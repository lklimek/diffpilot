//! Output of the `pr_context` job: the problem, related work, fit and architectural relocations.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::common::{Evidence, FitTopic, RelatedWorkKind, RepoRef};
use crate::ids::CommitSha;

/// The pull request at project scale.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct PrContextOutput {
    /// The problem the pull request solves.
    pub problem: String,
    /// Why the change is needed.
    pub why_needed: String,
    /// What the change gives users or developers.
    pub what_it_gives: String,
    /// Related pull requests, issues or mechanisms; may be empty.
    pub related_work: Vec<RelatedWork>,
    /// Legacy questions retained for stored analyses. Empty on fresh output.
    pub fit_questions: Vec<FitQuestion>,
    /// Per-concern results. Absent or null on question-only stored analyses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub fit_assessment: Option<Vec<FitAssessment>>,
    /// Relocation recommendations and known gaps. Absent or null on older analyses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub relocation_assessment: Option<RelocationAssessment>,
}

/// One piece of related work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct RelatedWork {
    /// URL or `owner/repo#number` of the related item.
    pub reference: String,
    /// Kind of relation.
    pub kind: RelatedWorkKind,
    /// One line on the overlap with this pull request.
    pub overlap: String,
}

/// A question about the fit of the change at project scale.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct FitQuestion {
    /// The question, phrased as a question.
    pub question: String,
    /// What the question is about.
    pub topic: FitTopic,
    /// Lines read that motivate the question.
    pub evidence: Vec<Evidence>,
}

/// An investigation of one specific PR fit concern.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct FitAssessment {
    /// The concrete concern under investigation.
    pub concern: String,
    /// Project-scale fit lens.
    pub topic: FitTopic,
    /// The scoped result of this investigation.
    pub status: FitStatus,
    /// What was inspected, distinguishing test execution from inspection.
    pub checked: String,
    /// How the evidence resolves the concern or what is already established.
    pub rationale: String,
    /// A concrete consequence for needs_changes.
    pub consequence: Option<String>,
    /// What would settle an uncertain result and is unavailable.
    pub missing_evidence: Option<String>,
    /// A concrete fix or reviewer action for needs_changes and uncertain.
    pub action: Option<String>,
    /// Repository code lines supporting this result.
    pub evidence: Vec<Evidence>,
    /// References to related_work that informed this result.
    pub related_references: Vec<String>,
}

/// The result for one fit concern, scoped to the evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum FitStatus {
    /// The checked evidence settles this concern.
    Ok,
    /// The evidence identified a concrete issue and follow-up.
    NeedsChanges,
    /// Specific missing evidence keeps the concern open.
    Uncertain,
}

/// Architecture recommendations from project-scale inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct RelocationAssessment {
    /// Gaps in the assessment reported by the model or the server.
    pub limits: Vec<String>,
    /// Evidence-backed moves recommended by the model.
    pub recommendations: Vec<RelocationRecommendation>,
}

/// A specific responsibility that should move across an architectural boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct RelocationRecommendation {
    /// The current code location at the reviewed head.
    pub source: Evidence,
    /// An existing target or the existing boundary for a proposed target.
    pub destination: RelocationDestination,
    /// The code responsibility to move.
    pub responsibility: String,
    /// What makes the destination the right owner.
    pub reason: String,
    /// Identity of each review thread that originated or supports the recommendation.
    pub review_threads: Vec<String>,
}

/// Destination evidence for an architectural relocation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
pub struct RelocationDestination {
    /// Existing code or ownership evidence at the reviewed head, including the parent of a proposed component.
    pub evidence: Option<Evidence>,
    /// Proposed component name, if the recommendation creates a new component. Displayed as text.
    pub proposed: Option<String>,
    /// An existing location in a related public GitHub repository. Exclusive with local evidence.
    pub external: Option<ExternalRelocationLocation>,
}

/// A pinned external file and line that the server independently checks before publication.
#[derive(Clone, Debug, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ExternalRelocationLocation {
    /// GitHub repository from the supplied project context.
    pub repo: RepoRef,
    /// Pinned full commit hash.
    pub revision: CommitSha,
    /// Existing file, relative to that repository.
    pub file: String,
    /// First evidence line.
    pub line: u32,
}

// GitHub repository names and hexadecimal object IDs are case-insensitive. Git paths are not.
impl PartialEq for ExternalRelocationLocation {
    fn eq(&self, other: &Self) -> bool {
        self.repo.owner.eq_ignore_ascii_case(&other.repo.owner)
            && self.repo.name.eq_ignore_ascii_case(&other.repo.name)
            && self.revision.0.eq_ignore_ascii_case(&other.revision.0)
            && self.file == other.file
            && self.line == other.line
    }
}

impl std::hash::Hash for ExternalRelocationLocation {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.repo.owner.to_ascii_lowercase().hash(state);
        self.repo.name.to_ascii_lowercase().hash(state);
        self.revision.0.to_ascii_lowercase().hash(state);
        self.file.hash(state);
        self.line.hash(state);
    }
}
