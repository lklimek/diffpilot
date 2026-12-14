//! Scope root-dependent calls independently in each pinned Cargo target that attaches the origin.
use super::{
    Gate, Layout, SymbolDefinition, SymbolLookup, Work, conditional, layout, literal_doc,
    lookup_in, module_files, node_module, parse, text,
};
use std::collections::{BTreeMap, BTreeSet};

type Sources<'a> = BTreeMap<&'a str, &'a str>;

// Only package manifests declare targets. Virtual workspaces still supply inherited settings.
fn packages<'a>(work: &Work, documents: &[(&'a str, &'a str)]) -> Option<Vec<(&'a str, &'a str)>> {
    if documents.len() > 12 {
        return None;
    }
    let mut out = Vec::new();
    for &(path, source) in documents {
        work.visit().then_some(())?;
        let doc = layout::manifest(source)?;
        if let Some(package) = doc.get("package") {
            if let Some(pointer) = package.get("workspace") {
                let dir = path.strip_suffix("Cargo.toml")?.trim_end_matches('/');
                let workspace =
                    layout::relative_to(dir, &format!("{}/Cargo.toml", pointer.as_str()?), dir)?;
                let (_, source) = documents.iter().find(|(p, _)| *p == workspace)?;
                layout::manifest(source)?.get("workspace")?;
            }
            out.push((path, source));
        } else if doc.get("workspace").is_none() {
            return None;
        }
    }
    Some(out)
}

// Enumerate literal members and shallow directory globs only. More general patterns need a tree walk.
fn workspace(
    work: &Work,
    docs: &[(&str, &str)],
    entries: &[crate::blob::TreeEntry],
) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    if docs.len() > 12 {
        return None;
    }
    let parsed = docs
        .iter()
        .map(|(p, s)| {
            work.visit().then_some(())?;
            Some((p.strip_suffix("Cargo.toml")?, layout::manifest(s)?))
        })
        .collect::<Option<Vec<_>>>()?;
    let (mut explicit, mut globs) = (BTreeSet::new(), BTreeSet::new());
    for (prefix, doc) in &parsed {
        let Some(ws) = doc.get("workspace") else {
            continue;
        };
        let dir = prefix.trim_end_matches('/');
        if let Some(exclusions) = ws.get("exclude") {
            let exclusions = exclusions.as_array()?;
            if exclusions.len() > 12
                || !exclusions.iter().all(|e| {
                    work.visit()
                        && e.as_str().is_some_and(|s| {
                            !s.contains(['*', '?', '[', ']', '{', '}'])
                                && layout::relative_to(dir, &format!("{s}/Cargo.toml"), dir)
                                    .is_some()
                        })
                })
            {
                return None;
            }
        }
        if ws
            .get("members")
            .is_some_and(|m| m.as_array().is_none_or(|a| a.len() > 12))
        {
            return None;
        }
        let rules = crate::deps::RootRules::from_workspace(dir, ws.as_table_like());
        for (member, member_doc) in parsed.iter().filter(|(p, _)| p.starts_with(prefix)) {
            let member_dir = member.trim_end_matches('/');
            let dependencies = crate::deps::path_dependencies(
                member_doc,
                ws.as_table_like(),
                || work.visit(),
                |inherited, relative| {
                    let base = if inherited { dir } else { member_dir };
                    layout::relative_to(base, &format!("{relative}/Cargo.toml"), base)
                },
            );
            for dependency in dependencies {
                let dependency = dependency?;
                if dependency.starts_with(prefix)
                    && !rules.excluded(dependency.strip_suffix("/Cargo.toml").unwrap_or(""))
                {
                    explicit.insert(dependency);
                    if explicit.len() > 12 {
                        return None;
                    }
                }
            }
        }
        let Some(members) = ws.get("members") else {
            continue;
        };
        for m in members.as_array()? {
            work.visit().then_some(())?;
            let m = m.as_str()?;
            let glob = m.strip_suffix("/*");
            let part = glob.unwrap_or(m);
            if part.contains(['*', '?', '[', ']', '{', '}']) {
                return None;
            }
            let path = layout::relative_to(dir, &format!("{part}/Cargo.toml"), dir)?;
            if glob.is_some() {
                let base = path.strip_suffix("/Cargo.toml")?;
                globs.insert(base.to_owned());
                for entry in entries {
                    work.visit().then_some(())?;
                    if let crate::blob::TreeEntry::Directory(dir) = entry
                        && dir
                            .rsplit_once('/')
                            .is_some_and(|(parent, _)| parent == base)
                        && !rules.excluded(dir)
                    {
                        explicit.insert(format!("{dir}/Cargo.toml"));
                    }
                }
            } else {
                explicit.insert(path);
            }
        }
    }
    (explicit.len() <= 12 && work.complete()).then_some((explicit, globs))
}

impl SymbolLookup {
    // Resume the shared processing clock only while interpreting source metadata.
    fn discover<T>(&mut self, f: impl FnOnce(&Self, &Work) -> Option<T>) -> Option<T> {
        let mut work = self.work.clone();
        work.deadline = std::time::Instant::now() + self.remaining_time;
        let result = work.visit().then(|| f(self, &work)).flatten();
        self.work.remaining.set(work.remaining.get());
        self.remaining_time = work
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        result.filter(|_| !self.processing_exhausted())
    }

    /// An admitted processing phase used all available time or work units.
    pub fn processing_exhausted(&self) -> bool {
        self.remaining_time.is_zero() || self.work.remaining.get() == 0
    }

    /// The other workspace targets could not all be inspected within the evidence limits.
    pub fn mark_workspace_partial(&mut self) {
        self.partial_workspace = true;
    }

    /// Ancestor manifests, nearest first. Only root-sensitive positions need package metadata.
    pub fn manifests(&self) -> Vec<String> {
        if self.position.is_none() {
            return Vec::new();
        }
        let mut path = self.origin.as_str();
        let mut out = Vec::new();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if out.len() >= 12 {
                return out;
            }
            out.push(format!("{parent}/Cargo.toml"));
            path = parent;
        }
        out.push("Cargo.toml".into());
        out
    }

    /// Pinned directories needed to enumerate supported workspace member globs.
    pub fn member_directories(&mut self, docs: &[(&str, &str)]) -> Option<Vec<String>> {
        self.discover(|_, work| {
            Some(
                workspace(work, docs, &[])
                    .unwrap_or_default()
                    .1
                    .into_iter()
                    .collect(),
            )
        })
    }

    /// Remember the complete bounded member inventory before resolving any root-dependent position.
    pub fn member_paths(
        &mut self,
        docs: &[(&str, &str)],
        entries: &[crate::blob::TreeEntry],
    ) -> Option<Vec<String>> {
        let inventory = self.discover(|_, work| Some(workspace(work, docs, entries)))?;
        let members: Vec<_> = match inventory {
            Some((paths, _)) => paths.into_iter().collect(),
            None => {
                self.mark_workspace_partial();
                Vec::new()
            }
        };
        self.members = Some(members.clone());
        Some(members)
    }

    /// All shallow discovery directories for the pinned ancestor packages.
    pub fn package_directories(&mut self, documents: &[(&str, &str)]) -> Option<Vec<String>> {
        self.discover(|_, work| {
            let mut dirs = BTreeSet::new();
            for (manifest, source) in packages(work, documents)? {
                work.visit().then_some(())?;
                dirs.extend(layout::directories(manifest, source)?);
            }
            Some(dirs.into_iter().collect())
        })
    }

    /// Exact, bounded candidate reads across the pinned packages.
    pub fn package_paths(
        &mut self,
        documents: &[(&str, &str)],
        entries: &[crate::blob::TreeEntry],
    ) -> Option<Vec<String>> {
        self.discover(|query, work| query.source_paths(work, documents, entries))
    }

    fn source_paths(
        &self,
        budget: &Work,
        documents: &[(&str, &str)],
        entries: &[crate::blob::TreeEntry],
    ) -> Option<Vec<String>> {
        let files: Vec<_> = entries
            .iter()
            .map(|entry| match entry {
                crate::blob::TreeEntry::File(path) => std::borrow::Cow::Borrowed(path.as_str()),
                crate::blob::TreeEntry::Directory(path) => {
                    std::borrow::Cow::Owned(format!("{path}/main.rs"))
                }
            })
            .collect();
        let mut roots = BTreeSet::new();
        for (manifest, source) in packages(budget, documents)? {
            budget.visit().then_some(())?;
            roots.extend(
                layout::targets(
                    budget,
                    manifest,
                    source,
                    files
                        .iter()
                        .map(|f| f.as_ref())
                        .chain(std::iter::once(self.origin.as_str())),
                    true,
                )?
                .into_iter()
                .map(|(path, _)| path),
            );
            if roots.len() > 24 {
                return None;
            }
        }
        let mut paths: BTreeSet<_> = self.paths.iter().cloned().collect();
        for root in roots {
            budget.visit().then_some(())?;
            let mut work = budget.clone();
            work.layout = Layout::target(&root);
            paths.insert(root);
            paths.extend(module_files(&work, &self.origin, &self.module));
            if self.origin.starts_with(&work.layout.directory) {
                paths.extend(module_files(
                    &work,
                    &self.origin,
                    &work.layout.segments(&self.origin),
                ));
            }
            if paths.len() > 80 {
                return None;
            }
            budget.remaining.set(work.remaining.get());
        }
        paths.remove(&self.origin);
        Some(paths.into_iter().collect())
    }

    pub(super) fn resolve_targets(
        &self,
        budget: &mut Work,
        files: &Sources<'_>,
        missing: &mut BTreeSet<String>,
        index: &super::DeclarationIndex,
    ) -> Option<(Vec<SymbolDefinition>, bool)> {
        let (line, col, origin) = self.position.as_ref()?;
        let mut sources = files.clone();
        sources.insert(&self.origin, origin);
        let ancestors = self.manifests();
        if ancestors.last().is_none_or(|m| m != "Cargo.toml") {
            return Some((vec![], false));
        }
        let mut documents: Vec<_> = ancestors
            .iter()
            .filter_map(|m| files.get_key_value(m.as_str()).map(|(p, s)| (*p, *s)))
            .collect();
        let inventory = workspace(budget, &documents, &[]);
        let mut complete = !self.partial_workspace && inventory.is_some();
        let (explicit, globs) = inventory.unwrap_or_default();
        complete &= self.members.is_some() || globs.is_empty();
        for manifest in explicit.iter().chain(self.members.iter().flatten()) {
            let Some((&p, &s)) = files.get_key_value(manifest.as_str()) else {
                complete = false;
                continue;
            };
            if layout::manifest(s).is_none_or(|doc| doc.get("package").is_none()) {
                return Some((vec![], false));
            }
            if !documents.iter().any(|(path, _)| *path == p) {
                documents.push((p, s));
            }
        }
        // A newly loaded member may depend on another workspace package beyond the read window.
        if complete
            && workspace(budget, &documents, &[]).is_none_or(|(required, _)| {
                required
                    .iter()
                    .any(|m| !documents.iter().any(|(p, _)| p == m))
            })
        {
            complete = false;
        }
        documents.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        let Some((roots, all_packages)) = package_roots(budget, &documents, &sources) else {
            return Some((vec![], false));
        };
        complete &= all_packages;
        let mut found = Vec::new();
        let complete_inventory = complete;
        let mut guaranteed_context = false;
        for ((root, modern), certain) in &roots {
            if !sources.contains_key(root.as_str()) {
                continue;
            }
            budget.layout = Layout::target(root);
            budget.layout.modern_imports = *modern;
            let mut unread = BTreeSet::new();
            let (attached, opaque) = attach(budget, root, &sources, self, &mut unread)?;
            if opaque || !unread.is_empty() {
                complete = false;
                missing.extend(
                    unread
                        .into_iter()
                        .take(12usize.saturating_sub(missing.len())),
                );
            }
            let Some(status) = attached.get(&self.origin) else {
                continue;
            };
            guaranteed_context |= *certain && *status == Gate::Active;
            if *status != Gate::Active || local_module(budget, &self.origin) {
                complete = false;
                continue;
            }
            let Some(q) = lookup_in(&self.origin, origin, *line, *col, budget, true) else {
                if !budget.complete() {
                    return None;
                }
                complete = false;
                continue;
            };
            let (mut hits, exact) =
                q.resolve_in_files(budget, sources.iter().map(|(p, s)| (*p, *s)), index)?;
            complete &= exact
                && hits.len() == 1
                && !local_module(budget, &hits[0].path)
                && attached.values().all(|gate| *gate == Gate::Active);
            found.append(&mut hits);
        }
        found.sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
        found.dedup_by(|a, b| a.path == b.path && a.line == b.line && a.column == b.column);
        complete &= guaranteed_context && found.len() == 1;
        found.truncate(super::MAX_HITS);
        // More unrelated sources cannot complete a partial workspace proof. Keep its verified hits.
        if !complete_inventory && !found.is_empty() {
            missing.clear();
        }
        budget.complete().then_some((found, complete))
    }
}

type TargetContexts = BTreeMap<(String, bool), bool>;

fn package_roots(
    work: &Work,
    documents: &[(&str, &str)],
    files: &Sources<'_>,
) -> Option<(TargetContexts, bool)> {
    let mut contexts = BTreeMap::new();
    let mut complete = true;
    for (manifest, source) in packages(work, documents)? {
        work.visit().then_some(())?;
        let document = layout::manifest(source)?;
        let inherited = document
            .get("package")
            .and_then(|p| p.as_table_like())
            .filter(|p| p.get("edition").is_some_and(crate::deps::inherits));
        let modern = inherited
            .and_then(|package| {
                crate::deps::workspace_edition(
                    manifest,
                    package,
                    documents.iter().copied().filter(|(p, _)| {
                        p.strip_suffix("Cargo.toml")
                            .is_some_and(|dir| manifest.starts_with(dir))
                    }),
                )
            })
            .and_then(|edition| layout::modern_edition(&edition));
        let roots = layout::targets(
            work,
            manifest,
            source,
            files.keys().copied(),
            modern.unwrap_or(true),
        )?;
        if !roots
            .iter()
            .any(|(root, _)| files.contains_key(root.as_str()))
        {
            complete = false;
            continue;
        }
        let guaranteed = if inherited.is_some() && modern.is_none() {
            Some(layout::targets(
                work,
                manifest,
                source,
                files.keys().copied(),
                false,
            )?)
        } else {
            None
        };
        for root in roots {
            let certain = guaranteed
                .as_ref()
                .is_none_or(|legacy| legacy.iter().any(|(path, _)| path == &root.0));
            *contexts.entry(root).or_default() |= certain;
        }
        // Every legacy root also exists under modern discovery. Both import origins
        // must agree when the workspace edition is unavailable.
        for root in guaranteed.into_iter().flatten() {
            contexts.insert(root, true);
        }
        if contexts.len() > 24 {
            return None;
        }
    }
    Some((contexts, complete))
}

// An empty segment cannot name a Rust module. It isolates a block-scoped attachment from crate paths.
fn local_module(work: &Work, file: &str) -> bool {
    work.layout
        .modules
        .get(file)
        .is_some_and(|scope| scope.iter().any(String::is_empty))
}

// A macro can emit an out-of-line module, including inside an expression block.
// A disabled enclosing item or statement prevents that expansion.
fn macro_can_attach(work: &Work, node: tree_sitter::Node<'_>, source: &str) -> bool {
    if node.kind() != "macro_invocation"
        && !(node.is_named()
            && node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "block" | "source_file" | "declaration_list"))
            && super::statement_macro(work, node, source))
    {
        return false;
    }
    super::ancestors(work, node).all(|n| match n.kind() {
        "source_file" => super::inner_attributes(work, n, source).membership != Gate::Inactive,
        _ => super::attached(work, n, source) != Gate::Inactive,
    })
}

// Visit module declarations in a container, including declarations inside executable blocks.
// A discovered module's own items are handled separately with its physical directory.
fn module_sites<'tree>(
    work: &Work,
    container: tree_sitter::Node<'tree>,
    source: &str,
    check_macros: bool,
) -> Option<(Vec<tree_sitter::Node<'tree>>, bool)> {
    let mut modules = Vec::new();
    let mut opaque = false;
    let mut cursor = container.walk();
    if !cursor.goto_first_child() {
        return Some((modules, opaque));
    }
    let mut depth = 1;
    loop {
        if !work.visit_depth(depth) {
            return None;
        }
        let node = cursor.node();
        if check_macros && !opaque && macro_can_attach(work, node, source) {
            opaque = true;
        }
        if node.kind() == "mod_item" {
            modules.push(node);
        } else if node.is_named()
            && !matches!(
                node.kind(),
                "token_tree" | "macro_definition" | "attribute_item" | "inner_attribute_item"
            )
            && (depth != 1
                || text(node, source).contains("mod")
                || (check_macros && !opaque && text(node, source).contains(['!', '#'])))
            && cursor.goto_first_child()
        {
            depth += 1;
            continue;
        }
        while !cursor.goto_next_sibling() {
            if depth == 1 || !cursor.goto_parent() {
                return Some((modules, opaque));
            }
            depth -= 1;
        }
    }
}

// Traverse only candidates already admitted by the bounded source read. The lexical name comes from
// the declaring `mod`, including for an explicitly relocated file.
fn attach(
    work: &mut Work,
    root: &str,
    files: &Sources<'_>,
    lookup: &SymbolLookup,
    unread: &mut BTreeSet<String>,
) -> Option<(BTreeMap<String, Gate>, bool)> {
    let mut opaque = false;
    let mut pending = vec![(
        root.to_owned(),
        Vec::new(),
        work.layout.directory.clone(),
        Gate::Active,
        None::<String>,
    )];
    let mut gates = BTreeMap::new();
    while let Some((file, module, mut directory, gate, inner_path_base)) = pending.pop() {
        if !work.visit_depth(module.len()) {
            return None;
        }
        if let Some(old) = work.layout.modules.get(&file) {
            if old != &module || gates.get(&file) != Some(&gate) {
                gates.insert(file, Gate::Possible);
            }
            continue;
        }
        work.layout.modules.insert(file.clone(), module);
        gates.insert(file.clone(), gate);
        let source = files[file.as_str()];
        let tree = parse(work, source)?;
        let verified = file.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut source_base = verified.to_owned();
        if let Some(base) = inner_path_base {
            let attrs = ModulePaths::of(work, tree.root_node(), source);
            if attrs.opaque || attrs.paths.len() + usize::from(attrs.default) != 1 {
                opaque = true;
                continue;
            }
            if let Some(value) = attrs.paths.first() {
                // In a separate module file the inner path names a virtual file, whose
                // parent becomes the base for both conventional and attributed children.
                let Some(path) = layout::relative_to(&base, value, verified) else {
                    opaque = true;
                    continue;
                };
                directory = path
                    .rsplit_once('/')
                    .map_or_else(String::new, |(dir, _)| format!("{dir}/"));
                source_base = directory.trim_end_matches('/').to_owned();
            }
        }
        let mut nodes = vec![(tree.root_node(), directory, gate, 0)];
        while let Some((container, directory, scope, depth)) = nodes.pop() {
            if !work.visit_depth(depth) {
                return None;
            }
            // The root already compiles as itself. Reattaching an ancestor file would be circular.
            let check_macros = !opaque && root != lookup.origin && file != lookup.origin;
            let (modules, macro_attachment) = module_sites(work, container, source, check_macros)?;
            opaque |= macro_attachment;
            for node in modules {
                let active = conditional(work, node, source, None).max(scope);
                if active == Gate::Inactive {
                    continue;
                }
                let Some(scope) = node_module(work, &file, node, source) else {
                    opaque = true;
                    continue;
                };
                let mut module = scope.segments;
                if let Some(index) = scope.block_local_at {
                    module.insert(index, String::new());
                }
                let Some(name) = module.last() else {
                    opaque = true;
                    continue;
                };
                let attrs = ModulePaths::of(work, node, source);
                opaque |= attrs.opaque;
                let choices = attrs.paths.len() + usize::from(attrs.default);
                let gate = if attrs.opaque || choices > 1 {
                    Gate::Possible
                } else {
                    active
                };
                let base = if container.kind() == "source_file" {
                    source_base.as_str()
                } else {
                    directory.trim_end_matches('/')
                };
                for choice in attrs
                    .paths
                    .iter()
                    .map(Some)
                    .chain(attrs.default.then_some(None))
                {
                    if !work.visit() {
                        return None;
                    }
                    let (path, custom) = if let Some(value) = choice {
                        let Some(path) = layout::relative_to(base, value, verified) else {
                            opaque = true;
                            continue;
                        };
                        (path, true)
                    } else {
                        (format!("{directory}{}", work.identifier_name(name)), false)
                    };
                    if nodes.len() + pending.len() >= 96 || !crate::blob::is_tree_path(&path) {
                        opaque = true;
                        continue;
                    }
                    if let Some(body) = node.child_by_field_name("body") {
                        nodes.push((body, format!("{path}/"), gate, depth + 1));
                        continue;
                    }
                    let (paths, child_dir) = if custom {
                        let dir = path
                            .rsplit_once('/')
                            .map_or_else(String::new, |(p, _)| format!("{p}/"));
                        (vec![path], dir)
                    } else {
                        (
                            vec![format!("{path}.rs"), format!("{path}/mod.rs")],
                            format!("{path}/"),
                        )
                    };
                    if paths.iter().all(|p| !files.contains_key(p.as_str())) {
                        for path in paths.into_iter().filter(|p| !lookup.paths.contains(p)) {
                            if unread.len() < 12 {
                                unread.insert(path);
                            } else {
                                opaque = true;
                            }
                        }
                    } else {
                        for path in paths.into_iter().filter(|p| files.contains_key(p.as_str())) {
                            pending.push((
                                path,
                                module.clone(),
                                child_dir.clone(),
                                gate,
                                (!custom).then(|| base.to_owned()),
                            ));
                        }
                    }
                }
            }
        }
    }
    Some((gates, opaque))
}

// Rust uses the first enabled path attribute. Fold from the closest (last) attribute
// so an earlier unconditional literal replaces every later alternative.
struct ModulePaths {
    paths: Vec<String>,
    default: bool,
    opaque: bool,
}
impl ModulePaths {
    fn of(work: &Work, node: tree_sitter::Node<'_>, s: &str) -> Self {
        let mut out = Self {
            paths: vec![],
            default: true,
            opaque: false,
        };
        let body = if node.kind() == "source_file" {
            Some(node)
        } else {
            node.child_by_field_name("body")
        };
        let last_inner = body.and_then(|body| super::inner_attribute_nodes(work, body).last());
        let inner = std::iter::successors(last_inner, |n| n.prev_named_sibling())
            .take_while(|_| work.visit())
            .filter(|n| n.kind() == "inner_attribute_item");
        for item in inner.chain(super::outer_attribute_nodes(work, node)) {
            let Some(attr) = item.named_child(0) else {
                out.opaque = true;
                continue;
            };
            let Some(name) = attr.named_child(0) else {
                out.opaque = true;
                continue;
            };
            match work.identifier_name(text(name, s)).as_ref() {
                "path" => out.literal(attr.child_by_field_name("value"), s, Gate::Active),
                "cfg_attr" => out.conditional(
                    work,
                    attr.child_by_field_name("arguments"),
                    s,
                    Gate::Active,
                    0,
                ),
                _ => {}
            }
        }
        out
    }

    fn literal(&mut self, value: Option<tree_sitter::Node<'_>>, source: &str, gate: Gate) {
        if gate == Gate::Active {
            self.paths.clear();
            self.default = false;
            self.opaque = false;
        }
        let Some(path) = value
            .filter(|n| n.byte_range().len() <= 4096)
            .and_then(|n| literal_doc(n, source))
        else {
            self.opaque = true;
            return;
        };
        if !self.paths.contains(&path) {
            if self.paths.len() < 4 {
                self.paths.push(path);
            } else {
                self.opaque = true;
            }
        }
    }

    fn conditional(
        &mut self,
        work: &Work,
        args: Option<tree_sitter::Node<'_>>,
        s: &str,
        parent: Gate,
        depth: usize,
    ) {
        let Some(tokens) = super::attribute_tokens(work, args, depth) else {
            self.opaque = true;
            return;
        };
        let mut attrs = tokens.split(|n| text(*n, s) == ",");
        let gate = parent.max(super::config_condition(
            work,
            attrs.next().unwrap_or_default(),
            s,
            depth + 1,
        ));
        if gate == Gate::Inactive {
            return;
        }
        for attr in attrs.rev() {
            let Some((name, rest)) = attr.split_first() else {
                continue;
            };
            match work.identifier_name(text(*name, s)).as_ref() {
                "path" => self.literal(
                    match rest {
                        [eq, value] if text(*eq, s) == "=" => Some(*value),
                        _ => None,
                    },
                    s,
                    gate,
                ),
                "cfg_attr" => self.conditional(work, rest.first().copied(), s, gate, depth + 1),
                _ => {}
            }
        }
    }
}
