//! MCP OAuth 2.1 client for HTTP MCP servers, following the MCP authorization specification
//! (the 2025-06-18 flow with the 2025-11-25 client discovery rules): RFC 9728 protected-resource
//! discovery from the `401` `WWW-Authenticate` challenge (well-known URIs as the fallback),
//! RFC 8414 / OpenID Connect authorization-server metadata, RFC 7591 dynamic client
//! registration with a pre-registered fallback, PKCE `S256` loopback login with `state`
//! verification, the RFC 8707 `resource` indicator on every authorization and token request, a
//! `0600` token store bound to the canonical server URI, and single-flight refresh.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tekvra_config::McpServerConfig;
use tekvra_providers::{
    IssuerCheck, LoopbackOAuthListener, SecretToken, build_oauth_http_client, generate_pkce_pair,
};
use tempfile::NamedTempFile;
use tokio::sync::Mutex;
use url::Url;

use crate::mcp_client::MODERN_PROTOCOL_VERSION;

/// Refresh an access token this many seconds before it expires.
const REFRESH_SKEW_SECS: i64 = 60;
/// Cap on each discovery, registration, and token HTTP call.
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap on a Client ID Metadata Document body.
const CLIENT_ID_DOCUMENT_MAX_BYTES: usize = 16 * 1024;
/// Token store file name inside the state directory.
const STORE_FILE_NAME: &str = "mcp-oauth.json";
/// Token store schema version.
const STORE_VERSION: u32 = 1;

/// Authentication state of one MCP server, as reported by every status surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAuthStatus {
    /// `stdio` server, or HTTP server connected anonymously.
    Unsupported,
    /// HTTP server configured with `bearer_token_env_var`.
    BearerToken,
    /// HTTP server whose handshake failed for missing or rejected credentials.
    NotLoggedIn,
    /// HTTP server authorized through the OAuth token store.
    OAuth,
}

impl McpAuthStatus {
    /// Wire name used by `mcpServerStatus/list` (`Codex McpAuthStatus`).
    #[must_use]
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::BearerToken => "bearerToken",
            Self::NotLoggedIn => "notLoggedIn",
            Self::OAuth => "oAuth",
        }
    }
}

/// The command that signs in to `server`: `` `tekvra mcp login <server>` ``.
#[must_use]
pub fn login_command(server: &str) -> String {
    format!("`tekvra mcp login {server}`")
}

/// Sign-in line for status surfaces: `` sign-in required — run `tekvra mcp login <server>` ``.
#[must_use]
pub fn sign_in_required(server: &str) -> String {
    format!("sign-in required — run {}", login_command(server))
}

/// Failures of the MCP OAuth client, one variant per failing step.
#[derive(Debug, thiserror::Error)]
pub enum McpOAuthError {
    /// `tekvra mcp login` was pointed at a `stdio` server.
    #[error(
        "MCP server `{server}` is not an HTTP (`url`) server; `tekvra mcp login` applies to remote MCP servers"
    )]
    NotHttpServer {
        /// Server name.
        server: String,
    },
    /// The configured server URL is unusable.
    #[error("invalid MCP server URL `{url}`: {message}")]
    InvalidUrl {
        /// Offending URL.
        url: String,
        /// Explanation.
        message: String,
    },
    /// The unauthenticated probe was not answered with `401`.
    #[error(
        "MCP server `{url}` answered HTTP {status} to the unauthenticated probe instead of `401`; it does not request OAuth authorization"
    )]
    NotAuthenticated {
        /// Server URL.
        url: String,
        /// Status code observed.
        status: u16,
    },
    /// Protected-resource or authorization-server discovery failed.
    #[error("OAuth discovery failed for MCP server `{server}`: {message}")]
    Discovery {
        /// Server name.
        server: String,
        /// Explanation.
        message: String,
    },
    /// An OAuth endpoint uses plain `http` outside loopback.
    #[error(
        "refusing insecure OAuth endpoint `{url}`: authorization endpoints must use https (only 127.0.0.1, [::1], and localhost may use http)"
    )]
    InsecureEndpoint {
        /// Offending URL.
        url: String,
    },
    /// Protected-resource metadata is for a different resource.
    #[error("protected-resource metadata describes `{found}` but the MCP server is `{expected}`")]
    ResourceMismatch {
        /// Canonical URI of the configured server.
        expected: String,
        /// `resource` declared by the metadata.
        found: String,
    },
    /// Authorization-server metadata declares another issuer.
    #[error("authorization server issuer mismatch: metadata at `{url}` declares `{found}`")]
    IssuerMismatch {
        /// Metadata URL that was fetched.
        url: String,
        /// Issuer it declares.
        found: String,
    },
    /// The authorization server does not support PKCE `S256`.
    #[error(
        "authorization server `{issuer}` does not advertise PKCE `S256` (`code_challenge_methods_supported`); refusing to authorize"
    )]
    PkceUnsupported {
        /// Authorization server issuer.
        issuer: String,
    },
    /// No way to obtain a client id.
    #[error(
        "authorization server `{issuer}` offers no dynamic client registration; set `[mcp_servers.{server}.oauth] client_id` (and `client_secret_env_var` when it issued a secret)"
    )]
    RegistrationUnavailable {
        /// Authorization server issuer.
        issuer: String,
        /// MCP server name.
        server: String,
    },
    /// The configured `[mcp_servers.<name>.oauth] client_id` cannot be used as a Client ID
    /// Metadata Document.
    #[error("invalid `[mcp_servers.{server}.oauth]` configuration: {message}")]
    ClientIdConfig {
        /// Server name.
        server: String,
        /// Explanation naming the offending key.
        message: String,
    },
    /// The authorization server of a server with stored credentials changed.
    #[error(
        "stored credentials for `{server}` were issued by `{previous}`, but the server now directs to `{current}`; run `tekvra mcp logout {server}` and `tekvra mcp login {server}`"
    )]
    IssuerChanged {
        /// Server name.
        server: String,
        /// Issuer that issued the stored credentials.
        previous: String,
        /// Issuer the server now directs to.
        current: String,
    },
    /// The browser authorization did not complete.
    #[error("authorization failed for MCP server `{server}`: {message}")]
    Authorization {
        /// Server name.
        server: String,
        /// Explanation.
        message: String,
    },
    /// A token request failed.
    #[error("token exchange failed for MCP server `{server}`: {message}")]
    TokenExchange {
        /// Server name.
        server: String,
        /// Explanation.
        message: String,
    },
    /// The authorization server rejected a refresh.
    #[error("authorization server rejected the refresh token for MCP server `{server}`: {message}")]
    RefreshRejected {
        /// Server name.
        server: String,
        /// Explanation.
        message: String,
    },
    /// Token store read or write failed.
    #[error("OAuth credential store I/O failed for `{path}`: {message}")]
    Io {
        /// Store path.
        path: String,
        /// Explanation.
        message: String,
    },
}

/// Canonical URI of an MCP server for the RFC 8707 `resource` parameter: lowercase scheme and
/// host, default port dropped, fragment dropped, no trailing `/` when the path is empty.
///
/// # Errors
/// Returns [`McpOAuthError::InvalidUrl`] when `raw` is not an absolute `http`/`https` URL.
pub fn canonical_server_uri(raw: &str) -> Result<String, McpOAuthError> {
    let invalid = |message: String| McpOAuthError::InvalidUrl {
        url: raw.to_string(),
        message,
    };
    let mut url = Url::parse(raw.trim()).map_err(|e| invalid(e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid(format!("unsupported scheme `{}`", url.scheme())));
    }
    url.set_fragment(None);
    let Some(host) = url.host_str() else {
        return Err(invalid("missing host".to_string()));
    };
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let path = if url.path() == "/" { "" } else { url.path() };
    let query = url.query().map_or(String::new(), |q| format!("?{q}"));
    Ok(format!("{}://{authority}{path}{query}", url.scheme()))
}

/// `Bearer` challenge parameters parsed from `WWW-Authenticate` (RFC 9728 §5.1).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BearerChallenge {
    /// Protected-resource metadata URL (`resource_metadata`).
    pub resource_metadata: Option<String>,
    /// Scopes required by the resource (`scope`).
    pub scope: Option<String>,
    /// Error code (`error`), when the challenge reports one.
    pub error: Option<String>,
}

/// Parses the `Bearer` challenge(s) across every `WWW-Authenticate` header value, merging their
/// parameters in order; `None` when no `Bearer` challenge is present.
#[must_use]
pub fn parse_bearer_challenge(values: &[HeaderValue]) -> Option<BearerChallenge> {
    let mut challenges: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for value in values {
        let text = value.to_str().ok()?;
        parse_www_authenticate(text, &mut challenges);
    }
    let mut out = BearerChallenge::default();
    let mut seen = false;
    for (scheme, params) in challenges {
        if !scheme.eq_ignore_ascii_case("bearer") {
            continue;
        }
        seen = true;
        for (key, value) in params {
            if key.eq_ignore_ascii_case("resource_metadata") {
                out.resource_metadata = Some(value);
            } else if key.eq_ignore_ascii_case("scope") {
                out.scope = Some(value);
            } else if key.eq_ignore_ascii_case("error") {
                out.error = Some(value);
            }
        }
    }
    seen.then_some(out)
}

/// One `www-authenticate` challenge: scheme plus its `auth-param` list.
type Challenge = (String, Vec<(String, String)>);

fn parse_www_authenticate(text: &str, out: &mut Vec<Challenge>) {
    for segment in split_outside_quotes(text) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let (name, rest) = take_token(segment);
        let rest = rest.trim_start();
        if rest.starts_with('=') {
            // An `auth-param` continuing the previous challenge (`Bearer a=1, b=2`).
            let Some((_, params)) = out.last_mut() else {
                continue;
            };
            parse_params(&format!("{name}{rest}"), params);
        } else {
            let mut params = Vec::new();
            parse_params(rest, &mut params);
            out.push((name, params));
        }
    }
}

/// Parses `name=value` pairs separated by whitespace and/or commas until the input ends.
fn parse_params(input: &str, params: &mut Vec<(String, String)>) {
    let mut rest = input.trim_start();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(',') {
            rest = after.trim_start();
            continue;
        }
        let (name, after_name) = take_token(rest);
        let Some(after_eq) = after_name.trim_start().strip_prefix('=') else {
            return;
        };
        let after_eq = after_eq.trim_start();
        let (value, after_value) = match after_eq.strip_prefix('"') {
            Some(quoted) => take_quoted(quoted),
            None => take_token(after_eq),
        };
        params.push((name, value));
        rest = after_value.trim_start();
    }
}

/// Leading run of non-separator characters, then the remainder.
fn take_token(input: &str) -> (String, &str) {
    let is_separator = |c: char| c.is_whitespace() || matches!(c, '=' | ',' | '"');
    let end = input.find(is_separator).unwrap_or(input.len());
    (input[..end].to_string(), &input[end..])
}

/// A quoted-string body (after the opening quote) with `\x` escapes, then the remainder after
/// the closing quote.
fn take_quoted(input: &str) -> (String, &str) {
    let mut out = String::new();
    let mut chars = input.char_indices();
    while let Some((idx, c)) = chars.next() {
        match c {
            '\\' => {
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                }
            }
            '"' => return (out, &input[idx + 1..]),
            _ => out.push(c),
        }
    }
    (out, "")
}

/// Splits on `sep` outside quoted strings (quote-pair escapes respected).
fn split_outside_quotes(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&text[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("127.0.0.1" | "localhost" | "[::1]" | "::1"))
}

/// Accepts `https` URLs, plus `http` on loopback hosts (local development servers and the
/// test stack); everything else is refused.
fn ensure_secure_url(server: &str, raw: &str) -> Result<Url, McpOAuthError> {
    let url = Url::parse(raw.trim())
        .map_err(|e| discovery(server, format!("invalid OAuth endpoint URL `{raw}`: {e}")))?;
    if url.scheme() == "https" || (url.scheme() == "http" && is_loopback_host(url.host_str())) {
        return Ok(url);
    }
    Err(McpOAuthError::InsecureEndpoint {
        url: raw.to_string(),
    })
}

fn discovery(server: &str, message: impl Into<String>) -> McpOAuthError {
    McpOAuthError::Discovery {
        server: server.to_string(),
        message: message.into(),
    }
}

fn oauth_client(server: &str, target_url: &str) -> Result<reqwest::Client, McpOAuthError> {
    build_oauth_http_client(target_url)
        .map_err(|e| discovery(server, format!("cannot build HTTP client: {e}")))
}

/// `scheme://host[:port]` of `url`.
fn origin_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

async fn fetch_json(
    server: &str,
    what: &str,
    http: &reqwest::Client,
    url: &str,
) -> Result<Value, McpOAuthError> {
    let send = http
        .get(url)
        .header(ACCEPT, "application/json")
        .timeout(OAUTH_HTTP_TIMEOUT)
        .send();
    let resp = send
        .await
        .map_err(|e| discovery(server, format!("{what} request to `{url}` failed: {e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(discovery(
            server,
            format!("{what} request to `{url}` returned HTTP {status}"),
        ));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| discovery(server, format!("reading {what} from `{url}` failed: {e}")))?;
    serde_json::from_str(&body)
        .map_err(|e| discovery(server, format!("{what} at `{url}` is not valid JSON: {e}")))
}

/// Fetches the first candidate that answers with a JSON document.
async fn fetch_first_json(
    server: &str,
    what: &str,
    http: &reqwest::Client,
    candidates: &[String],
) -> Result<(String, Value), McpOAuthError> {
    let mut last: Option<McpOAuthError> = None;
    for url in candidates {
        match fetch_json(server, what, http, url).await {
            Ok(value) => return Ok((url.clone(), value)),
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| discovery(server, format!("no {what} candidate URLs"))))
}

/// RFC 9728 protected-resource metadata document.
#[derive(Debug, Default, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Option<Vec<String>>,
}

/// RFC 8414 / OpenID Connect authorization-server metadata, reduced to the fields used here.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct AuthorizationServerMeta {
    /// Issuer identifier; must equal the issuer URL when present.
    #[serde(default)]
    pub issuer: Option<String>,
    /// Browser authorization endpoint.
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    /// Token endpoint (exchange and refresh).
    #[serde(default)]
    pub token_endpoint: Option<String>,
    /// RFC 7591 registration endpoint; absent when the server does not offer DCR.
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    /// PKCE challenge methods; `S256` is required.
    #[serde(default)]
    pub code_challenge_methods_supported: Option<Vec<String>>,
    /// RFC 9207: the authorization server returns `iss` on the authorization response, so a
    /// missing `iss` is refused.
    #[serde(default)]
    pub authorization_response_iss_parameter_supported: bool,
}

/// Everything `login` needs after discovery.
#[derive(Debug, Clone)]
pub struct DiscoveredAuthorization {
    /// Canonical URI of the MCP server (RFC 8707 `resource`).
    pub resource: String,
    /// Authorization server issuer that was selected.
    pub issuer: String,
    /// Validated authorization-server metadata.
    pub meta: AuthorizationServerMeta,
    /// `scope` advertised by the `401` challenge, when present.
    pub challenge_scope: Option<String>,
    /// `scopes_supported` from the protected-resource metadata, when present.
    pub resource_scopes: Option<Vec<String>>,
}

/// Sends the modern `server/discover` request unauthenticated to `server_url` and returns the
/// status and headers; only the `401` challenge matters here.
async fn probe_unauthenticated(
    server_name: &str,
    http: &reqwest::Client,
    server_url: &str,
) -> Result<(u16, HeaderMap), McpOAuthError> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientInfo": {
                    "name": "tekvra",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    let resp = http
        .post(server_url)
        .header(ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", MODERN_PROTOCOL_VERSION)
        .header("Mcp-Method", "server/discover")
        .timeout(OAUTH_HTTP_TIMEOUT)
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            discovery(
                server_name,
                format!("unauthenticated probe of `{server_url}` failed: {e}"),
            )
        })?;
    Ok((resp.status().as_u16(), resp.headers().clone()))
}

/// Discovers the authorization server of the HTTP MCP server at `server_url`: probe →
/// `WWW-Authenticate` (or well-known protected-resource metadata) → authorization-server
/// metadata, validating every document (resource match, issuer match, endpoints present, PKCE
/// `S256`, HTTPS-or-loopback endpoints).
///
/// # Errors
/// Returns [`McpOAuthError`] naming the failing step.
pub async fn discover_authorization_server(
    server_name: &str,
    server_url: &str,
) -> Result<DiscoveredAuthorization, McpOAuthError> {
    let resource = canonical_server_uri(server_url)?;
    let server = Url::parse(server_url.trim()).map_err(|e| McpOAuthError::InvalidUrl {
        url: server_url.to_string(),
        message: e.to_string(),
    })?;
    let http = oauth_client(server_name, server_url)?;

    let (status, headers) = probe_unauthenticated(server_name, &http, server_url).await?;
    if status != 401 {
        return Err(McpOAuthError::NotAuthenticated {
            url: server_url.to_string(),
            status,
        });
    }
    let challenge = parse_bearer_challenge(
        &headers
            .get_all("www-authenticate")
            .iter()
            .cloned()
            .collect::<Vec<HeaderValue>>(),
    );

    // Protected resource metadata: the challenged URL, else the well-known URIs in order.
    let prm_candidates: Vec<String> =
        match challenge.as_ref().and_then(|c| c.resource_metadata.clone()) {
            Some(url) => vec![url],
            None => {
                let origin = origin_of(&server);
                let path = server.path().trim_end_matches('/');
                let mut out = Vec::new();
                if !path.is_empty() {
                    out.push(format!(
                        "{origin}/.well-known/oauth-protected-resource{path}"
                    ));
                }
                out.push(format!("{origin}/.well-known/oauth-protected-resource"));
                out
            }
        };
    for url in &prm_candidates {
        ensure_secure_url(server_name, url)?;
    }
    let (_, prm) = fetch_first_json(
        server_name,
        "protected-resource metadata",
        &http,
        &prm_candidates,
    )
    .await?;
    let prm: ProtectedResourceMetadata = serde_json::from_value(prm).map_err(|e| {
        discovery(
            server_name,
            format!("invalid protected-resource metadata: {e}"),
        )
    })?;
    if let Some(declared) = prm.resource.as_deref().filter(|r| !r.trim().is_empty())
        && declared != resource
    {
        return Err(McpOAuthError::ResourceMismatch {
            expected: resource,
            found: declared.to_string(),
        });
    }
    let Some(issuer) = prm
        .authorization_servers
        .into_iter()
        .next()
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(discovery(
            server_name,
            "protected-resource metadata lists no `authorization_servers` entry".to_string(),
        ));
    };
    let issuer_url = ensure_secure_url(server_name, &issuer)?;
    let as_http = oauth_client(server_name, &issuer)?;

    // Authorization server metadata: RFC 8414 path-inserted, OIDC path-inserted, OIDC path-appended.
    let origin = origin_of(&issuer_url);
    let issuer_path = issuer_url.path().trim_end_matches('/');
    let mut as_candidates = vec![
        format!("{origin}/.well-known/oauth-authorization-server{issuer_path}"),
        format!("{origin}/.well-known/openid-configuration{issuer_path}"),
    ];
    if !issuer_path.is_empty() {
        as_candidates.push(format!(
            "{origin}{issuer_path}/.well-known/openid-configuration"
        ));
    }
    let (meta_url, meta) = fetch_first_json(
        server_name,
        "authorization-server metadata",
        &as_http,
        &as_candidates,
    )
    .await?;
    let meta: AuthorizationServerMeta = serde_json::from_value(meta).map_err(|e| {
        discovery(
            server_name,
            format!("invalid authorization-server metadata: {e}"),
        )
    })?;
    validate_meta(server_name, &issuer, &meta_url, &meta)?;

    Ok(DiscoveredAuthorization {
        resource,
        issuer,
        meta,
        challenge_scope: challenge
            .and_then(|c| c.scope)
            .filter(|s| !s.trim().is_empty()),
        resource_scopes: prm.scopes_supported,
    })
}

fn validate_meta(
    server_name: &str,
    issuer: &str,
    meta_url: &str,
    meta: &AuthorizationServerMeta,
) -> Result<(), McpOAuthError> {
    fn trim(s: &str) -> &str {
        s.trim().trim_end_matches('/')
    }
    if let Some(declared) = meta.issuer.as_deref().filter(|i| !i.trim().is_empty())
        && trim(declared) != trim(issuer)
    {
        return Err(McpOAuthError::IssuerMismatch {
            url: meta_url.to_string(),
            found: declared.to_string(),
        });
    }
    let authorization_endpoint = meta
        .authorization_endpoint
        .as_deref()
        .filter(|e| !e.trim().is_empty())
        .ok_or_else(|| {
            discovery(
                server_name,
                "authorization-server metadata has no `authorization_endpoint`".to_string(),
            )
        })?;
    let token_endpoint = meta
        .token_endpoint
        .as_deref()
        .filter(|e| !e.trim().is_empty())
        .ok_or_else(|| {
            discovery(
                server_name,
                "authorization-server metadata has no `token_endpoint`".to_string(),
            )
        })?;
    if !meta
        .code_challenge_methods_supported
        .as_ref()
        .is_some_and(|methods| methods.iter().any(|m| m == "S256"))
    {
        return Err(McpOAuthError::PkceUnsupported {
            issuer: issuer.to_string(),
        });
    }
    ensure_secure_url(server_name, authorization_endpoint)?;
    ensure_secure_url(server_name, token_endpoint)?;
    if let Some(registration) = meta
        .registration_endpoint
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        ensure_secure_url(server_name, registration)?;
    }
    Ok(())
}

/// OAuth client credentials used with the token endpoint.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredClient {
    /// Client identifier.
    pub client_id: String,
    /// Client secret of a confidential client.
    #[serde(default)]
    pub client_secret: Option<SecretToken>,
    /// RFC 7592 expiry of `client_secret` (epoch seconds); absent or `0` means no expiry.
    #[serde(default)]
    pub client_secret_expires_at: Option<i64>,
}

impl RegisteredClient {
    fn secret_expired(&self, now: i64) -> bool {
        self.client_secret.is_some()
            && self
                .client_secret_expires_at
                .is_some_and(|expires| expires > 0 && expires <= now)
    }

    /// Appends `client_id` (and `client_secret` for confidential clients) to `fields`.
    fn push_auth_fields<'a>(&'a self, fields: &mut Vec<(&'a str, &'a str)>) {
        fields.push(("client_id", self.client_id.as_str()));
        if let Some(secret) = &self.client_secret {
            fields.push(("client_secret", secret.expose()));
        }
    }
}

#[derive(Debug, Deserialize)]
struct RegistrationResponse {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    client_secret_expires_at: Option<i64>,
}

/// Client ID Metadata Document body (`draft-ietf-oauth-client-id-metadata-document`), reduced to
/// the fields tekvra uses.
#[derive(Debug, Clone, Deserialize)]
struct ClientIdDocument {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
}

/// Recognizes a URL-form `[mcp_servers.<name>.oauth] client_id` and enforces the
/// configuration-time rules; an opaque client id (or no configured client) returns `None`.
///
/// # Errors
/// Returns [`McpOAuthError::ClientIdConfig`] when the URL is not `https` (or loopback `http`)
/// with a non-root path, or when `client_secret_env_var` is set alongside it.
fn configured_client_id_document(
    server: &str,
    cfg: &McpServerConfig,
) -> Result<Option<Url>, McpOAuthError> {
    let Some(oauth) = cfg.oauth.as_ref() else {
        return Ok(None);
    };
    let Some(raw) = oauth
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let Ok(url) = Url::parse(raw) else {
        return Ok(None);
    };
    let invalid = |message: String| McpOAuthError::ClientIdConfig {
        server: server.to_string(),
        message,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback_host(url.host_str())) {
        return Err(invalid(format!(
            "`client_id` `{raw}` is a URL, so it must use https (only 127.0.0.1, [::1], and localhost may use http)"
        )));
    }
    if url.path() == "/" {
        return Err(invalid(format!(
            "`client_id` `{raw}` is a URL, so it must name a Client ID Metadata Document at a non-root path"
        )));
    }
    if oauth
        .client_secret_env_var
        .as_deref()
        .map(str::trim)
        .is_some_and(|key| !key.is_empty())
    {
        return Err(invalid(format!(
            "`client_id` `{raw}` is a Client ID Metadata Document URL and cannot be combined with `client_secret_env_var`; such clients are public and have no secret"
        )));
    }
    Ok(Some(url))
}

/// Fetches and validates a Client ID Metadata Document (10 s timeout, 16 KiB body cap).
async fn fetch_client_id_document(
    server: &str,
    http: &reqwest::Client,
    url: &Url,
) -> Result<ClientIdDocument, McpOAuthError> {
    let invalid = |message: String| McpOAuthError::ClientIdConfig {
        server: server.to_string(),
        message,
    };
    let mut resp = http
        .get(url.as_str())
        .header(ACCEPT, "application/json")
        .timeout(OAUTH_HTTP_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            invalid(format!(
                "Client ID Metadata Document request to `{url}` failed: {e}"
            ))
        })?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(invalid(format!(
            "Client ID Metadata Document `{url}` returned HTTP {status}"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        invalid(format!(
            "reading Client ID Metadata Document `{url}` failed: {e}"
        ))
    })? {
        if body.len() + chunk.len() > CLIENT_ID_DOCUMENT_MAX_BYTES {
            return Err(invalid(format!(
                "Client ID Metadata Document `{url}` exceeds 16 KiB"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let document: ClientIdDocument = serde_json::from_slice(&body).map_err(|e| {
        invalid(format!(
            "Client ID Metadata Document `{url}` is not a valid document: {e}"
        ))
    })?;
    if document.client_id != url.as_str() {
        return Err(invalid(format!(
            "Client ID Metadata Document `{url}` declares `client_id` `{}` instead of the document URL",
            document.client_id
        )));
    }
    if document.client_name.trim().is_empty() {
        return Err(invalid(format!(
            "Client ID Metadata Document `{url}` has an empty `client_name`"
        )));
    }
    if document.redirect_uris.is_empty() {
        return Err(invalid(format!(
            "Client ID Metadata Document `{url}` has no `redirect_uris`"
        )));
    }
    match document.token_endpoint_auth_method.as_deref() {
        None | Some("none") => {}
        Some(method) => {
            return Err(invalid(format!(
                "Client ID Metadata Document `{url}` declares `token_endpoint_auth_method` `{method}`; only public clients (`none`) are supported"
            )));
        }
    }
    Ok(document)
}

/// First `redirect_uris` entry on a loopback host with an explicit port, as
/// `(host, port, redirect_uri)`.
fn loopback_redirect_uri(document: &ClientIdDocument) -> Option<(String, u16, String)> {
    document.redirect_uris.iter().find_map(|raw| {
        let url = Url::parse(raw.trim()).ok()?;
        let host = url.host_str()?;
        if !is_loopback_host(Some(host)) {
            return None;
        }
        let port = url.port()?;
        Some((host.to_string(), port, raw.trim().to_string()))
    })
}

/// Everything `resolve_client` needs.
struct ClientResolution<'a> {
    server_name: &'a str,
    http: &'a reqwest::Client,
    meta: &'a AuthorizationServerMeta,
    cfg: &'a McpServerConfig,
    stored: Option<&'a StoredMcpOAuth>,
    /// Resolved Client ID Metadata Document when `client_id` is a URL.
    document: Option<&'a ClientIdDocument>,
    issuer: &'a str,
    redirect_uri: &'a str,
    scope: Option<&'a str>,
    now: i64,
}

/// Resolves the OAuth client with the precedence of the design: a URL-form
/// `[mcp_servers.<name>.oauth] client_id` (a Client ID Metadata Document) → configured opaque
/// `client_id` → registration stored for the same issuer (unless its secret expired) → RFC 7591
/// dynamic registration at `registration_endpoint` → error.
async fn resolve_client(req: ClientResolution<'_>) -> Result<RegisteredClient, McpOAuthError> {
    let ClientResolution {
        server_name,
        http,
        meta,
        cfg,
        stored,
        document,
        issuer,
        redirect_uri,
        scope,
        now,
    } = req;

    if let Some(document) = document {
        return Ok(RegisteredClient {
            client_id: document.client_id.clone(),
            client_secret: None,
            client_secret_expires_at: None,
        });
    }
    let non_empty = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
    if let Some(oauth) = cfg.oauth.as_ref()
        && let Some(client_id) = oauth.client_id.as_deref().and_then(non_empty)
    {
        let client_secret = oauth
            .client_secret_env_var
            .as_deref()
            .and_then(non_empty)
            .and_then(|key| {
                cfg.env
                    .get(&key)
                    .cloned()
                    .or_else(|| std::env::var(&key).ok())
                    .filter(|v| !v.trim().is_empty())
                    .map(SecretToken::new)
            });
        return Ok(RegisteredClient {
            client_id,
            client_secret,
            client_secret_expires_at: None,
        });
    }
    if let Some(previous) = stored.filter(|entry| {
        entry.authorization_server == issuer
            && !entry.client.client_id.trim().is_empty()
            && !entry.client.secret_expired(now)
    }) {
        return Ok(previous.client.clone());
    }
    if let Some(registration_endpoint) = meta
        .registration_endpoint
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        let registration_endpoint = ensure_secure_url(server_name, registration_endpoint)?;
        let mut body = json!({
            "client_name": "tekvra",
            "application_type": "native",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        if let Some(scope) = scope {
            body["scope"] = json!(scope);
        }
        let resp = http
            .post(registration_endpoint.as_str())
            .header(ACCEPT, "application/json")
            .timeout(OAUTH_HTTP_TIMEOUT)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                discovery(
                    server_name,
                    format!("dynamic client registration failed: {e}"),
                )
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| {
            discovery(
                server_name,
                format!("reading registration response failed: {e}"),
            )
        })?;
        if !(200..300).contains(&status) {
            return Err(discovery(
                server_name,
                format!("dynamic client registration returned HTTP {status}: {text}"),
            ));
        }
        let registration: RegistrationResponse = serde_json::from_str(&text)
            .map_err(|e| discovery(server_name, format!("invalid registration response: {e}")))?;
        return Ok(RegisteredClient {
            client_id: registration.client_id,
            client_secret: registration.client_secret.map(SecretToken::new),
            client_secret_expires_at: registration.client_secret_expires_at,
        });
    }
    Err(McpOAuthError::RegistrationUnavailable {
        issuer: issuer.to_string(),
        server: server_name.to_string(),
    })
}

/// Successful token endpoint response.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
    /// RFC 9207 `iss` echo of the authorization server, when present.
    #[serde(default)]
    iss: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// Failure of one token request.
#[derive(Debug)]
enum TokenError {
    /// OAuth error response (`invalid_grant`, `invalid_client`, …).
    Rejected {
        code: String,
        description: Option<String>,
    },
    /// Transport failure.
    Transport(String),
    /// Other non-2xx status.
    Status { status: u16, body: String },
    /// 2xx with an unusable body.
    InvalidResponse(String),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected { code, description } => write!(
                f,
                "token endpoint rejected the request (`{code}`{})",
                description
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default()
            ),
            Self::Transport(message) => write!(f, "token request failed: {message}"),
            Self::Status { status, body } => write!(f, "token endpoint HTTP {status}: {body}"),
            Self::InvalidResponse(message) => write!(f, "invalid token response: {message}"),
        }
    }
}

async fn post_token(
    http: &reqwest::Client,
    token_endpoint: &str,
    fields: &[(&str, &str)],
) -> Result<TokenResponse, TokenError> {
    let body = {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in fields {
            form.append_pair(key, value);
        }
        form.finish()
    };
    let send = http
        .post(token_endpoint)
        .header(ACCEPT, "application/json")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .timeout(OAUTH_HTTP_TIMEOUT)
        .body(body)
        .send();
    let resp = tokio::time::timeout(OAUTH_HTTP_TIMEOUT, send)
        .await
        .map_err(|_| TokenError::Transport("timed out".to_string()))?
        .map_err(|e| TokenError::Transport(e.to_string()))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    if matches!(status, 400 | 401)
        && let Ok(err) = serde_json::from_str::<OAuthErrorBody>(&body)
    {
        return Err(TokenError::Rejected {
            code: err.error,
            description: err.error_description,
        });
    }
    if !(200..300).contains(&status) {
        return Err(TokenError::Status { status, body });
    }
    serde_json::from_str(&body).map_err(|e| TokenError::InvalidResponse(e.to_string()))
}

/// Stored OAuth credentials of one MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMcpOAuth {
    /// Canonical server URI the tokens were issued for (RFC 8707 `resource`).
    pub resource: String,
    /// Authorization server issuer.
    pub authorization_server: String,
    /// Token endpoint used for refresh.
    pub token_endpoint: String,
    /// Client registration; kept when the tokens are cleared by a rejected refresh.
    #[serde(default)]
    pub client: RegisteredClient,
    /// Access token; `None` after the authorization server rejected the refresh.
    #[serde(default)]
    pub access_token: Option<SecretToken>,
    /// Refresh token.
    #[serde(default)]
    pub refresh_token: Option<SecretToken>,
    /// Expiry of `access_token` (epoch seconds).
    #[serde(default)]
    pub expires_at_epoch_secs: Option<i64>,
    /// Scope granted by the authorization server.
    #[serde(default)]
    pub scope: Option<String>,
}

impl StoredMcpOAuth {
    /// `true` when an access token is present and it was issued for `resource`.
    #[must_use]
    pub fn is_usable_for(&self, resource: &str) -> bool {
        self.access_token.is_some() && self.resource == resource
    }
}

/// On-disk shape of [`McpOAuthStore`] when read.
#[derive(Debug, Deserialize)]
struct StoreFile {
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, StoredMcpOAuth>,
}

/// On-disk shape of [`McpOAuthStore`] when written (borrows the live map).
#[derive(Serialize)]
struct StoreFileRef<'a> {
    version: u32,
    servers: &'a BTreeMap<String, StoredMcpOAuth>,
}

/// Persistent MCP OAuth token store at `<state_dir>/mcp-oauth.json` (`0600` on Unix, atomic
/// writes). Entries are keyed by server name; `Debug` prints names and `[REDACTED]` only.
pub struct McpOAuthStore {
    path: Option<PathBuf>,
    servers: RwLock<BTreeMap<String, StoredMcpOAuth>>,
}

impl fmt::Debug for McpOAuthStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let servers = self.servers.read().unwrap_or_else(PoisonError::into_inner);
        let names: Vec<&String> = servers.keys().collect();
        f.debug_struct("McpOAuthStore")
            .field("path", &self.path)
            .field("servers", &names)
            .field("tokens", &"[REDACTED]")
            .finish()
    }
}

impl McpOAuthStore {
    /// Loads `<state_dir>/mcp-oauth.json` (empty when absent).
    ///
    /// # Errors
    /// Returns [`McpOAuthError::Io`] when an existing file cannot be read, parsed, or has an
    /// unsupported `version`.
    pub fn load(state_dir: &Path) -> Result<Self, McpOAuthError> {
        let path = state_dir.join(STORE_FILE_NAME);
        let io = |message: String| McpOAuthError::Io {
            path: path.display().to_string(),
            message,
        };
        if !path.exists() {
            return Ok(Self {
                path: Some(path),
                servers: RwLock::new(BTreeMap::new()),
            });
        }
        let raw = fs::read_to_string(&path).map_err(|e| io(format!("cannot read: {e}")))?;
        let file: StoreFile =
            serde_json::from_str(&raw).map_err(|e| io(format!("invalid JSON: {e}")))?;
        if file.version != STORE_VERSION {
            return Err(io(format!(
                "unsupported version {} (expected {STORE_VERSION})",
                file.version
            )));
        }
        Ok(Self {
            path: Some(path),
            servers: RwLock::new(file.servers),
        })
    }

    /// Store without a backing file (tests, or sessions that must not persist tokens).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            servers: RwLock::new(BTreeMap::new()),
        }
    }

    /// Returns the entry stored for `server`.
    #[must_use]
    pub fn get(&self, server: &str) -> Option<StoredMcpOAuth> {
        self.servers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(server)
            .cloned()
    }

    /// Server names with an entry.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.servers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Inserts or replaces the entry of `server` and persists.
    ///
    /// # Errors
    /// Returns [`McpOAuthError::Io`] when the file cannot be written.
    pub fn put(&self, server: &str, entry: StoredMcpOAuth) -> Result<(), McpOAuthError> {
        let mut servers = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        servers.insert(server.to_string(), entry);
        self.persist(&servers)
    }

    /// Removes the entry of `server`; returns whether one existed. Persists only on change.
    ///
    /// # Errors
    /// Returns [`McpOAuthError::Io`] when the file cannot be written.
    pub fn remove(&self, server: &str) -> Result<bool, McpOAuthError> {
        let mut servers = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        if servers.remove(server).is_none() {
            return Ok(false);
        }
        self.persist(&servers)?;
        Ok(true)
    }

    fn persist(&self, servers: &BTreeMap<String, StoredMcpOAuth>) -> Result<(), McpOAuthError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let io = |message: String| McpOAuthError::Io {
            path: path.display().to_string(),
            message,
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| io(format!("cannot create {}: {e}", parent.display())))?;
        let tmp = NamedTempFile::new_in(parent).map_err(|e| io(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(tmp.path(), perms).map_err(|e| io(e.to_string()))?;
        }
        let body = serde_json::to_vec_pretty(&StoreFileRef {
            version: STORE_VERSION,
            servers,
        })
        .map_err(|e| io(e.to_string()))?;
        fs::write(tmp.path(), body).map_err(|e| io(e.to_string()))?;
        tmp.persist(path).map_err(|e| io(e.error.to_string()))?;
        Ok(())
    }
}
/// Receives the authorization URL once the client is registered.
pub type AuthorizationUrlSink = Box<dyn FnOnce(&str) + Send>;

/// Options of [`login`].
#[derive(Default)]
pub struct LoginOptions {
    /// Scopes to request; overrides the challenge and the resource metadata.
    pub scopes: Option<Vec<String>>,
    /// How long to wait for the browser callback.
    pub timeout: Duration,
    /// Receives the authorization URL once the client is registered.
    pub on_url: Option<AuthorizationUrlSink>,
}

/// Runs the browser login for the HTTP MCP server `server_name` and stores the result.
///
/// Configuration validation → probe → protected-resource discovery → authorization-server
/// metadata → issuer binding → client resolution (configured client, Client ID Metadata
/// Document, stored registration, or dynamic registration) → PKCE loopback authorization →
/// token exchange → [`McpOAuthStore::put`].
///
/// # Errors
/// Returns [`McpOAuthError`] naming the failing step; nothing is stored on failure.
pub async fn login(
    server_name: &str,
    cfg: &McpServerConfig,
    store: &McpOAuthStore,
    opts: LoginOptions,
) -> Result<StoredMcpOAuth, McpOAuthError> {
    let server_name = server_name.trim();
    let server_url = cfg
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| McpOAuthError::NotHttpServer {
            server: server_name.to_string(),
        })?;
    // Configuration-time rules run before any network request.
    let document_url = configured_client_id_document(server_name, cfg)?;
    let discovered = discover_authorization_server(server_name, server_url).await?;
    let http = oauth_client(server_name, &discovered.issuer)?;
    let now = now_epoch_secs();
    let timeout = if opts.timeout.is_zero() {
        Duration::from_secs(300)
    } else {
        opts.timeout
    };

    // Credentials are never reused across issuers: the store entry names the issuer that
    // issued it, and a moved authorization server requires a logout + login.
    let stored = store.get(server_name);
    if let Some(previous) = stored
        .as_ref()
        .filter(|entry| entry.authorization_server != discovered.issuer)
    {
        return Err(McpOAuthError::IssuerChanged {
            server: server_name.to_string(),
            previous: previous.authorization_server.clone(),
            current: discovered.issuer.clone(),
        });
    }

    let (verifier, challenge) = generate_pkce_pair();
    let (listener, document, redirect_uri) = if let Some(url) = document_url.as_ref() {
        let document = fetch_client_id_document(server_name, &http, url).await?;
        let (host, port, redirect_uri) =
            loopback_redirect_uri(&document).ok_or_else(|| McpOAuthError::ClientIdConfig {
                server: server_name.to_string(),
                message: format!(
                    "Client ID Metadata Document `{url}` has no loopback `redirect_uris` entry with an explicit port"
                ),
            })?;
        let listener = LoopbackOAuthListener::bind_at(&host, port)
            .await
            .map_err(|e| McpOAuthError::Authorization {
                server: server_name.to_string(),
                message: e.to_string(),
            })?
            .with_redirect_uri(redirect_uri.clone());
        (listener, Some(document), redirect_uri)
    } else {
        let listener =
            LoopbackOAuthListener::listen()
                .await
                .map_err(|e| McpOAuthError::Authorization {
                    server: server_name.to_string(),
                    message: e.to_string(),
                })?;
        let redirect_uri = listener.redirect_uri().to_string();
        (listener, None, redirect_uri)
    };
    let scope = opts
        .scopes
        .as_ref()
        .map(|scopes| scopes.join(" "))
        .filter(|s| !s.trim().is_empty())
        .or_else(|| discovered.challenge_scope.clone())
        .or_else(|| discovered.resource_scopes.as_ref().map(|s| s.join(" ")));
    let client = resolve_client(ClientResolution {
        server_name,
        http: &http,
        meta: &discovered.meta,
        cfg,
        stored: stored.as_ref(),
        document: document.as_ref(),
        issuer: &discovered.issuer,
        redirect_uri: &redirect_uri,
        scope: scope.as_deref(),
        now,
    })
    .await?;
    let authorization_endpoint = discovered
        .meta
        .authorization_endpoint
        .as_deref()
        .unwrap_or_default();
    let auth_url = {
        let mut extra_query = vec![("resource", discovered.resource.as_str())];
        if document.is_some() {
            extra_query.push(("client_id_metadata_document_supported", "true"));
        }
        listener
            .authorization_url(
                authorization_endpoint,
                &client.client_id,
                &challenge,
                scope.as_deref(),
                &extra_query,
            )
            .map_err(|e| McpOAuthError::Authorization {
                server: server_name.to_string(),
                message: e.to_string(),
            })?
    };
    if let Some(on_url) = opts.on_url {
        on_url(&auth_url);
    }

    // RFC 9207: the `iss` check runs before the code is redeemed. A server that advertises
    // `authorization_response_iss_parameter_supported` must return `iss`; a present `iss`
    // must always equal its issuer.
    let issuer_check = IssuerCheck {
        expected: &discovered.issuer,
        required: discovered
            .meta
            .authorization_response_iss_parameter_supported,
    };
    let accepted = tokio::time::timeout(
        timeout,
        listener.accept_authorization_code_checked(Some(issuer_check)),
    )
    .await;
    let code = match accepted {
        Ok(Ok(code)) => code,
        Ok(Err(err)) => {
            return Err(McpOAuthError::Authorization {
                server: server_name.to_string(),
                message: err.to_string(),
            });
        }
        Err(_) => {
            return Err(McpOAuthError::Authorization {
                server: server_name.to_string(),
                message: format!(
                    "no authorization callback within {} s; run `tekvra mcp login {server_name}` again",
                    timeout.as_secs()
                ),
            });
        }
    };

    let mut fields = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("code_verifier", verifier.as_str()),
        ("resource", discovered.resource.as_str()),
    ];
    client.push_auth_fields(&mut fields);
    let token_endpoint = discovered
        .meta
        .token_endpoint
        .as_deref()
        .unwrap_or_default();
    let token = post_token(&http, token_endpoint, &fields)
        .await
        .map_err(|err| McpOAuthError::TokenExchange {
            server: server_name.to_string(),
            message: err.to_string(),
        })?;
    // RFC 9207 §2.4: a token response `iss`, when present, must name this authorization server.
    if let Some(iss) = token.iss.as_deref().filter(|iss| *iss != discovered.issuer) {
        return Err(McpOAuthError::TokenExchange {
            server: server_name.to_string(),
            message: format!(
                "token response `iss` `{iss}` does not match the authorization server issuer `{}`",
                discovered.issuer
            ),
        });
    }
    let entry = StoredMcpOAuth {
        resource: discovered.resource,
        authorization_server: discovered.issuer,
        token_endpoint: token_endpoint.to_string(),
        client,
        access_token: Some(SecretToken::new(token.access_token)),
        refresh_token: token.refresh_token.map(SecretToken::new),
        expires_at_epoch_secs: token.expires_in.map(|ttl| now + ttl.max(0)),
        scope: token.scope.or(scope),
    };
    store.put(server_name, entry.clone())?;
    Ok(entry)
}

#[derive(Debug, Default, Clone)]
struct TokenState {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at_epoch_secs: Option<i64>,
    scope: Option<String>,
}

/// Live OAuth credential of one connected HTTP server: hands out the current access token,
/// refreshing it before it expires and after a `401` (single-flight per server), rotating the
/// stored refresh token, and clearing the stored tokens when the authorization server rejects
/// the refresh (the client registration is kept).
pub struct OAuthCredential {
    server_name: String,
    resource: String,
    authorization_server: String,
    token_endpoint: String,
    client: RegisteredClient,
    store: Arc<McpOAuthStore>,
    refresh_lock: Mutex<()>,
    current: RwLock<TokenState>,
}

impl OAuthCredential {
    /// Builds the credential from a stored entry whose `token_endpoint` is an HTTPS (or
    /// loopback) URL; `None` otherwise.
    #[must_use]
    pub fn from_entry(
        server_name: &str,
        entry: &StoredMcpOAuth,
        store: Arc<McpOAuthStore>,
    ) -> Option<Arc<Self>> {
        if ensure_secure_url(server_name, &entry.token_endpoint).is_err() {
            return None;
        }
        Some(Arc::new(Self {
            server_name: server_name.to_string(),
            resource: entry.resource.clone(),
            authorization_server: entry.authorization_server.clone(),
            token_endpoint: entry.token_endpoint.clone(),
            client: entry.client.clone(),
            store,
            refresh_lock: Mutex::new(()),
            current: RwLock::new(TokenState {
                access_token: entry.access_token.as_ref().map(|t| t.expose().to_string()),
                refresh_token: entry.refresh_token.as_ref().map(|t| t.expose().to_string()),
                expires_at_epoch_secs: entry.expires_at_epoch_secs,
                scope: entry.scope.clone(),
            }),
        }))
    }

    fn server(&self) -> String {
        self.server_name.clone()
    }

    fn snapshot(&self) -> TokenState {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn expiring(&self, state: &TokenState) -> bool {
        state.refresh_token.is_some()
            && state
                .expires_at_epoch_secs
                .is_some_and(|expires| expires - now_epoch_secs() <= REFRESH_SKEW_SECS)
    }

    /// Current access token, refreshed first when it expires within the skew window; `None`
    /// when no token is available (the request then goes out unauthenticated).
    pub async fn bearer(&self) -> Option<String> {
        let state = self.snapshot();
        let token = state.access_token.clone()?;
        if self.expiring(&state) {
            return match self.refresh_after(None).await {
                Ok(fresh) => Some(fresh),
                Err(_) => Some(token),
            };
        }
        Some(token)
    }

    /// Refreshes the access token; concurrent callers share one token request (a caller that
    /// passed the token which was just rejected gets the token the first caller obtained).
    ///
    /// # Errors
    /// Returns [`McpOAuthError::RefreshRejected`] when the authorization server rejected the
    /// refresh (the stored tokens are then cleared), [`McpOAuthError::TokenExchange`] for other
    /// token endpoint failures.
    pub async fn refresh_after(
        &self,
        rejected_token: Option<&str>,
    ) -> Result<String, McpOAuthError> {
        let _guard = self.refresh_lock.lock().await;
        self.refresh_locked(rejected_token).await
    }

    async fn refresh_locked(&self, rejected_token: Option<&str>) -> Result<String, McpOAuthError> {
        let state = self.snapshot();
        if let Some(rejected) = rejected_token {
            if state.access_token.as_deref() != Some(rejected) {
                return state
                    .access_token
                    .clone()
                    .ok_or_else(|| McpOAuthError::RefreshRejected {
                        server: self.server(),
                        message: "no access token stored".to_string(),
                    });
            }
        } else if !self.expiring(&state) {
            return state
                .access_token
                .clone()
                .ok_or_else(|| McpOAuthError::RefreshRejected {
                    server: self.server(),
                    message: "no access token stored".to_string(),
                });
        }
        let Some(refresh_token) = state.refresh_token.clone() else {
            return Err(McpOAuthError::RefreshRejected {
                server: self.server(),
                message: "no refresh token stored".to_string(),
            });
        };
        let http = oauth_client(&self.server_name, &self.token_endpoint)?;
        let mut fields = Vec::new();
        self.client.push_auth_fields(&mut fields);
        fields.push(("grant_type", "refresh_token"));
        fields.push(("refresh_token", refresh_token.as_str()));
        fields.push(("resource", self.resource.as_str()));
        match post_token(&http, &self.token_endpoint, &fields).await {
            Ok(token) => {
                let fresh = TokenState {
                    access_token: Some(token.access_token.clone()),
                    refresh_token: token.refresh_token.or(state.refresh_token),
                    expires_at_epoch_secs: token
                        .expires_in
                        .map(|ttl| now_epoch_secs() + ttl.max(0)),
                    scope: token.scope.or(state.scope),
                };
                let access_token = token.access_token;
                *self.current.write().unwrap_or_else(PoisonError::into_inner) = fresh.clone();
                self.store.put(&self.server_name, self.entry(&fresh))?;
                Ok(access_token)
            }
            Err(TokenError::Rejected { code, description }) => {
                let cleared = TokenState {
                    access_token: None,
                    refresh_token: None,
                    expires_at_epoch_secs: None,
                    scope: state.scope,
                };
                *self.current.write().unwrap_or_else(PoisonError::into_inner) = cleared.clone();
                self.store.put(&self.server_name, self.entry(&cleared))?;
                Err(McpOAuthError::RefreshRejected {
                    server: self.server(),
                    message: format!(
                        "`{code}`{}",
                        description
                            .as_deref()
                            .map(|d| format!(": {d}"))
                            .unwrap_or_default()
                    ),
                })
            }
            Err(err) => Err(McpOAuthError::TokenExchange {
                server: self.server(),
                message: err.to_string(),
            }),
        }
    }

    fn entry(&self, state: &TokenState) -> StoredMcpOAuth {
        StoredMcpOAuth {
            resource: self.resource.clone(),
            authorization_server: self.authorization_server.clone(),
            token_endpoint: self.token_endpoint.clone(),
            client: self.client.clone(),
            access_token: state.access_token.as_deref().map(SecretToken::new),
            refresh_token: state.refresh_token.as_deref().map(SecretToken::new),
            expires_at_epoch_secs: state.expires_at_epoch_secs,
            scope: state.scope.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_uri_lowercases_drops_fragment_trailing_slash_and_default_port() {
        assert_eq!(
            canonical_server_uri("HTTPS://MCP.Example.COM:8443/mcp#frag").unwrap(),
            "https://mcp.example.com:8443/mcp"
        );
        assert_eq!(
            canonical_server_uri("https://mcp.example.com/").unwrap(),
            "https://mcp.example.com"
        );
        assert_eq!(
            canonical_server_uri("https://mcp.example.com").unwrap(),
            "https://mcp.example.com"
        );
        assert_eq!(
            canonical_server_uri("https://mcp.example.com:443/server/mcp?api-version=1").unwrap(),
            "https://mcp.example.com/server/mcp?api-version=1"
        );
        assert_eq!(
            canonical_server_uri("http://127.0.0.1:3999/mcp").unwrap(),
            "http://127.0.0.1:3999/mcp"
        );
        assert!(canonical_server_uri("ftp://mcp.example.com").is_err());
        assert!(canonical_server_uri("mcp.example.com").is_err());
    }

    fn header(values: &[&str]) -> Vec<HeaderValue> {
        values
            .iter()
            .map(|v| HeaderValue::from_str(v).expect("header"))
            .collect()
    }

    #[test]
    fn bearer_challenge_parses_quoted_escaped_lowercase_and_multi_header_values() {
        let parsed = parse_bearer_challenge(&header(&[
            "Bearer resource_metadata=\"https://mcp.example.com/.well-known/oauth-protected-resource\", scope=\"mcp:read mcp:write\"",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            BearerChallenge {
                resource_metadata: Some(
                    "https://mcp.example.com/.well-known/oauth-protected-resource".to_string()
                ),
                scope: Some("mcp:read mcp:write".to_string()),
                error: None,
            }
        );

        // Lowercase scheme, escaped quotes, space separation, commas inside quoted values.
        let parsed = parse_bearer_challenge(&header(&[
            "bearer scope=\"read,write \\\"all\\\"\" error=\"invalid_token\" resource_metadata=https://r",
        ]))
        .unwrap();
        assert_eq!(parsed.scope.as_deref(), Some("read,write \"all\""));
        assert_eq!(parsed.error.as_deref(), Some("invalid_token"));
        assert_eq!(parsed.resource_metadata.as_deref(), Some("https://r"));

        // Several header values, other schemes in between, continuation params.
        let parsed = parse_bearer_challenge(&header(&[
            "Basic realm=\"x\"",
            "Bearer resource_metadata=\"https://r\"",
            "Bearer scope=\"s1\", error=\"invalid_token\"",
        ]))
        .unwrap();
        assert_eq!(parsed.resource_metadata.as_deref(), Some("https://r"));
        assert_eq!(parsed.scope.as_deref(), Some("s1"));
        assert_eq!(parsed.error.as_deref(), Some("invalid_token"));

        // Space-separated `auth-param`s (no commas), continued in a second header value.
        let parsed = parse_bearer_challenge(&header(&[
            "Bearer scope=\"a b\" resource_metadata=\"https://r\"",
            "Bearer error=\"invalid_token\"",
        ]))
        .unwrap();
        assert_eq!(parsed.scope.as_deref(), Some("a b"));
        assert_eq!(parsed.resource_metadata.as_deref(), Some("https://r"));
        assert_eq!(parsed.error.as_deref(), Some("invalid_token"));

        // Scheme only, and no Bearer challenge at all.
        assert_eq!(
            parse_bearer_challenge(&header(&["Bearer"])).unwrap(),
            BearerChallenge::default()
        );
        assert!(parse_bearer_challenge(&header(&["Basic realm=\"x\""])).is_none());
        assert!(parse_bearer_challenge(&[]).is_none());
    }
}
