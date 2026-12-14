//! Source-only navigation in a bounded Rust syntax tree. Only syntax proven by a definition or call is queried.
mod generics;
mod receiver;
use generics::{Nominal, blanket_arity};
use receiver::{Receiver, method_receiver};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};
use tree_sitter::{Node, ParseOptions, Parser, Point, Tree};
use unicode_normalization::UnicodeNormalization;

/// One callable declaration present in the pinned source.
#[derive(Clone, Debug)]
pub struct SymbolDefinition {
    unproven: bool,
    trait_method: bool,
    blanket_arity: Option<usize>,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CallKind {
    #[default]
    Free,
    Associated,
    Method,
}

/// Candidate files and definitions already verified in the source file.
#[derive(Clone, Debug, Default)]
pub struct SymbolLookup {
    /// Further conventional Rust module files to inspect at the same commit.
    pub paths: Vec<String>,
    /// Confirmed local declarations.
    pub local: Vec<SymbolDefinition>,
    /// The source does not prove which declaration a call reaches.
    pub uncertain: bool,
    name: String,
    module: Vec<String>,
    owner: Option<String>,
    kind: CallKind,
    generic_receiver: bool,
    receiver: Option<Receiver>,
    nominal: Nominal,
    origin: String,
    children: Vec<String>,
    work: Work,
    remaining_time: Duration,
}

/// The largest Rust source parsed for a hover. Includes the 656 KB Platform persistence module.
pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 48;
const MAX_LABEL: usize = 1024;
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
fn block_value_item(node: Node<'_>) -> bool {
    function(node)
        || matches!(node.kind(), "const_item" | "static_item")
        || (node.kind() == "struct_item"
            && node
                .child_by_field_name("body")
                .is_none_or(|body| body.kind() == "ordered_field_declaration_list"))
}
fn bare(s: &str) -> &str {
    s.strip_prefix("r#").unwrap_or(s)
}
fn ident(s: &str) -> bool {
    let s = bare(s);
    s.len() <= 200 && ra_ap_rustc_lexer::is_ident(s)
}
fn same_ident(a: &str, b: &str) -> bool {
    let (a, b) = (bare(a), bare(b));
    a == b || ((!a.is_ascii() || !b.is_ascii()) && a.nfc().eq(b.nfc()))
}
fn named(node: Node<'_>, s: &str, name: &str) -> bool {
    field(node, "name", s).is_some_and(|n| same_ident(n, name))
}
fn same_module(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_ident(a, b))
}
fn module_dir(module: &[impl AsRef<str>]) -> String {
    module
        .iter()
        .map(|p| bare(p.as_ref()))
        .collect::<Vec<_>>()
        .join("/")
}
fn prefix_bytes(parts: &[impl AsRef<str>]) -> usize {
    parts.iter().map(|p| p.as_ref().len() + 2).sum()
}

fn module_path(path: &str) -> (String, Vec<&str>) {
    let (root, relative) = if let Some((root, p)) = path.rsplit_once("/src/") {
        (format!("{root}/src/"), p)
    } else if let Some(p) = path.strip_prefix("src/") {
        ("src/".into(), p)
    } else {
        (String::new(), path)
    };
    let mut module: Vec<_> = relative.trim_end_matches(".rs").split('/').collect();
    if module
        .last()
        .is_some_and(|s| matches!(*s, "lib" | "main" | "mod"))
    {
        module.pop();
    }
    (root, module)
}

fn node_module(work: &Work, path: &str, node: Node<'_>, s: &str) -> Option<Vec<String>> {
    let mut module = module_path(path).1;
    let nested = ancestors(work, node)
        .filter(|n| n.kind() == "mod_item")
        .filter_map(|n| field(n, "name", s))
        .take(MAX_DEPTH)
        .collect::<Vec<_>>();
    module.extend(nested.into_iter().rev());
    (prefix_bytes(&module) <= MAX_LABEL).then(|| module.into_iter().map(str::to_owned).collect())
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
            if field(node, "alias", s).is_some_and(|alias| same_ident(alias, name))
                && let Some(p) = field(node, "path", s)
            {
                out.explicit.push(join(p))
            }
        }
        "identifier" | "scoped_identifier" => {
            let raw = text(node, s);
            if raw
                .rsplit("::")
                .next()
                .is_some_and(|part| same_ident(part, name))
            {
                out.explicit.push(join(raw));
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    #[default]
    Active,
    Possible,
    Inactive,
}

// Use the grammar's token-tree boundaries. Strings, comments and nested derive arguments
// cannot introduce a sibling cfg or path attribute. Unknown configurations stay possible.
fn attribute_gate(
    work: &Work,
    name: &str,
    args: Option<Node<'_>>,
    s: &str,
    module_path: bool,
    depth: usize,
) -> Gate {
    let name = name.strip_prefix("r#").unwrap_or(name);
    if name != "cfg" && name != "cfg_attr" {
        return if module_path && name == "path" {
            Gate::Possible
        } else {
            Gate::Active
        };
    }
    let Some(tree) = args.filter(|n| n.kind() == "token_tree") else {
        return Gate::Possible;
    };
    if !work.visit_depth(depth) || tree.child_count() > 128 {
        return Gate::Possible;
    }
    let mut cursor = tree.walk();
    let tokens: Vec<_> = tree
        .children(&mut cursor)
        .skip(1)
        .take(tree.child_count().saturating_sub(2) as usize)
        .take_while(|_| work.visit())
        .filter(|n| !matches!(n.kind(), "line_comment" | "block_comment"))
        .collect();
    let mut groups = tokens.split(|n| text(*n, s) == ",");
    let condition = match groups.next().unwrap_or_default() {
        [v] => match text(*v, s) {
            "true" => Gate::Active,
            "false" => Gate::Inactive,
            _ => Gate::Possible,
        },
        [op, empty]
            if empty.kind() == "token_tree"
                && empty.child_count() == 2
                && empty.child(0).is_some_and(|n| n.kind() == "(") =>
        {
            match text(*op, s) {
                "all" => Gate::Active,
                "any" => Gate::Inactive,
                _ => Gate::Possible,
            }
        }
        _ => Gate::Possible,
    };
    if name == "cfg" {
        return condition;
    }
    if condition == Gate::Inactive {
        return Gate::Active;
    }
    let applied = groups
        .filter_map(|nodes| nodes.split_first())
        .map(|(name, rest)| {
            attribute_gate(
                work,
                text(*name, s),
                rest.first().copied(),
                s,
                module_path,
                depth + 1,
            )
        })
        .max()
        .unwrap_or_default();
    if condition == Gate::Possible {
        applied.min(Gate::Possible)
    } else {
        applied
    }
}

fn gate(work: &Work, node: Node<'_>, s: &str, module_path: bool) -> Gate {
    let Some(attr) = node.named_child(0) else {
        return Gate::Possible;
    };
    let Some(name) = attr.named_child(0) else {
        return Gate::Possible;
    };
    attribute_gate(
        work,
        text(name, s),
        attr.child_by_field_name("arguments"),
        s,
        module_path,
        0,
    )
}

// Outer attributes are siblings of their item. Comments and other attributes can intervene.
fn attached(work: &Work, item: Node<'_>, s: &str, module_path: bool) -> Gate {
    std::iter::successors(item.prev_named_sibling(), |n| n.prev_named_sibling())
        .take_while(|n| {
            work.visit()
                && matches!(
                    n.kind(),
                    "line_comment" | "block_comment" | "attribute_item"
                )
        })
        .filter(|n| n.kind() == "attribute_item")
        .map(|n| gate(work, n, s, module_path))
        .max()
        .unwrap_or_default()
}

fn inner_gate(work: &Work, container: Node<'_>, s: &str) -> Gate {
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
        .filter(|n| n.kind() == "inner_attribute_item")
        .map(|n| gate(work, n, s, false))
        .max()
        .unwrap_or_default()
}

// A possible condition on a shared enclosing module applies equally to reference and target.
fn conditional(work: &Work, item: Node<'_>, s: &str, origin: Option<usize>) -> Gate {
    ancestors(work, item)
        .map(|n| {
            let condition = match n.kind() {
                "source_file" | "declaration_list" => inner_gate(work, n, s),
                "function_item"
                | "function_signature_item"
                | "mod_item"
                | "impl_item"
                | "trait_item"
                | "type_item"
                | "use_declaration"
                | "const_item"
                | "static_item"
                | "struct_item"
                | "enum_item"
                | "union_item" => attached(work, n, s, false),
                _ => Gate::Active,
            };
            if condition == Gate::Possible && origin.is_some_and(|at| n.byte_range().contains(&at))
            {
                Gate::Active
            } else {
                condition
            }
        })
        .max()
        .unwrap_or_default()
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
    for scope in ancestors(work, node).filter(|n| {
        matches!(n.kind(), "block" | "source_file")
            || (n.kind() == "declaration_list"
                && n.parent().is_some_and(|p| p.kind() == "mod_item"))
    }) {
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
                    let gate = attached(work, child, s, false);
                    if gate == Gate::Inactive {
                        continue;
                    }
                    let before = found.explicit.len();
                    imports(work, arg, s, "", name, &mut found, 0);
                    if found.explicit.len() != before && gate == Gate::Possible {
                        return Err(());
                    }
                }
                continue;
            }
            let relevant = match namespace {
                Namespace::Value if scope.kind() == "block" => block_value_item(child),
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
            if !relevant || !named(child, s, name) {
                continue;
            }
            let gate = conditional(work, child, s, Some(node.start_byte()));
            if gate == Gate::Inactive {
                continue;
            }
            // The candidates themselves retain the gates on alternative free-function declarations.
            if namespace == Namespace::Value && scope.kind() != "block" {
                local = true;
                continue;
            }
            if local || alias.is_some() || gate == Gate::Possible {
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

fn pattern_mentions(work: &Work, pattern: Node<'_>, s: &str, name: &str) -> bool {
    let mut stack = vec![(pattern, 0)];
    while let Some((n, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        if matches!(n.kind(), "identifier" | "shorthand_field_identifier")
            && same_ident(text(n, s), name)
        {
            return true;
        }
        if matches!(
            n.kind(),
            "scoped_identifier" | "const_block" | "range_pattern" | "generic_pattern"
        ) {
            continue;
        }
        let ty = n.child_by_field_name("type");
        let guard = n.child_by_field_name("condition");
        let mut c = n.walk();
        stack.extend(
            n.named_children(&mut c)
                .take_while(|_| work.visit())
                .filter(|child| Some(*child) != ty && Some(*child) != guard)
                .map(|child| (child, depth + 1)),
        );
    }
    false
}

// A local item or binding in the value namespace can shadow a module-level function.
fn local_binding(work: &Work, node: Node<'_>, s: &str, name: &str) -> bool {
    for scope in ancestors(work, node) {
        if scope_binds(work, scope, node.start_byte(), s, name) {
            return true;
        }
        match scope.kind() {
            "block" => {
                let mut c = scope.walk();
                for child in scope.named_children(&mut c).take_while(|_| work.visit()) {
                    let shadows = (block_value_item(child) && named(child, s, name))
                        || (child.kind() == "let_declaration"
                            && child.end_byte() <= node.start_byte()
                            && child
                                .child_by_field_name("pattern")
                                .is_some_and(|p| pattern_mentions(work, p, s, name)));
                    if shadows && attached(work, child, s, false) != Gate::Inactive {
                        return true;
                    }
                }
            }
            "match_arm" | "closure_expression" => {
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
                            && attached(work, p, s, false) != Gate::Inactive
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
                .any(|p| p.kind() == "type_parameter" && named(p, s, name))
        })
}

fn scope_binds(work: &Work, scope: Node<'_>, at: usize, s: &str, name: &str) -> bool {
    let binds = |n: Node<'_>| {
        n.child_by_field_name("pattern")
            .is_some_and(|p| pattern_mentions(work, p, s, name))
    };
    if scope.kind() == "for_expression" {
        return scope
            .child_by_field_name("body")
            .is_some_and(|b| b.byte_range().contains(&at))
            && binds(scope);
    }
    if scope
        .child_by_field_name("alternative")
        .is_some_and(|n| n.byte_range().contains(&at))
    {
        return false;
    }
    // A match guard is stored on the pattern, but its let bindings extend into the arm body.
    let condition_owner = match scope.kind() {
        "match_arm" => scope.child_by_field_name("pattern"),
        "if_expression" | "while_expression" => Some(scope),
        _ => None,
    };
    let Some(cond) = condition_owner.and_then(|owner| owner.child_by_field_name("condition"))
    else {
        return false;
    };
    let visible = |n: Node<'_>| n.kind() == "let_condition" && n.end_byte() <= at && binds(n);
    if cond.kind() == "let_chain" {
        let mut c = cond.walk();
        cond.named_children(&mut c)
            .take_while(|_| work.visit())
            .any(visible)
    } else {
        visible(cond)
    }
}

fn receiver_type<'tree>(
    work: &Work,
    path: &str,
    node: Node<'tree>,
    s: &str,
    receiver: &str,
) -> Option<(Node<'tree>, Option<Receiver>)> {
    if receiver == "self" {
        let method = ancestors(work, node).find(|n| function(*n))?;
        let owner = associated_container(method)?.child_by_field_name("type")?;
        let (form, gate) = method_receiver(work, method, s)?;
        return (gate == Gate::Active)
            .then(|| (owner, form.filter(|_| owner.kind() != "reference_type")));
    }
    if !ident(receiver) {
        return None;
    }
    let mut candidate = None;
    let mut consider = |binding: Node<'tree>| -> Option<Gate> {
        let pattern = binding.child_by_field_name("pattern")?;
        if !pattern_mentions(work, pattern, s, receiver) {
            return Some(Gate::Inactive);
        }
        let gate = attached(work, binding, s, false);
        if gate == Gate::Inactive {
            return Some(gate);
        }
        // The annotation belongs to the whole binding, never to a destructured field.
        if !same_ident(text(pattern, s), receiver) {
            return None;
        }
        let ty = binding.child_by_field_name("type")?;
        let form = Receiver::from_type(work, ty);
        if let Some((other, other_form)) = candidate
            && (form != other_form
                || type_path(work, path, ty, s)? != type_path(work, path, other, s)?)
        {
            return None;
        }
        candidate = Some((ty, form));
        Some(gate)
    };
    for scope in ancestors(work, node) {
        if scope_binds(work, scope, node.start_byte(), s, receiver) {
            return None;
        }
        if scope.kind() == "block" {
            // Search nearest first. A possible shadow also admits the next binding;
            // the first unconditional binding closes that set of alternatives.
            let mut cursor = scope.walk();
            cursor.goto_first_child_for_byte(node.start_byte())?;
            while cursor.goto_previous_sibling() && work.visit() {
                let binding = cursor.node();
                if binding.kind() == "let_declaration" && consider(binding)? == Gate::Active {
                    return candidate;
                }
            }
            // Items and imports are visible throughout the block, including before their declaration.
            for item in scope
                .named_children(&mut cursor)
                .take_while(|_| work.visit())
            {
                let shadows = if item.kind() == "use_declaration" {
                    let mut found = Imports::default();
                    imports(
                        work,
                        item.child_by_field_name("argument")?,
                        s,
                        "",
                        receiver,
                        &mut found,
                        0,
                    );
                    found.wildcard || !found.explicit.is_empty()
                } else {
                    block_value_item(item) && named(item, s, receiver)
                };
                if shadows && attached(work, item, s, false) != Gate::Inactive {
                    return None;
                }
            }
        }
        if matches!(scope.kind(), "closure_expression" | "match_arm") {
            return None;
        }
        if function(scope) {
            let params = scope.child_by_field_name("parameters")?;
            let mut cursor = params.walk();
            let mut active = false;
            for param in params
                .named_children(&mut cursor)
                .take_while(|_| work.visit())
            {
                if param.kind() == "parameter" {
                    active |= consider(param)? == Gate::Active;
                }
            }
            return if active { candidate } else { None };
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
        name if imported.is_some() && !same_ident(name, first) => return None,
        _ => {}
    }
    let mut bytes = prefix_bytes(&base);
    for part in all {
        bytes += part.len() + 2;
        if !ident(part) || base.len() >= MAX_DEPTH || bytes - 2 > MAX_LABEL {
            return None;
        }
        base.push(part.to_string());
    }
    Some(base)
}

fn module_files(path: &str, module: &[impl AsRef<str>]) -> Vec<String> {
    let (root, _) = module_path(path);
    let mut files = Vec::new();
    // A module may be defined inline in one of its ancestor files.
    for depth in (1..=module.len()).rev().take(6) {
        let dir = module_dir(&module[..depth]);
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

fn definition(
    work: &Work,
    path: &str,
    node: Node<'_>,
    s: &str,
    mut label: Vec<String>,
) -> Option<SymbolDefinition> {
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
    let trait_name = associated_container(node).and_then(|item| field(item, "trait", s));
    let bytes = prefix_bytes(&label)
        + trait_name.map_or(0, |name| name.len() + 6)
        + name.byte_range().len();
    if bytes > MAX_LABEL {
        return None;
    }
    if !label.is_empty()
        && let Some(trait_name) = trait_name
    {
        label = vec![format!("<{} as {trait_name}>", label.join("::"))];
    }
    label.push(text(name, s).to_owned());
    Some(SymbolDefinition {
        unproven: false,
        trait_method: false,
        blanket_arity: None,
        path: path.to_string(),
        line: u32::try_from(name.start_position().row + 1).ok()?,
        column: u32::try_from(name.start_position().column).ok()?,
        label: label.join("::"),
        signature: signature.into(),
        documentation: docs(work, node, s),
    })
}
fn associated_container(node: Node<'_>) -> Option<Node<'_>> {
    node.parent()?
        .parent()
        .filter(|n| matches!(n.kind(), "impl_item" | "trait_item"))
}

#[derive(PartialEq, Eq)]
struct DeclarationPath {
    segments: Vec<String>,
    specialized: bool,
}

// Resolve an impl's self type where the impl is written. Its lexical module can differ from
// the module that defines the type, and an imported name can be an alias.
fn type_path(work: &Work, path: &str, ty: Node<'_>, s: &str) -> Option<DeclarationPath> {
    let mut nominal = ty;
    let mut specialized = false;
    for depth in 0..=MAX_DEPTH {
        if !work.visit_depth(depth) {
            return None;
        }
        match nominal.kind() {
            "reference_type" => nominal = nominal.child_by_field_name("type")?,
            "generic_type" => {
                specialized = true;
                nominal = nominal.child_by_field_name("type")?;
            }
            "type_identifier" | "scoped_type_identifier" => {
                let name = text(nominal, s);
                if generic_parameter(work, ty, s, name) {
                    return None;
                }
                let here = node_module(work, path, ty, s)?;
                return Some(DeclarationPath {
                    segments: destination(work, name, Namespace::Type, &here, ty, s)?,
                    specialized,
                });
            }
            _ => return None,
        }
    }
    None
}

fn declaration_scope(work: &Work, path: &str, node: Node<'_>, s: &str) -> Option<DeclarationPath> {
    let container = associated_container(node);
    if let Some(item) = container.filter(|n| n.kind() == "impl_item") {
        return type_path(work, path, item.child_by_field_name("type")?, s);
    }
    let mut segments = node_module(work, path, node, s)?;
    if let Some(item) = container {
        let name = field(item, "name", s)?;
        if prefix_bytes(&segments) + name.len() > MAX_LABEL {
            return None;
        }
        segments.push(name.to_owned());
    }
    Some(DeclarationPath {
        segments,
        specialized: false,
    })
}

fn matches_in(
    work: &Work,
    path: &str,
    s: &str,
    tree: &Tree,
    q: &SymbolLookup,
    origin: Option<usize>,
) -> (Vec<SymbolDefinition>, bool, Nominal) {
    let mut nominal = Nominal::Missing;
    let mut stack = vec![(tree.root_node(), 0)];
    let mut out = Vec::new();
    let mut incomplete = false;
    while let Some((n, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        if matches!(n.kind(), "struct_item" | "enum_item" | "union_item")
            && q.owner.as_deref().is_some_and(|o| named(n, s, o))
            && node_module(work, path, n, s).is_some_and(|m| same_module(&m, &q.module))
        {
            nominal.include(Nominal::declaration(
                work,
                n,
                s,
                conditional(work, n, s, origin),
            ));
        }
        if function(n) {
            if !named(n, s, &q.name) {
                continue;
            }
            let container = associated_container(n);
            if container.is_some() != (q.kind != CallKind::Free) {
                continue;
            }
            let receiver = if q.kind == CallKind::Method {
                let Some((form, gate)) = method_receiver(work, n, s) else {
                    continue;
                };
                // Rust searches the expression type before borrowing or dereferencing it.
                // A trait outside the inspected source may win at an earlier receiver type.
                if form.is_some() && form == q.receiver {
                    gate
                } else {
                    gate.max(Gate::Possible)
                }
            } else {
                Gate::Active
            };
            if receiver == Gate::Inactive {
                continue;
            }
            let trait_impl = container.is_some_and(|i| i.child_by_field_name("trait").is_some());
            if q.owner.is_some() && container.is_some_and(|i| i.kind() == "trait_item") {
                continue;
            }
            if q.owner.is_some() && trait_impl && q.kind != CallKind::Method {
                continue;
            }
            let Some(scope) = declaration_scope(work, path, n, s) else {
                incomplete = true;
                continue;
            };
            let (module, own) = if q.kind != CallKind::Free {
                let Some((owner, module)) = scope.segments.split_last() else {
                    continue;
                };
                (module, Some(owner))
            } else {
                (scope.segments.as_slice(), None)
            };
            if !same_module(module, &q.module)
                || q.owner
                    .as_ref()
                    .is_some_and(|o| !own.is_some_and(|name| same_ident(name, o)))
            {
                continue;
            }
            let gate = conditional(work, n, s, origin);
            if gate == Gate::Inactive {
                continue;
            }
            let Some(mut d) = definition(work, path, n, s, scope.segments) else {
                incomplete = true;
                continue;
            };
            d.trait_method = trait_impl;
            d.unproven = trait_impl || gate == Gate::Possible || receiver == Gate::Possible;
            if scope.specialized || q.generic_receiver {
                d.blanket_arity = container.and_then(|i| blanket_arity(work, n, i, s));
                d.unproven |= d.blanket_arity.is_none();
            }
            out.push(d);
            if out.len() > MAX_HITS {
                incomplete = true;
                break;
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
    (out, incomplete, nominal)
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
            if attached(work, node, s, true) != Gate::Active
                || conditional(work, node, s, None) != Gate::Active
            {
                continue;
            }
            if node.child_by_field_name("body").is_none() {
                let Some(parts) = node_module(work, path, node, s) else {
                    continue;
                };
                let module = module_dir(&parts);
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
        let mut incomplete_paths = Vec::new();
        let mut remote_nominals = Vec::new();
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
                let (hits, incomplete, nominal) = matches_in(work, path, source, &tree, self, None);
                remote_nominals.push((path, nominal));
                candidates.extend(hits);
                if incomplete {
                    incomplete_paths.push(path);
                }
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
        complete &= !incomplete_paths.iter().any(|path| allowed.contains(path));
        let mut nominal = self.nominal;
        for (path, other) in remote_nominals {
            if allowed.contains(path) {
                nominal.include(other);
            }
        }
        let proven = |d: &SymbolDefinition| {
            !d.unproven
                && d.blanket_arity
                    .is_none_or(|arity| nominal == Nominal::Plain(arity))
        };
        // At the first receiver type, an applicable inherent method precedes traits.
        if complete && self.kind == CallKind::Method && found.iter().any(proven) {
            found.retain(|d| !d.trait_method);
        }
        complete &= found.iter().all(proven);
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
    let name = text(n, s);
    if !ident(name) {
        return None;
    }
    let parent = n.parent()?;
    let mut q = SymbolLookup {
        origin: path.to_owned(),
        name: name.to_owned(),
        module: node_module(work, path, n, s)?,
        ..Default::default()
    };
    if function(parent) && parent.child_by_field_name("name") == Some(n) {
        if conditional(work, parent, s, Some(n.start_byte())) == Gate::Inactive {
            return None;
        }
        let scope = declaration_scope(work, path, parent, s)?.segments;
        q.local.push(definition(work, path, parent, s, scope)?);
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
        q.kind = CallKind::Method;
        if let Some((declaration, form)) =
            receiver_type(work, path, n, s, field(callee, "value", s)?)
        {
            q.receiver = form;
            let mut ty = type_path(work, path, declaration, s)?;
            q.generic_receiver = ty.specialized;
            q.owner = ty.segments.pop();
            q.module = ty.segments;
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
            .is_some_and(|last| bare(last).starts_with(char::is_uppercase))
        {
            q.kind = CallKind::Associated;
            q.owner = qualified.pop();
            if q.owner
                .as_deref()
                .is_some_and(|o| generic_parameter(work, n, s, o))
            {
                return None;
            }
            if q.owner.as_deref() == Some("Self") {
                let ty = ancestors(work, n)
                    .find(|p| p.kind() == "impl_item")?
                    .child_by_field_name("type")?;
                let owner = type_path(work, path, ty, s)?;
                q.generic_receiver = owner.specialized;
                qualified = owner.segments;
                q.owner = qualified.pop();
            }
        }
        q.module = qualified;
    }
    let (hits, incomplete, nominal) = matches_in(work, path, s, &tree, &q, Some(n.start_byte()));
    q.nominal = nominal;
    q.local = hits;
    q.uncertain |= incomplete;
    if !same_module(&q.module, &here) {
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
