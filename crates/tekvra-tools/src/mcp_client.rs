//! Live `stdio` child-process and Streamable HTTP (`application/json` + `text/event-stream`)
//! JSON-RPC 2.0 MCP client gateway (`ConfiguredMcpGateway`).
//!
//! Connects enabled `[mcp_servers.<name>]` entries from trusted `tekvra.toml` configuration and
//! refreshes cached tool catalogs on `notifications/tools/list_changed` while keeping top-level
//! LLM `ToolDefinition`s completely unchanged across turns.
//!
//! Transport invariants:
//! - **Stdio**: one dedicated reader task owns the child stdout and feeds a pending-call
//!   `PendingMap` (oneshot resolution) plus a server→client request channel — concurrent calls
//!   never serialize behind a session lock.
//! - **HTTP**: `text/event-stream` responses are drained incrementally through
//!   [`SseFrameParser`] with a header-phase timeout and a per-chunk idle timeout;
//!   `application/json` responses keep the buffered path.
//! - **Session affinity**: `Mcp-Session-Id` is captured from server responses, echoed on every
//!   subsequent request, and released via `DELETE` on drop (opt-out: `mcp_servers.<name>.session = false`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use tekvra_config::{AgentSettings, McpServerConfig};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::sync::{Mutex, oneshot};
use tokio::time::Instant;

use crate::ToolsError;
use crate::mcp_oauth::{
    AuthorizationUrlSink, LoginOptions, McpAuthStatus, McpOAuthStore, OAuthCredential,
    canonical_server_uri, login, login_command,
};
use crate::pty::build_sanitized_shell_env;
use crate::web_and_code::{
    McpGateway, McpPromptArgument, McpPromptDescriptor, McpResourceDescriptor,
    McpResourceTemplateDescriptor, McpServerHooks, McpToolDescriptor,
};

/// Protocol versions this client can speak, oldest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NegotiatedProtocolVersion {
    /// MCP revision `2024-11-05`.
    V2024_11_05,
    /// MCP revision `2025-03-26`.
    V2025_03_26,
    /// MCP revision `2025-06-18`.
    V2025_06_18,
    /// MCP revision `2025-11-25`.
    V2025_11_25,
    /// MCP revision `2026-07-28` (the modern era: `server/discover`, no `initialize`).
    V2026_07_28,
}

impl NegotiatedProtocolVersion {
    /// Version this client offers in `initialize`.
    pub const LATEST: Self = Self::V2025_11_25;
    /// Every version this client accepts, oldest first.
    pub const SUPPORTED: [Self; 4] = [
        Self::V2024_11_05,
        Self::V2025_03_26,
        Self::V2025_06_18,
        Self::V2025_11_25,
    ];

    /// Parses a `protocolVersion` answer; `None` for a version this client cannot speak.
    ///
    /// `2026-07-28` is deliberately absent: it is never negotiated through `initialize`, it is
    /// detected by the `server/discover` probe ([`ProtocolEra`]).
    #[must_use]
    pub fn parse(answer: &str) -> Option<Self> {
        match answer {
            "2024-11-05" => Some(Self::V2024_11_05),
            "2025-03-26" => Some(Self::V2025_03_26),
            "2025-06-18" => Some(Self::V2025_06_18),
            "2025-11-25" => Some(Self::V2025_11_25),
            _ => None,
        }
    }

    /// Wire representation of this version.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V2024_11_05 => "2024-11-05",
            Self::V2025_03_26 => "2025-03-26",
            Self::V2025_06_18 => "2025-06-18",
            Self::V2025_11_25 => "2025-11-25",
            Self::V2026_07_28 => MODERN_PROTOCOL_VERSION,
        }
    }
}

/// The 2026-07-28 protocol revision this client speaks as a modern client.
pub(crate) const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";

/// Wire protocol family one connection uses, decided once by the connect-time probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProtocolEra {
    /// 2026-07-28: `server/discover` instead of `initialize`, per-request `_meta`, no session.
    Modern,
    /// A 2025-era revision negotiated by `initialize`; `version` is its own answer.
    Legacy { version: String },
}

impl ProtocolEra {
    /// Era every connection starts in: a version this client already knows how to negotiate.
    fn initial() -> Self {
        Self::Legacy {
            version: NegotiatedProtocolVersion::LATEST.as_str().to_string(),
        }
    }
}

/// How long one request may wait for its response.
#[derive(Debug, Clone, Copy)]
enum Deadline {
    /// The per-server `call_timeout` (today's behaviour).
    Call,
    /// A fixed instant, used by the bounded `server/discover` probe.
    At(Instant),
    /// No client-side deadline; the standing listen stream waits forever.
    Standing,
}

/// Error codes the 2026-07-28 revision defines for a rejected request.
const HEADER_MISMATCH: i64 = -32020;
const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
const INVALID_PARAMS: i64 = -32602;

/// Char bound on the server `instructions` kept from `initialize`.
pub const MCP_SERVER_INSTRUCTIONS_MAX_CHARS: usize = 4096;
/// Char bound on `serverInfo.name` / `serverInfo.version` kept from `initialize`.
const MCP_SERVER_INFO_MAX_CHARS: usize = 256;

/// What one server answered to `initialize`, validated against this client's versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHandshake {
    /// Version both sides agreed on.
    pub protocol_version: NegotiatedProtocolVersion,
    /// `serverInfo.name`, cut to 256 chars.
    pub server_name: String,
    /// `serverInfo.version`, cut to 256 chars.
    pub server_version: String,
    /// Optional usage instructions, cut to [`MCP_SERVER_INSTRUCTIONS_MAX_CHARS`].
    pub instructions: Option<String>,
    /// Capabilities the server advertised.
    pub capabilities: ServerCapabilities,
}

impl ServerHandshake {
    /// Validates an `initialize` result and captures everything the handshake told us.
    ///
    /// # Errors
    /// Returns a diagnostic naming the server and the answered version when the server answers
    /// a version this client cannot speak (missing, non-string, or unknown).
    pub fn from_initialize(server_name: &str, init_result: &Value) -> Result<Self, String> {
        let answered = init_result.get("protocolVersion");
        let protocol_version = answered
            .and_then(Value::as_str)
            .and_then(NegotiatedProtocolVersion::parse)
            .ok_or_else(|| {
                let seen = match answered {
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => other.to_string(),
                    None => "null".to_string(),
                };
                format!(
                    "MCP server `{server_name}` answered protocol version `{seen}` to \
                     `initialize`; tekvra offers {} and supports {}, {}, {}, {}",
                    NegotiatedProtocolVersion::LATEST.as_str(),
                    NegotiatedProtocolVersion::SUPPORTED[0].as_str(),
                    NegotiatedProtocolVersion::SUPPORTED[1].as_str(),
                    NegotiatedProtocolVersion::SUPPORTED[2].as_str(),
                    NegotiatedProtocolVersion::SUPPORTED[3].as_str(),
                )
            })?;
        let server_info = init_result.get("serverInfo");
        let info_str = |key: &str| {
            server_info
                .and_then(|info| info.get(key))
                .and_then(Value::as_str)
                .map_or_else(String::new, |value| {
                    truncate_chars(value, MCP_SERVER_INFO_MAX_CHARS)
                })
        };
        Ok(Self {
            protocol_version,
            server_name: info_str("name"),
            server_version: info_str("version"),
            instructions: init_result
                .get("instructions")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(|text| truncate_chars(text, MCP_SERVER_INSTRUCTIONS_MAX_CHARS)),
            capabilities: ServerCapabilities::advertised(init_result),
        })
    }

    /// Builds the handshake-equivalent state from a `server/discover` result (modern era).
    ///
    /// The discover result carries `capabilities` and `serverInfo` but no `protocolVersion`
    /// (the probe already proved it), and its `instructions` are ignored by design.
    pub(crate) fn from_discover(discover_result: &Value) -> Self {
        let server_info = discover_result.get("serverInfo");
        let info_str = |key: &str| {
            server_info
                .and_then(|info| info.get(key))
                .and_then(Value::as_str)
                .map_or_else(String::new, |value| {
                    truncate_chars(value, MCP_SERVER_INFO_MAX_CHARS)
                })
        };
        Self {
            protocol_version: NegotiatedProtocolVersion::V2026_07_28,
            server_name: info_str("name"),
            server_version: info_str("version"),
            instructions: None,
            capabilities: ServerCapabilities::advertised(discover_result),
        }
    }
}

/// Client capabilities advertised in `initialize`, decided by the host at connect time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpClientCapabilities {
    /// Whether this host can ask the user to answer `elicitation/create`.
    pub elicitation: bool,
}

impl McpClientCapabilities {
    /// Hosts with a question UI (TUI, app-server).
    pub const INTERACTIVE: Self = Self { elicitation: true };
    /// Hosts that can never answer an elicitation (`exec`, `acp`, `mcp test`).
    pub const HEADLESS: Self = Self { elicitation: false };
}

/// Version and identity of one connected server, as reported by status surfaces.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInfo {
    /// Configured server name.
    pub server: String,
    /// Negotiated protocol version.
    pub protocol_version: String,
    /// `serverInfo.name` of the server.
    pub server_name: String,
    /// `serverInfo.version` of the server.
    pub server_version: String,
    /// Server-provided usage instructions, already bounded.
    pub instructions: Option<String>,
}

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on the HTTP header phase (request sent → response headers received).
const HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// Per-chunk idle bound while draining an SSE body.
const HTTP_IDLE_CHUNK_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on the connect-time `server/discover` probe (capped by the startup budget).
const DISCOVER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The one method a modern server answers to establish the 2026-07-28 era.
const DISCOVER_METHOD: &str = "server/discover";

/// Requests one multi round-trip `tools/call` / `resources/read` / `prompts/get` may send.
const MAX_MRTR_ROUNDS: usize = 4;
/// Input requests one `input_required` result may carry.
const MAX_INPUT_REQUESTS_PER_ROUND: usize = 16;
/// Byte bound on one `inputRequests` key.
const INPUT_REQUEST_KEY_MAX_BYTES: usize = 128;
/// Byte bound on one opaque `requestState` string.
const REQUEST_STATE_MAX_BYTES: usize = 32 * 1024;
/// Delay before the round that only echoes `requestState` (no new input).
const STATE_ONLY_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Re-open delay after the first listen stream ends.
const LISTEN_BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// Longest re-open delay.
const LISTEN_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A stream that lasted this long resets the re-open backoff.
const LISTEN_STABLE_AFTER: Duration = Duration::from_secs(2);
/// Consecutive quick stream ends after which the listen task gives up.
const LISTEN_MAX_QUICK_ENDS: u32 = 8;
/// Idle bound while reading a listen stream (expiry counts as a normal end).
const LISTEN_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Byte bound on one listen-stream frame.
const LISTEN_FRAME_MAX: usize = 64 * 1024;

/// Re-open and read policy of the `subscriptions/listen` task; tests inject millisecond values.
#[derive(Debug, Clone, Copy)]
struct ListenPolicy {
    /// Delay after the first end.
    backoff_initial: Duration,
    /// Longest re-open delay.
    backoff_max: Duration,
    /// A stream that lasted at least this long resets the backoff.
    stable_after: Duration,
    /// Consecutive quick ends after which the task stops.
    max_quick_ends: u32,
    /// Idle bound while reading the body.
    idle: Duration,
    /// Byte bound on one frame.
    frame_max: usize,
}

impl ListenPolicy {
    const fn production() -> Self {
        Self {
            backoff_initial: LISTEN_BACKOFF_INITIAL,
            backoff_max: LISTEN_BACKOFF_MAX,
            stable_after: LISTEN_STABLE_AFTER,
            max_quick_ends: LISTEN_MAX_QUICK_ENDS,
            idle: LISTEN_IDLE_TIMEOUT,
            frame_max: LISTEN_FRAME_MAX,
        }
    }
}

/// Catalog lists one modern server declared `listChanged` for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ListenFilter {
    tools: bool,
    resources: bool,
    prompts: bool,
}

impl ListenFilter {
    fn from_discover(result: &Value) -> Self {
        let flags = result.get("capabilities");
        let changed = |key: &str| {
            flags
                .and_then(|caps| caps.get(key))
                .and_then(|cap| cap.get("listChanged"))
                .and_then(Value::as_bool)
                == Some(true)
        };
        Self {
            tools: changed("tools"),
            resources: changed("resources"),
            prompts: changed("prompts"),
        }
    }

    const fn any(self) -> bool {
        self.tools || self.resources || self.prompts
    }

    /// The `notifications` filter of the listen request: only the declared flags.
    fn notifications(self) -> Value {
        let mut filter = serde_json::Map::new();
        if self.tools {
            filter.insert("toolsListChanged".to_string(), Value::Bool(true));
        }
        if self.resources {
            filter.insert("resourcesListChanged".to_string(), Value::Bool(true));
        }
        if self.prompts {
            filter.insert("promptsListChanged".to_string(), Value::Bool(true));
        }
        Value::Object(filter)
    }
}

/// Classification of a result's `resultType` (absent and `"complete"` are the same).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResultKind {
    Complete,
    InputRequired,
    Task,
    Unknown(String),
}

/// Reads `resultType` off one result; leaves every other key untouched.
fn classify_result(result: &Value) -> ResultKind {
    match result.get("resultType") {
        None => ResultKind::Complete,
        Some(Value::String(kind)) => match kind.as_str() {
            "complete" => ResultKind::Complete,
            "input_required" => ResultKind::InputRequired,
            "task" => ResultKind::Task,
            _ => ResultKind::Unknown(kind.clone()),
        },
        Some(other) => ResultKind::Unknown(other.to_string()),
    }
}

/// Input responses and echoed state that continue one `input_required` round.
struct FulfilledInputs {
    responses: Option<Value>,
    request_state: Option<Value>,
}

/// The three methods the 2026-07-28 revision allows to answer with `input_required`.
fn is_mrtr_method(method: &str) -> bool {
    matches!(method, "tools/call" | "resources/read" | "prompts/get")
}

/// Methods whose broken response stream may be re-issued once on HTTP.
fn is_idempotent_method(method: &str) -> bool {
    matches!(
        method,
        "tools/list"
            | "resources/list"
            | "resources/templates/list"
            | "prompts/list"
            | "resources/read"
            | "prompts/get"
    )
}

/// Whether a request failed because its HTTP response stream broke before the response frame.
fn is_broken_stream_error(err: &ToolsError) -> bool {
    let ToolsError::CodeSandbox { message } = err else {
        return false;
    };
    message.contains("SSE stream ended without matching JSON-RPC response")
        || message.contains("SSE stream read failed")
}

/// Builds the caller-facing error of one multi round-trip failure.
fn mrtr_error(server_name: &str, method: &str, detail: &str) -> ToolsError {
    ToolsError::CodeSandbox {
        message: format!("MCP `{server_name}` `{method}` {detail}"),
    }
}

/// Page cap for cursor-paginated catalog lists (`nextCursor`).
const MAX_CATALOG_PAGES: usize = 16;
/// Item cap per catalog list.
const MAX_CATALOG_ITEMS: usize = 1000;

/// Summary of startup MCP server discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpStartupReport {
    /// Names of MCP servers that completed handshake and tool discovery.
    pub connected_servers: Vec<String>,
    /// Non-fatal connection warnings: servers that could not be reached, or that connected
    /// with a resource / prompt list that failed.
    pub warnings: Vec<String>,
    /// HTTP servers whose handshake answered `401` without a usable credential.
    pub auth_required_servers: Vec<String>,
}

type PendingMap = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

/// Shared inbound-frame router for one transport: resolves pending calls, marks the catalog
/// dirty on `*/*_list_changed` notifications, forwards `notifications/progress` for in-flight
/// `tools/call`s, and fans out server→client requests.
struct InboundRouter {
    pending: PendingMap,
    server_requests_tx: mpsc::UnboundedSender<Value>,
    catalog_dirty: Arc<AtomicBool>,
    /// Progress token → tool name of each in-flight `tools/call`.
    tracked_calls: TrackedCalls,
    progress_tx: mpsc::UnboundedSender<ProgressMessage>,
    /// Set when the stdio reader observed EOF, so the connect probe can fail instead of
    /// falling back to a handshake that can never be answered.
    closed: Arc<AtomicBool>,
    /// Connection era: a modern connection never fans out inline server→client requests.
    era: Arc<RwLock<ProtocolEra>>,
    /// Active `subscriptions/listen` id: the acknowledged id once seen, else the request's id.
    subscription: Arc<std::sync::Mutex<Option<String>>>,
}

impl InboundRouter {
    fn route(&self, msg: &Value) {
        if is_subscription_acknowledged_notification(msg) {
            if let Some(id) = subscription_acknowledged_id(msg) {
                *self
                    .subscription
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
            }
            return;
        }
        if is_catalog_changed_notification(msg) {
            // On a modern connection a list-changed frame belongs to this subscription only
            // when it carries no subscription id or the active one.
            if matches!(
                *self
                    .era
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                ProtocolEra::Modern
            ) && let Some(id) = list_changed_subscription_id(msg)
                && self.active_subscription().as_deref() != Some(id)
            {
                return;
            }
            self.catalog_dirty.store(true, Ordering::Release);
            return;
        }
        if is_progress_notification(msg) {
            // Progress is a notification: never answered, never treated as a server request.
            // Frames whose token is unknown (late, string, or not ours) are dropped.
            if let Some(update) = parse_progress_notification(msg)
                && let Some(tool) = self.tool_for_token(update.token)
            {
                let _ = self
                    .progress_tx
                    .send(ProgressMessage::Update(ProgressUpdate {
                        tool,
                        progress: update.progress,
                        total: update.total,
                        message: update.message,
                    }));
            }
            return;
        }
        let has_method = msg.get("method").is_some();
        let is_response = msg.get("result").is_some() || msg.get("error").is_some();
        if has_method && !is_response {
            // JSON-RPC forbids answering a notification (no `id`): only requests are fanned
            // out. Anything else the server sends (`notifications/message`, unknown
            // notifications) is dropped without a reply.
            if msg.get("id").is_none_or(Value::is_null) {
                return;
            }
            // 2026-07-28 replaced inline server→client requests with multi round-trip
            // requests; such a frame is dropped (never answered, hooks never invoked).
            if matches!(
                *self
                    .era
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                ProtocolEra::Modern
            ) {
                return;
            }
            // Server→client request (sampling / elicitation / ping): fan out to the handler
            // task regardless of id type (string ids are legal).
            let _ = self.server_requests_tx.send(msg.clone());
        } else if is_response && !has_method {
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                self.resolve(id, msg);
            } else {
                eprintln!(
                    "tekvra-mcp: dropping unmatched non-numeric JSON-RPC response id={}",
                    msg.get("id").map(|v| v.to_string()).unwrap_or_default()
                );
            }
        }
    }

    /// Resolves `id` with `msg` if a caller is parked on it; `false` for late/unknown ids.
    fn resolve(&self, id: u64, msg: &Value) -> bool {
        let tx = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(&id)
        };
        match tx {
            Some(tx) => {
                let _ = tx.send(msg.clone());
                true
            }
            None => {
                eprintln!("tekvra-mcp: dropping unmatched JSON-RPC response id={id}");
                false
            }
        }
    }

    /// Whether the stdio reader observed EOF (the server process ended its stdout).
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Records the id of the listen request about to be sent; an acknowledgement overrides it.
    fn set_subscription(&self, id: String) {
        *self
            .subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
    }

    fn active_subscription(&self) -> Option<String> {
        self.subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Fails every parked call (reader EOF / transport teardown) so callers never hang.
    fn fail_all_pending(&self, reason: &str) {
        self.closed.store(true, Ordering::Release);
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, tx) in guard.drain() {
            let _ = tx.send(json!({
                "error": { "code": -32000_i64, "message": reason }
            }));
        }
        drop(guard);
        self.tracked_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Registers `tool` as the in-flight call identified by progress token `token`; the
    /// returned guard forgets the token when dropped, on every exit path of the call.
    fn track_call(self: &Arc<Self>, token: u64, tool: &str) -> TrackedCall {
        self.tracked_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token, tool.to_string());
        TrackedCall {
            router: Arc::clone(self),
            token,
        }
    }

    fn forget_call(&self, token: u64) {
        self.tracked_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&token);
    }

    fn tool_for_token(&self, token: u64) -> Option<String> {
        self.tracked_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&token)
            .cloned()
    }

    /// Delivers any coalesced progress held for `tool` before returning, so a call's final
    /// value is on the hook by the time `call_tool` returns.
    async fn flush_progress(&self, tool: &str) {
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .progress_tx
            .send(ProgressMessage::Flush {
                tool: tool.to_string(),
                done: done_tx,
            })
            .is_err()
        {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), done_rx).await;
    }
}

/// Progress token → tool name of each in-flight `tools/call`. Tokens are JSON-RPC ids skipped
/// when the call's own id was allocated, so they never collide with a response id.
type TrackedCalls = Arc<std::sync::Mutex<HashMap<u64, String>>>;

/// RAII registration of one in-flight `tools/call` progress token (see `InboundRouter::track_call`).
struct TrackedCall {
    router: Arc<InboundRouter>,
    token: u64,
}

impl Drop for TrackedCall {
    fn drop(&mut self) {
        self.router.forget_call(self.token);
    }
}

/// One progress update, already correlated to an in-flight call's tool name.
struct ProgressUpdate {
    tool: String,
    progress: f64,
    total: Option<f64>,
    message: Option<String>,
}

/// Everything the progress forwarder receives: an update to coalesce, or a request to deliver
/// the latest held value for one tool immediately (the call-completion flush).
enum ProgressMessage {
    Update(ProgressUpdate),
    Flush {
        tool: String,
        done: oneshot::Sender<()>,
    },
}

/// One `notifications/progress` frame as sent by the server.
struct ParsedProgress {
    token: u64,
    progress: f64,
    total: Option<f64>,
    message: Option<String>,
}

/// Minimum interval between two hook deliveries for the same in-flight call.
const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(100);

fn is_progress_notification(msg: &Value) -> bool {
    matches!(
        msg.get("method").and_then(Value::as_str),
        Some("notifications/progress" | "progress")
    )
}

/// Parses a `notifications/progress` frame; `None` when the token is not a number we issued or
/// `progress` is missing/not a number.
fn parse_progress_notification(msg: &Value) -> Option<ParsedProgress> {
    let params = msg.get("params")?;
    Some(ParsedProgress {
        token: params.get("progressToken").and_then(Value::as_u64)?,
        progress: params.get("progress").and_then(Value::as_f64)?,
        total: params.get("total").and_then(Value::as_f64),
        message: params
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Per-transport forwarder for one server: coalesces progress updates to at most one hook
/// delivery per call per [`PROGRESS_MIN_INTERVAL`] while always delivering the latest value.
async fn forward_progress(
    mut rx: mpsc::UnboundedReceiver<ProgressMessage>,
    server_name: String,
    hooks: SharedMcpHooks,
) {
    let mut held: HashMap<String, ProgressUpdate> = HashMap::new();
    let mut last_sent: HashMap<String, Instant> = HashMap::new();
    let mut flush_at: Option<Instant> = None;
    loop {
        tokio::select! {
            message = rx.recv() => {
                let Some(message) = message else { break };
                match message {
                    ProgressMessage::Update(update) => {
                        let now = Instant::now();
                        if due(now, last_sent.get(&update.tool)) {
                            deliver_progress(&server_name, &hooks, &update);
                            last_sent.insert(update.tool.clone(), now);
                        } else {
                            held.insert(update.tool.clone(), update);
                            flush_at = next_flush(&held, &last_sent);
                        }
                    }
                    ProgressMessage::Flush { tool, done } => {
                        if let Some(update) = held.remove(&tool) {
                            deliver_progress(&server_name, &hooks, &update);
                            last_sent.insert(tool, Instant::now());
                        }
                        flush_at = next_flush(&held, &last_sent);
                        let _ = done.send(());
                    }
                }
            }
            _ = tokio::time::sleep_until(flush_at.unwrap_or_else(Instant::now)), if flush_at.is_some() => {
                let now = Instant::now();
                let ready: Vec<String> = held
                    .keys()
                    .filter(|tool| due(now, last_sent.get(*tool)))
                    .cloned()
                    .collect();
                for tool in ready {
                    if let Some(update) = held.remove(&tool) {
                        deliver_progress(&server_name, &hooks, &update);
                        last_sent.insert(tool, now);
                    }
                }
                flush_at = next_flush(&held, &last_sent);
            }
        }
    }
}

/// Whether a call last delivered at `last` (if ever) may be delivered again at `now`.
fn due(now: Instant, last: Option<&Instant>) -> bool {
    last.is_none_or(|last| now.duration_since(*last) >= PROGRESS_MIN_INTERVAL)
}

/// Earliest instant at which some held update becomes deliverable.
fn next_flush(
    held: &HashMap<String, ProgressUpdate>,
    last_sent: &HashMap<String, Instant>,
) -> Option<Instant> {
    held.keys()
        .filter_map(|tool| last_sent.get(tool))
        .map(|last| *last + PROGRESS_MIN_INTERVAL)
        .min()
}

fn deliver_progress(server_name: &str, hooks: &SharedMcpHooks, update: &ProgressUpdate) {
    let hooks = snapshot_hooks(hooks);
    if let Some(hook) = hooks.as_ref().and_then(|hooks| hooks.progress.as_deref()) {
        hook.on_progress(
            server_name,
            &update.tool,
            update.progress,
            update.total,
            update.message.as_deref(),
        );
    }
}

struct StdioSession {
    _child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    _reader: tokio::task::JoinHandle<()>,
}

/// Streamable-HTTP session-affinity state: captured `Mcp-Session-Id`, echoed per request,
/// released with a best-effort `DELETE` on drop.
struct HttpSessionState {
    enabled: bool,
    /// Set once the connection is known to be 2026-07-28: no capture, no `DELETE`.
    modern: AtomicBool,
    id: std::sync::Mutex<Option<String>>,
    /// Version negotiated at handshake; sent on the release `DELETE`.
    protocol_version: std::sync::Mutex<Option<NegotiatedProtocolVersion>>,
    url: String,
    client: reqwest::Client,
}

impl HttpSessionState {
    fn current(&self) -> Option<String> {
        self.id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Marks the connection as modern: session affinity and the release `DELETE` do not exist.
    fn set_modern(&self) {
        self.modern.store(true, Ordering::Release);
    }

    fn is_modern(&self) -> bool {
        self.modern.load(Ordering::Acquire)
    }

    fn set_protocol_version(&self, version: NegotiatedProtocolVersion) {
        *self
            .protocol_version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(version);
    }

    fn protocol_version(&self) -> Option<NegotiatedProtocolVersion> {
        *self
            .protocol_version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn capture(&self, value: Option<&str>) {
        if !self.enabled || self.is_modern() {
            return;
        }
        let Some(sid) = value.filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let mut guard = self
            .id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(sid.to_string());
        }
    }
}

impl Drop for HttpSessionState {
    fn drop(&mut self) {
        if self.is_modern() {
            return;
        }
        let Some(sid) = self
            .id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        // `Drop` is sync: spawn the best-effort DELETE when a runtime is available.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        let url = self.url.clone();
        let version = self.protocol_version();
        handle.spawn(async move {
            let mut req = client.delete(&url).header("Mcp-Session-Id", sid);
            if let Some(version) = version {
                req = req.header("MCP-Protocol-Version", version.as_str());
            }
            let _ = req.send().await;
        });
    }
}

/// Authorization attached to every HTTP MCP request.
#[derive(Clone)]
enum HttpCredential {
    /// Anonymous requests.
    None,
    /// Static token resolved from `bearer_token_env_var`.
    Bearer(String),
    /// OAuth token store entry (refreshed before expiry and after a `401`).
    OAuth(Arc<OAuthCredential>),
}

impl HttpCredential {
    fn is_bearer(&self) -> bool {
        matches!(self, Self::Bearer(_))
    }

    /// Token for the next request; an OAuth credential refreshes first when expiring, and an
    /// anonymous credential yields `None`.
    async fn bearer(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Bearer(token) => Some(token.clone()),
            Self::OAuth(credential) => credential.bearer().await,
        }
    }
}

/// One Streamable-HTTP JSON-RPC POST with the session header and the current bearer token.
///
/// `protocol_version` is the negotiated legacy version for every frame after `initialize`; the
/// `initialize` request itself passes `None` (no version exists yet). On the modern era this
/// client sends the fixed 2026-07-28 headers instead and never a session id.
#[allow(clippy::too_many_arguments)] // one-shot internal builder; each header source is distinct
fn build_http_post(
    client: &reqwest::Client,
    url: &str,
    payload: &Value,
    protocol_version: Option<&str>,
    session_id: Option<String>,
    bearer: Option<&str>,
    era: &ProtocolEra,
    method: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut req = client
        .post(url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(payload);
    if matches!(era, ProtocolEra::Modern) {
        req = req.header("MCP-Protocol-Version", MODERN_PROTOCOL_VERSION);
        if let Some(method) = method {
            req = req.header("Mcp-Method", method);
            if let Some(name) = method_name_header(payload, method) {
                req = req.header("Mcp-Name", encode_header_value(&name));
            }
        }
    } else {
        if let Some(version) = protocol_version {
            req = req.header("MCP-Protocol-Version", version);
        }
        if let Some(sid) = session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
    }
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    req
}

/// `Mcp-Name` for the three methods whose parameters identify a target; `None` for every other
/// method (the spec's header table lists exactly these).
fn method_name_header(payload: &Value, method: &str) -> Option<String> {
    let key = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return None,
    };
    payload
        .get("params")
        .and_then(|params| params.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Encodes one header value per the 2026-07-28 rule: raw when every byte is header-safe
/// (`0x20`, `0x09`, `0x21`–`0x7E`) with no leading/trailing whitespace and no reserved
/// `=?base64?` prefix; otherwise the `=?base64?<STANDARD base64>?=` sentinel.
fn encode_header_value(value: &str) -> String {
    let safe = !value.is_empty()
        && !value.starts_with("=?base64?")
        && !value.starts_with([' ', '\t'])
        && !value.ends_with([' ', '\t'])
        && value
            .bytes()
            .all(|byte| byte == 0x20 || byte == 0x09 || (0x21..=0x7E).contains(&byte));
    if safe {
        return value.to_string();
    }
    use base64::Engine as _;
    format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
    )
}

/// Sends one HTTP MCP request under the header-phase deadline.
async fn send_http(
    deadline: Duration,
    request: reqwest::RequestBuilder,
    server_name: &str,
    method: &str,
) -> Result<reqwest::Response, ToolsError> {
    tokio::time::timeout(deadline, request.send())
        .await
        .map_err(|_| ToolsError::CodeSandbox {
            message: format!("HTTP MCP `{server_name}` `{method}` header phase timed out"),
        })?
        .map_err(|e| ToolsError::CodeSandbox {
            message: format!("HTTP MCP `{server_name}` request `{method}` failed: {e}"),
        })
}

/// Handle of the spawned `subscriptions/listen` task, aborted when the transport drops.
type ListenHandle = Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;

enum McpClientTransport {
    Stdio {
        session: Box<StdioSession>,
        router: Arc<InboundRouter>,
        catalog_dirty: Arc<AtomicBool>,
        /// Catalog filled at handshake and replaced on refresh.
        catalog: Arc<std::sync::Mutex<ServerCatalog>>,
        next_id: Arc<AtomicU64>,
        call_timeout: Duration,
        /// Wire family decided once by the connect probe.
        era: Arc<RwLock<ProtocolEra>>,
        /// Hooks attached after connect, read per request and by the server-request handler.
        hooks: SharedMcpHooks,
        /// `[experimental] mcp_sampling` and per-server `sampling`, as gated at connect.
        sampling_allowed: bool,
        /// The one listen task, aborted on drop.
        listen: ListenHandle,
    },
    Http {
        client: reqwest::Client,
        url: String,
        credential: HttpCredential,
        router: Arc<InboundRouter>,
        catalog_dirty: Arc<AtomicBool>,
        catalog: Arc<std::sync::Mutex<ServerCatalog>>,
        next_id: Arc<AtomicU64>,
        call_timeout: Duration,
        /// Per-server overrides of [`HTTP_HEADER_TIMEOUT`].
        header_timeout: Duration,
        /// Per-server overrides of [`HTTP_IDLE_CHUNK_TIMEOUT`].
        idle_timeout: Duration,
        session: Arc<HttpSessionState>,
        /// Wire family decided once by the connect probe.
        era: Arc<RwLock<ProtocolEra>>,
        /// Hooks attached after connect, read per request and by the server-request handler.
        hooks: SharedMcpHooks,
        /// `[experimental] mcp_sampling` and per-server `sampling`, as gated at connect.
        sampling_allowed: bool,
        /// Client for the standing listen stream: same settings, no total request timeout.
        listen_client: reqwest::Client,
        /// The one listen task, aborted on drop.
        listen: ListenHandle,
    },
}

impl Drop for McpClientTransport {
    fn drop(&mut self) {
        let listen = match self {
            Self::Stdio { listen, .. } | Self::Http { listen, .. } => listen,
        };
        if let Some(handle) = listen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }
}

/// One `subscriptions/listen` stream: stdio parks a standing request, HTTP reads an SSE body.
struct ListenTask {
    server_name: String,
    filter: ListenFilter,
    router: Arc<InboundRouter>,
    next_id: Arc<AtomicU64>,
    hooks: SharedMcpHooks,
    sampling_allowed: bool,
    wire: ListenWire,
}

enum ListenWire {
    Stdio {
        stdin: Arc<Mutex<ChildStdin>>,
    },
    Http {
        client: reqwest::Client,
        url: String,
        credential: HttpCredential,
        /// Normal header-phase budget (`header_timeout` capped by `call_timeout`).
        header_budget: Duration,
    },
}

/// How one listen stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenEnd {
    /// Lasted at least [`ListenPolicy::stable_after`], or ended by idle expiry.
    Stable,
    /// Ended faster than that; counts toward the give-up bound.
    Quick,
}

/// Why the listen loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenExit {
    /// [`ListenPolicy::max_quick_ends`] consecutive quick ends.
    GaveUp,
}

impl ListenEnd {
    fn of_elapsed(elapsed: Duration, policy: &ListenPolicy) -> Self {
        if elapsed >= policy.stable_after {
            Self::Stable
        } else {
            Self::Quick
        }
    }
}

#[async_trait]
trait ListenAttempt {
    async fn attempt(&self, policy: &ListenPolicy) -> ListenEnd;
}

impl ListenTask {
    async fn run(self, policy: ListenPolicy) {
        if run_listen_loop(&policy, &self).await == ListenExit::GaveUp {
            eprintln!(
                "tekvra-mcp: `{}` stopped receiving list-change notifications after {} quick \
                 stream ends; calls continue",
                self.server_name, policy.max_quick_ends
            );
        }
    }

    /// The listen request's params: only the declared flags, modern `_meta`, never
    /// `resourceSubscriptions`.
    fn listen_params(&self) -> Result<Value, ToolsError> {
        decorate_params_with(
            &self.hooks,
            self.sampling_allowed,
            "subscriptions/listen",
            json!({ "notifications": self.filter.notifications() }),
            true,
        )
    }
}

#[async_trait]
impl ListenAttempt for ListenTask {
    async fn attempt(&self, policy: &ListenPolicy) -> ListenEnd {
        match &self.wire {
            ListenWire::Stdio { stdin } => self.attempt_stdio(stdin, policy).await,
            ListenWire::Http {
                client,
                url,
                credential,
                header_budget,
            } => {
                self.attempt_http(client, url, credential, *header_budget, policy)
                    .await
            }
        }
    }
}

impl ListenTask {
    async fn attempt_stdio(
        &self,
        stdin: &Arc<Mutex<ChildStdin>>,
        policy: &ListenPolicy,
    ) -> ListenEnd {
        let started = Instant::now();
        let Ok(params) = self.listen_params() else {
            return ListenEnd::Quick;
        };
        let outcome = stdio_request(
            &self.server_name,
            "subscriptions/listen",
            params,
            Deadline::Standing,
            stdin,
            &self.router,
            &self.next_id,
            Duration::ZERO,
        )
        .await;
        // The server's graceful-end result (or an error) is the only response this request has.
        match outcome {
            Ok(value) => {
                drop(value);
                ListenEnd::of_elapsed(started.elapsed(), policy)
            }
            Err(_) => ListenEnd::Quick,
        }
    }

    async fn attempt_http(
        &self,
        client: &reqwest::Client,
        url: &str,
        credential: &HttpCredential,
        header_budget: Duration,
        policy: &ListenPolicy,
    ) -> ListenEnd {
        let started = Instant::now();
        let Ok(params) = self.listen_params() else {
            return ListenEnd::Quick;
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "subscriptions/listen",
            "params": params,
        });
        self.router.set_subscription(id.to_string());
        let bearer = credential.bearer().await;
        let post = build_http_post(
            client,
            url,
            &payload,
            None,
            None,
            bearer.as_deref(),
            &ProtocolEra::Modern,
            Some("subscriptions/listen"),
        );
        let resp = match send_http(
            header_budget,
            post,
            &self.server_name,
            "subscriptions/listen",
        )
        .await
        {
            Ok(resp) => resp,
            Err(_) => return ListenEnd::Quick,
        };
        if !resp.status().is_success() {
            let _ = resp.text().await;
            return ListenEnd::Quick;
        }
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
        if !is_sse {
            let _ = resp.text().await;
            return ListenEnd::of_elapsed(started.elapsed(), policy);
        }

        let mut parser = SseFrameParser::default();
        let mut stream = resp.bytes_stream();
        loop {
            let received = tokio::time::timeout(policy.idle, stream.next()).await;
            let mut events: Vec<(Option<String>, String)> = Vec::new();
            let mut stream_ended = false;
            let chunk = match received {
                // Idle expiry counts as a normal end, never a quick one.
                Err(_idle) => return ListenEnd::Stable,
                Ok(None) => {
                    parser.finish(&mut events);
                    stream_ended = true;
                    None
                }
                Ok(Some(Ok(bytes))) => Some(bytes),
                Ok(Some(Err(_))) => return ListenEnd::Quick,
            };
            if let Some(bytes) = chunk {
                parser.feed(&bytes, &mut events);
                if parser.pending_bytes() > policy.frame_max {
                    return ListenEnd::Quick;
                }
            }
            for (_event, data) in events {
                if data.len() > policy.frame_max {
                    return ListenEnd::Quick;
                }
                let trimmed = data.trim();
                if trimmed.is_empty() || trimmed == "[DONE]" {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    return ListenEnd::Quick;
                };
                for frame in frame_elements(&msg) {
                    let is_response_frame = frame.get("method").is_none()
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                        && frame.get("id").and_then(Value::as_u64) == Some(id);
                    if is_response_frame {
                        return ListenEnd::of_elapsed(started.elapsed(), policy);
                    }
                    self.router.route(frame);
                }
            }
            if stream_ended {
                return ListenEnd::of_elapsed(started.elapsed(), policy);
            }
        }
    }
}

/// Re-opens a listen stream with bounded exponential backoff; a stable stream resets it.
async fn run_listen_loop<A: ListenAttempt + ?Sized>(
    policy: &ListenPolicy,
    attempt: &A,
) -> ListenExit {
    let mut backoff = policy.backoff_initial;
    let mut quick_ends = 0_u32;
    loop {
        let stable = attempt.attempt(policy).await == ListenEnd::Stable;
        if stable {
            quick_ends = 0;
            backoff = policy.backoff_initial;
        } else {
            quick_ends = quick_ends.saturating_add(1);
            if quick_ends >= policy.max_quick_ends {
                return ListenExit::GaveUp;
            }
        }
        tokio::time::sleep(backoff).await;
        if !stable {
            backoff = backoff.saturating_mul(2).min(policy.backoff_max);
        }
    }
}

struct StdioConnectParams<'a> {
    server_name: &'a str,
    executable: &'a str,
    args: &'a [String],
    extra_env: &'a BTreeMap<String, String>,
    cwd: &'a Path,
    agent_settings: &'a AgentSettings,
    handshake_timeout: Duration,
    call_timeout: Duration,
    sampling_allowed: bool,
    client_capabilities: McpClientCapabilities,
    hooks: SharedMcpHooks,
}

/// Builds the JSON-RPC response for a server→client request, consulting attached hooks.
async fn handle_server_request(
    hooks: Option<Arc<McpServerHooks>>,
    sampling_allowed: bool,
    server_name: &str,
    req: &Value,
) -> Value {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let rpc_result = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let rpc_error = |code: i64, message: String| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    match method.as_str() {
        "sampling/createMessage" => {
            let Some(hook) = hooks.as_ref().and_then(|h| h.sampling.clone()) else {
                return rpc_error(
                    -32603,
                    "MCP `sampling/createMessage` is not enabled on this client".to_string(),
                );
            };
            if !sampling_allowed {
                return rpc_error(
                    -32603,
                    "MCP server sampling is not enabled for this server (requires \
                     `[experimental] mcp_sampling = true` and per-server `sampling = true`)"
                        .to_string(),
                );
            }
            match hook.sample(server_name, &id, &params).await {
                Ok(result) => rpc_result(result),
                Err(message) => rpc_error(-32603, message),
            }
        }
        "ping" => rpc_result(json!({})),
        "elicitation/create" => {
            if let Some(mode) = params.get("mode").and_then(Value::as_str)
                && mode != "form"
            {
                if let Some(hook) = hooks.as_ref().and_then(|h| h.elicitation.clone()) {
                    let message = params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("The MCP server requests input.");
                    let notice = match params.get("url").and_then(Value::as_str) {
                        Some(url) if !url.is_empty() => format!("{message} — {url}"),
                        _ => message.to_string(),
                    };
                    hook.notify(server_name, &notice).await;
                }
                return rpc_error(
                    -32602,
                    format!(
                        "elicitation mode `{mode}` is not supported by this client (form mode only)"
                    ),
                );
            }
            let Some(hook) = hooks.as_ref().and_then(|h| h.elicitation.clone()) else {
                // No question host attached (headless): a plain, explicit decline.
                return rpc_result(json!({ "action": "decline" }));
            };
            match hook.elicit(server_name, &params).await {
                Ok(result) => rpc_result(result),
                Err(reason) => rpc_result(json!({
                    "action": "decline",
                    "_meta": { "io.tekvra/declineReason": reason }
                })),
            }
        }
        other => rpc_error(
            -32601,
            format!("method `{other}` is not supported by this client"),
        ),
    }
}

/// Client `capabilities` advertised in `initialize`: elicitation only when the host can answer
/// it, sampling only when the existing per-server gate allows it. Never `roots`,
/// `elicitation.url`, or `sampling.tools`.
fn initialize_capabilities(client: McpClientCapabilities, sampling_allowed: bool) -> Value {
    let mut capabilities = serde_json::Map::new();
    if client.elicitation {
        capabilities.insert("elicitation".to_string(), json!({}));
    }
    if sampling_allowed {
        capabilities.insert("sampling".to_string(), json!({}));
    }
    Value::Object(capabilities)
}

/// `clientInfo` shared by `initialize` and every modern `_meta` decoration.
fn client_info() -> Value {
    json!({
        "name": "tekvra",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// 2026-07-28 `clientCapabilities`, computed per send from the currently attached hooks:
/// form elicitation while an elicitation hook exists, sampling only while the per-server gate
/// allows it and a sampling hook exists. Never `roots`, `experimental`, or `extensions`.
fn client_capabilities(hooks: &SharedMcpHooks, sampling_allowed: bool) -> Value {
    let hooks = snapshot_hooks(hooks);
    let mut capabilities = serde_json::Map::new();
    if hooks
        .as_ref()
        .is_some_and(|hooks| hooks.elicitation.is_some())
    {
        capabilities.insert("elicitation".to_string(), json!({ "form": {} }));
    }
    if sampling_allowed && hooks.as_ref().is_some_and(|hooks| hooks.sampling.is_some()) {
        capabilities.insert("sampling".to_string(), json!({}));
    }
    Value::Object(capabilities)
}

/// [`McpClientTransport::decorate_params`] as a free function, so the listen task can build its
/// request from cloned hook handles.
fn decorate_params_with(
    hooks: &SharedMcpHooks,
    sampling_allowed: bool,
    method: &str,
    params: Value,
    modern: bool,
) -> Result<Value, ToolsError> {
    if !modern {
        return Ok(params);
    }
    let mut object = match params {
        Value::Object(object) => object,
        _ => {
            return Err(ToolsError::CodeSandbox {
                message: format!(
                    "MCP `{method}` params must be a JSON object on a 2026-07-28 connection"
                ),
            });
        }
    };
    let meta = match object.get_mut("_meta") {
        Some(Value::Object(meta)) => meta,
        Some(_) => {
            return Err(ToolsError::CodeSandbox {
                message: format!(
                    "MCP `{method}` params._meta must be a JSON object on a 2026-07-28 connection"
                ),
            });
        }
        None => {
            object.insert("_meta".to_string(), Value::Object(serde_json::Map::new()));
            let Some(Value::Object(meta)) = object.get_mut("_meta") else {
                unreachable!("just inserted an object");
            };
            meta
        }
    };
    meta.insert(
        "io.modelcontextprotocol/protocolVersion".to_string(),
        Value::String(MODERN_PROTOCOL_VERSION.to_string()),
    );
    meta.insert(
        "io.modelcontextprotocol/clientInfo".to_string(),
        client_info(),
    );
    meta.insert(
        "io.modelcontextprotocol/clientCapabilities".to_string(),
        client_capabilities(hooks, sampling_allowed),
    );
    Ok(Value::Object(object))
}

/// Spawns the stdio server-request handler task.
fn spawn_stdio_server_request_handler(
    stdin: Arc<Mutex<ChildStdin>>,
    mut rx: mpsc::UnboundedReceiver<Value>,
    server_name: String,
    sampling_allowed: bool,
    hooks: SharedMcpHooks,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            let hooks_now = hooks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let response =
                handle_server_request(hooks_now, sampling_allowed, &server_name, &req).await;
            if write_stdio_frame(&stdin, &response, &server_name, "server-request")
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

/// Shared, late-bound server→client hooks (set by the host session after connect).
type SharedMcpHooks = Arc<std::sync::Mutex<Option<Arc<McpServerHooks>>>>;

/// Reads the current hooks snapshot.
fn snapshot_hooks(hooks: &SharedMcpHooks) -> Option<Arc<McpServerHooks>> {
    hooks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

async fn write_stdio_frame(
    stdin: &Arc<Mutex<ChildStdin>>,
    payload: &Value,
    server_name: &str,
    method: &str,
) -> Result<(), ToolsError> {
    let mut raw = serde_json::to_vec(payload).map_err(|e| ToolsError::CodeSandbox {
        message: format!("failed encoding MCP request `{method}`: {e}"),
    })?;
    raw.push(b'\n');
    let mut guard = stdin.lock().await;
    guard
        .write_all(&raw)
        .await
        .map_err(|e| ToolsError::CodeSandbox {
            message: format!("MCP `{server_name}` stdin write failed on `{method}`: {e}"),
        })?;
    guard.flush().await.map_err(|e| ToolsError::CodeSandbox {
        message: format!("MCP `{server_name}` stdin flush failed on `{method}`: {e}"),
    })?;
    Ok(())
}

impl McpClientTransport {
    const fn call_timeout(&self) -> Duration {
        match self {
            Self::Stdio { call_timeout, .. } | Self::Http { call_timeout, .. } => *call_timeout,
        }
    }

    /// Current wire era (poison-tolerant: a poisoned lock keeps the last written value).
    fn era(&self) -> ProtocolEra {
        match self {
            Self::Stdio { era, .. } | Self::Http { era, .. } => era
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }

    /// Records the era decided by the connect probe.
    fn set_era(&self, next: ProtocolEra) {
        match self {
            Self::Stdio { era, .. } | Self::Http { era, .. } => {
                *era.write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
            }
        }
    }

    fn hooks(&self) -> &SharedMcpHooks {
        match self {
            Self::Stdio { hooks, .. } | Self::Http { hooks, .. } => hooks,
        }
    }

    fn sampling_allowed(&self) -> bool {
        match self {
            Self::Stdio {
                sampling_allowed, ..
            }
            | Self::Http {
                sampling_allowed, ..
            } => *sampling_allowed,
        }
    }

    /// Adds the 2026-07-28 `_meta` keys to one request's params (`WireShape::Modern`, or a
    /// connection already in the Modern era). Existing params keys — notably
    /// `_meta.progressToken` — are preserved.
    fn decorate_params(
        &self,
        method: &str,
        params: Value,
        modern: bool,
    ) -> Result<Value, ToolsError> {
        decorate_params_with(
            self.hooks(),
            self.sampling_allowed(),
            method,
            params,
            modern,
        )
    }

    /// Streaming budget for HTTP servers: the per-server `http_header_timeout_sec` /
    /// `http_idle_timeout_sec` overrides when set, else the built-in defaults.
    const fn http_stream_timeouts(&self) -> (Duration, Duration) {
        match self {
            Self::Stdio { .. } => (HTTP_HEADER_TIMEOUT, HTTP_IDLE_CHUNK_TIMEOUT),
            Self::Http {
                header_timeout,
                idle_timeout,
                ..
            } => (*header_timeout, *idle_timeout),
        }
    }

    /// Spawns the one `subscriptions/listen` task of a modern connection that declared a
    /// `listChanged` capability. Tool calls never wait on it; the transport aborts it on drop.
    fn spawn_listen(&self, server_name: &str, filter: ListenFilter) {
        let (wire, listen, router, next_id, hooks, sampling_allowed) = match self {
            Self::Stdio {
                session,
                router,
                next_id,
                hooks,
                sampling_allowed,
                listen,
                ..
            } => (
                ListenWire::Stdio {
                    stdin: Arc::clone(&session.stdin),
                },
                Arc::clone(listen),
                Arc::clone(router),
                Arc::clone(next_id),
                Arc::clone(hooks),
                *sampling_allowed,
            ),
            Self::Http {
                listen_client,
                url,
                credential,
                router,
                next_id,
                header_timeout,
                call_timeout,
                hooks,
                sampling_allowed,
                listen,
                ..
            } => (
                ListenWire::Http {
                    client: listen_client.clone(),
                    url: url.clone(),
                    credential: credential.clone(),
                    header_budget: (*header_timeout).min(*call_timeout),
                },
                Arc::clone(listen),
                Arc::clone(router),
                Arc::clone(next_id),
                Arc::clone(hooks),
                *sampling_allowed,
            ),
        };
        let task = ListenTask {
            server_name: server_name.to_string(),
            filter,
            router,
            next_id,
            hooks,
            sampling_allowed,
            wire,
        };
        let handle = tokio::spawn(task.run(ListenPolicy::production()));
        *listen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }

    fn take_catalog_dirty(&self) -> bool {
        match self {
            Self::Stdio { catalog_dirty, .. } | Self::Http { catalog_dirty, .. } => {
                catalog_dirty.swap(false, Ordering::AcqRel)
            }
        }
    }

    fn router(&self) -> &Arc<InboundRouter> {
        match self {
            Self::Stdio { router, .. } | Self::Http { router, .. } => router,
        }
    }

    /// Allocates a fresh progress token (a skipped JSON-RPC id, never reused for a response).
    fn allocate_progress_token(&self) -> u64 {
        match self {
            Self::Stdio { next_id, .. } | Self::Http { next_id, .. } => {
                next_id.fetch_add(1, Ordering::Relaxed)
            }
        }
    }

    fn capabilities(&self) -> ServerCapabilities {
        self.catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handshake
            .as_ref()
            .map_or_else(ServerCapabilities::default, |handshake| {
                handshake.capabilities
            })
    }

    /// Copies the handshake stored next to the catalog; `None` before `initialize` completes.
    fn server_handshake(&self) -> Option<ServerHandshake> {
        self.catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handshake
            .clone()
    }

    /// Records a validated handshake (before the catalog lists exist).
    fn store_handshake(&self, handshake: ServerHandshake) {
        self.catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handshake = Some(handshake);
    }

    /// Negotiated version; `None` until `initialize` has been answered.
    fn protocol_version(&self) -> Option<NegotiatedProtocolVersion> {
        self.catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handshake
            .as_ref()
            .map(|handshake| handshake.protocol_version)
    }

    /// Clones one list out of the shared catalog.
    fn catalog_list<T: Clone>(&self, pick: impl FnOnce(&ServerCatalog) -> &[T]) -> Vec<T> {
        let guard = self
            .catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pick(&guard).to_vec()
    }

    fn catalog(&self) -> &Arc<std::sync::Mutex<ServerCatalog>> {
        match self {
            Self::Stdio { catalog, .. } | Self::Http { catalog, .. } => catalog,
        }
    }

    /// Non-fatal catalog list failures recorded by the latest fill.
    fn catalog_warnings(&self) -> Vec<String> {
        self.catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .warnings
            .clone()
    }

    async fn connect_stdio(params: StdioConnectParams<'_>) -> Result<Self, ToolsError> {
        let StdioConnectParams {
            server_name,
            executable,
            args,
            extra_env,
            cwd,
            agent_settings,
            handshake_timeout,
            call_timeout,
            sampling_allowed,
            client_capabilities,
            hooks,
        } = params;

        let mut base_env = build_sanitized_shell_env(agent_settings);
        for (k, v) in extra_env {
            base_env.insert(k.clone(), v.clone());
        }

        let mut cmd = Command::new(executable);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(&base_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| ToolsError::CodeSandbox {
            message: format!(
                "failed spawning stdio MCP server `{server_name}` (`{executable}`): {e}"
            ),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| ToolsError::CodeSandbox {
            message: format!("stdio MCP server `{server_name}` missing stdin pipe"),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ToolsError::CodeSandbox {
            message: format!("stdio MCP server `{server_name}` missing stdout pipe"),
        })?;

        let stdin = Arc::new(Mutex::new(stdin));
        let (server_requests_tx, server_requests_rx) = mpsc::unbounded_channel();
        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let catalog_dirty = Arc::new(AtomicBool::new(false));
        let era = Arc::new(RwLock::new(ProtocolEra::initial()));
        let router = Arc::new(InboundRouter {
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            server_requests_tx,
            catalog_dirty: Arc::clone(&catalog_dirty),
            tracked_calls: Arc::new(std::sync::Mutex::new(HashMap::new())),
            progress_tx,
            closed: Arc::new(AtomicBool::new(false)),
            era: Arc::clone(&era),
            subscription: Arc::new(std::sync::Mutex::new(None)),
        });
        tokio::spawn(forward_progress(
            progress_rx,
            server_name.to_string(),
            Arc::clone(&hooks),
        ));

        // Dedicated reader task: owns stdout, routes every frame, fails parked calls on EOF.
        let reader_router = Arc::clone(&router);
        let reader_name = server_name.to_string();
        let reader = tokio::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match stdout.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                for msg in frame_elements(&frame) {
                    reader_router.route(msg);
                }
            }
            reader_router.fail_all_pending(&format!(
                "MCP server `{reader_name}` closed its stdout stream"
            ));
        });
        spawn_stdio_server_request_handler(
            Arc::clone(&stdin),
            server_requests_rx,
            server_name.to_string(),
            sampling_allowed,
            Arc::clone(&hooks),
        );

        let transport = Self::Stdio {
            session: Box::new(StdioSession {
                _child: child,
                stdin,
                _reader: reader,
            }),
            router,
            catalog: Arc::new(std::sync::Mutex::new(ServerCatalog::default())),
            catalog_dirty,
            next_id: Arc::new(AtomicU64::new(1)),
            call_timeout,
            era,
            hooks,
            sampling_allowed,
            listen: ListenHandle::default(),
        };

        let capabilities = initialize_capabilities(client_capabilities, sampling_allowed);
        let probe_deadline = Instant::now() + DISCOVER_PROBE_TIMEOUT.min(handshake_timeout);
        let listen = tokio::time::timeout(handshake_timeout, async {
            match transport.probe_stdio(server_name, probe_deadline).await? {
                ProbeOutcome::Modern(discover) => {
                    let filter = ListenFilter::from_discover(&discover);
                    transport.adopt_modern(server_name, discover).await?;
                    Ok::<Option<ListenFilter>, ToolsError>(Some(filter))
                }
                ProbeOutcome::Legacy => {
                    transport
                        .handshake_and_list(server_name, &capabilities)
                        .await?;
                    Ok(None)
                }
            }
        })
        .await
        .map_err(|_| ToolsError::CodeSandbox {
            message: format!("stdio MCP server `{server_name}` timed out during handshake"),
        })??;

        if let Some(filter) = listen.filter(|filter| filter.any()) {
            transport.spawn_listen(server_name, filter);
        }

        Ok(transport)
    }

    #[allow(clippy::too_many_arguments)] // one-shot internal connector; each param is distinct state
    async fn connect_http(
        server_name: &str,
        raw_url: &str,
        credential: HttpCredential,
        session_enabled: bool,
        sampling_allowed: bool,
        client_capabilities: McpClientCapabilities,
        hooks: SharedMcpHooks,
        handshake_timeout: Duration,
        call_timeout: Duration,
        header_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<Self, ToolsError> {
        let parsed = url::Url::parse(raw_url).map_err(|e| ToolsError::CodeSandbox {
            message: format!("invalid HTTP MCP URL `{raw_url}` for `{server_name}`: {e}"),
        })?;
        let is_loopback = parsed
            .host_str()
            .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "[::1]" | "::1"));

        let mut builder = reqwest::Client::builder().timeout(call_timeout);
        if is_loopback {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|e| ToolsError::CodeSandbox {
            message: format!("failed building HTTP MCP client for `{server_name}`: {e}"),
        })?;
        // The listen stream outlives one call timeout: same settings, no total timeout.
        let mut listen_builder = reqwest::Client::builder();
        if is_loopback {
            listen_builder = listen_builder.no_proxy();
        }
        let listen_client = listen_builder
            .build()
            .map_err(|e| ToolsError::CodeSandbox {
                message: format!("failed building HTTP MCP listen client for `{server_name}`: {e}"),
            })?;

        let (server_requests_tx, mut server_requests_rx) = mpsc::unbounded_channel();
        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let catalog_dirty = Arc::new(AtomicBool::new(false));
        let era = Arc::new(RwLock::new(ProtocolEra::initial()));
        let router = Arc::new(InboundRouter {
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            server_requests_tx,
            catalog_dirty: Arc::clone(&catalog_dirty),
            tracked_calls: Arc::new(std::sync::Mutex::new(HashMap::new())),
            progress_tx,
            closed: Arc::new(AtomicBool::new(false)),
            era: Arc::clone(&era),
            subscription: Arc::new(std::sync::Mutex::new(None)),
        });
        tokio::spawn(forward_progress(
            progress_rx,
            server_name.to_string(),
            Arc::clone(&hooks),
        ));

        // HTTP server→client requests are answered over POST to the endpoint.
        let handler_client = client.clone();
        let handler_url = raw_url.to_string();
        let handler_session = Arc::new(HttpSessionState {
            enabled: session_enabled,
            modern: AtomicBool::new(false),
            id: std::sync::Mutex::new(None),
            protocol_version: std::sync::Mutex::new(None),
            url: raw_url.to_string(),
            client: client.clone(),
        });
        let transport_session = Arc::clone(&handler_session);
        let handler_credential = credential.clone();
        let handler_name = server_name.to_string();
        let handler_hooks = Arc::clone(&hooks);
        let handler_era = Arc::clone(&era);
        tokio::spawn(async move {
            while let Some(req) = server_requests_rx.recv().await {
                let response = handle_server_request(
                    snapshot_hooks(&handler_hooks),
                    sampling_allowed,
                    &handler_name,
                    &req,
                )
                .await;
                let bearer = handler_credential.bearer().await;
                let era = handler_era
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let post = build_http_post(
                    &handler_client,
                    &handler_url,
                    &response,
                    handler_session
                        .protocol_version()
                        .map(NegotiatedProtocolVersion::as_str),
                    handler_session.current(),
                    bearer.as_deref(),
                    &era,
                    None,
                );
                let _ = post.send().await;
            }
        });

        let transport = Self::Http {
            client,
            url: raw_url.to_string(),
            credential,
            router,
            catalog: Arc::new(std::sync::Mutex::new(ServerCatalog::default())),
            catalog_dirty,
            next_id: Arc::new(AtomicU64::new(1)),
            call_timeout,
            header_timeout,
            idle_timeout,
            session: transport_session,
            era,
            hooks,
            sampling_allowed,
            listen_client,
            listen: ListenHandle::default(),
        };

        let capabilities = initialize_capabilities(client_capabilities, sampling_allowed);
        let probe_deadline =
            Instant::now() + header_timeout.min(call_timeout).min(handshake_timeout);
        let listen = tokio::time::timeout(handshake_timeout, async {
            match transport.probe_http(server_name, probe_deadline).await? {
                ProbeOutcome::Modern(discover) => {
                    let filter = ListenFilter::from_discover(&discover);
                    transport.adopt_modern(server_name, discover).await?;
                    Ok::<Option<ListenFilter>, ToolsError>(Some(filter))
                }
                ProbeOutcome::Legacy => {
                    transport
                        .handshake_and_list(server_name, &capabilities)
                        .await?;
                    Ok(None)
                }
            }
        })
        .await
        .map_err(|_| ToolsError::CodeSandbox {
            message: format!("HTTP MCP server `{server_name}` timed out during handshake"),
        })??;

        if let Some(filter) = listen.filter(|filter| filter.any()) {
            transport.spawn_listen(server_name, filter);
        }

        Ok(transport)
    }

    async fn handshake_and_list(
        &self,
        server_name: &str,
        capabilities: &Value,
    ) -> Result<(), ToolsError> {
        let init_res = self
            .request(
                server_name,
                "initialize",
                json!({
                    "protocolVersion": NegotiatedProtocolVersion::LATEST.as_str(),
                    "capabilities": capabilities,
                    "clientInfo": client_info(),
                }),
            )
            .await?;
        let handshake = ServerHandshake::from_initialize(server_name, &init_res)
            .map_err(|message| ToolsError::CodeSandbox { message })?;
        // The version exists before `notifications/initialized` is written, so the HTTP path
        // can send `MCP-Protocol-Version` on every frame after `initialize`.
        if let Self::Http { session, .. } = self {
            session.set_protocol_version(handshake.protocol_version);
        }
        self.store_handshake(handshake.clone());

        self.notify("notifications/initialized", json!({})).await?;
        self.fill_catalog(server_name, handshake).await
    }

    /// One bounded `server/discover` probe over stdio. Any answer that is not a modern
    /// discover result — a legacy JSON-RPC error, an unrelated result, or a timeout — means
    /// "older server"; transport failures propagate.
    async fn probe_stdio(
        &self,
        server_name: &str,
        at: Instant,
    ) -> Result<ProbeOutcome, ToolsError> {
        let outcome = self
            .call(
                server_name,
                DISCOVER_METHOD,
                json!({}),
                Deadline::At(at),
                WireShape::Modern,
            )
            .await;
        match outcome {
            // A reader that already saw EOF cannot answer a fallback handshake either.
            Err(failure) if self.router().is_closed() => Err(match failure {
                CallFailure::Rpc { err, .. } | CallFailure::Unusable(err) => rpc_tools_error(
                    &ProtocolEra::Modern,
                    server_name,
                    DISCOVER_METHOD,
                    None,
                    &err,
                ),
                CallFailure::Timeout(err) | CallFailure::Fatal(err) => err,
                CallFailure::Http { status, body } => {
                    http_status_error(server_name, DISCOVER_METHOD, status, &body)
                }
            }),
            Ok(result) => Ok(probe_result_verdict(result)),
            Err(CallFailure::Rpc { status, err }) => {
                self.probe_rpc_verdict(server_name, status, err)
            }
            // A stdio probe timeout (late reply dropped) or an unusable reply is a legacy server.
            Err(CallFailure::Unusable(_) | CallFailure::Timeout(_)) => Ok(ProbeOutcome::Legacy),
            Err(CallFailure::Http { status, body }) => Err(http_status_error(
                server_name,
                DISCOVER_METHOD,
                status,
                &body,
            )),
            Err(CallFailure::Fatal(err)) => Err(err),
        }
    }

    /// One bounded `server/discover` probe over Streamable HTTP. The probe is the first
    /// authenticated request and carries no `Mcp-Session-Id`.
    async fn probe_http(&self, server_name: &str, at: Instant) -> Result<ProbeOutcome, ToolsError> {
        let outcome = self
            .call(
                server_name,
                DISCOVER_METHOD,
                json!({}),
                Deadline::At(at),
                WireShape::Modern,
            )
            .await;
        match outcome {
            Ok(result) => Ok(probe_result_verdict(result)),
            Err(CallFailure::Rpc { status, err }) => {
                self.probe_rpc_verdict(server_name, status, err)
            }
            // A 2xx whose body was not a usable JSON-RPC answer is an older server.
            Err(CallFailure::Unusable(_)) => Ok(ProbeOutcome::Legacy),
            // A header-phase timeout is a transport failure, as before this change.
            Err(CallFailure::Timeout(err)) => Err(err),
            Err(CallFailure::Http { status, body: _ }) if legacy_probe_status(status) => {
                Ok(ProbeOutcome::Legacy)
            }
            Err(CallFailure::Http { status, body }) => Err(http_status_error(
                server_name,
                DISCOVER_METHOD,
                status,
                &body,
            )),
            Err(CallFailure::Fatal(err)) => Err(err),
        }
    }

    /// Verdict for a JSON-RPC error answering the probe: a 2026-07-28 code is surfaced, a
    /// `-32022` that lists a version the legacy path speaks falls back, anything else is legacy.
    fn probe_rpc_verdict(
        &self,
        server_name: &str,
        status: Option<u16>,
        err: McpRpcError,
    ) -> Result<ProbeOutcome, ToolsError> {
        if let McpRpcError::Rpc { code, data, .. } = &err {
            if *code == UNSUPPORTED_PROTOCOL_VERSION
                && status.is_none_or(legacy_probe_status)
                && lists_legacy_version(data)
            {
                return Ok(ProbeOutcome::Legacy);
            }
            if matches!(
                *code,
                HEADER_MISMATCH | MISSING_REQUIRED_CLIENT_CAPABILITY | UNSUPPORTED_PROTOCOL_VERSION
            ) {
                return Err(rpc_tools_error(
                    &ProtocolEra::Modern,
                    server_name,
                    DISCOVER_METHOD,
                    None,
                    &err,
                ));
            }
        }
        if status.is_none_or(legacy_probe_status) {
            Ok(ProbeOutcome::Legacy)
        } else {
            Err(rpc_tools_error(
                &ProtocolEra::Modern,
                server_name,
                DISCOVER_METHOD,
                None,
                &err,
            ))
        }
    }

    /// Adopts the 2026-07-28 era: no `initialize`, no initialized notification, no session;
    /// the discover result is the capability source and the catalog is filled as today.
    async fn adopt_modern(&self, server_name: &str, discover: Value) -> Result<(), ToolsError> {
        self.set_era(ProtocolEra::Modern);
        if let Self::Http { session, .. } = self {
            session.set_modern();
        }
        let handshake = ServerHandshake::from_discover(&discover);
        self.store_handshake(handshake.clone());
        self.fill_catalog(server_name, handshake).await
    }

    /// Re-queries every catalog the server advertised at handshake and replaces the shared one;
    /// non-fatal list failures go to stderr (startup reports them instead).
    async fn refresh_catalog(&self, server_name: &str) -> Result<(), ToolsError> {
        let Some(handshake) = self.server_handshake() else {
            return Ok(());
        };
        self.fill_catalog(server_name, handshake).await?;
        for warning in self.catalog_warnings() {
            eprintln!("tekvra-mcp: {warning}");
        }
        Ok(())
    }

    /// Fetches `tools/list` (fatal only when the server advertises `tools`) plus the
    /// resource/prompt catalogs the server advertises (list failures are recorded in the
    /// catalog's `warnings`), then swaps the shared catalog in one write.
    async fn fill_catalog(
        &self,
        server_name: &str,
        handshake: ServerHandshake,
    ) -> Result<(), ToolsError> {
        let capabilities = handshake.capabilities;
        let mut catalog = ServerCatalog {
            handshake: Some(handshake),
            tools: if capabilities.tools {
                self.list_tools_rpc(server_name).await?
            } else {
                // A server that advertises no tools may reject `tools/list`; that is not fatal.
                self.list_tools_rpc(server_name).await.unwrap_or_default()
            },
            ..ServerCatalog::default()
        };
        if capabilities.resources {
            match self
                .list_pages(server_name, "resources/list", "resources")
                .await
            {
                Ok(items) => catalog.resources = parse_resource_descriptors(server_name, &items),
                Err(err) => catalog
                    .warnings
                    .push(format!("MCP `{server_name}` resources/list failed: {err}")),
            }
            match self
                .list_pages(server_name, "resources/templates/list", "resourceTemplates")
                .await
            {
                Ok(items) => {
                    catalog.resource_templates =
                        parse_resource_template_descriptors(server_name, &items);
                }
                Err(err) => catalog.warnings.push(format!(
                    "MCP `{server_name}` resources/templates/list failed: {err}"
                )),
            }
        }
        if capabilities.prompts {
            match self
                .list_pages(server_name, "prompts/list", "prompts")
                .await
            {
                Ok(items) => catalog.prompts = parse_prompt_descriptors(server_name, &items),
                Err(err) => catalog
                    .warnings
                    .push(format!("MCP `{server_name}` prompts/list failed: {err}")),
            }
        }
        *self
            .catalog()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = catalog;
        Ok(())
    }

    async fn list_tools_rpc(
        &self,
        server_name: &str,
    ) -> Result<Vec<McpToolDescriptor>, ToolsError> {
        let list_res = self.request(server_name, "tools/list", json!({})).await?;
        Ok(parse_tool_descriptors(server_name, &list_res))
    }

    /// Collects every page of a list method (`nextCursor` cursor pagination), bounded by
    /// [`MAX_CATALOG_PAGES`] pages and [`MAX_CATALOG_ITEMS`] items.
    async fn list_pages(
        &self,
        server_name: &str,
        method: &str,
        key: &str,
    ) -> Result<Vec<Value>, ToolsError> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_CATALOG_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let page = self.request(server_name, method, params).await?;
            if let Some(page_items) = page.get(key).and_then(Value::as_array) {
                items.extend(page_items.iter().cloned());
            }
            if items.len() >= MAX_CATALOG_ITEMS {
                items.truncate(MAX_CATALOG_ITEMS);
                break;
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(items)
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), ToolsError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        match self {
            Self::Stdio { session, .. } => {
                write_stdio_frame(&session.stdin, &payload, "stdio server", method).await
            }
            Self::Http {
                client,
                url,
                credential,
                session: session_state,
                era,
                ..
            } => {
                // Best-effort notification over HTTP (servers may return 200, 202, or 204).
                let bearer = credential.bearer().await;
                let version = self
                    .protocol_version()
                    .map(NegotiatedProtocolVersion::as_str);
                let era = era
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let req = build_http_post(
                    client,
                    url,
                    &payload,
                    version,
                    session_state.current(),
                    bearer.as_deref(),
                    &era,
                    Some(method),
                );
                let _ = req.send().await;
                Ok(())
            }
        }
    }

    /// One request under today's per-call deadline.
    ///
    /// On HTTP a broken response stream is re-issued once with a new JSON-RPC id, but only for
    /// an idempotent list/read method; a `tools/call` or any other method fails immediately.
    async fn request(
        &self,
        server_name: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, ToolsError> {
        self.request_reissuing(server_name, method, params, Deadline::Call)
            .await
    }

    /// [`Self::request_once`] with the bounded broken-stream re-issue: on HTTP one re-issue with
    /// a new id, and only for an idempotent list/read method.
    async fn request_reissuing(
        &self,
        server_name: &str,
        method: &str,
        params: Value,
        deadline: Deadline,
    ) -> Result<Value, ToolsError> {
        let result = self
            .request_once(server_name, method, params.clone(), deadline)
            .await;
        let retry = matches!(self, Self::Http { .. })
            && is_idempotent_method(method)
            && result.as_ref().err().is_some_and(is_broken_stream_error);
        if retry {
            self.request_once(server_name, method, params, deadline)
                .await
        } else {
            result
        }
    }

    /// Runs one multi round-trip request (`tools/call`, `resources/read`, `prompts/get`).
    ///
    /// A legacy connection is a no-op wrapper: its results never carry `resultType`, and
    /// inline server→client requests keep flowing through the request handler.
    async fn request_mrtr(
        &self,
        server_name: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, ToolsError> {
        if matches!(self.era(), ProtocolEra::Legacy { .. }) {
            return self
                .request_once(server_name, method, params, Deadline::Call)
                .await;
        }
        // The whole conversation shares one window: no round may multiply the call timeout.
        let deadline = Deadline::At(Instant::now() + self.call_timeout());
        let original = params;
        let mut next = original.clone();
        let mut round = 0_usize;
        loop {
            round += 1;
            let result = self
                .request_reissuing(server_name, method, next, deadline)
                .await?;
            match classify_result(&result) {
                ResultKind::Complete => return Ok(result),
                ResultKind::Task => {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        "returned a task result; the tasks extension is not supported by tekvra",
                    ));
                }
                ResultKind::Unknown(kind) => {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        &format!("returned unknown resultType `{kind}`"),
                    ));
                }
                ResultKind::InputRequired => {
                    if !is_mrtr_method(method) {
                        return Err(mrtr_error(
                            server_name,
                            method,
                            "returned an `input_required` result, but only `tools/call`, \
                             `resources/read`, and `prompts/get` may require input",
                        ));
                    }
                    let fulfilled = self
                        .fulfill_input_requests(server_name, method, &result)
                        .await?;
                    if round >= MAX_MRTR_ROUNDS {
                        return Err(mrtr_error(
                            server_name,
                            method,
                            &format!(
                                "still required input after {MAX_MRTR_ROUNDS} requests; \
                                 give up (the server may be looping)"
                            ),
                        ));
                    }
                    let state_only = fulfilled.responses.is_none();
                    let mut retry = original.clone();
                    let Some(object) = retry.as_object_mut() else {
                        return Err(mrtr_error(
                            server_name,
                            method,
                            "params must be a JSON object to continue an `input_required` round",
                        ));
                    };
                    if let Some(responses) = fulfilled.responses {
                        object.insert("inputResponses".to_string(), responses);
                    }
                    if let Some(state) = fulfilled.request_state {
                        object.insert("requestState".to_string(), state);
                    }
                    if state_only {
                        tokio::time::sleep(STATE_ONLY_RETRY_DELAY).await;
                    }
                    next = retry;
                }
            }
        }
    }

    /// Fulfils every input request of one `input_required` result through the attached hooks,
    /// validating the result's shape and bounds first. `requestState` is copied verbatim.
    async fn fulfill_input_requests(
        &self,
        server_name: &str,
        method: &str,
        result: &Value,
    ) -> Result<FulfilledInputs, ToolsError> {
        let request_state = match result.get("requestState") {
            None => None,
            Some(Value::String(state)) if state.len() <= REQUEST_STATE_MAX_BYTES => {
                Some(Value::String(state.clone()))
            }
            Some(Value::String(_)) => {
                return Err(mrtr_error(
                    server_name,
                    method,
                    &format!("requestState exceeds {REQUEST_STATE_MAX_BYTES} bytes"),
                ));
            }
            Some(_) => {
                return Err(mrtr_error(
                    server_name,
                    method,
                    "requestState is not a string",
                ));
            }
        };
        let mut responses = serde_json::Map::new();
        if let Some(requests) = result.get("inputRequests") {
            let Some(object) = requests.as_object() else {
                return Err(mrtr_error(
                    server_name,
                    method,
                    "inputRequests is not a JSON object",
                ));
            };
            if object.len() > MAX_INPUT_REQUESTS_PER_ROUND {
                return Err(mrtr_error(
                    server_name,
                    method,
                    &format!(
                        "carried {} input requests; the bound is \
                         {MAX_INPUT_REQUESTS_PER_ROUND}",
                        object.len()
                    ),
                ));
            }
            for (key, request) in object {
                if key.len() > INPUT_REQUEST_KEY_MAX_BYTES {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        &format!(
                            "an input request key exceeds {INPUT_REQUEST_KEY_MAX_BYTES} bytes"
                        ),
                    ));
                }
                let Some(input_method) = request.get("method").and_then(Value::as_str) else {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        "an input request carries no `method` string",
                    ));
                };
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                if !params.is_object() {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        "an input request's `params` is not a JSON object",
                    ));
                }
                let response = self
                    .fulfill_one_input_request(server_name, method, key, input_method, &params)
                    .await?;
                responses.insert(key.clone(), response);
            }
        }
        if responses.is_empty() && request_state.is_none() {
            return Err(mrtr_error(
                server_name,
                method,
                "returned `input_required` without inputRequests or requestState",
            ));
        }
        Ok(FulfilledInputs {
            responses: (!responses.is_empty()).then_some(Value::Object(responses)),
            request_state,
        })
    }

    /// Answers one input request: elicitation declines on `Err`/no hook, sampling must be
    /// enabled and succeed, and anything else is an explicit error (never a retry).
    async fn fulfill_one_input_request(
        &self,
        server_name: &str,
        method: &str,
        key: &str,
        input_method: &str,
        params: &Value,
    ) -> Result<Value, ToolsError> {
        match input_method {
            "elicitation/create" => {
                if let Some(mode) = params.get("mode").and_then(Value::as_str)
                    && mode != "form"
                {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        &format!(
                            "requested elicitation mode `{mode}`; only form mode is supported"
                        ),
                    ));
                }
                let hook = snapshot_hooks(self.hooks()).and_then(|hooks| hooks.elicitation.clone());
                match hook {
                    Some(hook) => match hook.elicit(server_name, params).await {
                        Ok(response) => Ok(response),
                        Err(_) => Ok(json!({ "action": "decline" })),
                    },
                    None => Ok(json!({ "action": "decline" })),
                }
            }
            "sampling/createMessage" => {
                if !self.sampling_allowed() {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        "requires server sampling (enable `[experimental] mcp_sampling = true` \
                         and per-server `sampling = true`)",
                    ));
                }
                let Some(hook) =
                    snapshot_hooks(self.hooks()).and_then(|hooks| hooks.sampling.clone())
                else {
                    return Err(mrtr_error(
                        server_name,
                        method,
                        "requires a sampling hook, but none is attached to this client",
                    ));
                };
                let request_id = Value::String(key.to_string());
                hook.sample(server_name, &request_id, params)
                    .await
                    .map_err(|message| {
                        mrtr_error(server_name, method, &format!("sampling failed: {message}"))
                    })
            }
            "roots/list" => Err(mrtr_error(
                server_name,
                method,
                "`roots/list` input requests are not supported by tekvra",
            )),
            other => Err(mrtr_error(
                server_name,
                method,
                &format!("carried an unsupported input request method `{other}`"),
            )),
        }
    }

    /// One request under an explicit deadline; the connect probe and the standing listen
    /// stream use this shape.
    async fn request_once(
        &self,
        server_name: &str,
        method: &str,
        params: Value,
        deadline: Deadline,
    ) -> Result<Value, ToolsError> {
        self.request_wire(server_name, method, params, deadline, WireShape::Era)
            .await
    }

    /// [`Self::request_once`] with an explicit wire shape; the probe forces the modern shape
    /// before the era is known.
    async fn request_wire(
        &self,
        server_name: &str,
        method: &str,
        params: Value,
        deadline: Deadline,
        wire: WireShape,
    ) -> Result<Value, ToolsError> {
        let uri = (method == "resources/read")
            .then(|| {
                params
                    .get("uri")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .flatten();
        match self.call(server_name, method, params, deadline, wire).await {
            Ok(value) => Ok(value),
            Err(CallFailure::Rpc { err, .. } | CallFailure::Unusable(err)) => {
                Err(ToolsError::CodeSandbox {
                    message: rpc_error_text(&self.era(), server_name, method, uri.as_deref(), &err),
                })
            }
            Err(CallFailure::Timeout(err) | CallFailure::Fatal(err)) => Err(err),
            Err(CallFailure::Http { status, body }) => {
                Err(http_status_error(server_name, method, status, &body))
            }
        }
    }

    /// Wire-level request: allocates a JSON-RPC id, writes it, and classifies the answer into
    /// [`CallFailure`] so the connect probe can tell "older server" from "broken transport".
    async fn call(
        &self,
        server_name: &str,
        method: &str,
        params: Value,
        deadline: Deadline,
        wire: WireShape,
    ) -> Result<Value, CallFailure> {
        let modern = matches!(wire, WireShape::Modern) || matches!(self.era(), ProtocolEra::Modern);
        let params = match self.decorate_params(method, params, modern) {
            Ok(params) => params,
            Err(err) => return Err(CallFailure::Fatal(err)),
        };
        match self {
            Self::Stdio {
                session,
                router,
                next_id,
                call_timeout,
                ..
            } => {
                stdio_request(
                    server_name,
                    method,
                    params,
                    deadline,
                    &session.stdin,
                    router,
                    next_id,
                    *call_timeout,
                )
                .await
            }
            Self::Http {
                client,
                url,
                credential,
                router,
                next_id,
                call_timeout,
                session: session_state,
                ..
            } => {
                let req_id = next_id.fetch_add(1, Ordering::Relaxed);
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": method,
                    "params": params,
                });
                let bearer = credential.bearer().await;
                let version = self
                    .protocol_version()
                    .map(NegotiatedProtocolVersion::as_str);
                let header_era = if modern {
                    ProtocolEra::Modern
                } else {
                    self.era()
                };

                // Header phase: bounded independently of body streaming.
                let header_budget = match deadline {
                    Deadline::At(at) => at.saturating_duration_since(Instant::now()),
                    Deadline::Call | Deadline::Standing => {
                        self.http_stream_timeouts().0.min(*call_timeout)
                    }
                };
                let send = |bearer: Option<&str>| {
                    build_http_post(
                        client,
                        url,
                        &payload,
                        version,
                        session_state.current(),
                        bearer,
                        &header_era,
                        Some(method),
                    )
                };
                let mut resp =
                    send_http(header_budget, send(bearer.as_deref()), server_name, method)
                        .await
                        .map_err(CallFailure::Fatal)?;

                // OAuth: one refresh and one retry after a `401`.
                if resp.status() == reqwest::StatusCode::UNAUTHORIZED
                    && let HttpCredential::OAuth(oauth) = credential
                {
                    let retry = oauth
                            .refresh_after(bearer.as_deref())
                            .await
                            .map_err(|err| CallFailure::Fatal(ToolsError::McpAuthRequired {
                                server: server_name.to_string(),
                                message: format!(
                                    "HTTP MCP `{server_name}` `{method}` returned HTTP 401 and the token refresh failed: {err}; run {}",
                                    login_command(server_name)
                                ),
                            }))?;
                    resp = send_http(header_budget, send(Some(&retry)), server_name, method)
                        .await
                        .map_err(CallFailure::Fatal)?;
                }

                // Session affinity belongs to the 2025-era path only.
                if !modern {
                    session_state.capture(
                        resp.headers()
                            .get("mcp-session-id")
                            .and_then(|v| v.to_str().ok()),
                    );
                }

                if !resp.status().is_success() {
                    let status = resp.status().as_u16();
                    let body = resp.text().await.unwrap_or_default();
                    // Bearer servers are configured through an environment variable; every
                    // other HTTP server signs in through `tekvra mcp login`.
                    let unauthorized = status == 401;
                    let hint = if unauthorized && !credential.is_bearer() {
                        format!("; run {}", login_command(server_name))
                    } else {
                        String::new()
                    };
                    if unauthorized {
                        return Err(CallFailure::Fatal(ToolsError::McpAuthRequired {
                            server: server_name.to_string(),
                            message: format!(
                                "HTTP MCP `{server_name}` `{method}` returned HTTP {status}: {body}{hint}"
                            ),
                        }));
                    }
                    // The 2026-07-28 spec mandates `400` for its error codes; a body that
                    // parses as a JSON-RPC error is surfaced through `rpc_error_text`.
                    if let Some(err) = parse_rpc_error_body(&body) {
                        return Err(CallFailure::Rpc {
                            status: Some(status),
                            err,
                        });
                    }
                    return Err(CallFailure::Http { status, body });
                }
                let is_sse = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

                if is_sse {
                    self.drain_sse_response(resp, server_name, method, req_id, router)
                        .await
                } else {
                    let body: Value = resp.json().await.map_err(|e| {
                        CallFailure::Unusable(McpRpcError::Stream(format!(
                            "HTTP MCP `{server_name}` `{method}` returned invalid JSON: {e}"
                        )))
                    })?;
                    let mut matched = None;
                    for frame in frame_elements(&body) {
                        let is_response_frame = frame.get("method").is_none()
                            && (frame.get("result").is_some() || frame.get("error").is_some())
                            && frame.get("id").and_then(Value::as_u64) == Some(req_id);
                        if is_response_frame {
                            matched = Some(frame.clone());
                        } else {
                            router.route(frame);
                        }
                    }
                    let msg = matched.ok_or_else(|| {
                        CallFailure::Unusable(McpRpcError::Stream(format!(
                            "HTTP MCP `{server_name}` `{method}` JSON body held no matching JSON-RPC response"
                        )))
                    })?;
                    match extract_rpc_result(msg) {
                        Ok(value) => Ok(value),
                        Err(err) => Err(CallFailure::Rpc { status: None, err }),
                    }
                }
            }
        }
    }

    /// Drains an SSE body incrementally, routing inter-leaved notifications and server→client
    /// requests while resolving the frame matching `req_id`.
    async fn drain_sse_response(
        &self,
        resp: reqwest::Response,
        server_name: &str,
        method: &str,
        req_id: u64,
        router: &InboundRouter,
    ) -> Result<Value, CallFailure> {
        let idle_timeout = self.http_stream_timeouts().1;
        let mut parser = SseFrameParser::default();
        let mut stream = resp.bytes_stream();
        let mut matched: Option<Value> = None;

        loop {
            let received = tokio::time::timeout(idle_timeout, stream.next()).await;
            let mut events: Vec<(Option<String>, String)> = Vec::new();
            let mut stream_ended = false;
            let chunk = match received {
                Err(_idle) => {
                    return Err(CallFailure::Unusable(McpRpcError::Stream(format!(
                        "HTTP MCP `{server_name}` `{method}` SSE stream idle timeout"
                    ))));
                }
                Ok(None) => {
                    parser.finish(&mut events);
                    stream_ended = true;
                    None
                }
                Ok(Some(result)) => Some(result.map_err(|e| {
                    CallFailure::Unusable(McpRpcError::Stream(format!(
                        "HTTP MCP `{server_name}` `{method}` SSE stream read failed: {e}"
                    )))
                })?),
            };
            if let Some(bytes) = chunk {
                parser.feed(&bytes, &mut events);
            }

            for (_event, data) in events {
                let trimmed = data.trim();
                if trimmed.is_empty() || trimmed == "[DONE]" {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    return Err(CallFailure::Unusable(McpRpcError::Stream(format!(
                        "HTTP MCP `{server_name}` `{method}` emitted invalid SSE JSON: {trimmed}"
                    ))));
                };
                for frame in frame_elements(&msg) {
                    let is_response_frame = frame.get("method").is_none()
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                        && frame.get("id").and_then(Value::as_u64) == Some(req_id);
                    if is_response_frame {
                        matched = Some(frame.clone());
                        break;
                    }
                    router.route(frame);
                }
            }
            if matched.is_some() {
                break;
            }
            if stream_ended {
                break;
            }
        }

        let msg = matched.ok_or_else(|| {
            CallFailure::Unusable(McpRpcError::Stream(format!(
                "HTTP MCP `{server_name}` `{method}` SSE stream ended without matching JSON-RPC response"
            )))
        })?;
        match extract_rpc_result(msg) {
            Ok(value) => Ok(value),
            Err(err) => Err(CallFailure::Rpc { status: None, err }),
        }
    }
}

/// One stdio JSON-RPC request: parks the oneshot before writing and classifies the answer.
/// `Deadline::Standing` (the listen stream) waits forever for the server's graceful end.
#[allow(clippy::too_many_arguments)] // one-shot internal writer; each handle is distinct state
async fn stdio_request(
    server_name: &str,
    method: &str,
    params: Value,
    deadline: Deadline,
    stdin: &Arc<Mutex<ChildStdin>>,
    router: &InboundRouter,
    next_id: &AtomicU64,
    call_timeout: Duration,
) -> Result<Value, CallFailure> {
    let req_id = next_id.fetch_add(1, Ordering::Relaxed);
    if method == "subscriptions/listen" {
        // The active subscription id defaults to the listen request's own id.
        router.set_subscription(req_id.to_string());
    }
    let payload = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": method,
        "params": params,
    });
    // Park the oneshot BEFORE writing: the reader may resolve within microseconds.
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = router
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(req_id, tx);
    }
    if let Err(write_err) = write_stdio_frame(stdin, &payload, server_name, method).await {
        let mut guard = router
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&req_id);
        return Err(CallFailure::Fatal(write_err));
    }

    let received = match deadline {
        Deadline::Standing => Ok(rx.await),
        Deadline::Call => tokio::time::timeout(call_timeout, rx).await.map_err(|_| ()),
        Deadline::At(at) => tokio::time::timeout_at(at, rx).await.map_err(|_| ()),
    };
    let msg = match received {
        Ok(Ok(msg)) => msg,
        Ok(Err(_recv)) => {
            // Reader task failed the pending map (server died).
            return Err(CallFailure::Fatal(ToolsError::CodeSandbox {
                message: format!("MCP `{server_name}` closed stdout while awaiting `{method}`"),
            }));
        }
        Err(()) => {
            let mut guard = router
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(&req_id);
            return Err(CallFailure::Timeout(ToolsError::CodeSandbox {
                message: format!("MCP `{server_name}` timed out awaiting `{method}` response"),
            }));
        }
    };
    match extract_rpc_result(msg) {
        Ok(value) => Ok(value),
        Err(err) => Err(CallFailure::Rpc { status: None, err }),
    }
}

/// Incremental, CRLF-tolerant `text/event-stream` parser: `feed` accepts arbitrary byte chunks
/// and emits complete `(event, data)` frames on blank-line boundaries.
#[derive(Default)]
struct SseFrameParser {
    buf: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
}

impl SseFrameParser {
    /// Bytes buffered since the last complete line (bounds a stream without newlines).
    fn pending_bytes(&self) -> usize {
        self.buf.len()
    }

    fn feed(&mut self, chunk: &[u8], out: &mut Vec<(Option<String>, String)>) {
        self.buf.extend_from_slice(chunk);
        while let Some(idx) = self.buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.buf.drain(..=idx).collect();
            let mut line =
                String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]).into_owned();
            if line.ends_with('\r') {
                line.pop();
            }
            self.handle_line(&line, out);
        }
    }

    fn finish(&mut self, out: &mut Vec<(Option<String>, String)>) {
        if !self.buf.is_empty() {
            let rest = String::from_utf8_lossy(&self.buf).into_owned();
            self.buf.clear();
            self.handle_line(&rest, out);
        }
        self.flush_event(out);
    }

    fn handle_line(&mut self, line: &str, out: &mut Vec<(Option<String>, String)>) {
        if line.is_empty() {
            self.flush_event(out);
            return;
        }
        if line.starts_with(':') {
            return; // comment / heartbeat
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = Some(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            self.data_lines
                .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
        // `id:`/`retry:` and unknown fields are ignored (client never reconnects by id).
    }

    fn flush_event(&mut self, out: &mut Vec<(Option<String>, String)>) {
        if self.data_lines.is_empty() {
            self.event = None;
            return;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        out.push((self.event.take(), data));
    }
}

/// Splits one inbound frame into the messages it carries: a JSON array is a batch, anything
/// else is a single message.
fn frame_elements(msg: &Value) -> Vec<&Value> {
    match msg {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    }
}

/// `notifications/*/list_changed` from a server: its catalog must be re-queried before next use.
fn is_catalog_changed_notification(msg: &Value) -> bool {
    matches!(
        msg.get("method").and_then(Value::as_str),
        Some(
            "notifications/tools/list_changed"
                | "tools/list_changed"
                | "notifications/resources/list_changed"
                | "resources/list_changed"
                | "notifications/resources/templates/list_changed"
                | "resources/templates/list_changed"
                | "notifications/prompts/list_changed"
                | "prompts/list_changed"
        )
    )
}

/// `notifications/subscriptions/acknowledged`: names the active listen subscription.
fn is_subscription_acknowledged_notification(msg: &Value) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("notifications/subscriptions/acknowledged")
}

/// The id an acknowledgement names (`params.subscriptionId`, or its `_meta` spelling).
fn subscription_acknowledged_id(msg: &Value) -> Option<String> {
    msg.get("params")
        .and_then(|params| {
            params.get("subscriptionId").or_else(|| {
                params
                    .get("_meta")
                    .and_then(|meta| meta.get("io.modelcontextprotocol/subscriptionId"))
            })
        })
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// The subscription id a list-changed notification claims, when it carries one.
fn list_changed_subscription_id(msg: &Value) -> Option<&str> {
    msg.get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get("io.modelcontextprotocol/subscriptionId"))
        .and_then(Value::as_str)
}

/// Wraps an [`McpRpcError`] in the caller-facing [`ToolsError`].
fn rpc_tools_error(
    era: &ProtocolEra,
    server_name: &str,
    method: &str,
    uri: Option<&str>,
    err: &McpRpcError,
) -> ToolsError {
    ToolsError::CodeSandbox {
        message: rpc_error_text(era, server_name, method, uri, err),
    }
}

/// One JSON-RPC failure, keeping the code and `data` so the 2026-07-28 codes can be explained.
#[derive(Debug, Clone, PartialEq)]
enum McpRpcError {
    /// The server answered with a JSON-RPC `error` object.
    Rpc {
        code: i64,
        message: String,
        data: Value,
    },
    /// The response stream/body could not produce a JSON-RPC response at all.
    Stream(String),
}

/// How one wire request failed, before it is turned into a [`ToolsError`].
///
/// Kept structural (status/response-shape) so the connect probe can tell "older server"
/// (fall back to `initialize`) from a genuinely broken transport (fail the connect).
enum CallFailure {
    /// A JSON-RPC error; `status` is the HTTP status when it arrived as a non-2xx body.
    Rpc {
        status: Option<u16>,
        err: McpRpcError,
    },
    /// A 2xx answer whose body was not a usable JSON-RPC response.
    Unusable(McpRpcError),
    /// The request deadline expired.
    Timeout(ToolsError),
    /// A non-2xx HTTP status whose body was not a JSON-RPC error object.
    Http { status: u16, body: String },
    /// A transport-level failure (write, header phase, auth).
    Fatal(ToolsError),
}

/// Wire shape one request must use; the probe forces the modern shape before the era is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireShape {
    /// The era stored on the transport.
    Era,
    /// The 2026-07-28 shape regardless of the stored era.
    Modern,
}

/// Verdict of the one `server/discover` probe.
enum ProbeOutcome {
    /// The server answered a modern discover result; it is kept as the capability source.
    Modern(Value),
    /// Not a modern server: fall back to the 2025-era `initialize` handshake.
    Legacy,
}

fn extract_rpc_result(mut msg: Value) -> Result<Value, McpRpcError> {
    if let Some(err_obj) = msg.get("error")
        && !err_obj.is_null()
    {
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error")
            .to_string();
        return Err(McpRpcError::Rpc {
            code,
            message,
            data: err_obj.get("data").cloned().unwrap_or(Value::Null),
        });
    }
    Ok(msg.get_mut("result").map_or(Value::Null, Value::take))
}

/// Parses a non-2xx HTTP body that holds a JSON-RPC error object.
fn parse_rpc_error_body(body: &str) -> Option<McpRpcError> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    let err = value.get("error")?;
    if err.is_null() {
        return None;
    }
    Some(McpRpcError::Rpc {
        code: err.get("code").and_then(Value::as_i64)?,
        message: err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error")
            .to_string(),
        data: err.get("data").cloned().unwrap_or(Value::Null),
    })
}

/// `HTTP <status>` message used when a non-2xx body carried no JSON-RPC error.
fn http_status_error(server_name: &str, method: &str, status: u16, body: &str) -> ToolsError {
    ToolsError::CodeSandbox {
        message: format!("HTTP MCP `{server_name}` `{method}` returned HTTP {status}: {body}"),
    }
}

/// Statuses a probe treats as "this server does not speak 2026-07-28" (D2).
fn legacy_probe_status(status: u16) -> bool {
    matches!(status, 400 | 404 | 405 | 415 | 422)
}

/// Verdict for a 2xx probe result.
fn probe_result_verdict(result: Value) -> ProbeOutcome {
    let modern = result
        .get("supportedVersions")
        .and_then(Value::as_array)
        .is_some_and(|versions| {
            versions
                .iter()
                .any(|version| version.as_str() == Some(MODERN_PROTOCOL_VERSION))
        });
    if modern {
        ProbeOutcome::Modern(result)
    } else {
        ProbeOutcome::Legacy
    }
}

/// Whether a `-32022` `data.supported` list names a version the legacy path speaks.
fn lists_legacy_version(data: &Value) -> bool {
    data.get("supported")
        .and_then(Value::as_array)
        .is_some_and(|versions| {
            versions.iter().filter_map(Value::as_str).any(|version| {
                version != MODERN_PROTOCOL_VERSION
                    && NegotiatedProtocolVersion::parse(version).is_some()
            })
        })
}

/// Keys of the capabilities a `-32021` error names; the spec nests them, so both shapes work.
fn capability_keys(data: &Value) -> Vec<String> {
    for field in ["requiredClientCapabilities", "requiredCapabilities"] {
        if let Some(object) = data.get(field).and_then(Value::as_object) {
            return object.keys().cloned().collect();
        }
    }
    data.as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

/// Builds the user-facing message for one failed request, era-aware (D9).
fn rpc_error_text(
    era: &ProtocolEra,
    server_name: &str,
    method: &str,
    uri: Option<&str>,
    err: &McpRpcError,
) -> String {
    let (code, message, data) = match err {
        McpRpcError::Rpc {
            code,
            message,
            data,
        } => (*code, message.as_str(), data),
        // Stream failures already carry their full transport message.
        McpRpcError::Stream(text) => return text.clone(),
    };
    let prefix = format!("MCP `{server_name}` `{method}` error: ");
    if matches!(era, ProtocolEra::Legacy { .. }) {
        return format!("{prefix}{message} [code {code}]");
    }
    match code {
        INVALID_PARAMS if method == "resources/read" => {
            let uri = uri.unwrap_or_default();
            format!("{prefix}resource not found: {uri} ({message}) [code {code}]")
        }
        UNSUPPORTED_PROTOCOL_VERSION => {
            let supported = data
                .get("supported")
                .and_then(Value::as_array)
                .map(|versions| {
                    versions
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let requested = data
                .get("requested")
                .and_then(Value::as_str)
                .unwrap_or(MODERN_PROTOCOL_VERSION);
            format!(
                "{prefix}{message}; the server supports protocol versions [{supported}] but not {requested} [code {code}]"
            )
        }
        MISSING_REQUIRED_CLIENT_CAPABILITY => {
            let keys = capability_keys(data);
            let hint = if keys.iter().any(|key| key == "elicitation") {
                "run tekvra with a question host attached (TUI or app-server session) so the server's questions can be answered".to_string()
            } else if keys.iter().any(|key| key == "sampling") {
                format!(
                    "enable `[experimental] mcp_sampling = true` and `[mcp_servers.{server_name}] sampling = true`"
                )
            } else if keys.is_empty() {
                "the server requires client capabilities tekvra does not provide".to_string()
            } else {
                format!("tekvra does not provide {}", keys.join(", "))
            };
            format!("{prefix}{message} ({hint}) [code {code}]")
        }
        HEADER_MISMATCH => {
            format!("{prefix}{message} (this is a tekvra bug, please report it) [code {code}]")
        }
        _ => format!("{prefix}{message} [code {code}]"),
    }
}

fn parse_tool_descriptors(server_name: &str, result: &Value) -> Vec<McpToolDescriptor> {
    /// Char bound on the tool `title` kept from `tools/list`.
    const TITLE_MAX_CHARS: usize = 256;
    /// Byte bound on the JSON of kept `annotations` (dropped above, or when not an object).
    const ANNOTATIONS_MAX_BYTES: usize = 4096;
    /// Byte bound on the JSON of a kept `outputSchema` (dropped above).
    const OUTPUT_SCHEMA_MAX_BYTES: usize = 16 * 1024;
    let Some(items) = result.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let input_schema = item
            .get("inputSchema")
            .or_else(|| item.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(|text| truncate_chars(text, TITLE_MAX_CHARS));
        let annotations = item.get("annotations").and_then(|value| {
            (value.is_object()
                && serde_json::to_string(value)
                    .is_ok_and(|text| text.len() <= ANNOTATIONS_MAX_BYTES))
            .then(|| value.clone())
        });
        let output_schema = item
            .get("outputSchema")
            .or_else(|| item.get("output_schema"))
            .filter(|value| {
                serde_json::to_string(value).is_ok_and(|text| text.len() <= OUTPUT_SCHEMA_MAX_BYTES)
            })
            .cloned();
        out.push(McpToolDescriptor {
            server: server_name.to_string(),
            tool: name.to_string(),
            description,
            input_schema,
            title,
            annotations,
            output_schema,
        });
    }
    out
}

/// Catalogs a server advertised, filled at handshake and replaced on refresh.
#[derive(Debug, Default, Clone)]
struct ServerCatalog {
    handshake: Option<ServerHandshake>,
    tools: Vec<McpToolDescriptor>,
    resources: Vec<McpResourceDescriptor>,
    resource_templates: Vec<McpResourceTemplateDescriptor>,
    prompts: Vec<McpPromptDescriptor>,
    /// Non-fatal resource / prompt list failures of the fill that produced this catalog.
    warnings: Vec<String>,
}

/// Capabilities a server announced in its `initialize` result.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ServerCapabilities {
    tools: bool,
    resources: bool,
    prompts: bool,
}

impl ServerCapabilities {
    fn advertised(init_result: &Value) -> Self {
        let has = |key: &str| {
            init_result
                .get("capabilities")
                .and_then(|caps| caps.get(key))
                .is_some_and(|cap| !cap.is_null() && cap.as_bool() != Some(false))
        };
        Self {
            tools: has("tools"),
            resources: has("resources"),
            prompts: has("prompts"),
        }
    }

    /// Whether the server advertised the capability `operation` needs.
    fn supports(self, operation: &str) -> bool {
        match operation {
            "tools/call" => true,
            "resources/read" => self.resources,
            "prompts/get" => self.prompts,
            _ => false,
        }
    }
}

fn capability_name(operation: &str) -> &'static str {
    match operation {
        "resources/read" => "resources",
        "prompts/get" => "prompts",
        _ => "tools",
    }
}

fn optional_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Cuts `value` to at most `max` chars on a char boundary (no partial UTF-8 sequences).
fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        value.chars().take(max).collect()
    }
}

fn parse_resource_descriptors(server_name: &str, items: &[Value]) -> Vec<McpResourceDescriptor> {
    let mut out: Vec<_> = items
        .iter()
        .filter_map(|item| {
            let uri = item.get("uri").and_then(Value::as_str)?;
            Some(McpResourceDescriptor {
                server: server_name.to_string(),
                uri: uri.to_string(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(uri)
                    .to_string(),
                description: optional_string(item, "description"),
                mime_type: optional_string(item, "mimeType"),
            })
        })
        .collect();
    out.sort_by(|a, b| a.uri.cmp(&b.uri));
    out.dedup_by(|a, b| a.uri == b.uri);
    out
}

fn parse_resource_template_descriptors(
    server_name: &str,
    items: &[Value],
) -> Vec<McpResourceTemplateDescriptor> {
    let mut out: Vec<_> = items
        .iter()
        .filter_map(|item| {
            let uri_template = item.get("uriTemplate").and_then(Value::as_str)?;
            Some(McpResourceTemplateDescriptor {
                server: server_name.to_string(),
                uri_template: uri_template.to_string(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(uri_template)
                    .to_string(),
                description: optional_string(item, "description"),
                mime_type: optional_string(item, "mimeType"),
            })
        })
        .collect();
    out.sort_by(|a, b| a.uri_template.cmp(&b.uri_template));
    out.dedup_by(|a, b| a.uri_template == b.uri_template);
    out
}

fn parse_prompt_descriptors(server_name: &str, items: &[Value]) -> Vec<McpPromptDescriptor> {
    let mut out: Vec<_> = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?;
            let arguments = item
                .get("arguments")
                .and_then(Value::as_array)
                .map(|args| {
                    args.iter()
                        .filter_map(|arg| {
                            let name = arg.get("name").and_then(Value::as_str)?;
                            Some(McpPromptArgument {
                                name: name.to_string(),
                                description: optional_string(arg, "description"),
                                required: arg.get("required").and_then(Value::as_bool),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(McpPromptDescriptor {
                server: server_name.to_string(),
                name: name.to_string(),
                description: optional_string(item, "description"),
                arguments,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    out
}

/// Picks the credential of an HTTP server: a resolved `bearer_token_env_var` wins; else a
/// stored OAuth entry issued for the server's canonical URI; else anonymous.
fn resolve_http_credential(
    server_name: &str,
    url: &str,
    bearer_token: Option<String>,
    oauth: &Option<Arc<McpOAuthStore>>,
) -> (HttpCredential, McpAuthStatus) {
    if let Some(token) = bearer_token {
        return (HttpCredential::Bearer(token), McpAuthStatus::BearerToken);
    }
    if let Some(store) = oauth
        && let Some(entry) = store.get(server_name)
        && canonical_server_uri(url).is_ok_and(|resource| entry.is_usable_for(&resource))
        && let Some(credential) =
            OAuthCredential::from_entry(server_name, &entry, Arc::clone(store))
    {
        return (HttpCredential::OAuth(credential), McpAuthStatus::OAuth);
    }
    (HttpCredential::None, McpAuthStatus::Unsupported)
}

/// Outcome of [`ConfiguredMcpGateway::reconnect_server`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpReconnect {
    /// Authentication state of the fresh transport.
    pub auth_status: McpAuthStatus,
    /// Tools the server advertised after the fresh handshake.
    pub tools: Vec<McpToolDescriptor>,
    /// Non-fatal catalog list failures of the fresh handshake.
    pub warnings: Vec<String>,
}

/// Outcome of [`ConfiguredMcpGateway::logout_server`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpLogout {
    /// Whether stored credentials existed and were removed.
    pub removed: bool,
    /// Whether a transport connected through those credentials was dropped.
    pub disconnected: bool,
}

/// Everything needed to connect one enabled server again after a sign-in.
struct ServerRecipe {
    cfg: McpServerConfig,
    cwd: PathBuf,
    agent_settings: AgentSettings,
    sampling_allowed: bool,
    client_capabilities: McpClientCapabilities,
    oauth: Option<Arc<McpOAuthStore>>,
}

/// Multi-server MCP client gateway bridging child `stdio` processes and Streamable HTTP endpoints.
///
/// The gateway is live: [`ConfiguredMcpGateway::login_server`] and
/// [`ConfiguredMcpGateway::reconnect_server`] swap one server's transport in place, so a running
/// session picks a sign-in up without restarting; every other server is untouched.
pub struct ConfiguredMcpGateway {
    transports: RwLock<BTreeMap<String, Arc<McpClientTransport>>>,
    /// Late-bound server→client hooks shared by every transport handler task.
    hooks: SharedMcpHooks,
    /// Authentication state per configured HTTP server (see [`McpAuthStatus`]).
    auth_statuses: RwLock<BTreeMap<String, McpAuthStatus>>,
    /// Connect recipe of every enabled server, keyed by name.
    recipes: BTreeMap<String, ServerRecipe>,
}

impl std::fmt::Debug for ConfiguredMcpGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let transports = self
            .transports
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let servers: Vec<&String> = transports.keys().collect();
        f.debug_struct("ConfiguredMcpGateway")
            .field("servers", &servers)
            .finish_non_exhaustive()
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ConfiguredMcpGateway>();
};

impl ConfiguredMcpGateway {
    /// Connects all enabled `[mcp_servers.<name>]` entries from trusted configuration.
    ///
    /// `experimental_mcp_sampling` gates the `sampling/createMessage` server→client capability
    /// globally (per-server `[mcp_servers.<name>.sampling]` opts in additionally).
    ///
    /// Individual server failures are recorded in [`McpStartupReport::warnings`] without aborting
    /// the remaining servers or crashing CLI startup. The gateway is returned even when no server
    /// connected, so an auth-required server can still be signed in from a running session.
    pub async fn connect_all(
        servers: &IndexMap<String, McpServerConfig>,
        cwd: &Path,
        agent_settings: &AgentSettings,
        experimental_mcp_sampling: bool,
        oauth: Option<Arc<McpOAuthStore>>,
        client_capabilities: McpClientCapabilities,
    ) -> (Arc<Self>, McpStartupReport) {
        let mut transports = BTreeMap::new();
        let mut auth_statuses = BTreeMap::new();
        let mut recipes = BTreeMap::new();
        let mut report = McpStartupReport::default();
        let hooks: SharedMcpHooks = Arc::new(std::sync::Mutex::new(None));

        for (name, cfg) in servers {
            if !cfg.enabled {
                continue;
            }
            let recipe = ServerRecipe {
                cfg: cfg.clone(),
                cwd: cwd.to_path_buf(),
                agent_settings: agent_settings.clone(),
                sampling_allowed: experimental_mcp_sampling && cfg.sampling,
                client_capabilities,
                oauth: oauth.clone(),
            };
            match Self::connect_server(name, &recipe, &hooks).await {
                Ok((transport, auth_status)) => {
                    report.connected_servers.push(name.clone());
                    report.warnings.extend(transport.catalog_warnings());
                    transports.insert(name.clone(), Arc::new(transport));
                    auth_statuses.insert(name.clone(), auth_status);
                }
                Err((ToolsError::McpAuthRequired { message, .. }, auth_status)) => {
                    auth_statuses.insert(name.clone(), auth_status);
                    if auth_status == McpAuthStatus::BearerToken {
                        report
                            .warnings
                            .push(format!("MCP `{name}` unavailable: {message}"));
                    } else {
                        report.auth_required_servers.push(name.clone());
                        report.warnings.push(format!(
                            "MCP `{name}` requires sign-in — run {}",
                            login_command(name)
                        ));
                    }
                }
                Err((err, _)) => {
                    report
                        .warnings
                        .push(format!("MCP `{name}` unavailable: {err}"));
                }
            }
            recipes.insert(name.clone(), recipe);
        }

        let gateway = Arc::new(Self {
            transports: RwLock::new(transports),
            hooks,
            auth_statuses: RwLock::new(auth_statuses),
            recipes,
        });
        (gateway, report)
    }

    /// Connects one enabled server from `recipe`; `Err` pairs the failure with the
    /// authentication status to report for it.
    async fn connect_server(
        name: &str,
        recipe: &ServerRecipe,
        hooks: &SharedMcpHooks,
    ) -> Result<(McpClientTransport, McpAuthStatus), (ToolsError, McpAuthStatus)> {
        let ServerRecipe {
            cfg,
            cwd,
            agent_settings,
            sampling_allowed,
            client_capabilities,
            oauth,
        } = recipe;
        let handshake_timeout = cfg
            .startup_timeout_sec
            .filter(|&s| s > 0)
            .map_or(DEFAULT_HANDSHAKE_TIMEOUT, Duration::from_secs);
        let call_timeout = cfg
            .tool_timeout_sec
            .filter(|&s| s > 0)
            .map_or(DEFAULT_CALL_TIMEOUT, Duration::from_secs);
        let session_enabled = cfg.session.unwrap_or(true);

        if let Some(cmd) = cfg.command.as_deref().filter(|s| !s.trim().is_empty()) {
            return McpClientTransport::connect_stdio(StdioConnectParams {
                server_name: name,
                executable: cmd,
                args: &cfg.args,
                extra_env: &cfg.env,
                cwd,
                agent_settings,
                handshake_timeout,
                call_timeout,
                sampling_allowed: *sampling_allowed,
                client_capabilities: *client_capabilities,
                hooks: Arc::clone(hooks),
            })
            .await
            .map(|transport| (transport, McpAuthStatus::Unsupported))
            .map_err(|err| (err, McpAuthStatus::Unsupported));
        }
        let Some(url) = cfg.url.as_deref().filter(|s| !s.trim().is_empty()) else {
            return Err((
                ToolsError::invalid(format!(
                    "MCP server `{name}` is enabled but specifies neither `command` nor `url`"
                )),
                McpAuthStatus::Unsupported,
            ));
        };
        let bearer_token = cfg
            .bearer_token_env_var
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .and_then(|k| {
                cfg.env
                    .get(k)
                    .cloned()
                    .or_else(|| std::env::var(k).ok())
                    .filter(|v| !v.trim().is_empty())
            });
        let (credential, mut auth_status) = resolve_http_credential(name, url, bearer_token, oauth);
        McpClientTransport::connect_http(
            name,
            url,
            credential,
            session_enabled,
            *sampling_allowed,
            *client_capabilities,
            Arc::clone(hooks),
            handshake_timeout,
            call_timeout,
            cfg.http_header_timeout_sec
                .filter(|&s| s > 0)
                .map_or(HTTP_HEADER_TIMEOUT, Duration::from_secs),
            cfg.http_idle_timeout_sec
                .filter(|&s| s > 0)
                .map_or(HTTP_IDLE_CHUNK_TIMEOUT, Duration::from_secs),
        )
        .await
        .map(|transport| (transport, auth_status))
        .map_err(|err| {
            if matches!(err, ToolsError::McpAuthRequired { .. })
                && auth_status != McpAuthStatus::BearerToken
            {
                auth_status = McpAuthStatus::NotLoggedIn;
            }
            (err, auth_status)
        })
    }

    /// Runs `f` on the transport map under its read lock (never held across an `await`).
    fn with_transports<R>(
        &self,
        f: impl FnOnce(&BTreeMap<String, Arc<McpClientTransport>>) -> R,
    ) -> R {
        f(&self
            .transports
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// The connect recipe of `server`; `Err` for a server that is not configured or disabled.
    fn recipe(&self, server: &str) -> Result<&ServerRecipe, ToolsError> {
        self.recipes.get(server).ok_or_else(|| {
            ToolsError::invalid(format!(
                "MCP server `{server}` is not configured or is disabled"
            ))
        })
    }

    /// The OAuth token store the gateway was started with; `Err` when it could not be loaded.
    fn oauth_store(&self, server: &str) -> Result<&Arc<McpOAuthStore>, ToolsError> {
        self.recipe(server)?.oauth.as_ref().ok_or_else(|| {
            ToolsError::invalid(format!(
                "MCP OAuth credentials for `{server}` are unavailable: the token store could not be loaded"
            ))
        })
    }

    /// Reconnects `server` from its recorded recipe — the OAuth credential is resolved again from
    /// the token store — and swaps the fresh transport in atomically. In-flight requests on the
    /// previous transport finish on it; on failure the previous transport and status stay.
    ///
    /// # Errors
    /// Returns [`ToolsError`] for an unknown server or when the fresh handshake fails.
    pub async fn reconnect_server(&self, server: &str) -> Result<McpReconnect, ToolsError> {
        let recipe = self.recipe(server)?;
        let (transport, auth_status) = Self::connect_server(server, recipe, &self.hooks)
            .await
            .map_err(|(err, _)| err)?;
        let transport = Arc::new(transport);
        let reconnect = McpReconnect {
            auth_status,
            tools: transport.catalog_list(|catalog| &catalog.tools),
            warnings: transport.catalog_warnings(),
        };
        drop(
            self.transports
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(server.to_string(), Arc::clone(&transport)),
        );
        self.auth_statuses
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(server.to_string(), auth_status);
        Ok(reconnect)
    }

    /// Runs the browser sign-in for HTTP `server` (discovery, client registration, PKCE loopback
    /// authorization, token store: see [`login`]) and reconnects it, so its tools are callable
    /// without a restart. `on_url` receives the authorization URL once it is known.
    ///
    /// # Errors
    /// Returns [`ToolsError`] naming the failing step (unknown server, unavailable token store,
    /// denied or timed-out authorization, failed reconnect); nothing is swapped in on failure.
    pub async fn login_server(
        &self,
        server: &str,
        scopes: Option<Vec<String>>,
        timeout: Duration,
        on_url: Option<AuthorizationUrlSink>,
    ) -> Result<McpReconnect, ToolsError> {
        let recipe = self.recipe(server)?;
        let store = self.oauth_store(server)?;
        login(
            server,
            &recipe.cfg,
            store,
            LoginOptions {
                scopes,
                timeout,
                on_url,
            },
        )
        .await
        .map_err(|err| ToolsError::invalid(err.to_string()))?;
        self.reconnect_server(server).await
    }

    /// Removes the stored OAuth credentials (tokens and client registration) of `server`. A
    /// server connected through those credentials is disconnected and reported as
    /// [`McpAuthStatus::NotLoggedIn`]; a server connected through `bearer_token_env_var` or
    /// without credentials keeps its transport.
    ///
    /// # Errors
    /// Returns [`ToolsError`] for an unknown server or when the store cannot be written.
    pub async fn logout_server(&self, server: &str) -> Result<McpLogout, ToolsError> {
        let store = self.oauth_store(server)?;
        let removed = store
            .remove(server)
            .map_err(|err| ToolsError::invalid(err.to_string()))?;
        let was_oauth = self
            .auth_statuses
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(server)
            == Some(&McpAuthStatus::OAuth);
        let mut logout = McpLogout {
            removed,
            disconnected: false,
        };
        if removed && was_oauth {
            drop(
                self.transports
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(server),
            );
            self.auth_statuses
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(server.to_string(), McpAuthStatus::NotLoggedIn);
            logout.disconnected = true;
        }
        Ok(logout)
    }

    /// Re-queries every catalog of `server_name` (`tools/list` plus the resource/prompt lists it
    /// advertises) and atomically replaces its shared catalog; other servers are untouched.
    ///
    /// # Errors
    /// Returns [`ToolsError`] if `server_name` is disconnected, the refresh times out, or
    /// `tools/list` fails.
    pub async fn refresh_server_catalog(
        &self,
        server_name: &str,
    ) -> Result<Vec<McpToolDescriptor>, ToolsError> {
        let transport = self.transport(server_name)?;
        tokio::time::timeout(
            transport.call_timeout(),
            transport.refresh_catalog(server_name),
        )
        .await
        .map_err(|_| ToolsError::CodeSandbox {
            message: format!("MCP `{server_name}` `tools/list` refresh timed out"),
        })??;
        Ok(self.list_tools())
    }

    fn transport(&self, server: &str) -> Result<Arc<McpClientTransport>, ToolsError> {
        self.with_transports(|transports| transports.get(server).cloned())
            .ok_or_else(|| ToolsError::CodeSandbox {
                message: format!("MCP server `{server}` is not connected"),
            })
    }

    /// One multi round-trip request on `transport` (`resources/read` / `prompts/get`); the
    /// whole input conversation happens under the transport's single call window.
    async fn bounded_request(
        &self,
        transport: &Arc<McpClientTransport>,
        server: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, ToolsError> {
        let result = transport.request_mrtr(server, method, params).await?;
        if transport.take_catalog_dirty() {
            let _ = self.refresh_server_catalog(server).await;
        }
        Ok(result)
    }

    /// Returns `true` when no MCP servers are currently connected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.with_transports(BTreeMap::is_empty)
    }

    /// Returns the number of connected MCP servers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.with_transports(BTreeMap::len)
    }
}

#[async_trait]
impl McpGateway for ConfiguredMcpGateway {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        self.with_transports(|transports| {
            transports
                .values()
                .flat_map(|transport| transport.catalog_list(|catalog| &catalog.tools))
                .collect()
        })
    }
    fn list_resources(&self) -> Vec<McpResourceDescriptor> {
        self.with_transports(|transports| {
            transports
                .values()
                .flat_map(|transport| transport.catalog_list(|catalog| &catalog.resources))
                .collect()
        })
    }

    fn list_resource_templates(&self) -> Vec<McpResourceTemplateDescriptor> {
        self.with_transports(|transports| {
            transports
                .values()
                .flat_map(|transport| transport.catalog_list(|catalog| &catalog.resource_templates))
                .collect()
        })
    }

    fn list_prompts(&self) -> Vec<McpPromptDescriptor> {
        self.with_transports(|transports| {
            transports
                .values()
                .flat_map(|transport| transport.catalog_list(|catalog| &catalog.prompts))
                .collect()
        })
    }

    /// Version, identity, and bounded instructions of every connected server, sorted by name.
    fn server_infos(&self) -> Vec<McpServerInfo> {
        let mut infos: Vec<McpServerInfo> = self.with_transports(|transports| {
            transports
                .iter()
                .filter_map(|(server, transport)| {
                    transport.server_handshake().map(|handshake| McpServerInfo {
                        server: server.clone(),
                        protocol_version: handshake.protocol_version.as_str().to_string(),
                        server_name: handshake.server_name,
                        server_version: handshake.server_version,
                        instructions: handshake.instructions,
                    })
                })
                .collect()
        });
        infos.sort_by(|a, b| a.server.cmp(&b.server));
        infos
    }

    /// Authentication state of every configured HTTP server, sorted by name; `stdio` servers
    /// are absent.
    fn auth_statuses(&self) -> Vec<(String, McpAuthStatus)> {
        self.auth_statuses
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, status)| (name.clone(), *status))
            .collect()
    }

    async fn login_server(
        &self,
        server: &str,
        scopes: Option<Vec<String>>,
        timeout: Duration,
        on_url: Option<AuthorizationUrlSink>,
    ) -> Result<Vec<McpToolDescriptor>, ToolsError> {
        ConfiguredMcpGateway::login_server(self, server, scopes, timeout, on_url)
            .await
            .map(|reconnect| reconnect.tools)
    }

    async fn logout_server(&self, server: &str) -> Result<McpLogout, ToolsError> {
        ConfiguredMcpGateway::logout_server(self, server).await
    }

    fn check_support(&self, server: &str, operation: &str) -> Result<(), ToolsError> {
        let transport = self
            .with_transports(|transports| transports.get(server).cloned())
            .ok_or_else(|| {
                ToolsError::invalid(format!("MCP server `{server}` is not connected"))
            })?;
        if transport.capabilities().supports(operation) {
            return Ok(());
        }
        Err(ToolsError::invalid(format!(
            "MCP server `{server}` does not advertise the `{}` capability (needed for `{operation}`)",
            capability_name(operation)
        )))
    }

    /// Attaches server→client hooks (`sampling/createMessage`, `elicitation/create`, progress)
    /// that transport handler tasks consult for every subsequent server-initiated request.
    fn set_server_hooks(&self, hooks: Arc<McpServerHooks>) {
        *self
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hooks);
    }

    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, ToolsError> {
        let transport = self.transport(server)?;
        let token = transport.allocate_progress_token();
        let _tracked = transport.router().track_call(token, tool);
        let result = transport
            .request_mrtr(
                server,
                "tools/call",
                json!({
                    "name": tool,
                    "arguments": arguments,
                    "_meta": { "progressToken": token },
                }),
            )
            .await?;
        drop(_tracked);
        // The last progress value may still be coalesced; deliver it before the caller sees
        // the result so "the final value always arrives" holds at call completion.
        transport.router().flush_progress(tool).await;

        if transport.take_catalog_dirty() {
            let _ = self.refresh_server_catalog(server).await;
        }

        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(ToolsError::CodeSandbox {
                message: format!("MCP tool `{server}/{tool}` returned error: {result}"),
            });
        }

        Ok(result)
    }

    async fn read_resource(&self, server: &str, uri: &str) -> Result<Value, ToolsError> {
        let transport = self.transport(server)?;
        self.bounded_request(&transport, server, "resources/read", json!({ "uri": uri }))
            .await
    }

    async fn get_prompt(
        &self,
        server: &str,
        name: &str,
        arguments: Value,
    ) -> Result<Value, ToolsError> {
        let transport = self.transport(server)?;
        self.bounded_request(
            &transport,
            server,
            "prompts/get",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }
}

#[cfg(test)]
mod era_wire_tests {
    use super::*;

    fn hooks(elicitation: bool, sampling: bool) -> SharedMcpHooks {
        struct NoopSampler;
        #[async_trait::async_trait]
        impl crate::web_and_code::McpSamplingHook for NoopSampler {
            async fn sample(
                &self,
                _server: &str,
                _request_id: &Value,
                _params: &Value,
            ) -> Result<Value, String> {
                Ok(json!({}))
            }
        }
        struct NoopElicit;
        #[async_trait::async_trait]
        impl crate::web_and_code::McpElicitationHook for NoopElicit {
            async fn elicit(&self, _server: &str, _params: &Value) -> Result<Value, String> {
                Ok(json!({ "action": "decline" }))
            }
        }
        Arc::new(std::sync::Mutex::new(Some(Arc::new(McpServerHooks {
            sampling: sampling
                .then(|| Arc::new(NoopSampler) as Arc<dyn crate::web_and_code::McpSamplingHook>),
            elicitation: elicitation
                .then(|| Arc::new(NoopElicit) as Arc<dyn crate::web_and_code::McpElicitationHook>),
            progress: None,
        }))))
    }

    #[test]
    fn client_capabilities_follow_hooks_and_the_sampling_gate() {
        let empty: SharedMcpHooks = Arc::new(std::sync::Mutex::new(None));
        assert_eq!(client_capabilities(&empty, true), json!({}));
        let both = hooks(true, true);
        assert_eq!(
            client_capabilities(&both, true),
            json!({ "elicitation": { "form": {} }, "sampling": {} })
        );
        assert_eq!(
            client_capabilities(&both, false),
            json!({ "elicitation": { "form": {} } })
        );
        assert_eq!(
            client_capabilities(&hooks(true, false), true),
            json!({ "elicitation": { "form": {} } })
        );
    }

    #[test]
    fn header_values_stay_raw_only_when_header_safe() {
        assert_eq!(encode_header_value("echo"), "echo");
        assert_eq!(encode_header_value("file:///a b.txt"), "file:///a b.txt");
        assert_eq!(encode_header_value(""), "=?base64??=");
        assert_eq!(encode_header_value(" lead"), "=?base64?IGxlYWQ=?=");
        assert_eq!(encode_header_value("trail "), "=?base64?dHJhaWwg?=");
        assert_eq!(encode_header_value("bad\nname"), "=?base64?YmFkCm5hbWU=?=");
        assert_eq!(
            encode_header_value("=?base64?x?="),
            "=?base64?PT9iYXNlNjQ/eD89?="
        );
        assert_eq!(encode_header_value("héllo"), "=?base64?aMOpbGxv?=");
    }

    fn rpc(code: i64, message: &str, data: Value) -> McpRpcError {
        McpRpcError::Rpc {
            code,
            message: message.to_string(),
            data,
        }
    }

    #[test]
    fn rpc_error_text_maps_the_2026_codes() {
        let modern = ProtocolEra::Modern;
        assert_eq!(
            rpc_error_text(
                &modern,
                "srv",
                "resources/read",
                Some("file:///missing"),
                &rpc(INVALID_PARAMS, "no such resource", Value::Null)
            ),
            "MCP `srv` `resources/read` error: resource not found: file:///missing (no such resource) [code -32602]"
        );
        assert_eq!(
            rpc_error_text(
                &modern,
                "srv",
                "tools/list",
                None,
                &rpc(
                    UNSUPPORTED_PROTOCOL_VERSION,
                    "bad version",
                    json!({ "supported": ["2027-01-01"], "requested": "2026-07-28" })
                )
            ),
            "MCP `srv` `tools/list` error: bad version; the server supports protocol versions [2027-01-01] but not 2026-07-28 [code -32022]"
        );
        let elicit = rpc_error_text(
            &modern,
            "srv",
            "tools/call",
            None,
            &rpc(
                MISSING_REQUIRED_CLIENT_CAPABILITY,
                "missing capability",
                json!({ "requiredClientCapabilities": { "elicitation": {} } }),
            ),
        );
        assert!(elicit.contains("question host"), "{elicit}");
        assert!(elicit.ends_with("[code -32021]"), "{elicit}");
        let sampling = rpc_error_text(
            &modern,
            "srv",
            "tools/call",
            None,
            &rpc(
                MISSING_REQUIRED_CLIENT_CAPABILITY,
                "missing capability",
                json!({ "requiredClientCapabilities": { "sampling": {} } }),
            ),
        );
        assert!(sampling.contains("mcp_sampling"), "{sampling}");
        assert!(
            sampling.contains("[mcp_servers.srv] sampling = true"),
            "{sampling}"
        );
        let other = rpc_error_text(
            &modern,
            "srv",
            "tools/call",
            None,
            &rpc(
                MISSING_REQUIRED_CLIENT_CAPABILITY,
                "missing capability",
                json!({ "requiredClientCapabilities": { "roots": {}, "tasks": {} } }),
            ),
        );
        assert!(
            other.contains("tekvra does not provide roots, tasks"),
            "{other}"
        );
        assert_eq!(
            rpc_error_text(
                &modern,
                "srv",
                "tools/call",
                None,
                &rpc(HEADER_MISMATCH, "header mismatch", Value::Null)
            ),
            "MCP `srv` `tools/call` error: header mismatch (this is a tekvra bug, please report it) [code -32020]"
        );
        assert_eq!(
            rpc_error_text(
                &modern,
                "srv",
                "tools/call",
                None,
                &rpc(-32603, "boom", Value::Null)
            ),
            "MCP `srv` `tools/call` error: boom [code -32603]"
        );
        assert_eq!(
            rpc_error_text(
                &ProtocolEra::Legacy {
                    version: "2025-11-25".to_string()
                },
                "srv",
                "tools/call",
                None,
                &rpc(-32603, "boom", Value::Null)
            ),
            "MCP `srv` `tools/call` error: boom [code -32603]"
        );
        assert_eq!(
            rpc_error_text(
                &modern,
                "srv",
                "tools/list",
                None,
                &McpRpcError::Stream("stream broke".to_string())
            ),
            "stream broke"
        );
    }
}

#[cfg(test)]
mod mrtr_and_listen_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn result_type_classification_is_exact() {
        assert_eq!(classify_result(&json!({})), ResultKind::Complete);
        assert_eq!(
            classify_result(&json!({ "resultType": "complete" })),
            ResultKind::Complete
        );
        assert_eq!(
            classify_result(&json!({ "resultType": "input_required" })),
            ResultKind::InputRequired
        );
        assert_eq!(
            classify_result(&json!({ "resultType": "task" })),
            ResultKind::Task
        );
        assert_eq!(
            classify_result(&json!({ "resultType": "compressed" })),
            ResultKind::Unknown("compressed".to_string())
        );
        assert_eq!(
            classify_result(&json!({ "resultType": 7 })),
            ResultKind::Unknown("7".to_string())
        );
    }

    #[test]
    fn broken_stream_errors_are_recognized_for_idempotent_methods_only() {
        let ended = ToolsError::CodeSandbox {
            message:
                "HTTP MCP `s` `tools/list` SSE stream ended without matching JSON-RPC response"
                    .to_string(),
        };
        let read = ToolsError::CodeSandbox {
            message: "HTTP MCP `s` `tools/list` SSE stream read failed: reset".to_string(),
        };
        let idle = ToolsError::CodeSandbox {
            message: "HTTP MCP `s` `tools/list` SSE stream idle timeout".to_string(),
        };
        assert!(is_broken_stream_error(&ended));
        assert!(is_broken_stream_error(&read));
        assert!(!is_broken_stream_error(&idle));
        assert!(is_idempotent_method("tools/list"));
        assert!(is_idempotent_method("resources/read"));
        assert!(is_idempotent_method("prompts/get"));
        assert!(!is_idempotent_method("tools/call"));
        assert!(is_mrtr_method("tools/call"));
        assert!(!is_mrtr_method("tools/list"));
    }

    struct AlwaysQuick(AtomicUsize);

    #[async_trait]
    impl ListenAttempt for AlwaysQuick {
        async fn attempt(&self, _policy: &ListenPolicy) -> ListenEnd {
            self.0.fetch_add(1, Ordering::Relaxed);
            ListenEnd::Quick
        }
    }

    #[tokio::test]
    async fn quick_listen_ends_back_off_then_give_up() {
        let policy = ListenPolicy {
            backoff_initial: Duration::from_millis(1),
            backoff_max: Duration::from_millis(4),
            stable_after: Duration::from_secs(60),
            max_quick_ends: 3,
            idle: Duration::from_secs(60),
            frame_max: LISTEN_FRAME_MAX,
        };
        let fake = AlwaysQuick(AtomicUsize::new(0));
        assert_eq!(run_listen_loop(&policy, &fake).await, ListenExit::GaveUp);
        assert_eq!(fake.0.load(Ordering::Relaxed), 3);
    }
}
