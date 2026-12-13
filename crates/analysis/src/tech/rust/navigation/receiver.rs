//! Receiver forms needed to prove an inherent method at the first candidate type.
use super::{Gate, Work, attached, text};
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Receiver {
    Value,
    Shared,
    Mutable,
}

impl Receiver {
    fn borrow(work: &Work, n: Node<'_>) -> Self {
        let mut c = n.walk();
        if n.named_children(&mut c)
            .take_while(|_| work.visit())
            .any(|child| child.kind() == "mutable_specifier")
        {
            Self::Mutable
        } else {
            Self::Shared
        }
    }

    pub(super) fn from_type(work: &Work, ty: Node<'_>) -> Option<Self> {
        if ty.kind() != "reference_type" {
            return Some(Self::Value);
        }
        let pointee = ty.child_by_field_name("type")?;
        (pointee.kind() != "reference_type").then(|| Self::borrow(work, ty))
    }
}

pub(super) fn is_self_type(ty: Node<'_>, s: &str) -> bool {
    let base = if ty.kind() == "reference_type" {
        ty.child_by_field_name("type")
    } else {
        Some(ty)
    };
    base.is_some_and(|node| node.kind() == "type_identifier" && text(node, s) == "Self")
}

/// A wrapped or nested receiver is eligible for a possible target only.
pub(super) fn method_receiver(
    work: &Work,
    item: Node<'_>,
    s: &str,
) -> Option<(Option<Receiver>, Gate)> {
    let params = item.child_by_field_name("parameters")?;
    let mut cursor = params.walk();
    let first = params
        .named_children(&mut cursor)
        .take_while(|_| work.visit())
        .find(|n| {
            !matches!(
                n.kind(),
                "line_comment" | "block_comment" | "attribute_item"
            )
        })?;
    if first.has_error() {
        return None;
    }
    let form = match first.kind() {
        "self_parameter" if first.child(0)?.kind() == "&" => Some(Receiver::borrow(work, first)),
        "self_parameter" => Some(Receiver::Value),
        "parameter" if first.child_by_field_name("pattern")?.kind() == "self" => {
            let ty = first.child_by_field_name("type")?;
            if is_self_type(ty, s) {
                Receiver::from_type(work, ty)
            } else {
                None
            }
        }
        _ => return None,
    };
    Some((form, attached(work, first, s)))
}
