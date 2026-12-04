//! Opt-in explanations of the displayed PR diff.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::api::files::ReviewRevision;
use crate::common::LineSide;
use crate::ids::CommitSha;

/// Exact revision and optional file whose text the screen displays.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct LineAnnotationsQuery {
    /// Merge base of the diff.
    pub base_sha: CommitSha,
    /// Head commit of the diff.
    pub head_sha: CommitSha,
    /// Canonical path in the Files tree. Without it, only status and counts are returned.
    pub path: Option<String>,
}

/// Requests generation, or withdraws this reader's queued work.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct SetLineAnnotationsRequest {
    /// Currently displayed diff.
    pub revision: ReviewRevision,
    /// True to request and retry any missing work.
    pub requested: bool,
}

/// A checked LLM explanation of an added or removed line.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct LineAnnotation {
    /// Path in the pinned tree of `side`; renamed files can have two paths.
    pub path: String,
    /// Head for an addition, base for a deletion.
    pub side: LineSide,
    /// One-based line number on that side.
    pub line: u32,
    /// Explanation in the reader's selected language.
    pub text: String,
}

/// State of the whole PR request.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LineAnnotationsState {
    /// Waiting for an explicit request.
    Idle,
    /// A batch is waiting for its runner slot or usage allowance.
    Queued,
    /// A runner has a batch.
    Running,
    /// Some eligible lines were explained; the rest can be requested again.
    Partial,
    /// All eligible lines were explained.
    Ready,
    /// No explanations were accepted.
    Failed,
}

/// Whole-PR progress plus the selected file's available annotations.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct LineAnnotations {
    /// Progress of the shared request for this revision and language.
    pub state: LineAnnotationsState,
    /// Whether this reader requested the work.
    pub requested: bool,
    /// Accepted explanations across the PR.
    pub completed_lines: u32,
    /// Eligible changed lines across the PR.
    pub total_lines: u32,
    /// Why queued work is waiting for its Codex payer, when known.
    pub detail: Option<String>,
    /// Explanations for the requested file.
    pub lines: Vec<LineAnnotation>,
}
