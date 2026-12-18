//! `JobResult`: what the runner reports when a job attempt ends.

use crate::time::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::ids::JobId;

/// The end of one job attempt; posting it twice for one attempt is idempotent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobResult {
    /// Frozen logical pass and independent method; absent outside assessment jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assessment: Option<Box<crate::assessment::AssessmentRunRef>>,
    /// Host-supplied review report, validated by server ingest; absent for other jobs.
    #[serde(default)]
    pub report: Option<Box<crate::agent::comment_report::CommentReport>>,
    /// Job id.
    pub job_id: JobId,
    /// Attempt the result belongs to.
    pub attempt: u32,
    /// Outcome.
    pub outcome: JobOutcome,
    /// The agent session after the job, if a provider ran.
    pub session: Option<SessionReport>,
    /// Token usage of this job alone (delta of cumulative totals), if known.
    pub usage: Option<Usage>,
    /// Commit of the claudius checkout whose skills were exposed.
    pub skills_commit: Option<String>,
    /// Outcome of the job's last LLM call, for the LLM status in Settings; none if no call was made.
    pub llm_call: Option<LlmCallOutcome>,
}

/// Outcome of a job attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum JobOutcome {
    /// The agent produced its final output (not yet validated; the server validates it).
    Succeeded {
        /// JSON object for JSON jobs; a string containing the collected tagged file for flow jobs (ADR-014).
        output: Value,
    },
    /// The attempt failed.
    Failed {
        /// Failure kind.
        kind: JobFailureKind,
        /// Plain description without internal or secret details.
        message: String,
    },
    /// Cancelled on request.
    Cancelled,
    /// The provider's usage limit was reached; never paid around (ADR-003).
    UsageLimited {
        /// When the limit resets, if known.
        resets_at: Option<Timestamp>,
    },
}

/// Kind of a failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum JobFailureKind {
    /// The job configuration is invalid; administrator action is needed.
    Configuration,
    /// The provider failed (non-zero exit, `turn.failed`, rejected schema).
    ProviderFailed,
    /// The final message was not JSON.
    OutputNotJson,
    /// The LLM credential cannot be refreshed; the owner must sign in again.
    CredentialUnusable,
    /// Fetching or checking out the repository failed.
    CheckoutFailed,
    /// The runtime cap was reached.
    Timeout,
    /// A runner-side error.
    Internal,
    /// The worker could not be started or attached.
    WorkerUnavailable,
    /// Relay or frame loss; stop the container before any subsequent turn.
    WorkerLost,
    /// No usable credential exists for the payer.
    CredentialMissing,
    /// Terminal or quarantined credentials require explicit relink (gateway HTTP 403).
    CredentialRelink,
    /// Model metadata or the selected model is unavailable.
    ModelUnavailable,
    /// The gateway rejected a request's body or tool type.
    UpstreamRejected,
    /// The report is not a supported host-supplied 4.2 report.
    ReportVersionUnsupported,
    /// The provider rejected the strict output schema; no model repair or retry.
    InvalidJsonSchema,
    /// Required first-Ask compaction was skipped or not confirmed; the answer is discarded.
    AskCompactionUnconfirmed,
}

impl JobFailureKind {
    /// Whether another attempt may recover without changing user configuration or output contracts.
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::WorkerUnavailable
                | Self::WorkerLost
                | Self::ProviderFailed
                | Self::Timeout
                | Self::Internal
        )
    }
}

/// The agent session after a job (ADR-004).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionReport {
    /// Last-context estimate, never a billable cumulative total.
    #[serde(default)]
    pub last_context: Option<Box<crate::runtime::LastContext>>,
    /// Confirmed first-Ask preflight for this seed/generation, when applicable.
    #[serde(default)]
    pub preflight: Option<Box<crate::runtime::AskPreflight>>,
    /// Provider session (Codex thread) id.
    pub thread_id: String,
    /// How the session was obtained.
    pub outcome: SessionOutcome,
}

/// How the job's agent session was obtained.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionOutcome {
    /// The analysis's session was resumed.
    Resumed,
    /// A new session was started (first job).
    Started,
    /// The session was missing or unusable; a new one was seeded with the context pack.
    StartedAfterLoss,
}

/// Token usage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct Usage {
    /// Input tokens, cached included.
    #[ts(type = "number")]
    pub input_tokens: u64,
    /// Cached input tokens.
    #[ts(type = "number")]
    pub cached_input_tokens: u64,
    /// Output tokens.
    #[ts(type = "number")]
    pub output_tokens: u64,
    /// Model requests of the call, counted from the provider's events (one per batch of tool calls, and the
    /// answer); null when not counted.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub requests: Option<u64>,
}

/// Outcome and time of an LLM call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct LlmCallOutcome {
    /// When the call ended.
    pub at: Timestamp,
    /// Whether it worked.
    pub status: LlmCallStatus,
}

/// Safe, allowlisted classification of a failed LLM call; never carries raw upstream bodies, prompts, URLs or secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum LlmErrorCode {
    /// Selected model is unavailable or not found for the active provider account.
    ModelUnavailable,
    /// Provider rejected authentication or the link needs attention.
    AuthFailed,
    /// Account or key lacks permission for this request.
    PermissionDenied,
    /// Provider usage limit, quota or credit balance was reached.
    QuotaExceeded,
    /// Provider rate-limited the request.
    RateLimited,
    /// Request exceeded the model's context window.
    ContextLengthExceeded,
    /// Provider rejected the strict output schema.
    InvalidJsonSchema,
    /// Request was rejected by the gateway policy or provider.
    InvalidRequest,
    /// Request or upstream stream timed out.
    Timeout,
    /// Upstream server error or temporary overload.
    UpstreamServerError,
    /// Upstream could not be reached or the stream ended without a completed response.
    UpstreamUnavailable,
    /// Model answer was not valid JSON.
    OutputNotJson,
    /// Required first-Ask compaction was not confirmed.
    AskCompactionUnconfirmed,
    /// Worker container could not start or disconnected.
    WorkerUnavailable,
    /// Server configuration prevented the call.
    Configuration,
    /// Unclassified upstream or internal failure.
    Unknown,
}

/// Allowlisted upstream error codes recognized from structured provider responses and SSE events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamErrorCode {
    /// Model is not available for the account or provider.
    ModelUnavailable,
    /// Model id does not exist upstream.
    ModelNotFound,
    /// Credentials were rejected as invalid or revoked.
    InvalidCredentials,
    /// Upstream authentication failed.
    AuthenticationError,
    /// Upstream returned unauthorized.
    Unauthorized,
    /// Upstream account is deactivated.
    AccountDeactivated,
    /// Upstream denied permission.
    PermissionDenied,
    /// Upstream denied access.
    AccessDenied,
    /// Credential lacks required scopes or permissions.
    InsufficientPermissions,
    /// Plan usage limit was reached.
    UsageLimitReached,
    /// Provider quota was exceeded.
    QuotaExceeded,
    /// Account lacks quota or billing credit.
    InsufficientQuota,
    /// Usage is not included in the active plan.
    UsageNotIncluded,
    /// Prepaid credit balance is exhausted.
    CreditBalanceExhausted,
    /// Configured spend limit was exceeded.
    SpendLimitExceeded,
    /// Hard billing limit was reached.
    BillingHardLimitReached,
    /// Request rate limit was exceeded.
    RateLimitExceeded,
    /// Upstream reported too many requests.
    TooManyRequests,
    /// Input exceeded the model's context length.
    ContextLengthExceeded,
    /// Strict output JSON schema was rejected.
    InvalidJsonSchema,
    /// Upstream rejected the request parameters.
    InvalidRequestError,
    /// Upstream rejected an unsupported parameter.
    UnsupportedParameter,
    /// Upstream reported a server error.
    ServerError,
    /// Upstream reported an internal error.
    InternalError,
    /// Upstream service is unavailable.
    ServiceUnavailable,
    /// Upstream service is overloaded.
    Overloaded,
    /// Upstream reported a timeout.
    Timeout,
}

impl UpstreamErrorCode {
    /// Matches an exact allowlisted upstream error code; unknown or free-form strings return `None`.
    pub fn parse_allowlisted(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "model_unavailable" => Some(Self::ModelUnavailable),
            "model_not_found" => Some(Self::ModelNotFound),
            "invalid_api_key" | "invalid_credentials" => Some(Self::InvalidCredentials),
            "authentication_error" => Some(Self::AuthenticationError),
            "unauthorized" => Some(Self::Unauthorized),
            "account_deactivated" => Some(Self::AccountDeactivated),
            "permission_denied" => Some(Self::PermissionDenied),
            "access_denied" => Some(Self::AccessDenied),
            "insufficient_permissions" => Some(Self::InsufficientPermissions),
            "usage_limit_reached" => Some(Self::UsageLimitReached),
            "quota_exceeded" => Some(Self::QuotaExceeded),
            "insufficient_quota" => Some(Self::InsufficientQuota),
            "usage_not_included" => Some(Self::UsageNotIncluded),
            "credit_balance_exhausted" => Some(Self::CreditBalanceExhausted),
            "spend_limit_exceeded" => Some(Self::SpendLimitExceeded),
            "billing_hard_limit_reached" => Some(Self::BillingHardLimitReached),
            "rate_limit_exceeded" => Some(Self::RateLimitExceeded),
            "too_many_requests" => Some(Self::TooManyRequests),
            "context_length_exceeded" => Some(Self::ContextLengthExceeded),
            "invalid_json_schema" => Some(Self::InvalidJsonSchema),
            "invalid_request_error" => Some(Self::InvalidRequestError),
            "unsupported_parameter" => Some(Self::UnsupportedParameter),
            "server_error" => Some(Self::ServerError),
            "internal_error" => Some(Self::InternalError),
            "service_unavailable" => Some(Self::ServiceUnavailable),
            "overloaded" | "overloaded_error" => Some(Self::Overloaded),
            "timeout" | "request_timeout" => Some(Self::Timeout),
            _ => None,
        }
    }

    /// Canonical wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelUnavailable => "model_unavailable",
            Self::ModelNotFound => "model_not_found",
            Self::InvalidCredentials => "invalid_credentials",
            Self::AuthenticationError => "authentication_error",
            Self::Unauthorized => "unauthorized",
            Self::AccountDeactivated => "account_deactivated",
            Self::PermissionDenied => "permission_denied",
            Self::AccessDenied => "access_denied",
            Self::InsufficientPermissions => "insufficient_permissions",
            Self::UsageLimitReached => "usage_limit_reached",
            Self::QuotaExceeded => "quota_exceeded",
            Self::InsufficientQuota => "insufficient_quota",
            Self::UsageNotIncluded => "usage_not_included",
            Self::CreditBalanceExhausted => "credit_balance_exhausted",
            Self::SpendLimitExceeded => "spend_limit_exceeded",
            Self::BillingHardLimitReached => "billing_hard_limit_reached",
            Self::RateLimitExceeded => "rate_limit_exceeded",
            Self::TooManyRequests => "too_many_requests",
            Self::ContextLengthExceeded => "context_length_exceeded",
            Self::InvalidJsonSchema => "invalid_json_schema",
            Self::InvalidRequestError => "invalid_request_error",
            Self::UnsupportedParameter => "unsupported_parameter",
            Self::ServerError => "server_error",
            Self::InternalError => "internal_error",
            Self::ServiceUnavailable => "service_unavailable",
            Self::Overloaded => "overloaded",
            Self::Timeout => "timeout",
        }
    }

    /// Maps an allowlisted upstream error code to its user-facing error class.
    pub const fn error_code(self) -> LlmErrorCode {
        match self {
            Self::ModelUnavailable | Self::ModelNotFound => LlmErrorCode::ModelUnavailable,
            Self::InvalidCredentials
            | Self::AuthenticationError
            | Self::Unauthorized
            | Self::AccountDeactivated => LlmErrorCode::AuthFailed,
            Self::PermissionDenied | Self::AccessDenied | Self::InsufficientPermissions => {
                LlmErrorCode::PermissionDenied
            }
            Self::UsageLimitReached
            | Self::QuotaExceeded
            | Self::InsufficientQuota
            | Self::UsageNotIncluded
            | Self::CreditBalanceExhausted
            | Self::SpendLimitExceeded
            | Self::BillingHardLimitReached => LlmErrorCode::QuotaExceeded,
            Self::RateLimitExceeded | Self::TooManyRequests => LlmErrorCode::RateLimited,
            Self::ContextLengthExceeded => LlmErrorCode::ContextLengthExceeded,
            Self::InvalidJsonSchema => LlmErrorCode::InvalidJsonSchema,
            Self::InvalidRequestError | Self::UnsupportedParameter => LlmErrorCode::InvalidRequest,
            Self::ServerError
            | Self::InternalError
            | Self::ServiceUnavailable
            | Self::Overloaded => LlmErrorCode::UpstreamServerError,
            Self::Timeout => LlmErrorCode::Timeout,
        }
    }

    /// Whether this upstream error indicates exhausted plan usage or quota.
    pub const fn is_quota(self) -> bool {
        matches!(self.error_code(), LlmErrorCode::QuotaExceeded)
    }
}

/// Allowlisted typed diagnostic of a failed LLM call; never holds free-form upstream text, URLs or secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
pub struct LlmCallDiagnostic {
    /// Typed failure classification.
    pub code: LlmErrorCode,
    /// Upstream HTTP error status observed by the gateway (400..=599).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub http_status: Option<u16>,
    /// Allowlisted upstream error code recognized from a structured response or SSE error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub upstream_code: Option<UpstreamErrorCode>,
}

impl LlmCallDiagnostic {
    /// Builds a diagnostic with a typed error class and no upstream HTTP status or code.
    pub const fn of(code: LlmErrorCode) -> Self {
        Self {
            code,
            http_status: None,
            upstream_code: None,
        }
    }

    /// Classifies an upstream failure strictly from its HTTP error status and allowlisted code.
    pub fn from_upstream(http_status: Option<u16>, raw_code: Option<&str>) -> Self {
        let http_status = http_status.filter(|status| (400..=599).contains(status));
        let upstream_code = raw_code.and_then(UpstreamErrorCode::parse_allowlisted);
        let code = match (upstream_code, http_status) {
            (Some(upstream), _) => upstream.error_code(),
            (None, Some(401)) => LlmErrorCode::AuthFailed,
            (None, Some(403)) => LlmErrorCode::PermissionDenied,
            (None, Some(408 | 504)) => LlmErrorCode::Timeout,
            (None, Some(429)) => LlmErrorCode::RateLimited,
            (None, Some(400 | 404 | 422)) => LlmErrorCode::InvalidRequest,
            (None, Some(500..=599)) => LlmErrorCode::UpstreamServerError,
            (None, _) => LlmErrorCode::Unknown,
        };
        Self {
            code,
            http_status,
            upstream_code,
        }
    }

    /// Rejects out-of-range HTTP status values from untrusted or stale inputs.
    pub const fn is_valid(&self) -> bool {
        match self.http_status {
            None => true,
            Some(status) => status >= 400 && status <= 599,
        }
    }

    /// Formats the concrete, jargon-free user message for this diagnostic.
    pub fn plain_message(&self) -> String {
        let detail = match (self.http_status, self.upstream_code) {
            (Some(status), Some(code)) => format!(" (HTTP {status}, {})", code.as_str()),
            (Some(status), None) => format!(" (HTTP {status})"),
            (None, Some(code)) => format!(" ({})", code.as_str()),
            (None, None) => String::new(),
        };
        match self.code {
            LlmErrorCode::ModelUnavailable => {
                format!("The selected model is unavailable for your provider account{detail}.")
            }
            LlmErrorCode::AuthFailed => {
                if detail.is_empty() {
                    "Link your Codex account in Settings".to_owned()
                } else {
                    format!(
                        "The LLM provider rejected your credentials{detail}. Relink or replace your credentials in Settings."
                    )
                }
            }
            LlmErrorCode::PermissionDenied => {
                format!("The LLM provider denied access to this request{detail}.")
            }
            LlmErrorCode::QuotaExceeded => {
                if detail.is_empty() {
                    "The LLM provider's usage limit was reached.".to_owned()
                } else {
                    format!("The LLM provider's usage limit or quota was reached{detail}.")
                }
            }
            LlmErrorCode::RateLimited => {
                format!("The LLM provider rate-limited the request{detail}. Try again later.")
            }
            LlmErrorCode::ContextLengthExceeded => {
                format!("The request exceeded the model's context length limit{detail}.")
            }
            LlmErrorCode::InvalidJsonSchema => {
                if detail.is_empty() {
                    "The LLM answer was not in the expected format.".to_owned()
                } else {
                    format!("The LLM provider rejected the response schema{detail}.")
                }
            }
            LlmErrorCode::InvalidRequest => {
                if detail.is_empty() {
                    "The request was rejected before or by the LLM provider.".to_owned()
                } else {
                    format!("The LLM provider rejected the request{detail}.")
                }
            }
            LlmErrorCode::Timeout => {
                if detail.is_empty() {
                    "The LLM call took too long and was stopped.".to_owned()
                } else {
                    format!("The LLM call timed out{detail}.")
                }
            }
            LlmErrorCode::UpstreamServerError => {
                format!("The LLM provider returned a server error{detail}. Try again later.")
            }
            LlmErrorCode::UpstreamUnavailable => {
                format!("Could not reach the LLM provider or the response did not complete{detail}.")
            }
            LlmErrorCode::OutputNotJson => {
                "The LLM answer was not in the expected format.".to_owned()
            }
            LlmErrorCode::AskCompactionUnconfirmed => {
                "The answer was discarded because the required context shortening was not confirmed."
                    .to_owned()
            }
            LlmErrorCode::WorkerUnavailable => {
                "The worker running the LLM job became unavailable or disconnected.".to_owned()
            }
            LlmErrorCode::Configuration => {
                "The server configuration prevented the job from running. Ask the administrator."
                    .to_owned()
            }
            LlmErrorCode::Unknown => {
                if detail.is_empty() {
                    "The LLM provider reported an unrecognized error.".to_owned()
                } else {
                    format!("The LLM provider returned an error{detail}.")
                }
            }
        }
    }
}

/// Whether the LLM worked on its most recent call (brief §4.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LlmCallStatus {
    /// The call succeeded.
    Working,
    /// The call failed.
    NotWorking {
        /// Plain error message.
        message: String,
        /// Allowlisted typed diagnostic when available; absent on older records.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        diagnostic: Option<LlmCallDiagnostic>,
    },
}

impl LlmCallStatus {
    /// Builds a failed status from an allowlisted diagnostic.
    pub fn from_diagnostic(diagnostic: LlmCallDiagnostic) -> Self {
        Self::NotWorking {
            message: diagnostic.plain_message(),
            diagnostic: Some(diagnostic),
        }
    }
}

/// Usage counters regressed or overflowed; do not substitute cumulative totals or silently undercharge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("provider usage counters are inconsistent")]
pub struct InvalidUsage;

impl Usage {
    /// Billable delta of one turn, excluding the inherited baseline of a fork.
    pub fn delta_from(self, baseline: Self) -> Result<Self, InvalidUsage> {
        let delta = Self {
            input_tokens: self
                .input_tokens
                .checked_sub(baseline.input_tokens)
                .ok_or(InvalidUsage)?,
            cached_input_tokens: self
                .cached_input_tokens
                .checked_sub(baseline.cached_input_tokens)
                .ok_or(InvalidUsage)?,
            output_tokens: self
                .output_tokens
                .checked_sub(baseline.output_tokens)
                .ok_or(InvalidUsage)?,
            requests: match (self.requests, baseline.requests) {
                (Some(end), Some(start)) => Some(end.checked_sub(start).ok_or(InvalidUsage)?),
                _ => None,
            },
        };
        if delta.cached_input_tokens > delta.input_tokens {
            return Err(InvalidUsage);
        }
        Ok(delta)
    }

    /// Sums independent turn deltas, including standalone compaction before an answer.
    pub fn checked_add(self, other: Self) -> Result<Self, InvalidUsage> {
        if self.cached_input_tokens > self.input_tokens
            || other.cached_input_tokens > other.input_tokens
        {
            return Err(InvalidUsage);
        }
        Ok(Self {
            input_tokens: self
                .input_tokens
                .checked_add(other.input_tokens)
                .ok_or(InvalidUsage)?,
            cached_input_tokens: self
                .cached_input_tokens
                .checked_add(other.cached_input_tokens)
                .ok_or(InvalidUsage)?,
            output_tokens: self
                .output_tokens
                .checked_add(other.output_tokens)
                .ok_or(InvalidUsage)?,
            requests: match (self.requests, other.requests) {
                (Some(a), Some(b)) => Some(a.checked_add(b).ok_or(InvalidUsage)?),
                _ => None,
            },
        })
    }
}
