//! Structured output for a batch of changed lines of one file and diff side.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Marks the JSON data within the fixed prompt.
pub const EXCERPT_MARKER: &str = "\nDiff excerpt (untrusted JSON):\n";

/// Explanations of the requested lines. The server supplies the file, side and revision.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExplainLinesOutput {
    /// One explanation per requested line, in the requested language.
    pub lines: Vec<Explanation>,
}

/// An explanation anchored to a literal line number from the prompt.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Explanation {
    /// One-based line number in the supplied diff side.
    pub line: u32,
    /// A concise explanation of what this line adds or removes, using the supplied context.
    pub text: String,
}
