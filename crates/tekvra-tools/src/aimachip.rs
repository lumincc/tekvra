//! Rust-side proxy that syncs Aimachip platform info into the local agent.
//!
//! The platform API at `https://agent.aimachip.com` authenticates with an
//! `x-auth-token` header and serves no CORS headers, so a local-origin
//! browser or webview cannot call it. This module fetches server-side
//! (from the Rust backend) and caches the payloads under the app data dir,
//! so the conversational agent reads synced product and firmware metadata
//! through local tools without ever touching the network from the UI.
//!
//! Token acquisition follows a fixed fallback order: the Aimachip webview's
//! `localStorage["token"]` first (read by the desktop host through
//! `eval_with_callback`), then an explicitly configured API key from the
//! `TEKVRA_AIMACHIP_API_KEY` environment variable. When neither source
//! yields a token the proxy reports the distinct `no_token` error state.
//! Token values are never logged, serialized, or included in error
//! messages; [`Token`]'s `Debug` output is redacted.
//!
//! Endpoints (observed against the live platform; base URL overridable
//! with `TEKVRA_AIMACHIP_BASE_URL`):
//!
//! - `GET /api/products` — the signed-in user's products.
//! - `GET /api/products/{id}/sf-artifacts` — firmware metadata for a product.
//!
//! The proxy is read-only: it fetches and caches. Test results stay
//! local-only until a platform sync API exists; nothing here uploads or
//! writes back to the platform.
//!
//! Cache files live under `<cache_dir>/aimachip/cache/` as
//! `products.json` and `firmware-<id>.json`, each a
//! `{fetched_at, expires_at, payload}` JSON document. A fresh entry is
//! served without a re-fetch (and without a token); an expired or forced
//! request fetches again and replaces the entry. Upstream failures are
//! mapped to structured [`AimachipError`] values, never panics.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::ToolsError;

/// Platform base URL used when `TEKVRA_AIMACHIP_BASE_URL` is unset.
pub const DEFAULT_PLATFORM_BASE_URL: &str = "https://agent.aimachip.com";

/// Environment variable holding an explicitly configured API key, used
/// when the webview yields no token.
pub const API_KEY_ENV_VAR: &str = "TEKVRA_AIMACHIP_API_KEY";

/// Environment variable overriding the platform base URL.
pub const BASE_URL_ENV_VAR: &str = "TEKVRA_AIMACHIP_BASE_URL";

/// Environment variable overriding the proxy cache directory.
pub const CACHE_DIR_ENV_VAR: &str = "TEKVRA_AIMACHIP_CACHE_DIR";

/// Default freshness window for a cached payload.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(300);

/// Per-request timeout for platform calls.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Structured proxy error. Every variant serializes with a stable `kind`,
/// matching the `firmware_*` tool error documents.
#[derive(Debug, Clone, PartialEq, Error, Serialize)]
pub enum AimachipError {
    /// No token source yielded a usable token.
    #[error("no Aimachip token available: sign in in the Aimachip window or set {API_KEY_ENV_VAR}")]
    NoToken,
    /// The platform rejected the token (HTTP 401).
    #[error("Aimachip token rejected (401): sign in again in the Aimachip window")]
    AuthRequired,
    /// The platform answered a non-success status.
    #[error("Aimachip platform returned HTTP {status} for {path}")]
    Upstream {
        /// HTTP status code.
        status: u16,
        /// Request path, without the base URL or any token.
        path: String,
    },
    /// Transport failure reaching the platform.
    #[error("Aimachip platform request failed: {message}")]
    Network {
        /// Diagnostic without token material.
        message: String,
    },
    /// The platform answered with a body that is not JSON.
    #[error("Aimachip platform returned a non-JSON response for {path}")]
    InvalidResponse {
        /// Request path.
        path: String,
    },
    /// Cache read or write failed.
    #[error("Aimachip cache error on `{path}`: {message}")]
    CacheIo {
        /// Cache file path.
        path: PathBuf,
        /// Diagnostic.
        message: String,
    },
    /// Proxy is not configured in this execution context.
    #[error("Aimachip proxy is not configured")]
    ProxyUnavailable,
    /// Request shape is invalid (e.g. empty product id).
    #[error("invalid Aimachip input: {message}")]
    InvalidInput {
        /// Diagnostic message.
        message: String,
    },
}

impl AimachipError {
    /// Stable `kind` string for the JSON error document.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::NoToken => "no_token",
            Self::AuthRequired => "auth_required",
            Self::Upstream { .. } => "upstream_error",
            Self::Network { .. } => "network",
            Self::InvalidResponse { .. } => "invalid_response",
            Self::CacheIo { .. } => "cache_io",
            Self::ProxyUnavailable => "proxy_unavailable",
            Self::InvalidInput { .. } => "invalid_input",
        }
    }

    /// JSON document the registry returns for this error.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut error = json!({ "kind": self.kind(), "message": self.to_string() });
        match self {
            Self::Upstream { status, path } => {
                error["status"] = json!(status);
                error["path"] = Value::from(path.as_str());
            }
            Self::InvalidResponse { path } => {
                error["path"] = Value::from(path.as_str());
            }
            Self::CacheIo { path, .. } => {
                error["path"] = Value::from(path.to_string_lossy().into_owned());
            }
            _ => {}
        }
        json!({ "status": "error", "error": error })
    }
}

/// A platform token. `Debug` is redacted and the value is never serialized;
/// only the client header path reads it.
pub struct Token(String);

impl Token {
    /// Parses a raw token value: trimmed, non-empty.
    ///
    /// # Errors
    /// [`AimachipError::NoToken`] when the value is empty after trimming.
    pub fn parse(raw: &str) -> Result<Self, AimachipError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AimachipError::NoToken);
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// The token value, for the `x-auth-token` header only.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token([redacted])")
    }
}

/// One token source (webview evaluation or configured key). Returns the
/// raw value, or `None` when this source has no token; empty values are
/// treated as absent by the resolver.
pub trait TokenSource: Send + Sync {
    /// The raw token value from this source, when available.
    fn token(&self) -> Option<String>;
}

/// A token held in memory (tests, and hosts that already read one).
#[derive(Debug)]
pub struct StaticTokenSource(pub Option<String>);

impl TokenSource for StaticTokenSource {
    fn token(&self) -> Option<String> {
        self.0.clone()
    }
}

/// A token read from an environment variable at resolve time.
#[derive(Debug)]
pub struct EnvTokenSource {
    /// Environment variable name.
    pub var: &'static str,
}

impl TokenSource for EnvTokenSource {
    fn token(&self) -> Option<String> {
        std::env::var(self.var).ok()
    }
}

/// Resolves a token with a fixed fallback order: the webview source
/// first, then the configured key. Neither source yields a token, and
/// the distinct [`AimachipError::NoToken`] state results.
pub struct TokenResolver {
    webview: Option<Arc<dyn TokenSource>>,
    configured: Option<Arc<dyn TokenSource>>,
}

impl TokenResolver {
    /// Builds a resolver from optional webview and configured sources.
    #[must_use]
    pub fn new(
        webview: Option<Arc<dyn TokenSource>>,
        configured: Option<Arc<dyn TokenSource>>,
    ) -> Self {
        Self {
            webview,
            configured,
        }
    }

    /// Resolver with only the configured-key source (app-server process:
    /// no webview access). The webview path populates the cache through
    /// the desktop host's `aimachip_sync` command instead.
    #[must_use]
    pub fn configured_only() -> Self {
        Self {
            webview: None,
            configured: Some(Arc::new(EnvTokenSource {
                var: API_KEY_ENV_VAR,
            })),
        }
    }

    /// Resolves the first usable token in fallback order.
    ///
    /// # Errors
    /// [`AimachipError::NoToken`] when no source yields a non-empty token.
    pub fn resolve(&self) -> Result<Token, AimachipError> {
        for source in [&self.webview, &self.configured] {
            if let Some(source) = source
                && let Some(raw) = source.token()
                && let Ok(token) = Token::parse(&raw)
            {
                return Ok(token);
            }
        }
        Err(AimachipError::NoToken)
    }
}

/// Fetches platform payloads with an `x-auth-token` header.
#[async_trait]
pub trait PlatformClient: Send + Sync {
    /// `GET /api/products`.
    ///
    /// # Errors
    /// [`AimachipError`] mapped from transport, status, or body failures.
    async fn products(&self, token: &Token) -> Result<Value, AimachipError>;

    /// `GET /api/products/{id}/sf-artifacts`.
    ///
    /// # Errors
    /// [`AimachipError`] mapped from transport, status, or body failures.
    async fn firmware_metadata(
        &self,
        token: &Token,
        product_id: &str,
    ) -> Result<Value, AimachipError>;
}

/// `reqwest`-backed platform client. Sends only `x-auth-token`; the token
/// is never logged.
pub struct ReqwestPlatformClient {
    base_url: String,
    http: reqwest::Client,
}

impl ReqwestPlatformClient {
    /// Builds a client for `base_url` (trailing slash trimmed).
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }

    /// Client using `TEKVRA_AIMACHIP_BASE_URL` or the default base URL.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(
            &std::env::var(BASE_URL_ENV_VAR)
                .unwrap_or_else(|_| DEFAULT_PLATFORM_BASE_URL.to_owned()),
        )
    }

    async fn get(&self, path: &str, token: &Token) -> Result<Value, AimachipError> {
        let response = self
            .http
            .get(format!("{}{path}", self.base_url))
            .header("x-auth-token", token.as_str())
            .send()
            .await
            .map_err(|e| AimachipError::Network {
                message: format!("GET {path}: {e}"),
            })?;
        let status = response.status();
        if status.as_u16() == 401 {
            return Err(AimachipError::AuthRequired);
        }
        if !status.is_success() {
            return Err(AimachipError::Upstream {
                status: status.as_u16(),
                path: path.to_owned(),
            });
        }
        response
            .json::<Value>()
            .await
            .map_err(|_| AimachipError::InvalidResponse {
                path: path.to_owned(),
            })
    }
}

#[async_trait]
impl PlatformClient for ReqwestPlatformClient {
    async fn products(&self, token: &Token) -> Result<Value, AimachipError> {
        self.get("/api/products", token).await
    }

    async fn firmware_metadata(
        &self,
        token: &Token,
        product_id: &str,
    ) -> Result<Value, AimachipError> {
        let path = format!(
            "/api/products/{}/sf-artifacts",
            encode_path_segment(product_id)
        );
        self.get(&path, token).await
    }
}

/// Percent-encodes one path segment, keeping RFC 3986 unreserved bytes.
fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// One cache file document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEntry {
    /// Unix seconds when the payload was fetched.
    fetched_at: u64,
    /// Unix seconds after which the entry is stale.
    expires_at: u64,
    /// Raw platform payload.
    payload: Value,
}

/// TTL file cache under `<dir>/aimachip/cache/`.
pub struct FileCache {
    dir: PathBuf,
    ttl: Duration,
}

impl FileCache {
    /// Cache rooted at `dir` (the app data dir) with the given TTL.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, ttl: Duration) -> Self {
        Self {
            dir: dir.into(),
            ttl,
        }
    }

    /// Cache rooted at `dir` with [`DEFAULT_CACHE_TTL`].
    #[must_use]
    pub fn with_default_ttl(dir: impl Into<PathBuf>) -> Self {
        Self::new(dir, DEFAULT_CACHE_TTL)
    }

    /// Cache root for an app data dir: `<app_data_dir>/aimachip/cache`.
    #[must_use]
    pub fn cache_root(app_data_dir: &Path) -> PathBuf {
        app_data_dir.join("aimachip").join("cache")
    }

    fn cache_dir(&self) -> PathBuf {
        Self::cache_root(&self.dir)
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.cache_dir().join(format!("{key}.json"))
    }

    /// Validates a product id for use as a cache key.
    ///
    /// # Errors
    /// [`AimachipError::InvalidInput`] for empty ids or ids containing
    /// separators or dot segments.
    pub fn validate_product_id(product_id: &str) -> Result<(), AimachipError> {
        if product_id.is_empty()
            || product_id.contains(['/', '\\', '\0'])
            || product_id == "."
            || product_id == ".."
        {
            return Err(AimachipError::InvalidInput {
                message: format!("invalid product id `{product_id}`"),
            });
        }
        Ok(())
    }

    /// Reads a fresh entry for `key`; expired or unreadable entries are
    /// misses (`None`). Corrupt files are misses, never errors, so a
    /// damaged cache simply re-fetches.
    #[must_use]
    pub fn read_fresh(&self, key: &str) -> Option<CacheEntry> {
        let text = std::fs::read_to_string(self.path_for(key)).ok()?;
        let entry: CacheEntry = serde_json::from_str(&text).ok()?;
        (entry.expires_at > now_unix()).then_some(entry)
    }

    /// Writes `payload` under `key`, replacing any previous entry.
    ///
    /// # Errors
    /// [`AimachipError::CacheIo`] when the file cannot be written.
    pub fn write(&self, key: &str, payload: &Value) -> Result<u64, AimachipError> {
        let fetched_at = now_unix();
        let entry = CacheEntry {
            fetched_at,
            expires_at: fetched_at + self.ttl.as_secs(),
            payload: payload.clone(),
        };
        let path = self.path_for(key);
        let dir = self.cache_dir();
        std::fs::create_dir_all(&dir).map_err(|e| AimachipError::CacheIo {
            path: dir.clone(),
            message: e.to_string(),
        })?;
        let tmp = dir.join(format!(".{key}.tmp"));
        std::fs::write(
            &tmp,
            serde_json::to_string(&entry).expect("cache entry serializes"),
        )
        .map_err(|e| AimachipError::CacheIo {
            path: tmp.clone(),
            message: e.to_string(),
        })?;
        std::fs::rename(&tmp, &path).map_err(|e| AimachipError::CacheIo {
            path,
            message: e.to_string(),
        })?;
        Ok(fetched_at)
    }

    /// Deletes the entry for `key` (no-op when absent).
    pub fn invalidate(&self, key: &str) {
        let _ = std::fs::remove_file(self.path_for(key));
    }
}

/// A proxy result: the payload plus whether it came from the cache.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProxyResult {
    /// Raw platform payload.
    pub payload: Value,
    /// Whether the payload came from a fresh cache entry.
    pub cached: bool,
    /// Unix seconds when the payload was fetched upstream.
    pub fetched_at: u64,
}

/// Read-only proxy: cache-first, fetch-on-miss, structured errors.
pub struct AimachipProxy {
    client: Arc<dyn PlatformClient>,
    cache: FileCache,
    tokens: TokenResolver,
}

impl AimachipProxy {
    /// Builds a proxy over explicit client, cache, and token sources.
    #[must_use]
    pub fn new(client: Arc<dyn PlatformClient>, cache: FileCache, tokens: TokenResolver) -> Self {
        Self {
            client,
            cache,
            tokens,
        }
    }

    /// Production proxy for `cache_dir`: reqwest client from the
    /// environment, configured-key token source only (see
    /// [`TokenResolver::configured_only`]).
    #[must_use]
    pub fn configured(cache_dir: PathBuf) -> Self {
        Self::new(
            Arc::new(ReqwestPlatformClient::from_env()),
            FileCache::with_default_ttl(cache_dir),
            TokenResolver::configured_only(),
        )
    }

    /// Resolves the cache dir: `TEKVRA_AIMACHIP_CACHE_DIR`, else
    /// `<fallback>/aimachip/cache` under the caller's state dir.
    #[must_use]
    pub fn resolve_cache_dir(fallback_state_dir: &Path) -> PathBuf {
        std::env::var(CACHE_DIR_ENV_VAR)
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| FileCache::cache_root(fallback_state_dir))
    }

    /// Products, from a fresh cache entry when possible.
    ///
    /// # Errors
    /// [`AimachipError`] when a fetch is needed and the token, upstream,
    /// or cache fails.
    pub async fn products(&self, force_refresh: bool) -> Result<ProxyResult, AimachipError> {
        if !force_refresh && let Some(entry) = self.cache.read_fresh("products") {
            return Ok(ProxyResult {
                payload: entry.payload,
                cached: true,
                fetched_at: entry.fetched_at,
            });
        }
        let token = self.tokens.resolve()?;
        let payload = self.client.products(&token).await?;
        let fetched_at = self.cache.write("products", &payload)?;
        Ok(ProxyResult {
            payload,
            cached: false,
            fetched_at,
        })
    }

    /// Firmware metadata for one product, from a fresh cache entry when
    /// possible.
    ///
    /// # Errors
    /// [`AimachipError::InvalidInput`] for a bad product id, or the fetch
    /// failure kinds from [`AimachipProxy::products`].
    pub async fn firmware_metadata(
        &self,
        product_id: &str,
        force_refresh: bool,
    ) -> Result<ProxyResult, AimachipError> {
        FileCache::validate_product_id(product_id)?;
        let key = format!("firmware-{product_id}");
        if !force_refresh && let Some(entry) = self.cache.read_fresh(&key) {
            return Ok(ProxyResult {
                payload: entry.payload,
                cached: true,
                fetched_at: entry.fetched_at,
            });
        }
        let token = self.tokens.resolve()?;
        let payload = self.client.firmware_metadata(&token, product_id).await?;
        let fetched_at = self.cache.write(&key, &payload)?;
        Ok(ProxyResult {
            payload,
            cached: false,
            fetched_at,
        })
    }

    /// Drops the cached products entry.
    pub fn invalidate_products(&self) {
        self.cache.invalidate("products");
    }

    /// Drops the cached firmware entry for one product.
    pub fn invalidate_firmware(&self, product_id: &str) {
        if FileCache::validate_product_id(product_id).is_ok() {
            self.cache.invalidate(&format!("firmware-{product_id}"));
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl From<AimachipError> for ToolsError {
    fn from(err: AimachipError) -> Self {
        Self::invalid(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;

    fn static_source(value: Option<&str>) -> Arc<dyn TokenSource> {
        Arc::new(StaticTokenSource(value.map(str::to_string)))
    }

    #[test]
    fn token_parse_trims_and_rejects_empty() {
        assert_eq!(Token::parse("  tok  ").expect("token").as_str(), "tok");
        assert_eq!(
            Token::parse("   ").expect_err("blank token"),
            AimachipError::NoToken
        );
        assert_eq!(
            Token::parse("").expect_err("empty token"),
            AimachipError::NoToken
        );
    }

    #[test]
    fn token_debug_is_redacted() {
        let token = Token::parse("secret-value").expect("token");
        assert_eq!(format!("{token:?}"), "Token([redacted])");
    }

    #[test]
    fn resolver_prefers_webview_over_configured() {
        let resolver = TokenResolver::new(
            Some(static_source(Some("webview-token"))),
            Some(static_source(Some("configured-token"))),
        );
        assert_eq!(resolver.resolve().expect("token").as_str(), "webview-token");
    }

    #[test]
    fn resolver_falls_back_to_configured_when_webview_missing() {
        let resolver = TokenResolver::new(
            Some(static_source(None)),
            Some(static_source(Some("configured-token"))),
        );
        assert_eq!(
            resolver.resolve().expect("token").as_str(),
            "configured-token"
        );
    }

    #[test]
    fn resolver_skips_empty_webview_token() {
        let resolver = TokenResolver::new(
            Some(static_source(Some("  "))),
            Some(static_source(Some("configured-token"))),
        );
        assert_eq!(
            resolver.resolve().expect("token").as_str(),
            "configured-token"
        );
    }

    #[test]
    fn resolver_reports_no_token_when_neither_source_yields_one() {
        let resolver = TokenResolver::new(Some(static_source(None)), None);
        let err = resolver.resolve().expect_err("no token");
        assert_eq!(err, AimachipError::NoToken);
        assert_eq!(err.kind(), "no_token");
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn error_json_is_structured_and_token_free() {
        let err = AimachipError::Upstream {
            status: 503,
            path: "/api/products".to_owned(),
        };
        let doc = err.to_json();
        assert_eq!(doc["status"], "error");
        assert_eq!(doc["error"]["kind"], "upstream_error");
        assert_eq!(doc["error"]["status"], 503);
    }

    #[test]
    fn cache_round_trip_and_expiry() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let cache = FileCache::new(dir.path(), Duration::from_secs(60));
        let payload = json!([{ "id": 1, "name": "thermometer" }]);
        let fetched = cache.write("products", &payload).expect("write");
        let entry = cache.read_fresh("products").expect("fresh entry");
        assert_eq!(entry.payload, payload);
        assert_eq!(entry.fetched_at, fetched);
        // Zero TTL entries are immediately stale.
        let stale = FileCache::new(dir.path(), Duration::ZERO);
        stale.write("products", &payload).expect("write stale");
        assert!(stale.read_fresh("products").is_none());
        // Corrupt files are misses, not errors.
        let path = dir.path().join("aimachip/cache/products.json");
        std::fs::write(&path, b"{not json").expect("corrupt");
        assert!(cache.read_fresh("products").is_none());
    }

    #[test]
    fn cache_invalidate_removes_entry() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let cache = FileCache::with_default_ttl(dir.path());
        cache.write("products", &json!([])).expect("write");
        cache.invalidate("products");
        assert!(cache.read_fresh("products").is_none());
        // Invalidating an absent key is a no-op.
        cache.invalidate("products");
    }

    #[test]
    fn validate_product_id_rejects_separators_and_dots() {
        assert!(FileCache::validate_product_id("92").is_ok());
        assert!(FileCache::validate_product_id("").is_err());
        assert!(FileCache::validate_product_id("../x").is_err());
        assert!(FileCache::validate_product_id("a/b").is_err());
    }

    #[test]
    fn encode_path_segment_keeps_unreserved() {
        assert_eq!(encode_path_segment("92"), "92");
        assert_eq!(encode_path_segment("a b"), "a%20b");
    }

    /// Counting fake client: records calls, returns canned payloads.
    struct FakeClient {
        calls: Mutex<Vec<String>>,
        products_payload: Value,
    }

    #[async_trait]
    impl PlatformClient for FakeClient {
        async fn products(&self, token: &Token) -> Result<Value, AimachipError> {
            self.calls
                .lock()
                .expect("lock")
                .push(format!("products:{}", token.as_str()));
            Ok(self.products_payload.clone())
        }

        async fn firmware_metadata(
            &self,
            token: &Token,
            product_id: &str,
        ) -> Result<Value, AimachipError> {
            self.calls
                .lock()
                .expect("lock")
                .push(format!("firmware:{product_id}:{}", token.as_str()));
            Ok(json!([{ "id": product_id, "file": "firmware.bin" }]))
        }
    }

    fn fake_proxy(dir: &Path) -> (AimachipProxy, Arc<FakeClient>) {
        let client = Arc::new(FakeClient {
            calls: Mutex::new(Vec::new()),
            products_payload: json!([{ "id": 92, "name": "thermometer" }]),
        });
        let proxy = AimachipProxy::new(
            client.clone(),
            FileCache::with_default_ttl(dir),
            TokenResolver::new(
                Some(static_source(Some("webview-token"))),
                Some(static_source(Some("configured-token"))),
            ),
        );
        (proxy, client)
    }

    #[tokio::test]
    async fn proxy_fetches_then_serves_cache_hit_without_refetch() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (proxy, client) = fake_proxy(dir.path());
        let first = proxy.products(false).await.expect("first fetch");
        assert!(!first.cached);
        assert_eq!(first.payload, json!([{ "id": 92, "name": "thermometer" }]));
        let second = proxy.products(false).await.expect("cache hit");
        assert!(second.cached);
        assert_eq!(second.fetched_at, first.fetched_at);
        assert_eq!(client.calls.lock().expect("lock").len(), 1);
        assert_eq!(
            client.calls.lock().expect("lock")[0],
            "products:webview-token"
        );
    }

    #[tokio::test]
    async fn proxy_force_refresh_bypasses_cache() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (proxy, client) = fake_proxy(dir.path());
        proxy.products(false).await.expect("first");
        let refreshed = proxy.products(true).await.expect("refresh");
        assert!(!refreshed.cached);
        assert_eq!(client.calls.lock().expect("lock").len(), 2);
    }

    #[tokio::test]
    async fn proxy_firmware_caches_per_product() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (proxy, client) = fake_proxy(dir.path());
        let first = proxy.firmware_metadata("92", false).await.expect("fetch");
        assert!(!first.cached);
        let second = proxy.firmware_metadata("92", false).await.expect("hit");
        assert!(second.cached);
        proxy
            .firmware_metadata("93", false)
            .await
            .expect("other product");
        assert_eq!(client.calls.lock().expect("lock").len(), 2);
    }

    #[tokio::test]
    async fn proxy_without_token_errors_without_fetching() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let client = Arc::new(FakeClient {
            calls: Mutex::new(Vec::new()),
            products_payload: json!([]),
        });
        let proxy = AimachipProxy::new(
            client.clone(),
            FileCache::with_default_ttl(dir.path()),
            TokenResolver::new(None, None),
        );
        let err = proxy.products(false).await.expect_err("no token");
        assert_eq!(err.kind(), "no_token");
        assert!(client.calls.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn proxy_rejects_bad_product_id_before_fetch() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (proxy, client) = fake_proxy(dir.path());
        let err = proxy
            .firmware_metadata("../etc", false)
            .await
            .expect_err("bad id");
        assert_eq!(err.kind(), "invalid_input");
        assert!(client.calls.lock().expect("lock").is_empty());
    }
}
