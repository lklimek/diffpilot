//! The stored judgement body (`dashboard_judgements.body`): a validated answer, and what the scorer and the item's
//! LLM text read from it.

use contracts::agent::judge_work::{JudgeItem, ValidAnswer};
use contracts::api::dashboard::{ItemKey, ItemText, PartStatus, ScoreComponent};
use contracts::common::LlmLanguage;
use contracts::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::dashboard::score::{EligibilityJudgement, Freshness, JudgedPart, Judgement};

pub(super) use db::repo::dashboard::PullIdentity;

/// A validated judge answer as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Body {
    /// Judged parts (defect severity as likelihood + impact).
    pub parts: Vec<BodyPart>,
    /// The eligibility decision; only when the scorer asked for it.
    pub eligibility: Option<BodyEligibility>,
    /// Suggested items this one covers.
    pub also_keys: Vec<ItemKey>,
    /// P0 alarm reason.
    pub alarm: Option<String>,
    /// Why it ranks where it does.
    pub why: String,
    /// Next action.
    pub next: String,
    /// Language of the texts; absent in judgements stored before it was recorded.
    #[serde(default)]
    pub language: Option<LlmLanguage>,
    /// PR node and repository observed for the prompt, also retained on shared projections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_identity: Option<PullIdentity>,
    /// Payer-only live proof binding a partial snapshot to its repository and neutral facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_proof: Option<db::repo::dashboard::TargetProof>,
    /// Every TODO in the paid prompt, including siblings that may influence this answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_sources: Option<Vec<db::repo::dashboard::TodoSource>>,
    /// Complete provenance for a personal answer produced by a singleton TODO prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_source: Option<db::repo::dashboard::TodoSource>,
}

/// One judged part.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BodyPart {
    pub component: ScoreComponent,
    pub points: i32,
    pub basis: String,
}

/// An eligibility decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BodyEligibility {
    pub eligible: bool,
    pub reason: String,
}

impl Body {
    /// The stored form of a validated answer to `item`. The judge sets only asked parts and estimated defaults
    /// sent for confirmation: an answer for a part computed from facts is dropped (AR-9). An eligibility answer
    /// counts only when the scorer asked for it: an unasked flip could hide an item.
    pub fn of(answer: ValidAnswer, item: &JudgeItem, language: LlmLanguage) -> Self {
        let settable = |component: ScoreComponent| {
            item.asks.contains(&component)
                || item
                    .known
                    .iter()
                    .any(|k| k.component == component && k.status == PartStatus::Estimated)
        };
        let eligibility_asked = item.asks_eligibility;
        Self {
            parts: answer
                .parts
                .into_iter()
                .filter(|part| {
                    let keep = settable(part.component);
                    if !keep {
                        tracing::debug!(item = %item.key, component = ?part.component,
                            "dashboard judge answer for a part computed from facts dropped; the computed value stays");
                    }
                    keep
                })
                .map(|part| BodyPart {
                    component: part.component,
                    points: part.points,
                    basis: part.basis,
                })
                .collect(),
            eligibility: answer.eligibility.filter(|_| eligibility_asked).map(|e| {
                BodyEligibility {
                    eligible: e.eligible,
                    reason: e.reason,
                }
            }),
            also_keys: answer.also_keys,
            alarm: answer.alarm,
            why: answer.why,
            next: answer.next,
            language: Some(language),
            todo_sources: None,
            todo_source: None,
            pull_identity: None,
            pull_proof: None,
        }
    }

    /// What the scorer merges into the item.
    pub fn judgement(&self, judged_at: Timestamp, freshness: Freshness) -> Judgement {
        Judgement {
            parts: self
                .parts
                .iter()
                .map(|part| JudgedPart {
                    component: part.component,
                    points: part.points,
                    basis: part.basis.clone(),
                })
                .collect(),
            eligibility: self.eligibility.as_ref().map(|e| EligibilityJudgement {
                eligible: e.eligible,
                reason: e.reason.clone(),
            }),
            alarm: self.alarm.is_some(),
            also: self.also_keys.clone(),
            judged_at,
            freshness,
        }
    }

    /// The item's LLM text.
    pub fn text(&self, judged_at: Timestamp, freshness: Freshness) -> ItemText {
        ItemText {
            why: self.why.clone(),
            next: self.next.clone(),
            alarm: self.alarm.clone(),
            judged_at,
            inherited: freshness == Freshness::Inherited,
            also_keys: self.also_keys.clone(),
        }
    }
}
