//! Tokio + Reqwest (`rustls`) multi-provider LLM client, stateless OpenAI `/responses` driver,
//! ChatGPT/Codex OAuth, multi-account quota failover, and role-based model routing.

pub mod auth;
pub mod catalog;
pub mod driver;

use thiserror::Error;

pub use auth::{
    AccountCandidate, AccountPin, AccountPool, CredentialStore, DeviceCodeSession, IssuerCheck,
    LoopbackOAuthListener, OAuthProviderEndpoints, SecretToken, StoredOAuthAccount,
    build_oauth_http_client, exchange_oauth_token, extract_jwt_account_metadata,
    generate_pkce_pair, pkce_s256_challenge, poll_device_code_token, refresh_oauth_account,
    request_device_code,
};
pub use catalog::{
    FALLBACK_CHAIN_CAP, JobRole, ModelCapabilities, ModelRouter, ProviderDefinition,
    ProviderRegistry, WireProtocol,
};
pub use driver::{
    CompletionRequest, CompletionResponse, HttpProviderDriver, MessagePart, MessageRole,
    ProviderDriver, ProviderMessage, StreamDelta, StreamDeltaSink, ToolDefinition,
    build_anthropic_messages_payload, build_chat_completions_payload, build_gemini_payload,
    build_openai_responses_payload, compute_cost_usd, parse_gemini_body,
    parse_openai_responses_body, request_has_image,
};

/// Errors emitted by `tekvra-providers`.
#[derive(Debug, Error)]
pub enum ProviderError {
    /// Referenced provider slug is not registered.
    #[error("unknown LLM provider `{provider}`")]
    UnknownProvider {
        /// Unrecognized provider id.
        provider: String,
    },
    /// Requested reasoning effort is unsupported by the target model.
    #[error(
        "model `{model}` does not support reasoning effort `{requested}` (supported: {supported:?})"
    )]
    UnsupportedReasoningEffort {
        /// Target model spec.
        model: String,
        /// Requested effort string.
        requested: String,
        /// Allowed effort strings.
        supported: Vec<String>,
    },
    /// Image (multimodal) attachment submitted to a model with `supports_vision == false`.
    #[error("model `{model}` does not support {modality} input; pick a vision-capable model")]
    UnsupportedModality {
        /// Target model spec.
        model: String,
        /// Rejected modality name (`"image"`).
        modality: String,
    },
    /// Malformed `--account PROVIDER:NAME` pin string.
    #[error("invalid account pin `{raw}`; expected `PROVIDER:NAME`")]
    InvalidAccountPin {
        /// Raw input string.
        raw: String,
    },
    /// No healthy or pinned account is eligible for the provider.
    #[error("no eligible account for provider `{provider}`: {reason}")]
    NoEligibleAccount {
        /// Provider slug.
        provider: String,
        /// Explanation.
        reason: String,
    },
    /// OAuth flow or token refresh error.
    #[error("OAuth authentication failed: {message}")]
    OAuth {
        /// Error detail.
        message: String,
    },
    /// Credential storage I/O failure.
    #[error("credential store error: {message}")]
    CredentialIo {
        /// Error detail.
        message: String,
    },
    /// Network or TLS transport failure.
    #[error("transport error talking to `{provider}`: {message}")]
    Transport {
        /// Provider slug.
        provider: String,
        /// Error detail.
        message: String,
    },
    /// Non-2xx HTTP status returned by provider.
    #[error("provider `{provider}` returned HTTP {status}: {body}")]
    HttpStatus {
        /// Provider slug.
        provider: String,
        /// HTTP status code.
        status: u16,
        /// Raw error body.
        body: String,
    },
    /// Response JSON or SSE decoding failure.
    #[error("failed to decode `{provider}` response: {message}")]
    Decode {
        /// Provider slug.
        provider: String,
        /// Error detail.
        message: String,
    },
}

impl ProviderError {
    /// `true` when retrying the *same* model cannot succeed: the provider's accounts are
    /// exhausted, the transport is down, or the provider returned a non-retryable HTTP
    /// status. These are the conditions that trigger a configured fallback chain.
    #[must_use]
    pub fn is_hard_failure(&self) -> bool {
        match self {
            Self::NoEligibleAccount { .. } | Self::Transport { .. } => true,
            Self::HttpStatus { status, .. } => !crate::driver::is_retryable_status(*status),
            _ => false,
        }
    }
}
