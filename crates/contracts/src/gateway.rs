//! Common gateway admin DTOs; real credentials, rotation generations and markers stay gateway-only.

use crate::{
    ids::UserId,
    job::{
        access::Secret,
        result::{LlmCallOutcome, LlmCallStatus, Usage},
    },
    runtime::ContainerId,
    time::Timestamp,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Provider connection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum CredentialState {
    /// A staged connection attempt, preserving an existing usable connection.
    Linking,
    /// A usable credential is held by the gateway.
    Linked,
    /// Explicit user action is required; the gateway responds with HTTP 403.
    RelinkNeeded,
}

/// Safe relink reason; never contains a token, upstream response or account identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum RelinkReason {
    /// The upstream definitively rejected the credential.
    Terminal,
    /// Exchange or persistence outcome is unknown; the generation must never be replayed.
    Quarantined,
}

/// Active provider. A job never falls back to another provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum CredentialMode {
    /// Gateway-run ChatGPT-plan device linking.
    #[default]
    ChatgptPlan,
    /// Manual Responses provider. Retain the original wire name for existing clients.
    Sub2api,
}

/// Device challenges are only available for the ChatGPT plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum DeviceMode {
    /// Gateway-owned device login.
    ChatgptPlan,
}

/// Optional provider metadata. Header values are write-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ProviderHeader {
    /// Provider extension header name.
    #[schemars(length(min = 3, max = 64), regex(pattern = "^[a-zA-Z0-9-]+$"))]
    pub name: String,
    /// Printable ASCII value without line breaks.
    #[ts(type = "string")]
    #[schemars(
        with = "String",
        length(min = 1, max = 512),
        regex(pattern = "^[ -~]+$")
    )]
    pub value: Secret,
}

impl ProviderHeader {
    fn valid(&self) -> bool {
        let name = self.name.to_ascii_lowercase();
        let value = self.value.expose();
        (3..=64).contains(&name.len())
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && (name.starts_with("x-")
                || matches!(
                    name.as_str(),
                    "openai-organization" | "openai-project" | "openai-beta" | "api-key"
                ))
            && ![
                "x-codex-",
                "x-forwarded-",
                "x-openai-internal-",
                "x-real-ip",
                "x-openai-fedramp",
                "x-http-method",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            && (1..=512).contains(&value.len())
            && !value.trim().is_empty()
            && value.bytes().all(|c| (32..=126).contains(&c))
    }
}

/// Write-only personal key. The gateway checks the endpoint against operator policy.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[schemars(extend(
    "if" = {"required": ["base_url"], "properties": {"base_url": {"type": "string"}}},
    "else" = {"properties": {"api_key": {"pattern": "^sk-"}, "headers": {"type": "null"}}}
))]
pub struct Sub2ApiKey {
    /// Forwarded only to the scoped gateway, never returned.
    #[ts(type = "string")]
    #[schemars(
        with = "String",
        length(min = 4, max = 512),
        regex(pattern = "^[a-zA-Z0-9._~-]+$")
    )]
    pub api_key: Secret,
    /// Exact provider root, without a trailing slash. Absent for legacy clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(
        length(max = 512),
        regex(pattern = "^https://[a-zA-Z0-9:/._-]*[a-zA-Z0-9:._-]$")
    )]
    pub base_url: Option<String>,
    /// Optional provider headers for catalog and inference requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(length(max = 8))]
    pub headers: Option<Vec<ProviderHeader>>,
    /// Link observed by the user, zero before the first link.
    pub link_generation: u32,
}

impl Sub2ApiKey {
    /// Shared syntax check for configured and submitted roots.
    pub fn valid_root(url: &str) -> bool {
        url.starts_with("https://")
            && url.len() <= 512
            && !url.ends_with('/')
            && url
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":/.-_".contains(&b))
    }

    /// Accept only a bounded bearer value without whitespace or control characters.
    pub fn valid(&self) -> bool {
        let value = self.api_key.expose();
        (4..=512).contains(&value.len())
            && self.headers.as_ref().is_none_or(|headers| {
                headers.len() <= 8
                    && headers.iter().enumerate().all(|(i, h)| {
                        h.valid()
                            && !headers[..i]
                                .iter()
                                .any(|prior| prior.name.eq_ignore_ascii_case(&h.name))
                    })
            })
            && match &self.base_url {
                Some(url) => Self::valid_root(url),
                None => self.headers.is_none() && value.starts_with("sk-"),
            }
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
    }
}

/// Starts device linking without accepting upstream secrets or endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct LinkCredential {
    /// ChatGPT-plan linking only.
    pub mode: DeviceMode,
}

/// Public device-code challenge; upstream tokens never cross this boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct DeviceLink {
    /// Short code the owner enters at the provider.
    pub user_code: String,
    /// Fixed provider verification page.
    pub verification_url: String,
    /// Deadline of the staged attempt.
    pub expires_at: Timestamp,
}

/// Observed usage of one plan window; absent fields have not been reported upstream.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct PlanUsage {
    /// Percentage supplied by x-codex-*-used-percent; never estimated from tokens.
    pub used_percent: Option<f64>,
    /// Absolute reset time supplied by the backend.
    pub resets_at: Option<Timestamp>,
    /// Duration in minutes reported for this window.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub window_minutes: Option<u32>,
    /// Gateway receipt time of this window's response headers.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub observed_at: Option<Timestamp>,
}

/// Safe account observations; gateway fills plan data and server fills payer job data.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct CredentialTelemetry {
    /// Number of provider headers. Names and values remain private.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub provider_header_count: Option<u32>,
    /// Advances on account link or unlink. Token refresh keeps the same generation.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub link_generation: Option<u32>,
    /// Gateway commit time of the current account link; refresh does not change it.
    pub linked_at: Option<Timestamp>,
    /// Last observed primary plan window.
    pub primary: Option<PlanUsage>,
    /// Last observed secondary plan window.
    pub secondary: Option<PlanUsage>,
    /// Retained provider reports finished today in UTC, null without reports.
    pub tokens_today: Option<crate::api::usage::UsageTotals>,
    /// Retained provider reports finished this calendar month in UTC, null without reports.
    pub tokens_month: Option<crate::api::usage::UsageTotals>,
    /// Server-known containers with claimed/running jobs; null until read from server state.
    pub live_containers: Option<Vec<ContainerId>>,
}

/// Non-secret status shared by gateway, server and Settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct CredentialStatus {
    /// Safe observations, without tokens, key IDs or upstream response bodies.
    #[serde(default)]
    pub telemetry: CredentialTelemetry,
    /// Current device challenge on the staged-link GET only; reading never starts a flow.
    #[serde(default)]
    pub challenge: Option<DeviceLink>,
    /// Provider currently selected by this payer.
    pub mode: CredentialMode,
    /// Common connection state.
    pub state: CredentialState,
    /// Present only when relink is needed.
    pub relink_reason: Option<RelinkReason>,
    /// Human-readable connection label.
    pub label: Option<String>,
    /// Provider plan label, when supplied.
    pub plan: Option<String>,
    /// Payer pause after a usage limit.
    pub paused_until: Option<Timestamp>,
    /// Most recent model call.
    pub last_call: Option<LlmCallOutcome>,
}

/// Explicit user-authorized upstream unlink; distinct from retiring a local virtual key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct UnlinkCredential {
    /// Only remove the link confirmed by the user. Older clients omit this for ChatGPT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub link_generation: Option<u32>,
    /// User whose credential and local keys are unlinked.
    pub user: UserId,
}

/// Reasons to revoke a local virtual key; none authorizes upstream revoke.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum KeyRevokeReason {
    /// The job ended or the next turn rotates the key.
    Rotation,
    /// Worker stopped idle.
    IdleStop,
    /// Worker was removed or reconciled as missing.
    Retirement,
}

/// Mint a fresh, expiring key and revoke the previous key for this container.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct MintKey {
    /// Worker identity and payer.
    pub container: ContainerId,
}

/// A local virtual key returned only to the runner, for its tmpfs file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MintedKey {
    /// Gateway-local opaque key id.
    pub id: String,
    /// Virtual key, never a real upstream credential.
    pub key: Secret,
    /// Bounded lifetime (at most 90 minutes).
    pub expires_at: Timestamp,
}

/// Revoke local keys without logging out or revoking an upstream credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct RevokeKeys {
    /// Worker whose keys become unusable.
    pub container: ContainerId,
    /// Local-only revocation reason.
    pub reason: KeyRevokeReason,
}

/// Payer usage, summed from request or turn deltas without fork inheritance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PayerUsage {
    /// Payer.
    pub user: UserId,
    /// Billable token counts, separate from last-context estimates.
    pub usage: Usage,
    /// Reset time if usage is limited.
    pub resets_at: Option<Timestamp>,
}

/// Admin request to run one tiny synthetic generation using the payer's active provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct TestLlmRequest {
    /// Server-selected effective model id from the deployment catalog.
    #[schemars(length(min = 1, max = 128), regex(pattern = "^[a-zA-Z0-9._:-]+$"))]
    pub model: String,
}

impl TestLlmRequest {
    /// Bounded model-id syntax check shared by gateway and tests.
    pub fn valid(&self) -> bool {
        (1..=128).contains(&self.model.len())
            && self
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    }
}

/// Safe outcome of an on-demand LLM test call; never carries model output, prompts, URLs or secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct LlmTestResult {
    /// When the test finished.
    pub at: Timestamp,
    /// Active provider mode that ran the test.
    pub mode: CredentialMode,
    /// Effective model id tested.
    pub model: String,
    /// Wall-clock duration of the upstream call in milliseconds.
    #[ts(type = "number")]
    pub duration_ms: u64,
    /// Outcome (`working` or `not_working` with allowlisted typed diagnostic).
    pub status: LlmCallStatus,
}
