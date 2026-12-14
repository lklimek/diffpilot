//! Source-confirmed function and method definitions at a position in a pinned review revision.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::common::{LineSide, RepoRef};
use crate::ids::CommitSha;

/// A position in code from a particular analysis or manual review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SymbolQuery {
    /// Repository-relative path on the displayed side.
    pub path: String,
    /// Revision of the displayed row.
    pub side: LineSide,
    /// One-based source line.
    pub line: u32,
    /// Zero-based UTF-8 byte column.
    pub column: u32,
}

/// A position bound to both commits of a manual review.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct ManualSymbolQuery {
    /// Displayed merge base.
    pub base_sha: CommitSha,
    /// Displayed PR head.
    pub head_sha: CommitSha,
    /// Repository-relative path on the displayed side.
    pub path: String,
    /// Revision of the displayed row.
    pub side: LineSide,
    /// One-based source line.
    pub line: u32,
    /// Zero-based UTF-8 byte column.
    pub column: u32,
}

/// Source evidence for a symbol, sorted by path, line and column.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct SymbolResponse {
    /// Commit actually read for all candidates.
    pub commit: CommitSha,
    /// Verified repository for a GitHub permalink. May be missing for old head snapshots.
    pub repository: Option<RepoRef>,
    /// False for an untyped receiver or an incomplete candidate set.
    pub precise: bool,
    /// Empty when no callable definition can be confirmed.
    pub candidates: Vec<SymbolCandidate>,
}

/// A definition from the immutable source tree.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct SymbolCandidate {
    /// Path on the requested revision.
    pub path: String,
    /// One-based line of the definition name.
    pub line: u32,
    /// Zero-based UTF-8 byte column.
    pub column: u32,
    /// Qualified name or containing type.
    pub label: String,
    /// Source signature without the function body.
    pub signature: String,
    /// Untrusted source Markdown, empty if undocumented.
    pub documentation: String,
    /// Whether this review's Files view can render the definition.
    pub in_files: bool,
}
