//! Ask: private questions about a step, lines or a file, a flow, the whole PR or a review-comment item, with
//! follow-ups in threads, answered in the asker's private working session for this PR.

use crate::time::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::agent::ask::AskOutput;
use crate::common::{LineRange, LineSide, LlmLanguage};
use crate::ids::{CommentItemId, FlowId, QuestionId, StepId};
use crate::job::spec::ReasoningEffort;

/// Body of `POST /api/v1/analyses/{id}/steps/{step_id}/questions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct AskRequest {
    /// The question, at most `AskRequest::MAX_TEXT_CHARS` characters.
    pub text: String,
    /// Editable context supplied separately from the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context: Option<String>,
    /// Settings for this new thread; absent means the existing defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub options: Option<AskOptions>,
}

impl AskRequest {
    /// Longest question accepted, in characters.
    pub const MAX_TEXT_CHARS: usize = 2000;
    /// Largest attached context, in UTF-8 bytes.
    pub const MAX_CONTEXT_BYTES: usize = 64 * 1024;
}

/// Body of `POST /api/v1/analyses/{id}/questions`: a question with what it is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct AnchoredAskRequest {
    /// The question, at most `AskRequest::MAX_TEXT_CHARS` characters.
    pub text: String,
    /// What the question is about; a follow-up repeats its thread's anchor.
    pub anchor: AskAnchor,
    /// A follow-up: a question of the thread it continues (the thread's first question is stored); absent for a new
    /// thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_id: Option<QuestionId>,
    /// Editable context supplied separately from the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context: Option<String>,
    /// Settings for this turn and later follow-ups; absent means inherit the thread's current settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub options: Option<AskOptions>,
}

/// Per-thread preferences for Ask; null fields use the existing defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct AskOptions {
    /// Preferred language unless the current question explicitly asks for another.
    pub language: Option<LlmLanguage>,
    /// Preferred reasoning effort, with the payer's setting as the fallback.
    pub effort: Option<ReasoningEffort>,
}

/// What a question is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskAnchor {
    /// A step of the Tour, optionally narrowed to some of its lines.
    Step {
        /// The step.
        step_id: StepId,
        /// Lines inside the step, on its side and file; null for the whole step.
        lines: Option<LineRange>,
    },
    /// Lines of a file of the pull request that lie in no single step (or a whole file).
    Lines {
        /// Repository-relative path on `side`.
        path: String,
        /// Commit the lines refer to.
        side: LineSide,
        /// The lines, at most `AskAnchor::MAX_LINES`; null for the whole file.
        range: Option<LineRange>,
    },
    /// An analysed flow as a whole.
    Flow {
        /// The flow.
        flow_id: FlowId,
    },
    /// The whole pull request.
    Pr,
    /// A review-comment item of the pull request (ADR-023): with an analysis of the head its Ask session answers,
    /// without one a `verify_comments` question pass answers.
    CommentItem {
        /// The item.
        item: CommentItemId,
    },
}

impl AskAnchor {
    /// Longest line range of an anchor, in lines: the longest range the API serves.
    pub const MAX_LINES: u32 = crate::api::code::RangeQuery::MAX_LINES;

    /// The step of a step anchor.
    pub fn step_id(&self) -> Option<&StepId> {
        match self {
            Self::Step { step_id, .. } => Some(step_id),
            Self::Lines { .. } | Self::Flow { .. } | Self::Pr | Self::CommentItem { .. } => None,
        }
    }
}

/// A private question and its LLM answer, pinned to its anchor; returned only to its asker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct AskQuestion {
    /// Question id.
    pub id: QuestionId,
    /// GitHub login of the asker; absent only in older stored payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub asked_by: Option<String>,
    /// Always true in current HTTP/SSE responses; absent only in older payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mine: Option<bool>,
    /// What the question is about.
    pub anchor: AskAnchor,
    /// The step of a step anchor; absent for other anchors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub step_id: Option<StepId>,
    /// A follow-up: the first question of its thread; absent for a first question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_id: Option<QuestionId>,
    /// The question.
    pub text: String,
    /// The separately supplied context of this question, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context: Option<String>,
    /// The thread preferences captured when this turn was submitted; absent for default or older turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub options: Option<AskOptions>,
    /// State.
    pub state: AskState,
    /// The LLM answer once answered.
    pub answer: Option<AskOutput>,
    /// Plain description when failed.
    pub failure: Option<String>,
    /// When it was asked.
    pub created_at: Timestamp,
    /// When the answer became final; null for an open question, a ready output or a failure.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub answered_at: Option<Timestamp>,
    /// While `pending` and waiting for the LLM usage limit to reset: when its job is queued again; absent
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resumes_at: Option<Timestamp>,
}

/// State of a question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum AskState {
    /// Queued.
    Pending,
    /// The agent is working on it.
    Answering,
    /// Answered.
    Answered,
    /// Failed.
    Failed,
}
