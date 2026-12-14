//! Accessibility of inherent methods within the inspected crate.
use super::{Gate, MAX_DEPTH, Work, node_module, same_path, text};
use tree_sitter::Node;

pub(super) fn inherent(
    work: &Work,
    path: &str,
    method: Node<'_>,
    s: &str,
    caller: &[String],
) -> Gate {
    let mut cursor = method.walk();
    let visibility = method
        .named_children(&mut cursor)
        .take_while(|n| work.visit() && n.kind() != "identifier")
        .find(|n| n.kind() == "visibility_modifier");
    let mut restriction = None;
    if let Some(vis) = visibility {
        if vis.has_error() {
            return Gate::Possible;
        }
        let mut cursor = vis.walk();
        restriction = vis
            .named_children(&mut cursor)
            .take_while(|_| work.visit())
            .find(|n| !matches!(n.kind(), "line_comment" | "block_comment"));
        if restriction.is_none() {
            return if vis.child_count() == 1 {
                Gate::Active
            } else {
                Gate::Possible
            };
        }
        if restriction.is_some_and(|n| n.kind() == "crate") {
            return Gate::Active;
        }
    }
    // A private method belongs to its impl's lexical module, which need not define the type.
    let Some(home) = node_module(work, path, method, s) else {
        return Gate::Possible;
    };
    let home = home.segments;
    let extent = match restriction {
        None => home.len(),
        Some(scope) => match ancestor_depth(work, scope, s, &home) {
            Some(depth) => depth,
            None => return Gate::Possible,
        },
    };
    if caller
        .get(..extent)
        .is_some_and(|prefix| same_path(work, prefix, &home[..extent]))
    {
        Gate::Active
    } else {
        Gate::Inactive
    }
}

/// Resolve only direct ancestors. Imports and unsupported edition-specific paths prove no scope.
fn ancestor_depth(work: &Work, mut scope: Node<'_>, s: &str, home: &[String]) -> Option<usize> {
    let mut suffix = Vec::new();
    while scope.kind() == "scoped_identifier" {
        if !work.visit_depth(suffix.len()) || suffix.len() >= MAX_DEPTH {
            return None;
        }
        suffix.push(text(scope.child_by_field_name("name")?, s));
        scope = scope.child_by_field_name("path")?;
    }
    let mut depth = match scope.kind() {
        "crate" => 0,
        "self" => home.len(),
        "super" => home.len().checked_sub(1)?,
        _ => return None,
    };
    for part in suffix.into_iter().rev() {
        if part == "super" {
            depth = depth.checked_sub(1)?;
        } else if work.identifier_name(home.get(depth)?) == work.identifier_name(part) {
            depth += 1;
        } else {
            return None;
        }
    }
    Some(depth)
}
