//! Status and selections on the PR analysis table.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::ids::{AnalysisId, CommitSha, FlowId};

/// One run's progress on the PR page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum PrWorkState {
    /// There is no request for this revision.
    Idle,
    /// Blocked on plan and PR context or on a user action.
    Waiting,
    /// Work admitted but still waiting for a runner or provider allowance.
    Queued,
    /// A runner has started this work.
    Running,
    /// Results for the current head.
    Ready,
    /// Some outputs are available.
    Partial,
    /// The work failed.
    Failed,
    /// Available output belongs to an older head.
    Stale,
}

/// A selection and the shared state it controls.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct PrWorkRow {
    /// Whether this reader selected it.
    pub selected: bool,
    /// Whether this reader can withdraw their demand.
    pub can_withdraw: bool,
    /// State of work on the current revision.
    pub state: PrWorkState,
    /// Optional human-readable reason or progress.
    pub detail: Option<String>,
}

/// A named flow from the accepted plan.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct PrFlowWorkRow {
    /// Stable plan id.
    pub id: FlowId,
    /// The accepted title.
    pub title: String,
    /// Selection state and shared progress.
    pub work: PrWorkRow,
}

/// The PR table's live status and its available analysis destinations.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct PrAnalysisWork {
    /// Current head.
    pub head: CommitSha,
    /// Analysis of this head, if it exists.
    pub analysis_id: Option<AnalysisId>,
    /// Whether Flows and Dependencies can already open.
    pub review_ready: bool,
    /// Plan and PR context.
    pub initial: PrWorkRow,
    /// Summary over all flows.
    pub flows: PrWorkRow,
    /// The accepted plan's flows, possibly while the PR context is still running.
    pub flow_rows: Vec<PrFlowWorkRow>,
    /// Whole-PR comment assessment.
    pub comments: PrWorkRow,
    /// Whole-PR line annotations.
    pub annotations: PrWorkRow,
}

/// Target of a single selection change.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrWorkTarget {
    /// Initial plan and PR context.
    Initial,
    /// All flows.
    AllFlows,
    /// One flow of the plan.
    Flow {
        /// Id from the accepted plan.
        flow_id: FlowId,
    },
    /// Assess discussion on the PR.
    Comments,
    /// Explain the changed lines.
    Annotations,
}

/// Changes only the reader's demand at the head they saw.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, TS)]
pub struct SetPrAnalysisWork {
    /// Displayed head.
    pub head: CommitSha,
    /// Row to change.
    pub target: PrWorkTarget,
    /// Whether the reader wants the work.
    pub selected: bool,
}
