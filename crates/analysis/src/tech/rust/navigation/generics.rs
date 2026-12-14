//! Proof that an inherent impl applies to every argument of the nominal type.
use super::{Gate, MAX_DEPTH, Work, field, text};
use std::collections::BTreeSet;
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Nominal {
    #[default]
    Missing,
    Plain(usize),
    ValueConstructor,
    Unproven,
}

impl Nominal {
    pub(super) fn include(&mut self, other: Self) {
        if *self == Self::ValueConstructor || other == Self::ValueConstructor {
            *self = Self::ValueConstructor;
        } else if other != Self::Missing {
            *self = if *self == Self::Missing {
                other
            } else {
                Self::Unproven
            };
        }
    }

    pub(super) fn declaration(work: &Work, node: Node<'_>, s: &str, gate: Gate) -> Self {
        match gate {
            Gate::Active => {
                plain_parameters(work, node, s).map_or(Self::Unproven, |p| Self::Plain(p.len()))
            }
            Gate::Possible => Self::Unproven,
            Gate::Inactive => Self::Missing,
        }
    }
}

fn plain_parameters<'s>(
    work: &Work,
    item: Node<'_>,
    s: &'s str,
) -> Option<BTreeSet<std::borrow::Cow<'s, str>>> {
    let params = item.child_by_field_name("type_parameters")?;
    let mut names = BTreeSet::new();
    let mut cursor = params.walk();
    for p in params.named_children(&mut cursor) {
        if !work.visit() || names.len() >= MAX_DEPTH {
            return None;
        }
        if matches!(p.kind(), "line_comment" | "block_comment") {
            continue;
        }
        if p.kind() != "type_parameter"
            || p.has_error()
            || p.child_by_field_name("bounds").is_some()
            || p.child_by_field_name("default_type").is_some()
            || !names.insert(work.identifier_name(field(p, "name", s)?))
        {
            return None;
        }
    }
    (!names.is_empty()).then_some(names)
}

fn has_restrictions(work: &Work, node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .any(|n| !work.visit() || n.kind() == "where_clause")
}

pub(super) fn blanket_arity(
    work: &Work,
    method: Node<'_>,
    item: Node<'_>,
    s: &str,
) -> Option<usize> {
    if item.kind() != "impl_item" || item.child_by_field_name("trait").is_some() {
        return None;
    }
    if has_restrictions(work, item) || has_restrictions(work, method) {
        return None;
    }
    let mut remaining = plain_parameters(work, item, s)?;
    let arity = remaining.len();
    let args = item
        .child_by_field_name("type")?
        .child_by_field_name("type_arguments")?;
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        if !work.visit() {
            return None;
        }
        if matches!(arg.kind(), "line_comment" | "block_comment") {
            continue;
        }
        if arg.kind() != "type_identifier"
            || !remaining.remove(work.identifier_name(text(arg, s)).as_ref())
        {
            return None;
        }
    }
    remaining.is_empty().then_some(arity)
}
