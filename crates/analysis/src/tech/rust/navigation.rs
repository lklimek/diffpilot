//! Source-only navigation in a bounded Rust syntax tree. Only syntax proven by a definition or call is queried.
mod generics;
mod layout;
mod receiver;
mod targets;
mod visibility;
use super::super::SymbolBudgetExceeded;
use generics::{Nominal, blanket_arity};
use layout::Layout;
use receiver::{Receiver, method_receiver};
use std::borrow::Cow;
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
    associated: bool,
    blanket_arity: Option<usize>,
    needs_attachment: bool,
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
    Qualified,
    Associated,
    Method,
}

/// Zero-based source rows by pinned path and declaration spelling. Entries only guide traversal.
pub type DeclarationIndex = BTreeMap<String, BTreeMap<String, Vec<usize>>>;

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
    caller_module: Vec<String>,
    owner: Option<String>,
    kind: CallKind,
    generic_receiver: bool,
    needs_attachment: bool,
    members: Option<Vec<String>>,
    partial_workspace: bool,
    receiver: Option<Receiver>,
    nominal: Nominal,
    origin: String,
    work: Work,
    remaining_time: Duration,
    position: Option<(u32, u32, std::sync::Arc<str>)>,
}

/// The largest Rust source parsed for a hover. Includes the 656 KB Platform persistence module.
pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 48;
const MAX_LABEL: usize = 1024;
const MAX_DOC: usize = 8192;
const MAX_HITS: usize = 12;

#[derive(Clone, Debug)]
struct Work {
    layout: Layout,
    rooted: std::cell::Cell<bool>,
    remaining: std::cell::Cell<usize>,
    deadline: Instant,
}
impl Default for Work {
    fn default() -> Self {
        Self {
            layout: Layout::default(),
            rooted: std::cell::Cell::new(false),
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
    // Keep source text for coordinates and labels. Charge non-ASCII normalization by input
    // length so adversarial combining sequences cannot bypass the shared semantic budget.
    fn identifier_name<'s>(&self, spelling: &'s str) -> Cow<'s, str> {
        let name = spelling.strip_prefix("r#").unwrap_or(spelling);
        if name.len() > 200 || !name.is_ascii() {
            let left = self.remaining.get().saturating_sub(name.len());
            self.remaining.set(left);
            if left > 0 && !name.is_ascii() {
                return Cow::Owned(name.nfc().collect());
            }
        }
        Cow::Borrowed(name)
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
fn prefix_bytes(parts: &[impl AsRef<str>]) -> usize {
    parts.iter().map(|p| p.as_ref().len() + 2).sum()
}
fn named(work: &Work, node: Node<'_>, key: &str, s: &str, name: &str) -> bool {
    field(node, key, s).is_some_and(|v| work.identifier_name(v) == work.identifier_name(name))
}

fn same_path(work: &Work, left: &[String], right: &[String]) -> bool {
    left.iter()
        .map(|p| work.identifier_name(p))
        .eq(right.iter().map(|p| work.identifier_name(p)))
}

fn module_directory(work: &Work, parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| work.identifier_name(p))
        .collect::<Vec<_>>()
        .join("/")
}

fn ident(work: &Work, s: &str) -> bool {
    let s = work.identifier_name(s);
    s.len() <= 200 && ra_ap_rustc_lexer::is_ident(&s)
}

struct ModuleScope {
    file_depth: usize,
    segments: Vec<String>,
    block_local_at: Option<usize>,
}

fn node_module(work: &Work, path: &str, node: Node<'_>, s: &str) -> Option<ModuleScope> {
    let mut segments = work.layout.segments(path);
    let file_depth = segments.len();
    let mut block_local_at = None;
    let nested: Vec<_> = ancestors(work, node)
        .filter(|n| n.kind() == "mod_item")
        .collect();
    let mut bytes = prefix_bytes(&segments);
    for item in nested.into_iter().rev() {
        if item.parent().is_some_and(|parent| parent.kind() == "block") {
            block_local_at.get_or_insert(segments.len());
        }
        if let Some(name) = field(item, "name", s) {
            bytes += name.len() + 2;
            if bytes > MAX_LABEL {
                return None;
            }
            segments.push(name.to_owned());
        }
    }
    (bytes <= MAX_LABEL).then_some(ModuleScope {
        file_depth,
        segments,
        block_local_at,
    })
}

#[derive(Default)]
struct Imports {
    namespace: Namespace,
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
        if prefix == "::" {
            format!("::{part}")
        } else if prefix.is_empty() {
            part.to_owned()
        } else {
            format!("{prefix}::{part}")
        }
    };
    let join_path = |path| match parsed_path(work, path, s) {
        Some((absolute, segments)) => {
            let path = segments.join("::");
            if absolute {
                format!("::{path}")
            } else {
                join(&path)
            }
        }
        None => join(text(path, s)),
    };
    match node.kind() {
        "use_wildcard" => out.wildcard = true,
        "scoped_use_list" => {
            if let Some(list) = node.child_by_field_name("list") {
                imports(
                    work,
                    list,
                    s,
                    &node
                        .child_by_field_name("path")
                        .map(join_path)
                        .unwrap_or_else(|| "::".into()),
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
            if named(work, node, "alias", s, name)
                && let Some(path) = node.child_by_field_name("path")
            {
                if path.kind() != "self" {
                    out.explicit.push(join_path(path));
                } else if out.namespace == Namespace::Type {
                    out.explicit.push(if prefix.is_empty() {
                        "self".to_owned()
                    } else {
                        prefix.to_owned()
                    });
                }
            }
        }
        "self" if out.namespace == Namespace::Type => {
            // The grouped self leaf imports the prefix in the type namespace only.
            let prefix_node = ancestors(work, node)
                .take_while(|n| n.kind() != "use_declaration")
                .find_map(|n| n.child_by_field_name("path"));
            if prefix_node.is_some_and(|p| {
                let leaf = p.child_by_field_name("name").unwrap_or(p);
                work.identifier_name(text(leaf, s)) == work.identifier_name(name)
            }) {
                out.explicit.push(prefix.to_owned());
            }
        }
        "identifier" | "scoped_identifier" => {
            let leaf = node.child_by_field_name("name").unwrap_or(node);
            if work.identifier_name(text(leaf, s)) == work.identifier_name(name) {
                out.explicit.push(join_path(node));
            }
        }
        _ => {}
    }
}

fn import_path(
    work: &Work,
    scope: Node<'_>,
    source: &str,
    path: String,
    reference: usize,
) -> Result<String, ()> {
    let head = path.split("::").next().ok_or(())?;
    if matches!(head, "self" | "super" | "crate") {
        return Ok(path);
    }
    // The first pass plans reads. Only a pinned target can confirm a bare use.
    work.rooted.set(true);
    if !work.layout.modern_imports {
        return Ok(format!("crate::{}", path.trim_start_matches("::")));
    }
    // A modern import needs a proven module in its declaration scope. An absolute
    // path names an external crate, and block items may shadow a module.
    let mut cursor = scope.walk();
    let local_module = scope.kind() != "block"
        && !head.is_empty()
        && scope
            .named_children(&mut cursor)
            .take_while(|_| work.visit())
            .any(|item| {
                item.kind() == "mod_item"
                    && named(work, item, "name", source, head)
                    && conditional(work, item, source, Some(reference)) == Gate::Active
            });
    local_module.then(|| format!("self::{path}")).ok_or(())
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    #[default]
    Active,
    Possible,
    Inactive,
}

const BUILTIN_DERIVES: &[&str] = &[
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "Eq",
    "Hash",
    "Ord",
    "PartialEq",
    "PartialOrd",
];

// The standard derive appends items, but a macro import can shadow its name.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Expansion {
    #[default]
    None,
    BuiltinDerive(u16),
    Derive,
    Replace,
}

#[derive(Default)]
struct Attributes {
    membership: Gate,
    expansion: Expansion,
}

impl Attributes {
    fn combine(self, other: Self) -> Self {
        Self {
            membership: self.membership.max(other.membership),
            expansion: match (self.expansion, other.expansion) {
                (Expansion::BuiltinDerive(a), Expansion::BuiltinDerive(b)) => {
                    Expansion::BuiltinDerive(a | b)
                }
                (a, b) => a.max(b),
            },
        }
    }
}

// A bit for each unqualified builtin lets us check only the names used by siblings.
fn builtin_derives(work: &Work, args: Option<Node<'_>>, s: &str, depth: usize) -> Option<u16> {
    let tokens = attribute_tokens(work, args, depth)?;
    let mut names = 0;
    for group in tokens
        .split(|n| text(*n, s) == ",")
        .filter(|g| !g.is_empty())
    {
        let [name] = group else { return None };
        let index = BUILTIN_DERIVES
            .iter()
            .position(|&builtin| text(*name, s) == builtin)?;
        names |= 1 << index;
    }
    Some(names)
}

// Use token-tree boundaries so a nested argument cannot introduce a sibling attribute.
fn attribute_effects(
    work: &Work,
    name: &str,
    args: Option<Node<'_>>,
    s: &str,
    depth: usize,
) -> Attributes {
    let name = name.strip_prefix("r#").unwrap_or(name);
    if name != "cfg" && name != "cfg_attr" {
        return Attributes {
            membership: if name == "test" {
                Gate::Possible
            } else {
                Gate::Active
            },
            expansion: match name {
                "derive" => builtin_derives(work, args, s, depth)
                    .map_or(Expansion::Derive, Expansion::BuiltinDerive),
                "allow"
                | "expect"
                | "warn"
                | "deny"
                | "forbid"
                | "doc"
                | "deprecated"
                | "must_use"
                | "repr"
                | "non_exhaustive"
                | "inline"
                | "cold"
                | "track_caller"
                | "ignore"
                | "should_panic"
                | "path"
                | "automatically_derived"
                | "target_feature"
                | "link_name"
                | "link_section"
                | "no_mangle"
                | "used" => Expansion::None,
                _ => Expansion::Replace,
            },
        };
    }
    let Some(tokens) = attribute_tokens(work, args, depth) else {
        return Attributes {
            membership: Gate::Possible,
            expansion: if name == "cfg_attr" {
                Expansion::Replace
            } else {
                Expansion::None
            },
        };
    };
    let mut groups = tokens.split(|n| text(*n, s) == ",");
    let condition = config_condition(work, groups.next().unwrap_or_default(), s, depth + 1);
    if name == "cfg" {
        return Attributes {
            membership: condition,
            expansion: Expansion::None,
        };
    }
    if condition == Gate::Inactive {
        return Attributes::default();
    }
    let mut applied = groups
        .filter_map(|nodes| nodes.split_first())
        .map(|(name, rest)| {
            if rest.first().is_some_and(|token| token.kind() == "::") {
                return Attributes {
                    expansion: Expansion::Replace,
                    ..Default::default()
                };
            }
            attribute_effects(work, text(*name, s), rest.first().copied(), s, depth + 1)
        })
        .fold(Attributes::default(), Attributes::combine);
    if condition == Gate::Possible {
        if applied.membership == Gate::Inactive {
            applied.expansion = Expansion::None;
        }
        applied.membership = applied.membership.min(Gate::Possible);
    }
    applied
}

fn attribute_tokens<'tree>(
    work: &Work,
    args: Option<Node<'tree>>,
    depth: usize,
) -> Option<Vec<Node<'tree>>> {
    let tree = args.filter(|n| n.kind() == "token_tree")?;
    if !work.visit_depth(depth) || tree.child_count() > 128 {
        return None;
    }
    let mut cursor = tree.walk();
    Some(
        tree.children(&mut cursor)
            .skip(1)
            .take(tree.child_count().saturating_sub(2) as usize)
            .take_while(|_| work.visit())
            .filter(|n| !matches!(n.kind(), "line_comment" | "block_comment"))
            .collect(),
    )
}
fn config_condition(work: &Work, nodes: &[Node<'_>], s: &str, depth: usize) -> Gate {
    match nodes {
        [value] => match text(*value, s) {
            "true" => Gate::Active,
            "false" => Gate::Inactive,
            _ => Gate::Possible,
        },
        [op, args]
            if args.kind() == "token_tree" && args.child(0).is_some_and(|n| n.kind() == "(") =>
        {
            let Some(tokens) = attribute_tokens(work, Some(*args), depth) else {
                return Gate::Possible;
            };
            let mut predicates = tokens
                .split(|n| text(*n, s) == ",")
                .filter(|p| !p.is_empty())
                .map(|p| config_condition(work, p, s, depth + 1));
            match text(*op, s) {
                "all" => predicates.max().unwrap_or(Gate::Active),
                "any" => predicates.min().unwrap_or(Gate::Inactive),
                "not" => match (predicates.next(), predicates.next()) {
                    (Some(Gate::Active), None) => Gate::Inactive,
                    (Some(Gate::Inactive), None) => Gate::Active,
                    _ => Gate::Possible,
                },
                _ => Gate::Possible,
            }
        }
        _ => Gate::Possible,
    }
}
fn attribute(work: &Work, node: Node<'_>, s: &str) -> Attributes {
    if let Some(attr) = node.named_child(0)
        && let Some(name) = attr.named_child(0)
    {
        attribute_effects(
            work,
            text(name, s),
            attr.child_by_field_name("arguments"),
            s,
            0,
        )
    } else {
        Attributes {
            membership: Gate::Possible,
            expansion: Expansion::Replace,
        }
    }
}

// Outer attributes are siblings of their item. Comments and other attributes can intervene.
fn outer_attribute_nodes<'a, 'tree: 'a>(
    work: &'a Work,
    item: Node<'tree>,
) -> impl Iterator<Item = Node<'tree>> + 'a {
    std::iter::successors(item.prev_named_sibling(), |n| n.prev_named_sibling())
        .take_while(|n| {
            work.visit()
                && matches!(
                    n.kind(),
                    "line_comment" | "block_comment" | "attribute_item"
                )
        })
        .filter(|n| n.kind() == "attribute_item")
}

fn item_attributes(work: &Work, item: Node<'_>, s: &str) -> Attributes {
    let outer = outer_attribute_nodes(work, item)
        .map(|n| attribute(work, n, s))
        .fold(Attributes::default(), Attributes::combine);
    // Inner attributes at the start of these bodies apply to the enclosing item.
    if matches!(
        item.kind(),
        "function_item" | "impl_item" | "trait_item" | "mod_item" | "foreign_mod_item"
    ) && let Some(body) = item.child_by_field_name("body")
    {
        outer.combine(inner_attributes(work, body, s))
    } else {
        outer
    }
}

fn nominal_item(node: Node<'_>) -> bool {
    matches!(node.kind(), "struct_item" | "enum_item" | "union_item")
}

fn may_be_rewritten(work: &Work, path: &str, item: Node<'_>, s: &str) -> bool {
    ancestors(work, item).any(|n| match item_attributes(work, n, s).expansion {
        Expansion::None => false,
        Expansion::Replace => true,
        Expansion::BuiltinDerive(_) | Expansion::Derive => {
            !nominal_item(n) || derive_may_be_imported(work, path, n, s)
        }
    })
}

// A non-root file cannot exclude a crate-level macro-use import from this source alone.
fn derive_may_be_imported(work: &Work, path: &str, item: Node<'_>, s: &str) -> bool {
    work.rooted.set(true);
    if !work.layout.roots.iter().any(|root| root == path) {
        return true;
    }
    let mut sibling_derives = 0;
    let mut uses = Vec::new();
    let opaque = ancestors(work, item)
        .filter(|n| matches!(n.kind(), "source_file" | "declaration_list" | "block"))
        .any(|scope| {
            let mut cursor = scope.walk();
            scope
                .named_children(&mut cursor)
                .take_while(|_| work.visit())
                .any(|child| {
                    if child == item {
                        return false;
                    }
                    match statement_expansion(work, child, s) {
                        Expansion::None => {}
                        // Ordinary derives only emit impls. A use can still shadow a builtin.
                        Expansion::BuiltinDerive(names) if nominal_item(child) => {
                            sibling_derives |= names
                        }
                        _ => return true,
                    }
                    if child.kind() != "use_declaration"
                        || attached(work, child, s) == Gate::Inactive
                    {
                        return false;
                    }
                    let Some(arg) = child.child_by_field_name("argument") else {
                        return true;
                    };
                    let mut found = Imports::default();
                    imports(work, arg, s, "", "derive", &mut found, 0);
                    uses.push(arg);
                    found.wildcard || !found.explicit.is_empty()
                })
        });
    opaque
        || BUILTIN_DERIVES.iter().enumerate().any(|(i, name)| {
            sibling_derives & (1 << i) != 0
                && uses.iter().take_while(|_| work.visit()).any(|&arg| {
                    let mut found = Imports::default();
                    imports(work, arg, s, "", name, &mut found, 0);
                    !found.explicit.is_empty()
                })
        })
}

fn attached(work: &Work, item: Node<'_>, s: &str) -> Gate {
    item_attributes(work, item, s).membership
}

fn inner_attribute_nodes<'a, 'tree: 'a>(
    work: &'a Work,
    container: Node<'tree>,
) -> impl Iterator<Item = Node<'tree>> + 'a {
    std::iter::successors(container.named_child(0), |n| n.next_named_sibling())
        .take_while(|n| {
            work.visit()
                && matches!(
                    n.kind(),
                    "line_comment" | "block_comment" | "inner_attribute_item" | "shebang"
                )
        })
        .filter(|n| n.kind() == "inner_attribute_item")
}

fn inner_attributes(work: &Work, container: Node<'_>, s: &str) -> Attributes {
    inner_attribute_nodes(work, container)
        .map(|n| attribute(work, n, s))
        .fold(Attributes::default(), Attributes::combine)
}

// A possible condition on a shared enclosing module applies equally to reference and target.
fn conditional(work: &Work, item: Node<'_>, s: &str, origin: Option<usize>) -> Gate {
    ancestors(work, item)
        .map(|n| {
            let condition = match n.kind() {
                "source_file" => inner_attributes(work, n, s).membership,
                "function_item"
                | "function_signature_item"
                | "foreign_mod_item"
                | "trait_item"
                | "impl_item"
                | "mod_item"
                | "use_declaration"
                | "extern_crate_declaration"
                | "type_item" => {
                    let attrs = item_attributes(work, n, s);
                    // A procedural attribute can preserve a caller while replacing a sibling item.
                    if attrs.expansion != Expansion::None {
                        return attrs.membership.max(Gate::Possible);
                    }
                    attrs.membership
                }
                "struct_item" | "enum_item" | "union_item" | "const_item" | "static_item" => {
                    attached(work, n, s)
                }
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Namespace {
    #[default]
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
    for scope in ancestors(work, node) {
        if generic_parameter(work, scope, s, name, namespace).is_some() {
            // A parameter cannot establish a concrete module path or free function.
            return Err(());
        }
        let item_scope = matches!(scope.kind(), "block" | "source_file")
            || (scope.kind() == "declaration_list"
                && scope.parent().is_some_and(|p| p.kind() == "mod_item"));
        if !item_scope {
            continue;
        }
        let mut found = Imports {
            namespace,
            ..Default::default()
        };
        let mut local = false;
        let mut glob_may_win = false;
        let mut alias = None;
        let mut cursor = scope.walk();
        for child in scope
            .named_children(&mut cursor)
            .take_while(|_| work.visit())
        {
            // An item macro in the impl's module can bind even a primitive spelling.
            if namespace == Namespace::Type
                && (scope.kind() == "block" || node.kind() == "primitive_type")
                && name != "Self"
                && statement_macro(work, child, s)
            {
                return Err(());
            }
            if namespace == Namespace::Type && child.kind() == "extern_crate_declaration" {
                let bound = field(child, "alias", s).or_else(|| field(child, "name", s));
                if bound.is_some_and(|n| work.identifier_name(n) == work.identifier_name(name)) {
                    match conditional(work, child, s, Some(node.start_byte())) {
                        Gate::Inactive => {}
                        Gate::Active if field(child, "name", s) == Some("self") => {
                            found.explicit.push("crate".to_owned());
                        }
                        _ => return Err(()),
                    }
                }
                continue;
            }
            if child.kind() == "use_declaration" {
                if let Some(arg) = child.child_by_field_name("argument") {
                    let gate = conditional(work, child, s, Some(node.start_byte()));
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
            if !relevant || !named(work, child, "name", s, name) {
                continue;
            }
            let gate = conditional(work, child, s, Some(node.start_byte()));
            if gate == Gate::Inactive {
                continue;
            }
            // The candidates themselves retain the gates on alternative free-function declarations.
            if namespace == Namespace::Value && scope.kind() != "block" {
                // A qualified or renamed test attribute can remove the named function.
                glob_may_win |= item_attributes(work, child, s).expansion != Expansion::None;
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
                // A glob can supply both a replacement derive and a fallback type.
                glob_may_win |= item_attributes(work, child, s).expansion != Expansion::None;
                local = true;
            }
        }
        if local || alias.is_some() {
            if !found.explicit.is_empty() || (found.wildcard && glob_may_win) {
                return Err(());
            }
            let Some(alias) = alias else { return Ok(None) };
            let ty = alias.child_by_field_name("type").ok_or(())?;
            if !matches!(ty.kind(), "type_identifier" | "scoped_type_identifier") {
                return Err(());
            }
            let segments = path_segments(work, ty, s).ok_or(())?;
            let (&first, rest) = segments.split_first().ok_or(())?;
            if matches!(first, "crate" | "self" | "super") {
                return Ok(Some(segments.join("::")));
            }
            let mut path = binding(work, alias, s, first, Namespace::Type, depth + 1)?
                .unwrap_or_else(|| format!("self::{first}"));
            if !rest.is_empty() {
                path.push_str("::");
                path.push_str(&rest.join("::"));
            }
            return Ok(Some(path));
        }
        match found.explicit.len() {
            0 if found.wildcard => return Err(()),
            0 => {}
            1 => {
                return import_path(
                    work,
                    scope,
                    s,
                    found.explicit.pop().ok_or(())?,
                    node.start_byte(),
                )
                .map(Some);
            }
            _ => return Err(()),
        }
        if scope.parent().is_some_and(|n| n.kind() == "mod_item") {
            break;
        }
    }
    Ok(None)
}

fn pattern_may_bind(work: &Work, pattern: Node<'_>, s: &str, name: &str) -> bool {
    let mut stack = vec![(pattern, 0)];
    while let Some((n, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        // A procedural pattern macro can introduce a call-site binding absent from its input.
        if n.is_error() || n.kind() == "macro_invocation" {
            return true;
        }
        if matches!(n.kind(), "identifier" | "shorthand_field_identifier")
            && work.identifier_name(text(n, s)) == work.identifier_name(name)
        {
            return true;
        }
        if matches!(
            n.kind(),
            "scoped_identifier" | "generic_pattern" | "range_pattern" | "const_block"
        ) {
            continue;
        }
        let constructor = n.child_by_field_name("type");
        let guard = n.child_by_field_name("condition");
        let mut c = n.walk();
        stack.extend(
            n.named_children(&mut c)
                .take_while(|_| work.visit())
                .filter(|child| Some(*child) != constructor && Some(*child) != guard)
                .map(|child| (child, depth + 1)),
        );
    }
    false
}

// A statement macro can emit block-wide items or call-site bindings absent from its input.
fn statement_macro(work: &Work, statement: Node<'_>, s: &str) -> bool {
    statement_expansion(work, statement, s) != Expansion::None
}

fn statement_expansion(work: &Work, statement: Node<'_>, s: &str) -> Expansion {
    let invocation = statement.kind() == "macro_invocation"
        || (statement.kind() == "expression_statement"
            && statement
                .named_child(0)
                .is_some_and(|n| n.kind() == "macro_invocation"));
    if matches!(
        statement.kind(),
        "line_comment" | "block_comment" | "attribute_item" | "inner_attribute_item"
    ) {
        return Expansion::None;
    }
    let attrs = item_attributes(work, statement, s);
    if attrs.membership == Gate::Inactive {
        Expansion::None
    } else if invocation {
        Expansion::Replace
    } else {
        attrs.expansion
    }
}

// These items introduce names throughout their block. A braced struct only names a type.
fn block_value_gate(work: &Work, item: Node<'_>, s: &str, name: &str) -> Gate {
    if item.kind() == "foreign_mod_item" {
        let Some(body) = item.child_by_field_name("body") else {
            return Gate::Inactive;
        };
        let mut cursor = body.walk();
        let matches = body
            .named_children(&mut cursor)
            .take_while(|_| work.visit())
            .any(|child| {
                (function(child) || child.kind() == "static_item")
                    && named(work, child, "name", s, name)
                    && attached(work, child, s) != Gate::Inactive
            });
        return if matches {
            attached(work, item, s)
        } else {
            Gate::Inactive
        };
    }
    if block_value_item(item) && named(work, item, "name", s, name) {
        attached(work, item, s)
    } else {
        Gate::Inactive
    }
}

// Err means that this block can supply the value but cannot establish its type.
fn block_receiver_item<'tree>(
    work: &Work,
    block: Node<'tree>,
    s: &str,
    name: &str,
) -> Result<Option<Node<'tree>>, ()> {
    let mut declaration = None;
    let mut imported = Imports::default();
    let mut cursor = block.walk();
    for item in block
        .named_children(&mut cursor)
        .take_while(|_| work.visit())
    {
        if statement_macro(work, item, s) {
            return Err(());
        }
        if item.kind() == "use_declaration" {
            if let Some(arg) = item.child_by_field_name("argument")
                && attached(work, item, s) != Gate::Inactive
            {
                imports(work, arg, s, "", name, &mut imported, 0);
            }
            continue;
        }
        match block_value_gate(work, item, s, name) {
            Gate::Inactive => continue,
            Gate::Active
                if declaration.is_none() && matches!(item.kind(), "const_item" | "static_item") =>
            {
                declaration = Some(item);
            }
            _ => return Err(()),
        }
    }
    // A named declaration has priority over a glob in the same scope.
    if !imported.explicit.is_empty() || (imported.wildcard && declaration.is_none()) {
        return Err(());
    }
    Ok(declaration)
}

// Nested items see enclosing block items but cannot capture locals or generic parameters.
// Associated items share the generic parameters of the enclosing trait or impl.
fn value_scopes<'a, 'tree: 'a>(
    work: &'a Work,
    node: Node<'tree>,
) -> impl Iterator<Item = (Node<'tree>, bool)> + 'a {
    let mut locals_visible = true;
    ancestors(work, node)
        .take_while(|n| n.kind() != "mod_item")
        .map(move |scope| {
            let visible = locals_visible;
            if item_scope(scope) && associated_container(scope).is_none() {
                locals_visible = false;
            }
            (scope, visible)
        })
}

// A local item or binding in the value namespace can shadow a module-level function.
fn local_binding(work: &Work, node: Node<'_>, s: &str, name: &str) -> bool {
    for (scope, locals_visible) in value_scopes(work, node) {
        if locals_visible && pattern_in_scope(work, scope, node.start_byte(), s, name) {
            return true;
        }
        match scope.kind() {
            "block" => {
                let mut c = scope.walk();
                for child in scope.named_children(&mut c).take_while(|_| work.visit()) {
                    let shadows = statement_macro(work, child, s)
                        || block_value_gate(work, child, s, name) != Gate::Inactive
                        || (locals_visible
                            && child.is_error()
                            && child.end_byte() <= node.start_byte())
                        || (locals_visible
                            && child.kind() == "let_declaration"
                            && child.end_byte() <= node.start_byte()
                            && child
                                .child_by_field_name("pattern")
                                .is_some_and(|p| pattern_may_bind(work, p, s, name))
                            && attached(work, child, s) != Gate::Inactive);
                    if shadows {
                        return true;
                    }
                }
            }
            _ if locals_visible && function(scope) => {
                let Some(params) = scope.child_by_field_name("parameters") else {
                    return true;
                };
                let mut c = params.walk();
                if params
                    .named_children(&mut c)
                    .take_while(|_| work.visit())
                    .any(|p| {
                        p.child_by_field_name("pattern")
                            .is_some_and(|n| pattern_may_bind(work, n, s, name))
                            && attached(work, p, s) != Gate::Inactive
                    })
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn generic_parameter<'tree>(
    work: &Work,
    scope: Node<'tree>,
    s: &str,
    name: &str,
    namespace: Namespace,
) -> Option<Node<'tree>> {
    let kind = match namespace {
        Namespace::Value => "const_parameter",
        Namespace::Type => "type_parameter",
    };
    let params = scope.child_by_field_name("type_parameters")?;
    let mut cursor = params.walk();
    params
        .named_children(&mut cursor)
        .take_while(|_| work.visit())
        .find(|&p| {
            p.kind() == kind
                && named(work, p, "name", s, name)
                && attached(work, p, s) != Gate::Inactive
        })
}

fn parameter_trivia(n: Node<'_>) -> bool {
    matches!(
        n.kind(),
        "ERROR" | "attribute_item" | "line_comment" | "block_comment"
    )
}

// The grammar recovers closure attributes as ERROR nodes. Reparse only the bounded prefix up to
// this parameter, stopping at its comma; malformed and oversized attributes cannot disable a binding.
fn disabled_parameter(work: &Work, param: Node<'_>, s: &str) -> Option<bool> {
    let first = std::iter::successors(param.prev_sibling(), |n| n.prev_sibling())
        .take_while(|n| work.visit() && parameter_trivia(*n))
        .last()?;
    let raw = &s[first.start_byte()..param.start_byte()];
    if raw.len() > 1024 {
        return None;
    }
    let wrapped = format!("{raw} fn param(){{}}");
    let tree = parse(work, &wrapped)?;
    let root = tree.root_node();
    let item = root.named_descendant_for_byte_range(raw.len() + 1, wrapped.len())?;
    Some(
        !root.has_error()
            && item.kind() == "function_item"
            && attached(work, item, &wrapped) == Gate::Inactive,
    )
}

fn pattern_in_scope(work: &Work, scope: Node<'_>, at: usize, s: &str, name: &str) -> bool {
    let inside = |field| {
        scope
            .child_by_field_name(field)
            .is_some_and(|n| n.byte_range().contains(&at))
    };
    let binds = |n: Node<'_>| {
        let pattern = n.child_by_field_name("pattern").unwrap_or(n);
        attached(work, n, s) != Gate::Inactive
            && (n.has_error() || pattern_may_bind(work, pattern, s, name))
    };
    let condition_binds = |owner: Node<'_>| {
        let Some(cond) = owner.child_by_field_name("condition") else {
            return false;
        };
        let visible = |n: Node<'_>| n.kind() == "let_condition" && n.end_byte() <= at && binds(n);
        let mut cursor = cond.walk();
        visible(cond)
            || (cond.kind() == "let_chain"
                && cond
                    .named_children(&mut cursor)
                    .take_while(|_| work.visit())
                    .any(visible))
    };
    match scope.kind() {
        "ERROR" => true,
        _ if function(scope) => scope
            .child_by_field_name("parameters")
            .is_some_and(|p| p.has_error()),
        "for_expression" if inside("body") => {
            scope.child_by_field_name("pattern").is_some_and(binds)
        }
        "match_arm" => scope.child_by_field_name("pattern").is_some_and(|p| {
            let condition = p.child_by_field_name("condition");
            if !inside("value") && !condition.is_some_and(|guard| guard.byte_range().contains(&at))
            {
                return false;
            }
            let mut cursor = p.walk();
            p.named_children(&mut cursor)
                .take_while(|_| work.visit())
                .find(|n| !n.is_extra() && Some(*n) != condition)
                .is_some_and(binds)
                || condition_binds(p)
        }),
        "closure_expression" if inside("body") => {
            scope.child_by_field_name("parameters").is_some_and(|p| {
                let mut cursor = p.walk();
                p.named_children(&mut cursor)
                    .take_while(|_| work.visit())
                    .filter(|n| !parameter_trivia(*n))
                    .any(|n| binds(n) && disabled_parameter(work, n, s) != Some(true))
            })
        }
        "if_expression" | "while_expression"
            if inside("condition") || inside("consequence") || inside("body") =>
        {
            condition_binds(scope)
        }
        _ => false,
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
    if !ident(work, receiver) {
        return None;
    }
    let mut candidate = None;
    let mut consider = |binding: Node<'tree>| -> Option<Gate> {
        let pattern = binding.child_by_field_name("pattern");
        if let Some(pattern) = pattern {
            if !pattern_may_bind(work, pattern, s, receiver) {
                return Some(Gate::Inactive);
            }
        } else if !matches!(
            binding.kind(),
            "const_item" | "static_item" | "const_parameter"
        ) {
            return None;
        }
        let attributes = item_attributes(work, binding, s);
        let gate = attributes.membership;
        if gate == Gate::Inactive {
            return Some(gate);
        }
        // The annotation belongs to the whole binding, never to a destructured field.
        if pattern.is_some_and(|p| {
            p.kind() != "identifier"
                || work.identifier_name(text(p, s)) != work.identifier_name(receiver)
        }) {
            return None;
        }
        let ty = binding.child_by_field_name("type")?;
        let form = Receiver::from_type(work, ty);
        let ty = if matches!(binding.kind(), "parameter" | "let_declaration")
            && attributes.expansion == Expansion::None
            && receiver::is_self_type(ty, s)
        {
            ancestors(work, binding)
                .find(|scope| item_scope(*scope))
                .and_then(associated_container)
                .filter(|item| {
                    item.kind() == "impl_item" && item.child_by_field_name("trait").is_none()
                })
                .and_then(|item| item.child_by_field_name("type"))
                .unwrap_or(ty)
        } else {
            ty
        };
        if let Some((other, other_form)) = candidate
            && (form != other_form
                || !type_path(work, path, ty, s)?.agrees(work, &type_path(work, path, other, s)?))
        {
            return None;
        }
        candidate = Some((ty, form));
        Some(gate)
    };
    for (scope, locals_visible) in value_scopes(work, node) {
        if locals_visible && pattern_in_scope(work, scope, node.start_byte(), s, receiver) {
            return None;
        }
        if scope.kind() == "block" {
            // Search nearest first. A possible shadow also admits the next binding;
            // the first unconditional binding closes that set of alternatives.
            let mut cursor = scope.walk();
            cursor.goto_first_child_for_byte(node.start_byte())?;
            while cursor.goto_previous_sibling() && work.visit() {
                let binding = cursor.node();
                // Recovery can split a destructuring let into several apparent statements.
                if locals_visible && (binding.is_error() || statement_macro(work, binding, s)) {
                    return None;
                }
                if locals_visible
                    && binding.kind() == "let_declaration"
                    && consider(binding)? == Gate::Active
                {
                    return candidate;
                }
            }
            if let Some(item) = block_receiver_item(work, scope, s, receiver).ok()? {
                consider(item)?;
                return candidate;
            }
        }
        if locals_visible && function(scope) {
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
            if active {
                return candidate;
            }
        }
        if let Some(param) = generic_parameter(work, scope, s, receiver, Namespace::Value) {
            // An inaccessible or conditional parameter still prevents an exact outer target.
            return if locals_visible && consider(param)? == Gate::Active {
                candidate
            } else {
                None
            };
        }
    }
    None
}

fn path_segments<'a>(work: &Work, node: Node<'_>, s: &'a str) -> Option<Vec<&'a str>> {
    let (absolute, segments) = parsed_path(work, node, s)?;
    (!absolute).then_some(segments)
}

// Keep the absolute anchor separate from identifiers so only imports interpret it by edition.
fn parsed_path<'a>(work: &Work, mut node: Node<'_>, s: &'a str) -> Option<(bool, Vec<&'a str>)> {
    let mut reversed = Vec::new();
    loop {
        if !work.visit_depth(reversed.len()) {
            return None;
        }
        let scoped = matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier");
        let leaf = if scoped {
            node.child_by_field_name("name")?
        } else {
            node
        };
        let name = text(leaf, s);
        if !ident(work, name) {
            return None;
        }
        reversed.push(name);
        if !scoped {
            reversed.reverse();
            return Some((false, reversed));
        }
        let Some(parent) = node.child_by_field_name("path") else {
            reversed.reverse();
            return (node.child(0)?.kind() == "::").then_some((true, reversed));
        };
        node = parent;
    }
}

fn destination(
    work: &Work,
    parts: Node<'_>,
    namespace: Namespace,
    here: &ModuleScope,
    node: Node<'_>,
    s: &str,
) -> Option<(Vec<String>, bool)> {
    let mut split = path_segments(work, parts, s)?.into_iter();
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
    let mut base = here.segments.clone();
    match all.peek().copied()? {
        "crate" => {
            all.next();
            work.rooted.set(true);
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
        _ => {}
    }
    // A block-local module can only reach the conventional tree through a rooted path.
    if here.block_local_at.is_some_and(|first| base.len() > first) {
        return None;
    }
    let needs_attachment = base.len() < here.file_depth;
    if needs_attachment {
        work.rooted.set(true);
    }
    let mut bytes = prefix_bytes(&base);
    for part in all {
        bytes += part.len() + 2;
        if !ident(work, part) || base.len() >= MAX_DEPTH || bytes - 2 > MAX_LABEL {
            return None;
        }
        base.push(part.to_string());
    }
    Some((base, needs_attachment))
}

fn module_files(work: &Work, path: &str, module: &[String]) -> Vec<String> {
    let root = &work.layout.directory;
    let mut files = Vec::new();
    // A module may be defined inline in one of its ancestor files.
    for depth in (1..=module.len()).rev().take(6) {
        let dir = module_directory(work, &module[..depth]);
        files.extend([format!("{root}{dir}.rs"), format!("{root}{dir}/mod.rs")]);
    }
    files.extend(work.layout.roots.iter().cloned());
    files.retain(|p| p != path && crate::blob::is_tree_path(p));
    files
}

/// Decode a string literal after the Rust grammar has identified its token.
fn literal_doc(node: Node<'_>, s: &str) -> Option<String> {
    if node.has_error() {
        return None;
    }
    let raw = text(node, s);
    let value = raw
        .get(raw.find('"')?.checked_add(1)?..raw.rfind('"')?)?
        .replace("\r\n", "\n");
    if node.kind() == "raw_string_literal" {
        return Some(value);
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
        associated: associated_container(node).is_some(),
        blanket_arity: None,
        needs_attachment: false,
        path: path.to_string(),
        line: u32::try_from(name.start_position().row + 1).ok()?,
        column: u32::try_from(name.start_position().column).ok()?,
        label: label.join("::"),
        signature: signature.into(),
        documentation: docs(work, node, s),
    })
}
fn item_scope(node: Node<'_>) -> bool {
    node.kind().ends_with("_item") || node.kind() == "associated_type"
}

fn associated_container(node: Node<'_>) -> Option<Node<'_>> {
    node.parent()?
        .parent()
        .filter(|n| matches!(n.kind(), "impl_item" | "trait_item"))
}

struct DeclarationPath {
    needs_attachment: bool,
    segments: Vec<String>,
    specialized: bool,
}

impl DeclarationPath {
    fn agrees(&self, work: &Work, other: &Self) -> bool {
        self.specialized == other.specialized
            && self.needs_attachment == other.needs_attachment
            && same_path(work, &self.segments, &other.segments)
    }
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
                let here = node_module(work, path, ty, s)?;
                let (segments, needs_attachment) =
                    destination(work, nominal, Namespace::Type, &here, ty, s)?;
                return Some(DeclarationPath {
                    segments,
                    needs_attachment,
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
    let mut segments = node_module(work, path, node, s)?.segments;
    if let Some(item) = container {
        let name = field(item, "name", s)?;
        if prefix_bytes(&segments) + name.len() > MAX_LABEL {
            return None;
        }
        segments.push(name.to_owned());
    }
    Some(DeclarationPath {
        needs_attachment: false,
        segments,
        specialized: false,
    })
}

// A unit or tuple variant occupies the value namespace ahead of an associated function.
fn has_value_constructor(work: &Work, item: Node<'_>, s: &str, name: &str) -> bool {
    if item.kind() != "enum_item" {
        return false;
    }
    let Some(body) = item.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    body.named_children(&mut cursor)
        .take_while(|_| work.visit())
        .any(|variant| {
            variant.kind() == "enum_variant"
                && named(work, variant, "name", s, name)
                && variant
                    .child_by_field_name("body")
                    .is_none_or(|b| b.kind() == "ordered_field_declaration_list")
                && attached(work, variant, s) != Gate::Inactive
        })
}

// Seek to covered rows in source order so the stack preserves declaration order and hit limits.
fn indexed_children<'tree>(
    work: &Work,
    parent: Node<'tree>,
    rows: &BTreeSet<usize>,
    depth: usize,
    stack: &mut Vec<(Node<'tree>, usize)>,
) {
    let mut cursor = parent.walk();
    let mut start = parent.start_position();
    while let Some(&row) = rows.range(start.row..=parent.end_position().row).next() {
        cursor.reset(parent);
        if cursor
            .goto_first_child_for_point(start.max(Point::new(row, 0)))
            .is_none()
        {
            return;
        }
        loop {
            if !work.complete() {
                return;
            }
            let child = cursor.node();
            if child.start_position().row > row {
                start = child.start_position();
                break;
            }
            if child.is_named() {
                if !work.visit() {
                    return;
                }
                stack.push((child, depth));
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

fn matches_in(
    work: &Work,
    path: &str,
    s: &str,
    tree: &Tree,
    q: &SymbolLookup,
    origin: Option<usize>,
    rows: Option<&BTreeSet<usize>>,
) -> (Vec<SymbolDefinition>, bool, Nominal) {
    let mut nominal = Nominal::Missing;
    let mut stack = vec![(tree.root_node(), 0)];
    let mut out = Vec::new();
    let mut incomplete = false;
    while let Some((n, depth)) = stack.pop() {
        if !work.visit_depth(depth) {
            break;
        }
        if nominal_item(n)
            && q.owner
                .as_deref()
                .is_some_and(|o| named(work, n, "name", s, o))
            && node_module(work, path, n, s)
                .is_some_and(|m| same_path(work, &m.segments, &q.module))
        {
            let gate = conditional(work, n, s, origin);
            if gate == Gate::Inactive {
                continue;
            }
            let declaration = if may_be_rewritten(work, path, n, s) {
                // Expansion can change generic parameters or introduce a competing constructor.
                incomplete = true;
                Nominal::Unproven
            } else if matches!(q.kind, CallKind::Qualified | CallKind::Associated)
                && has_value_constructor(work, n, s, &q.name)
            {
                Nominal::ValueConstructor
            } else {
                Nominal::declaration(work, n, s, gate)
            };
            nominal.include(declaration);
        }
        if function(n) {
            if !named(work, n, "name", s, &q.name) {
                continue;
            }
            let container = associated_container(n);
            if q.kind != CallKind::Qualified && container.is_some() != (q.kind != CallKind::Free) {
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
            let Some(scope) = declaration_scope(work, path, n, s) else {
                // A primitive spelling can still be an alias or be rewritten by an attribute.
                let unrelated_primitive = trait_impl
                    && q.kind == CallKind::Method
                    && container
                        .and_then(|item| item.child_by_field_name("type"))
                        .is_some_and(|ty| {
                            let name = text(ty, s);
                            ty.kind() == "primitive_type"
                                && q.owner
                                    .as_deref()
                                    .is_some_and(|owner| work.identifier_name(owner) != name)
                                && binding(work, ty, s, name, Namespace::Type, 0) == Ok(None)
                                && !may_be_rewritten(work, path, n, s)
                        });
                incomplete |= !unrelated_primitive;
                continue;
            };
            // A qualified path can name a function in a module or an associated function.
            // Both are compared to their source-declared scope.
            let (module, own) = if q.owner.is_some() || container.is_some() {
                let Some((owner, module)) = scope.segments.split_last() else {
                    continue;
                };
                (module, Some(owner))
            } else {
                (scope.segments.as_slice(), None)
            };
            if !same_path(work, module, &q.module)
                || q.owner.as_ref().is_some_and(|o| {
                    Some(work.identifier_name(o)) != own.map(|n| work.identifier_name(n))
                })
            {
                continue;
            }
            let mut gate = conditional(work, n, s, origin);
            if gate != Gate::Inactive
                && container.is_some_and(|i| i.kind() == "impl_item")
                && !trait_impl
            {
                gate = gate.max(visibility::inherent(work, path, n, s, &q.caller_module));
            }
            if gate == Gate::Inactive {
                continue;
            }
            let Some(mut d) = definition(work, path, n, s, scope.segments) else {
                incomplete = true;
                continue;
            };
            d.needs_attachment = scope.needs_attachment;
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
            if let Some(rows) = rows {
                indexed_children(work, n, rows, depth + 1, &mut stack);
                continue;
            }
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

impl SymbolLookup {
    // A missed spelling (including raw identifiers or NFC equivalents) needs the full source walk.
    // Only skip subtrees when every possible declaration name is covered by a discovery row.
    fn declaration_rows(
        &self,
        source: &str,
        tags: &BTreeMap<String, Vec<usize>>,
    ) -> Option<BTreeSet<usize>> {
        if !source.is_ascii()
            || !self.name.is_ascii()
            || self.owner.as_ref().is_some_and(|s| !s.is_ascii())
        {
            return None;
        }
        let names = std::iter::once(self.name.as_str())
            .chain(self.owner.as_deref())
            .map(|name| name.strip_prefix("r#").unwrap_or(name));
        let rows: BTreeSet<_> = names
            .clone()
            .filter_map(|name| tags.get(name))
            .flatten()
            .copied()
            .collect();
        for (row, line) in source.split('\n').enumerate() {
            if !rows.contains(&row) && names.clone().any(|name| line.contains(name)) {
                return None;
            }
        }
        Some(rows)
    }

    /// Finish the search in loaded module files. Source files are untrusted; only a chain of conventional
    /// module declarations from a shared crate root confirms a cross-file candidate.
    /// The boolean indicates completeness within the supported source proof.
    pub fn resolve<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (Vec<SymbolDefinition>, bool) {
        self.clone().resolve_round(files).unwrap_or_default()
    }

    /// Resolve loaded files and replace `paths` with bounded reads that can distinguish an
    /// uninspected alternate target. Processing limits carry over into a subsequent round.
    pub fn resolve_round<'a>(
        &mut self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<(Vec<SymbolDefinition>, bool)> {
        self.resolve_indexed_round(files, &DeclarationIndex::new())
    }

    /// Verify the candidate declarations while retaining every loaded file for attachment proof.
    pub fn resolve_indexed_round<'a>(
        &mut self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        index: &DeclarationIndex,
    ) -> Option<(Vec<SymbolDefinition>, bool)> {
        let mut budget = self.work.clone();
        budget.deadline = Instant::now() + self.remaining_time;
        let files: BTreeMap<_, _> = files.into_iter().take(97).collect();
        let mut missing = std::collections::BTreeSet::new();
        let result = if files.len() > 96 {
            Some((Vec::new(), false))
        } else if self.position.is_some() {
            self.resolve_targets(&mut budget, &files, &mut missing, index)
        } else {
            self.resolve_in_files(&budget, files, index)
        };
        self.paths = missing.into_iter().take(12).collect();
        self.work.remaining.set(budget.remaining.get());
        self.remaining_time = budget.deadline.saturating_duration_since(Instant::now());
        result.filter(|_| !self.processing_exhausted())
    }

    fn resolve_in_files<'a>(
        &self,
        budget: &Work,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        index: &DeclarationIndex,
    ) -> Option<(Vec<SymbolDefinition>, bool)> {
        let work = budget;
        let mut found = self.local.clone();
        let mut nominal = self.nominal;
        let mut complete = !self.uncertain;
        for (path, source) in files {
            if path == self.origin || !work.layout.modules.contains_key(path) {
                continue;
            }
            let rows = index
                .get(path)
                .and_then(|tags| self.declaration_rows(source, tags));
            if rows.as_ref().is_some_and(BTreeSet::is_empty) {
                continue;
            }
            let tree = parse(work, source)?;
            let (mut hits, incomplete, other) =
                matches_in(work, path, source, &tree, self, None, rows.as_ref());
            found.append(&mut hits);
            complete &= !incomplete;
            nominal.include(other);
        }
        // An opaque type declaration cannot exclude a same-named enum constructor.
        if matches!(self.kind, CallKind::Associated | CallKind::Qualified) {
            if found.iter().any(|d| !d.associated) && nominal != Nominal::Missing {
                complete = false;
            }
            if matches!(nominal, Nominal::ValueConstructor | Nominal::Missing) {
                found.retain(|d| !d.associated);
                complete &= !found.is_empty();
            }
        }
        let proven = |d: &SymbolDefinition| {
            !d.unproven
                && d.blanket_arity
                    .is_none_or(|arity| nominal == Nominal::Plain(arity))
        };
        // An accessible, proven inherent method precedes traits for this receiver or type.
        if complete && self.kind != CallKind::Free && found.iter().any(proven) {
            found.retain(|d| !d.trait_method);
        }
        complete &= found.iter().all(proven);
        found.sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
        found.dedup_by(|a, b| a.path == b.path && a.line == b.line && a.column == b.column);
        work.complete().then_some((found, complete))
    }
}

pub(super) fn lookup(
    path: &str,
    s: &str,
    line: u32,
    column: u32,
) -> Result<Option<SymbolLookup>, SymbolBudgetExceeded> {
    lookup_with_work(path, s, line, column, Work::default())
}
fn lookup_with_work(
    path: &str,
    s: &str,
    line: u32,
    column: u32,
    mut budget: Work,
) -> Result<Option<SymbolLookup>, SymbolBudgetExceeded> {
    let contextual = !budget.layout.roots.is_empty();
    if !contextual {
        budget.layout = Layout::for_origin(path);
    }
    let plan = lookup_in(path, s, line, column, &budget, contextual);
    budget
        .complete()
        .then_some(plan)
        .ok_or(SymbolBudgetExceeded)
}

fn lookup_in(
    path: &str,
    s: &str,
    line: u32,
    column: u32,
    budget: &Work,
    contextual: bool,
) -> Option<SymbolLookup> {
    let work = budget;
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
    if !ident(work, name) {
        return None;
    }
    let parent = n.parent()?;
    let caller = node_module(work, path, n, s)?;
    let mut q = SymbolLookup {
        origin: path.to_owned(),
        name: name.to_owned(),
        module: caller.segments.clone(),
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
        q.work = budget.clone();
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
    // An attribute macro can preserve the call text while rewriting its lexical bindings.
    q.uncertain = may_be_rewritten(work, path, n, s);
    if callee == n && local_binding(work, n, s, &q.name) {
        return None;
    }
    // Only the conventional ancestors prove visibility of declarations in indexed modules.
    let conventional = caller.block_local_at.unwrap_or(caller.segments.len());
    q.caller_module = caller.segments[..conventional].to_vec();
    if callee.kind() == "field_expression" {
        q.kind = CallKind::Method;
        if let Some((declaration, form)) =
            receiver_type(work, path, n, s, field(callee, "value", s)?)
        {
            q.receiver = form;
            let mut ty = type_path(work, path, declaration, s)?;
            q.generic_receiver = ty.specialized;
            q.needs_attachment = ty.needs_attachment;
            q.owner = ty.segments.pop();
            q.module = ty.segments;
        } else if caller.block_local_at.is_some() {
            return None;
        } else {
            q.uncertain = true;
        }
    } else {
        let (mut qualified, needs_attachment) = destination(
            work,
            callee,
            if callee == n {
                Namespace::Value
            } else {
                Namespace::Type
            },
            &caller,
            n,
            s,
        )?;
        q.needs_attachment = needs_attachment;
        q.name = qualified.pop()?;
        if callee != n && !qualified.is_empty() {
            q.kind = CallKind::Qualified;
            q.owner = qualified.pop();
            if q.owner.as_deref() == Some("Self") {
                q.kind = CallKind::Associated;
                let ty = ancestors(work, n)
                    .take_while(|p| {
                        !matches!(
                            p.kind(),
                            "trait_item" | "struct_item" | "enum_item" | "union_item"
                        )
                    })
                    .find(|p| p.kind() == "impl_item")?
                    .child_by_field_name("type")?;
                let owner = type_path(work, path, ty, s)?;
                q.generic_receiver = owner.specialized;
                q.needs_attachment |= owner.needs_attachment;
                qualified = owner.segments;
                q.owner = qualified.pop();
            }
        }
        q.module = qualified;
    }
    let (hits, incomplete, nominal) =
        matches_in(work, path, s, &tree, &q, Some(n.start_byte()), None);
    q.nominal = nominal;
    q.local = hits;
    q.uncertain |= incomplete;
    if q.needs_attachment
        || q.local.iter().any(|d| d.needs_attachment)
        || (q.kind == CallKind::Qualified && q.local.is_empty())
        || !same_path(work, &q.module, &q.caller_module)
    {
        let mut scope = q.module.clone();
        if q.kind == CallKind::Qualified {
            scope.extend(q.owner.iter().cloned());
        }
        q.paths = module_files(work, path, &scope);
        q.paths
            .extend(module_files(work, path, &work.layout.segments(path)));
        q.paths.sort();
        q.paths.dedup();
    }
    if !work.complete() {
        return None;
    }
    if !contextual && (work.rooted.get() || !q.paths.is_empty()) {
        q.position = Some((line, column, s.into()));
    }
    q.remaining_time = budget.deadline.saturating_duration_since(Instant::now());
    q.work = budget.clone();
    Some(q)
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn exhausted_work_cannot_discover_workspace_members() {
        let manifest = "[workspace]\n[dependencies]\na='1'\nb='2'\nc='3'\nd='4'\ne='5'";
        for units in [0, 5] {
            let mut query = SymbolLookup {
                remaining_time: Duration::from_secs(2),
                ..Default::default()
            };
            query.work.remaining.set(units);
            assert!(
                query
                    .member_paths(&[("Cargo.toml", manifest)], &[])
                    .is_none()
            );
            assert!(query.processing_exhausted());
        }
    }
    #[test]
    fn unicode_comparison_uses_the_shared_work_budget() {
        let work = Work::default();
        work.remaining.set(100);
        assert!(matches!(
            work.identifier_name("r#ascii"),
            Cow::Borrowed("ascii")
        ));
        assert_eq!(work.remaining.get(), 100);
        assert_eq!(work.identifier_name("e\u{301}"), "é");
        assert_eq!(work.remaining.get(), 97);
        let long = "e\u{301}".repeat(64);
        assert!(matches!(work.identifier_name(&long), Cow::Borrowed(_)));
        assert!(!work.complete());
    }

    #[test]
    fn deep_sibling_exhausts_origin_verification_instead_of_reporting_a_miss() {
        let src = format!(
            "fn hit(){{}} fn outer(){{hit();}}{}{}",
            "mod nested {".repeat(25),
            "}".repeat(25)
        );
        let col = src.find("hit();").unwrap() as u32;
        assert!(matches!(
            lookup("src/lib.rs", &src, 1, col),
            Err(SymbolBudgetExceeded)
        ));
        assert!(matches!(lookup("src/lib.rs", &src, 1, 0), Ok(None)));
    }

    #[test]
    fn ordinary_nested_call_respects_the_shared_work_counter() {
        let src = "fn run(){} fn outer(){ if true { run(); } }";
        let col = src.rfind("run()").unwrap() as u32;
        let q = lookup_with_work("src/lib.rs", src, 1, col, Work::default())
            .unwrap()
            .unwrap();
        assert_eq!(q.local[0].label, "run");
        let work = Work::default();
        work.remaining.set(3);
        assert!(lookup_with_work("src/lib.rs", src, 1, col, work).is_err());
        let q = lookup_with_work("src/lib.rs", src, 1, col, Work::default())
            .unwrap()
            .unwrap();
        q.work.remaining.set(0);
        assert!(q.clone().resolve_round([]).is_none());
        assert_eq!(q.resolve([]).0.len(), 0);
        assert!(!q.resolve([]).1);
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    #[test]
    fn indexed_walk_reaches_every_candidate_on_sparse_rows_within_budget() {
        let unrelated = "fn unrelated() {}\n".repeat(400);
        let source = format!(
            "{unrelated}mod nested {{ fn target() {{\n}} fn target() {{}} fn target() {{}} }}\n{unrelated}mod nested {{ fn target() {{}} }}\nfn unfinished("
        );
        let q = SymbolLookup {
            name: "target".into(),
            module: vec!["nested".into()],
            ..Default::default()
        };
        let tags = BTreeMap::from([("target".into(), vec![400, 401, 802])]);
        let rows = q.declaration_rows(&source, &tags).unwrap();
        let work = Work {
            layout: Layout::target("src/lib.rs"),
            ..Default::default()
        };
        let tree = parse(&work, &source).unwrap();
        work.remaining.set(400);
        let (hits, incomplete, _) =
            matches_in(&work, "src/lib.rs", &source, &tree, &q, None, Some(&rows));
        assert!(work.complete() && !incomplete);
        assert_eq!(
            hits.iter().map(|d| (d.line, d.column)).collect::<Vec<_>>(),
            [(803, 16), (402, 20), (402, 5), (401, 16)]
        );
    }

    #[test]
    fn discovery_hints_cover_untagged_raw_and_canonically_equivalent_names() {
        let q = SymbolLookup {
            name: "target".into(),
            ..Default::default()
        };
        let tags = BTreeMap::from([("target".into(), vec![1])]);
        assert_eq!(
            q.declaration_rows("fn unrelated(){}\nfn target(){}", &tags),
            Some([1].into())
        );
        assert!(
            q.declaration_rows("fn r#target(){}\nfn target(){}", &tags)
                .is_none()
        );
        let q = SymbolLookup {
            name: "K".into(),
            ..Default::default()
        };
        assert!(q.declaration_rows("fn K(){}", &BTreeMap::new()).is_none());
        let q = SymbolLookup {
            name: "K".into(),
            ..Default::default()
        };
        assert!(q.declaration_rows("fn K(){}", &BTreeMap::new()).is_none());
    }
}
