//! Strict output for a private review-comment translation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// An English translation or a report that the input needs no translation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TranslationOutput {
    /// True if the source prose was already English or contains no translatable prose.
    pub already_english: bool,
    /// The translated source Markdown, or an empty string when the source needs no translation.
    pub text: String,
}
