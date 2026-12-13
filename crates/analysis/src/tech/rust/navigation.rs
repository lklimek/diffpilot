//! Source-only navigation in a bounded Rust syntax tree. Only syntax proven by a definition or call is queried.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};
use tree_sitter::{Node, ParseOptions, Parser, Point, Tree};

/// One confirmed callable declaration.
#[derive(Clone, Debug)]
pub struct SymbolDefinition {
    conditional: bool,
    /// File on the requested revision.
    pub path: String,
    /// One-based line of the identifier.
    pub line: u32,
    /// Zero-based UTF-8 byte column.
    pub column: u32,
    /// Qualified name.
    pub label: String,
    /// Source before the body.
    pub signature: String,
    /// Bounded untrusted Markdown from outer doc comments and literal attributes.
    pub documentation: String,
}

/// Candidate files and definitions already verified in the source file.
#[derive(Clone, Debug, Default)]
pub struct SymbolLookup {
    /// Further conventional Rust module files to inspect at the same commit.
    pub paths: Vec<String>,
    /// Confirmed local declarations.
    pub local: Vec<SymbolDefinition>,
    /// The receiver type cannot be proven from its declaration.
    pub uncertain: bool,
    name: String,
    module: Vec<String>,
    owner: Option<String>,
    method: bool,
    origin: String,
    children: Vec<String>,
    work: Work,
    remaining_time: Duration,
}

/// The largest Rust source parsed for a hover. Includes the 656 KB Platform persistence module.
pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 48;
const MAX_DOC: usize = 8192;
const MAX_HITS: usize = 12;

#[derive(Clone, Debug)]
struct Work {
    remaining: std::cell::Cell<usize>,
    deadline: Instant,
}
impl Default for Work {
    fn default() -> Self {
        Self {
            remaining: std::cell::Cell::new(240_000),
            deadline: Instant::now() + Duration::from_secs(2),
        }
    }
}
impl Work {
    fn visit(&self) -> bool {
        self.visit_depth(0)
    }
    fn visit_depth(&self, depth: usize) -> bool {
        let left = self.remaining.get();
        if left == 0 || depth > MAX_DEPTH || Instant::now() >= self.deadline {
            self.remaining.set(0);
            false
        } else {
            self.remaining.set(left - 1);
            true
        }
    }
    fn complete(&self) -> bool {
        self.remaining.get() > 0 && Instant::now() < self.deadline
    }
}

fn parse(work: &Work, source: &str) -> Option<Tree> {
    if source.len() > MAX_SOURCE_BYTES {
        return None;
    }
    if !work.visit() {
        return None;
    }
    let mut budget = |_: &tree_sitter::ParseState| {
        if !work.visit() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    parser.parse_with_options(
        &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut budget)),
    )
}

fn text<'a>(node: Node<'_>, s: &'a str) -> &'a str {
    &s[node.byte_range()]
}
fn field<'a>(node: Node<'_>, name: &str, s: &'a str) -> Option<&'a str> {
    Some(text(node.child_by_field_name(name)?, s))
}
fn ancestors<'a, 'tree>(work: &'a Work, node: Node<'tree>) -> impl Iterator<Item = Node<'tree>> + 'a
where
    'tree: 'a,
{
    std::iter::successors(Some(node), |n| n.parent())
        .enumerate()
        .map_while(move |(depth, n)| work.visit_depth(depth).then_some(n))
}
fn function(node: Node<'_>) -> bool {
    matches!(node.kind(), "function_item" | "function_signature_item")
}
fn ident(s: &str) -> bool {
    let s = s.strip_prefix("r#").unwrap_or(s);
    !s.is_empty() && s.len() <= 200 && s.chars().all(|c| c == '_' || c.is_alphanumeric())
}

fn module_path(path: &str) -> (String, Vec<String>) {
    let (root, relative) = if let Some((root, p)) = path.rsplit_once("/src/") {
        (format!("{root}/src/"), p)
    } else if let Some(p) = path.strip_prefix("src/") {
        ("src/".into(), p)
    } else {
        (String::new(), path)
    };
    let mut module: Vec<_> = relative
        .trim_end_matches(".rs")
        .split('/')
        .map(str::to_string)
        .collect();
    if module
        .last()
        .is_some_and(|s| matches!(s.as_str(), "lib" | "main" | "mod"))
    {
        module.pop();
    }
    (root, module)
}

fn node_module(work: &Work, path: &str, node: Node<'_>, s: &str) -> Vec<String> {
    let mut module = module_path(path).1;
    let mut nested = ancestors(work, node)
        .filter(|n| n.kind() == "mod_item")
        .filter_map(|n| field(n, "name", s))
        .take(MAX_DEPTH)
        .collect::<Vec<_>>();
    nested.reverse();
    module.extend(nested.into_iter().map(str::to_string));
    module
}

#[derive(Default)]
struct Imports {
    explicit: Vec<String>,
    wildcard: bool,
}

fn imports(
    work: &Work,
    node: Node<'_>,
    s: &str,
    prefix: &str,
    name: &str,
    out: &mut Imports,
    depth: usize,
) {
    if !work.visit_depth(depth) || out.explicit.len() > 1 {
        return;
    }
    let join = |part: &str| {
        if prefix.is_empty() {
            part.to_owned()
        } else {
            format!("{prefix}::{part}")
        }
    };
    match node.kind() {
        "use_wildcard" => out.wildcard = true,
        "scoped_use_list" => {
            if let Some(list) = node.child_by_field_name("list") {
                imports(
                    work,
                    list,
                    s,
                    &join(field(node, "path", s).unwrap_or("")),
                    name,
                    out,
                    depth + 1,
                )
            }
        }
        "use_list" => {
            let mut c = node.walk();
            for child in node.named_children(&mut c).take_while(|_| work.visit()) {
                imports(work, child, s, prefix, name, out, depth + 1)
            }
        }
        "use_as_clause" => {
            if field(node, "alias", s) == Some(name)
                && let Some(p) = field(node, "path", s)
            {
                out.explicit.push(join(p))
            }
        }
        "identifier" | "scoped_identifier" => {
            let raw = text(node, s);
            if raw.rsplit("::").next() == Some(name) {
                out.explicit.push(join(raw));
            }
        }
        _ => {}
    }
}

fn attr_name<'a>(node: Node<'_>, s: &'a str) -> Option<&'a str> {
    Some(text(node.named_child(0)?.named_child(0)?, s))
}

// Outer attributes are siblings of their item. Comments and other attributes can intervene.
fn attached(work: &Work, item: Node<'_>, s: &str, module_path: bool) -> bool {
    std::iter::successors(item.prev_named_sibling(), |n| n.prev_named_sibling())
        .take_while(|n| {
            work.visit()
                && matches!(
                    n.kind(),
                    "line_comment" | "block_comment" | "attribute_item"
                )
        })
        .any(|n| {
            n.kind() == "attribute_item"
                && match attr_name(n, s) {
                    Some("cfg" | "cfg_attr") => true,
                    Some("path") => module_path,
                    _ => false,
                }
        })
}

fn inner_gate(work: &Work, container: Node<'_>, s: &str) -> bool {
    let mut cursor = container.walk();
    container
        .named_children(&mut cursor)
        .take_while(|n| {
            work.visit()
                && matches!(
                    n.kind(),
                    "line_comment" | "block_comment" | "inner_attribute_item" | "shebang"
                )
        })
        .any(|n| {
            n.kind() == "inner_attribute_item"
                && matches!(attr_name(n, s), Some("cfg" | "cfg_attr"))
        })
}

// A condition on a shared enclosing module applies equally to the source reference and its target.
fn conditional(work: &Work, item: Node<'_>, s: &str, origin: Option<usize>) -> bool {
    ancestors(work, item)
        .take_while(|n| !origin.is_some_and(|at| n.byte_range().contains(&at)))
        .any(|n| match n.kind() {
            "source_file" | "declaration_list" => inner_gate(work, n, s),
            "function_item"
            | "function_signature_item"
            | "mod_item"
            | "impl_item"
            | "trait_item"
            | "type_item"
            | "use_declaration"
            | "struct_item"
            | "enum_item"
            | "union_item" => attached(work, n, s, false),
            _ => false,
        })
}

#[derive(Clone, Copy, PartialEq)]
enum Namespace {
    Value,
    Type,
}

fn binding(
    work: &Work,
    node: Node<'_>,
    s: &str,
    name: &str,
    namespace: Namespace,
    depth: usize,
) -> Result<Option<String>, ()> {
    if !work.visit_depth(depth) {
        return Err(());
    }
    for scope in ancestors(work, node)
        .filter(|n| matches!(n.kind(), "block" | "declaration_list" | "source_file"))
    {
        let mut found = Imports::default();
        let mut local = false;
        let mut alias = None;
        let mut cursor = scope.walk();
        for child in scope
            .named_children(&mut cursor)
            .take_while(|_| work.visit())
        {
            if child.kind() == "use_declaration" {
                if let Some(arg) = child.child_by_field_name("argument") {
                    let before = found.explicit.len();
                    imports(work, arg, s, "", name, &mut found, 0);
                    if found.explicit.len() != before && attached(work, child, s, false) {
                        return Err(());
                    }
                }
                continue;
            }
            let relevant = match namespace {
                Namespace::Value => function(child),
                Namespace::Type => matches!(
                    child.kind(),
                    "type_item"
                        | "struct_item"
                        | "enum_item"
                        | "union_item"
                        | "trait_item"
                        | "mod_item"
                ),
            };
            if !relevant || field(child, "name", s) != Some(name) {
                continue;
            }
            if local || alias.is_some() || conditional(work, child, s, Some(node.start_byte())) {
                return Err(());
            }
            if child.kind() == "type_item" {
                if child.child_by_field_name("type_parameters").is_some() {
                    return Err(());
                }
                alias = Some(child);
            } else if scope.kind() == "block" {
                return Err(());
            } else {
                local = true;
            }
        }
        if local || alias.is_some() {
            if !found.explicit.is_empty() {
                return Err(());
            }
            let Some(alias) = alias else { return Ok(None) };
            let ty = alias.child_by_field_name("type").ok_or(())?;
            if !matches!(ty.kind(), "type_identifier" | "scoped_type_identifier") {
                return Err(());
            }
            let target = text(ty, s);
            let (first, rest) = target.split_once("::").unwrap_or((target, ""));
            if matches!(first, "crate" | "self" | "super") {
                return Ok(Some(target.to_owned()));
            }
            let mut path = binding(work, alias, s, first, Namespace::Type, depth + 1)?
                .unwrap_or_else(|| format!("self::{first}"));
            if !rest.is_empty() {
                path.push_str("::");
                path.push_str(rest);
            }
            return Ok(Some(path));
        }
        match found.explicit.len() {
            0 if found.wildcard => return Err(()),
            0 => {}
            1 => return Ok(found.explicit.pop()),
            _ => return Err(()),
        }
        if scope.parent().is_some_and(|n| n.kind() == "mod_item") {
            break;
        }
    }
    Ok(None)
}

fn type_name<'a>(mut node: Node<'_>, s: &'a str) -> Option<&'a str> {
    for _ in 0..MAX_DEPTH {
        match node.kind() {
            "reference_type" | "generic_type" => node = node.child_by_field_name("type")?,
            "type_identifier" | "scoped_type_identifier" => return Some(text(node, s)),
            _ => return None,
        }
    }
    None
}

fn pattern_mentions(work: &Work, pattern: Node<'_>, s: &str, name: &str) -> bool {
    let mut stack = vec![(pattern, 0)];
    while let Some((n, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        if n.kind() == "identifier" && text(n, s) == name {
            return true;
        }
        let mut c = n.walk();
        stack.extend(
            n.named_children(&mut c)
                .take_while(|_| work.visit())
                .map(|child| (child, depth + 1)),
        );
    }
    false
}

// A local item or binding in the value namespace can shadow a module-level function.
fn local_binding(work: &Work, node: Node<'_>, s: &str, name: &str) -> bool {
    for scope in ancestors(work, node) {
        if condition_binds(work, scope, s, name) {
            return true;
        }
        match scope.kind() {
            "block" => {
                let mut c = scope.walk();
                for child in scope.named_children(&mut c).take_while(|_| work.visit()) {
                    if ((function(child) || matches!(child.kind(), "const_item" | "static_item"))
                        && field(child, "name", s) == Some(name))
                        || (child.kind() == "let_declaration"
                            && child.end_byte() <= node.start_byte()
                            && child
                                .child_by_field_name("pattern")
                                .is_some_and(|p| pattern_mentions(work, p, s, name)))
                    {
                        return true;
                    }
                }
            }
            "match_arm" | "for_expression" | "closure_expression" => {
                let pattern = scope
                    .child_by_field_name("pattern")
                    .or_else(|| scope.child_by_field_name("parameters"));
                if pattern.is_some_and(|p| pattern_mentions(work, p, s, name)) {
                    return true;
                }
            }
            _ if function(scope) => {
                let Some(params) = scope.child_by_field_name("parameters") else {
                    return false;
                };
                let mut c = params.walk();
                return params
                    .named_children(&mut c)
                    .take_while(|_| work.visit())
                    .any(|p| {
                        p.child_by_field_name("pattern")
                            .is_some_and(|n| pattern_mentions(work, n, s, name))
                    });
            }
            _ => {}
        }
    }
    false
}

fn generic_parameter(work: &Work, node: Node<'_>, s: &str, name: &str) -> bool {
    ancestors(work, node)
        .filter_map(|n| n.child_by_field_name("type_parameters"))
        .any(|params| {
            let mut c = params.walk();
            params
                .named_children(&mut c)
                .take_while(|_| work.visit())
                .any(|p| p.kind() == "type_parameter" && field(p, "name", s) == Some(name))
        })
}

fn condition_binds(work: &Work, node: Node<'_>, s: &str, name: &str) -> bool {
    let Some(cond) = node.child_by_field_name("condition") else {
        return false;
    };
    if cond.kind() == "let_condition" {
        return cond
            .child_by_field_name("pattern")
            .is_some_and(|p| pattern_mentions(work, p, s, name));
    }
    if cond.kind() == "let_chain" {
        let mut c = cond.walk();
        return cond
            .named_children(&mut c)
            .take_while(|_| work.visit())
            .filter(|n| n.kind() == "let_condition")
            .any(|n| {
                n.child_by_field_name("pattern")
                    .is_some_and(|p| pattern_mentions(work, p, s, name))
            });
    }
    false
}

fn receiver_type<'tree>(
    work: &Work,
    node: Node<'tree>,
    s: &str,
    receiver: &str,
) -> Option<Node<'tree>> {
    if receiver == "self" {
        return ancestors(work, node)
            .find(|n| n.kind() == "impl_item")
            .and_then(|n| n.child_by_field_name("type"));
    }
    if !ident(receiver) {
        return None;
    }
    for scope in ancestors(work, node) {
        if condition_binds(work, scope, s, receiver) {
            return None;
        }
        if scope.kind() == "block" {
            let mut cursor = scope.walk();
            let last = scope
                .named_children(&mut cursor)
                .take_while(|_| work.visit())
                .take_while(|n| n.end_byte() <= node.start_byte())
                .filter(|n| {
                    n.kind() == "let_declaration"
                        && n.child_by_field_name("pattern")
                            .is_some_and(|p| pattern_mentions(work, p, s, receiver))
                })
                .last();
            if let Some(decl) = last {
                if field(decl, "pattern", s) != Some(receiver) {
                    return None;
                }
                return decl.child_by_field_name("type");
            }
        }
        if matches!(
            scope.kind(),
            "closure_expression" | "match_arm" | "for_expression"
        ) {
            return None;
        }
        if function(scope) {
            let params = scope.child_by_field_name("parameters")?;
            let mut cursor = params.walk();
            let param = params
                .named_children(&mut cursor)
                .take_while(|_| work.visit())
                .find(|n| {
                    n.child_by_field_name("pattern")
                        .is_some_and(|p| pattern_mentions(work, p, s, receiver))
                })?;
            return param.child_by_field_name("type");
        }
    }
    None
}

fn destination(
    work: &Work,
    parts: &str,
    namespace: Namespace,
    here: &[String],
    node: Node<'_>,
    s: &str,
) -> Option<Vec<String>> {
    let mut split = parts.split("::");
    let first = split.next()?;
    let imported = match first {
        "crate" | "self" | "super" => None,
        _ => binding(work, node, s, first, namespace, 0).ok()?,
    };
    let mut all = imported
        .as_deref()
        .unwrap_or(first)
        .split("::")
        .chain(split)
        .peekable();
    let mut base = here.to_vec();
    match all.peek().copied()? {
        "crate" => {
            all.next();
            base.clear();
        }
        "self" => {
            all.next();
        }
        "super" => {
            while all.peek() == Some(&"super") {
                all.next();
                base.pop()?;
            }
        }
        // Without an explicit local root, external crates and prelude symbols cannot be inferred.
        name if imported.is_some() && name != first => return None,
        _ => {}
    }
    for part in all {
        if !ident(part) || base.len() >= MAX_DEPTH {
            return None;
        }
        base.push(part.to_string());
    }
    Some(base)
}

fn module_files(path: &str, module: &[String]) -> Vec<String> {
    let (root, _) = module_path(path);
    let mut files = Vec::new();
    // A module may be defined inline in one of its ancestor files.
    for depth in (1..=module.len()).rev().take(6) {
        let dir = module[..depth].join("/");
        files.extend([format!("{root}{dir}.rs"), format!("{root}{dir}/mod.rs")]);
    }
    files.extend([format!("{root}lib.rs"), format!("{root}main.rs")]);
    files.retain(|p| p != path && crate::blob::is_tree_path(p));
    files
}

/// Decode a string literal after the Rust grammar has identified its token.
fn literal_doc(node: Node<'_>, s: &str) -> Option<String> {
    if node.has_error() {
        return None;
    }
    let raw = text(node, s);
    let value = raw.get(raw.find('"')?.checked_add(1)?..raw.rfind('"')?)?;
    if node.kind() == "raw_string_literal" {
        return Some(value.into());
    }
    if node.kind() != "string_literal" {
        return None;
    }
    let mut chars = value.chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            '0' => out.push('\0'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '\n' => {
                while chars
                    .next_if(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
                    .is_some()
                {}
            }
            'x' => {
                let code = chars.next()?.to_digit(16)? * 16 + chars.next()?.to_digit(16)?;
                if code > 127 {
                    return None;
                }
                out.push(char::from_u32(code)?);
            }
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut code = 0u32;
                loop {
                    let c = chars.next()?;
                    if c == '}' {
                        break;
                    }
                    if c != '_' {
                        code = code.checked_mul(16)?.checked_add(c.to_digit(16)?)?;
                    }
                }
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

fn doc_attribute(node: Node<'_>, s: &str) -> Option<String> {
    let attr = node.named_child(0)?;
    if text(attr.named_child(0)?, s) != "doc" {
        return None;
    }
    let value = attr.child_by_field_name("value")?;
    literal_doc(value, s)
}

fn docs(work: &Work, node: Node<'_>, s: &str) -> String {
    let mut lines = Vec::new();
    let mut size = 0;
    for attr in std::iter::successors(node.prev_named_sibling(), |n| n.prev_named_sibling())
        .take(128)
        .take_while(|_| work.visit())
    {
        let raw = text(attr, s);
        if raw.len() > MAX_DOC {
            break;
        }
        let piece = match attr.kind() {
            "attribute_item" => doc_attribute(attr, s),
            "line_comment" if raw.starts_with("///") && !raw.starts_with("////") => Some(
                raw[3..]
                    .trim_end()
                    .strip_prefix(' ')
                    .unwrap_or(raw[3..].trim_end())
                    .to_string(),
            ),
            "block_comment" if raw.starts_with("/**") && !raw.starts_with("/***") => raw
                .strip_prefix("/**")
                .and_then(|v| v.strip_suffix("*/"))
                .map(|v| v.trim().to_owned()),
            "line_comment" | "block_comment" => None,
            _ => break,
        };
        if let Some(piece) = piece {
            size += piece.len() + 1;
            if size > MAX_DOC {
                break;
            }
            lines.push(piece);
        }
    }
    lines.reverse();
    lines.join("\n")
}

fn definition(work: &Work, path: &str, node: Node<'_>, s: &str) -> Option<SymbolDefinition> {
    let name = node.child_by_field_name("name")?;
    let signature = s
        .get(
            node.start_byte()
                ..node
                    .child_by_field_name("body")
                    .map_or(node.end_byte(), |b| b.start_byte()),
        )?
        .trim_end_matches(';')
        .trim();
    if signature.len() > 2048 || name.has_error() {
        return None;
    }
    let mut label = node_module(work, path, node, s);
    if let Some(owner) = owner(node, s) {
        label.push(owner.to_string());
    }
    label.push(text(name, s).to_owned());
    Some(SymbolDefinition {
        conditional: false,
        path: path.to_string(),
        line: u32::try_from(name.start_position().row + 1).ok()?,
        column: u32::try_from(name.start_position().column).ok()?,
        label: label.join("::"),
        signature: signature.into(),
        documentation: docs(work, node, s),
    })
}
fn owner<'a>(node: Node<'_>, s: &'a str) -> Option<&'a str> {
    let container = node.parent()?.parent()?;
    match container.kind() {
        "impl_item" => type_name(container.child_by_field_name("type")?, s)?
            .rsplit("::")
            .next(),
        "trait_item" => field(container, "name", s),
        _ => None,
    }
}

fn matches_in(
    work: &Work,
    path: &str,
    s: &str,
    tree: &Tree,
    q: &SymbolLookup,
    origin: Option<usize>,
) -> Vec<SymbolDefinition> {
    let mut stack = vec![(tree.root_node(), 0)];
    let mut out = Vec::new();
    while let Some((n, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        if function(n) {
            if field(n, "name", s) != Some(&q.name) {
                continue;
            }
            let own = owner(n, s);
            if own.is_some() == q.method
                && q.owner.as_deref().is_none_or(|o| Some(o) == own)
                && node_module(work, path, n, s) == q.module
                && let Some(mut d) = definition(work, path, n, s)
            {
                d.conditional = conditional(work, n, s, origin);
                out.push(d);
                if out.len() > MAX_HITS {
                    break;
                }
            }
        } else if matches!(
            n.kind(),
            "source_file" | "mod_item" | "impl_item" | "trait_item" | "declaration_list"
        ) {
            let mut c = n.walk();
            stack.extend(
                n.named_children(&mut c)
                    .take_while(|_| work.visit())
                    .map(|child| (child, depth + 1)),
            );
        }
    }
    out
}

/// Conventional module relationships relevant to this lookup. Custom path attributes and macro expansion
/// cannot prove a conventional destination.
fn children(work: &Work, path: &str, s: &str, tree: &Tree, wanted: &[String]) -> Vec<String> {
    let (root, _) = module_path(path);
    let mut out = Vec::new();
    let mut stack = vec![(tree.root_node(), 0)];
    while let Some((node, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        if node.kind() == "mod_item" {
            if attached(work, node, s, true) || conditional(work, node, s, None) {
                continue;
            }
            if node.child_by_field_name("body").is_none() {
                let module = node_module(work, path, node, s).join("/");
                for file in [
                    format!("{root}{module}.rs"),
                    format!("{root}{module}/mod.rs"),
                ] {
                    if wanted.contains(&file) && !out.contains(&file) {
                        out.push(file);
                    }
                }
                continue;
            }
        }
        if matches!(node.kind(), "source_file" | "mod_item" | "declaration_list") {
            let mut cursor = node.walk();
            stack.extend(
                node.named_children(&mut cursor)
                    .take_while(|_| work.visit())
                    .filter(|n| matches!(n.kind(), "mod_item" | "declaration_list"))
                    .map(|n| (n, depth + 1)),
            );
        }
    }
    out
}

fn reachable<'a>(root: &'a str, graph: &'a BTreeMap<String, Vec<String>>) -> BTreeSet<&'a str> {
    let mut visited = BTreeSet::new();
    let mut todo = vec![root];
    while let Some(path) = todo.pop() {
        if visited.insert(path)
            && let Some(children) = graph.get(path)
        {
            todo.extend(children.iter().map(String::as_str));
        }
    }
    visited
}

impl SymbolLookup {
    /// Finish the search in loaded module files. Source files are untrusted; only a chain of conventional
    /// module declarations from a shared crate root (or the reviewed file) confirms a cross-file candidate.
    /// The boolean indicates completeness within the supported source proof.
    pub fn resolve<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (Vec<SymbolDefinition>, bool) {
        self.resolve_with_budget(files).unwrap_or_default()
    }

    /// Returns None when the CPU-phase deadline or work budget interrupts the search.
    /// The caller can retry that position. Incomplete source evidence is a completed search.
    pub fn resolve_with_budget<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<(Vec<SymbolDefinition>, bool)> {
        let mut budget = self.work.clone();
        budget.deadline = Instant::now() + self.remaining_time;
        let work = &budget;
        let mut graph = BTreeMap::from([(self.origin.clone(), self.children.clone())]);
        let mut candidates = Vec::new();
        let mut complete = !self.uncertain;
        let mut wanted = self.paths.clone();
        wanted.push(self.origin.clone());
        for (path, source) in files {
            if !self.paths.iter().any(|p| p == path) {
                continue;
            }
            if let Some(tree) = parse(work, source) {
                graph.insert(
                    path.to_owned(),
                    children(work, path, source, &tree, &wanted),
                );
                candidates.extend(matches_in(work, path, source, &tree, self, None));
            } else {
                complete = false;
            }
        }
        let mut allowed = reachable(&self.origin, &graph);
        let (root, _) = module_path(&self.origin);
        for basename in ["lib.rs", "main.rs"] {
            let filename = format!("{root}{basename}");
            if let Some((path, _)) = graph.get_key_value(&filename) {
                let reached = reachable(path, &graph);
                if reached.contains(self.origin.as_str()) {
                    allowed.extend(reached);
                }
            }
        }
        let mut found = self.local.clone();
        found.extend(
            candidates
                .into_iter()
                .filter(|d| allowed.contains(d.path.as_str())),
        );
        complete &= !found.iter().any(|d| d.conditional);
        found.retain(|d| !d.conditional);
        found.sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
        found.dedup_by(|a, b| a.path == b.path && a.line == b.line && a.column == b.column);
        work.complete().then_some((found, complete))
    }
}

pub(super) fn lookup(path: &str, s: &str, line: u32, column: u32) -> Option<SymbolLookup> {
    lookup_with_work(path, s, line, column, Work::default())
}
fn lookup_with_work(
    path: &str,
    s: &str,
    line: u32,
    column: u32,
    budget: Work,
) -> Option<SymbolLookup> {
    let work = &budget;
    let row = usize::try_from(line.checked_sub(1)?).ok()?;
    let col = usize::try_from(column).ok()?;
    let tree = parse(work, s)?;
    let point = Point::new(row, col);
    let mut cursor = tree.walk();
    let mut depth = 0;
    let mut n = cursor.node();
    while work.visit_depth(depth) && cursor.goto_first_child_for_point(point).is_some() {
        let child = cursor.node();
        if child.start_position() > point || child.end_position() <= point {
            break;
        }
        if child.is_named() {
            n = child;
        }
        depth += 1;
    }
    if !work.complete() {
        return None;
    }
    if !matches!(n.kind(), "identifier" | "field_identifier")
        || n.start_position().row != row
        || !((n.start_position().column..n.end_position().column).contains(&col))
    {
        return None;
    }
    let parent = n.parent()?;
    let mut q = SymbolLookup {
        origin: path.to_owned(),
        name: text(n, s).to_string(),
        module: node_module(work, path, n, s),
        ..Default::default()
    };
    if !ident(&q.name) {
        return None;
    }
    if function(parent) && parent.child_by_field_name("name") == Some(n) {
        q.local.push(definition(work, path, parent, s)?);
        if !work.complete() {
            return None;
        }
        q.remaining_time = budget.deadline.saturating_duration_since(Instant::now());
        q.work = budget;
        return Some(q);
    }
    let callee = if matches!(parent.kind(), "field_expression" | "scoped_identifier")
        && (parent.child_by_field_name("field") == Some(n)
            || parent.child_by_field_name("name") == Some(n))
    {
        parent
    } else {
        n
    };
    let outer = callee
        .parent()
        .filter(|n| n.kind() == "generic_function")
        .unwrap_or(callee);
    let call = outer.parent()?;
    if call.kind() != "call_expression"
        || call.has_error()
        || call.child_by_field_name("function") != Some(outer)
    {
        return None;
    }
    if callee == n && local_binding(work, n, s, &q.name) {
        return None;
    }
    let here = q.module.clone();
    if callee.kind() == "field_expression" {
        q.method = true;
        if let Some(declaration) = receiver_type(work, n, s, field(callee, "value", s)?) {
            let ty = type_name(declaration, s)?;
            if generic_parameter(work, declaration, s, ty) {
                return None;
            }
            let mut qualified = destination(
                work,
                ty,
                Namespace::Type,
                &node_module(work, path, declaration, s),
                declaration,
                s,
            )?;
            q.owner = qualified.pop();
            q.module = qualified;
        } else {
            q.uncertain = true;
        }
    } else {
        let mut qualified = destination(
            work,
            text(callee, s),
            if callee == n {
                Namespace::Value
            } else {
                Namespace::Type
            },
            &here,
            n,
            s,
        )?;
        q.name = qualified.pop()?;
        if qualified
            .last()
            .is_some_and(|last| last.starts_with(char::is_uppercase))
        {
            q.method = true;
            q.owner = qualified.pop();
            if q.owner
                .as_deref()
                .is_some_and(|o| generic_parameter(work, n, s, o))
            {
                return None;
            }
            if q.owner.as_deref() == Some("Self") {
                q.owner = receiver_type(work, n, s, "self")
                    .and_then(|decl| type_name(decl, s))
                    .map(str::to_owned);
                q.uncertain = q.owner.is_none();
            }
        }
        q.module = qualified;
    }
    q.local = matches_in(work, path, s, &tree, &q, Some(n.start_byte()));
    if q.module != here {
        q.paths = module_files(path, &q.module);
        q.paths.extend(module_files(path, &module_path(path).1));
        q.paths.sort();
        q.paths.dedup();
        let mut wanted = q.paths.clone();
        wanted.push(path.to_owned());
        q.children = children(work, path, s, &tree, &wanted);
    }
    if !work.complete() {
        return None;
    }
    q.remaining_time = budget.deadline.saturating_duration_since(Instant::now());
    q.work = budget;
    Some(q)
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn ordinary_nested_call_respects_the_shared_work_counter() {
        let src = "fn run(){} fn outer(){ if true { run(); } }";
        let col = src.rfind("run()").unwrap() as u32;
        let q = lookup_with_work("src/lib.rs", src, 1, col, Work::default()).unwrap();
        assert_eq!(q.local[0].label, "run");
        let work = Work::default();
        work.remaining.set(3);
        assert!(lookup_with_work("src/lib.rs", src, 1, col, work).is_none());
        let q = lookup_with_work("src/lib.rs", src, 1, col, Work::default()).unwrap();
        q.work.remaining.set(0);
        assert!(q.resolve_with_budget([]).is_none());
        assert_eq!(q.resolve([]).0.len(), 0);
        assert!(!q.resolve([]).1);
    }
}
