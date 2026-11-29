//! SSRF-safe outbound `webfetch` client (validating DNS and redirects hop-by-hop) and
//! isolated Monty Python `code` sandbox + prompt-cache-stable `McpGateway`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ipnet::IpNet;
use monty::{MontyRun, RunProgress};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult,
    ObjectRef, PrintWriter, PrintWriterCallback, ResourceLimits, ResourceTracker,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value, json};
use tekvra_protocol::ToolOutput;
use tokio::sync::{mpsc, oneshot};

use crate::ToolsError;
use crate::mcp_client::{McpLogout, McpServerInfo};
use crate::mcp_oauth::{AuthorizationUrlSink, McpAuthStatus, login_command};

const MAX_REDIRECT_HOPS: usize = 5;
const MAX_WEBFETCH_BYTES: usize = 512 * 1024;
const MONTY_MAX_MEMORY: usize = 32 * 1024 * 1024;
const MONTY_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns `true` when `ip` belongs to loopback, link-local, cloud metadata (`169.254.0.0/16`),
/// private RFC1918, IPv6 ULA (`fc00::/7`), CGNAT (`100.64.0.0/10`), unspecified, or multicast space.
#[must_use]
pub fn is_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_blocked_v4(mapped_v4);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

const fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_multicast()
        || is_cgnat
        || is_benchmark
}

/// Outbound HTTP/HTTPS fetcher enforcing DNS + per-redirect SSRF checks and reading proxy env
/// strictly from the host process environment (never from `.env` files).
#[derive(Debug, Clone)]
pub struct SafeWebFetcher {
    allowlisted_hosts: Vec<String>,
    allowlisted_cidrs: Vec<IpNet>,
}

impl SafeWebFetcher {
    /// Constructs a [`SafeWebFetcher`] from `AgentSettings::webfetch_allow_private_hosts`.
    #[must_use]
    pub fn new(allowlist_entries: &[String]) -> Self {
        let mut hosts = Vec::new();
        let mut cidrs = Vec::new();
        for entry in allowlist_entries {
            let trimmed = entry.trim();
            if let Ok(net) = trimmed.parse::<IpNet>() {
                cidrs.push(net);
            } else if let Ok(ip) = trimmed.parse::<IpAddr>() {
                cidrs.push(IpNet::from(ip));
            } else if !trimmed.is_empty() {
                hosts.push(trimmed.to_ascii_lowercase());
            }
        }
        Self {
            allowlisted_hosts: hosts,
            allowlisted_cidrs: cidrs,
        }
    }

    /// Fetches `raw_url` after validating DNS and manually validating every redirect hop.
    ///
    /// # Errors
    /// Returns [`ToolsError::WebFetch`] if any target or redirect resolves to a blocked private/loopback/metadata IP.
    pub async fn fetch(&self, raw_url: &str) -> Result<ToolOutput, ToolsError> {
        self.fetch_with_hop_check(raw_url, &|_| Ok(())).await
    }

    /// Fetches `raw_url` exactly like [`fetch`](Self::fetch), additionally invoking `check`
    /// with the host of every hop (the requested URL and each redirect target) before DNS
    /// resolution, so callers can enforce their own per-host policy on top of the SSRF checks.
    ///
    /// # Errors
    /// Returns the error produced by `check` for a denied hop, or [`ToolsError::WebFetch`] as for [`fetch`](Self::fetch).
    pub async fn fetch_with_hop_check(
        &self,
        raw_url: &str,
        check: &(dyn Fn(&str) -> Result<(), ToolsError> + Send + Sync),
    ) -> Result<ToolOutput, ToolsError> {
        let mut current = url::Url::parse(raw_url).map_err(|e| ToolsError::WebFetch {
            message: format!("invalid URL `{raw_url}`: {e}"),
        })?;

        for hop in 0..=MAX_REDIRECT_HOPS {
            let scheme = current.scheme();
            if scheme != "http" && scheme != "https" {
                return Err(ToolsError::WebFetch {
                    message: format!("unsupported URL scheme `{scheme}` (expected http or https)"),
                });
            }
            let host = current
                .host_str()
                .ok_or_else(|| ToolsError::WebFetch {
                    message: format!("URL `{current}` is missing a host"),
                })?
                .to_string();
            check(&host)?;
            let port = current.port_or_known_default().unwrap_or(80);

            let resolved_addrs = self.resolve_and_validate(&host, port).await?;

            // Build hop client with redirects disabled and resolved safe IPs pinned to prevent DNS rebinding!
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .user_agent(format!("tekvra/{}", env!("CARGO_PKG_VERSION")));
            if current
                .host()
                .is_some_and(|h| matches!(h, url::Host::Domain(_)))
            {
                builder = builder.resolve_to_addrs(&host, &resolved_addrs);
            }
            let client = builder.build().map_err(|e| ToolsError::WebFetch {
                message: format!("failed building HTTP client: {e}"),
            })?;

            let resp =
                client
                    .get(current.clone())
                    .send()
                    .await
                    .map_err(|e| ToolsError::WebFetch {
                        message: format!("GET `{current}` failed: {e}"),
                    })?;

            let status = resp.status();
            if status.is_redirection() {
                if hop == MAX_REDIRECT_HOPS {
                    return Err(ToolsError::WebFetch {
                        message: format!("exceeded maximum redirect hops ({MAX_REDIRECT_HOPS})"),
                    });
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| ToolsError::WebFetch {
                        message: format!("redirect {} missing Location header", status.as_u16()),
                    })?;
                current = current.join(loc).map_err(|e| ToolsError::WebFetch {
                    message: format!("invalid redirect Location `{loc}`: {e}"),
                })?;
                continue;
            }

            let bytes = resp.bytes().await.map_err(|e| ToolsError::WebFetch {
                message: format!("failed reading response body: {e}"),
            })?;
            let truncated = bytes.len() > MAX_WEBFETCH_BYTES;
            let slice = &bytes[..bytes.len().min(MAX_WEBFETCH_BYTES)];
            let mut text = String::from_utf8_lossy(slice).into_owned();
            if truncated {
                text.push_str("\n...[webfetch body truncated at 512 KiB]");
            }
            return Ok(ToolOutput::Text {
                text: format!("HTTP {} {current}\n\n{text}", status.as_u16()),
            });
        }

        Err(ToolsError::WebFetch {
            message: "redirect loop aborted".to_string(),
        })
    }

    async fn resolve_and_validate(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Vec<SocketAddr>, ToolsError> {
        let host_unbracketed = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let host_allowed = self
            .allowlisted_hosts
            .iter()
            .any(|h| h == &host_unbracketed.to_ascii_lowercase());

        let addrs: Vec<SocketAddr> = if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            tokio::net::lookup_host((host_unbracketed, port))
                .await
                .map_err(|e| ToolsError::WebFetch {
                    message: format!("DNS lookup failed for `{host}`: {e}"),
                })?
                .collect()
        };

        if addrs.is_empty() {
            return Err(ToolsError::WebFetch {
                message: format!("DNS lookup returned no addresses for `{host}`"),
            });
        }

        for sock in &addrs {
            let ip = sock.ip();
            let ip_allowed =
                host_allowed || self.allowlisted_cidrs.iter().any(|net| net.contains(&ip));
            if !ip_allowed && is_blocked_ssrf_ip(ip) {
                return Err(ToolsError::WebFetch {
                    message: format!(
                        "blocked SSRF request to `{host}` resolving to restricted IP `{ip}`"
                    ),
                });
            }
        }
        Ok(addrs)
    }
}

/// Metadata describing an external MCP server tool discoverable inside `code` via `mcp_list()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolDescriptor {
    /// MCP server identifier.
    pub server: String,
    /// Tool name on that server.
    pub tool: String,
    /// Short tool description.
    pub description: String,
    /// JSON Schema for input parameters.
    pub input_schema: Value,
    /// Optional human-readable title, cut to 256 chars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Raw tool annotations, kept only as an object whose JSON is ≤ 4 KiB. Never interpreted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
    /// JSON Schema for output, dropped when it exceeds 16 KiB.
    #[serde(
        default,
        rename = "outputSchema",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<Value>,
}

/// Authorization name used for `mcp_read` calls (`ToolAction::McpCall` pseudo-tool).
pub const MCP_READ_AUTH_NAME: &str = "resources/read";
/// Authorization name used for `mcp_get_prompt` calls (`ToolAction::McpCall` pseudo-tool).
pub const MCP_PROMPT_AUTH_NAME: &str = "prompts/get";
/// Default per-content character bound for `mcp_read` when `max_chars` is omitted.
pub const MCP_READ_DEFAULT_CHARS: usize = 64 * 1024;
/// Hard per-content character bound for `mcp_read` (larger requests are clamped).
pub const MCP_READ_MAX_CHARS: usize = 256 * 1024;
/// Total character budget across every `text` content of one `mcp_read` result.
pub const MCP_READ_TOTAL_CHARS: usize = 256 * 1024;
/// Total text budget for one `mcp_get_prompt` result.
pub const MCP_PROMPT_MAX_BYTES: usize = 1024 * 1024;

/// One MCP resource advertised by a server (`resources/list`), reachable from `code` via `mcp_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceDescriptor {
    /// MCP server identifier.
    pub server: String,
    /// Resource URI.
    pub uri: String,
    /// Human-readable name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// MIME type when the server declares one.
    pub mime_type: Option<String>,
}

/// One MCP resource template advertised by a server (`resources/templates/list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceTemplateDescriptor {
    /// MCP server identifier.
    pub server: String,
    /// URI template (RFC 6570), for example `file:///{+path}`.
    pub uri_template: String,
    /// Human-readable name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// MIME type when the server declares one.
    pub mime_type: Option<String>,
}

/// One argument accepted by an MCP prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    /// Argument name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Whether the server requires the argument.
    pub required: Option<bool>,
}

/// One MCP prompt advertised by a server (`prompts/list`), reachable from `code` via `mcp_get_prompt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptDescriptor {
    /// MCP server identifier.
    pub server: String,
    /// Prompt name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Declared arguments.
    pub arguments: Vec<McpPromptArgument>,
}

/// Prompt-cache-stable MCP gateway: connecting, disconnecting, or calling MCP servers happens behind
/// this interface via the isolated `code` tool so top-level LLM `ToolDefinition`s never mutate!
#[async_trait]
pub trait McpGateway: Send + Sync {
    /// Lists currently connected MCP tools.
    fn list_tools(&self) -> Vec<McpToolDescriptor>;

    /// Lists resources of connected servers (discovered at connect time); empty unless cataloged.
    fn list_resources(&self) -> Vec<McpResourceDescriptor> {
        Vec::new()
    }

    /// Lists resource templates of connected servers; empty unless cataloged.
    fn list_resource_templates(&self) -> Vec<McpResourceTemplateDescriptor> {
        Vec::new()
    }

    /// Lists prompts of connected servers; empty unless cataloged.
    fn list_prompts(&self) -> Vec<McpPromptDescriptor> {
        Vec::new()
    }

    /// Version, identity, and instructions of connected servers; empty for gateways that do
    /// not report a handshake.
    fn server_infos(&self) -> Vec<McpServerInfo> {
        Vec::new()
    }

    /// Authentication state of each configured HTTP server, sorted by name; empty for
    /// gateways without HTTP servers.
    fn auth_statuses(&self) -> Vec<(String, McpAuthStatus)> {
        Vec::new()
    }

    /// Runs the browser sign-in for HTTP `server` (discovery, registration, PKCE loopback login,
    /// token store) and swaps a fresh connected transport in, returning its tools; `on_url`
    /// receives the authorization URL once known. Unsupported by default.
    async fn login_server(
        &self,
        server: &str,
        scopes: Option<Vec<String>>,
        timeout: Duration,
        on_url: Option<AuthorizationUrlSink>,
    ) -> Result<Vec<McpToolDescriptor>, ToolsError> {
        let _ = (server, scopes, timeout, on_url);
        Err(ToolsError::invalid(
            "this gateway cannot sign in to MCP servers",
        ))
    }

    /// Removes the stored credentials of `server` and disconnects it when they were in use.
    /// Unsupported by default.
    async fn logout_server(&self, server: &str) -> Result<McpLogout, ToolsError> {
        let _ = server;
        Err(ToolsError::invalid(
            "this gateway cannot sign out of MCP servers",
        ))
    }

    /// Validates that `server` can serve `operation` (`"tools/call"`, `"resources/read"`,
    /// `"prompts/get"`) before any authorization prompt: `Err` names an unknown server or an
    /// unadvertised capability. `Ok` by default.
    fn check_support(&self, server: &str, operation: &str) -> Result<(), ToolsError> {
        let _ = (server, operation);
        Ok(())
    }

    /// Reads `uri` on `server`; returns the `resources/read` result (`{ contents: [...] }`).
    /// Unsupported by default.
    async fn read_resource(&self, server: &str, uri: &str) -> Result<Value, ToolsError> {
        let _ = (server, uri);
        Err(ToolsError::invalid(
            "MCP resources are not supported by this gateway",
        ))
    }

    /// Resolves prompt `name` on `server`; returns the `prompts/get` result
    /// (`{ description?, messages: [...] }`). Unsupported by default.
    async fn get_prompt(
        &self,
        server: &str,
        name: &str,
        arguments: Value,
    ) -> Result<Value, ToolsError> {
        let _ = (server, name, arguments);
        Err(ToolsError::invalid(
            "MCP prompts are not supported by this gateway",
        ))
    }

    /// Invokes `server`/`tool` with `arguments`.
    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, ToolsError>;

    /// Attaches server→client hooks (`sampling/createMessage`, `elicitation/create`).
    /// No-op by default; live gateways override to route server-initiated requests.
    fn set_server_hooks(&self, hooks: Arc<McpServerHooks>) {
        let _ = hooks;
    }
}

/// Completes one MCP `sampling/createMessage` server→client request.
#[async_trait]
pub trait McpSamplingHook: Send + Sync {
    /// Returns the JSON-RPC `result` object (`{ role, content: { type, text }, model }`)
    /// or an error message surfaced as `-32603`.
    async fn sample(
        &self,
        server: &str,
        request_id: &Value,
        params: &Value,
    ) -> Result<Value, String>;
}

/// Answers one MCP `elicitation/create` server→client request.
#[async_trait]
pub trait McpElicitationHook: Send + Sync {
    /// Returns the JSON-RPC `result` object (`{ action: "accept"|"decline", content? }`);
    /// an `Err` is reported as a `decline` carrying the reason in `_meta`.
    async fn elicit(&self, server: &str, params: &Value) -> Result<Value, String>;

    /// Reports an elicitation this client cannot serve (URL mode or an unknown mode) without
    /// asking anything. No-op by default; interactive hosts surface [`notify`](Self::notify)
    /// as a user-visible warning.
    async fn notify(&self, server: &str, notice: &str) {
        let _ = (server, notice);
    }
}

/// Receives `notifications/progress` updates for in-flight `tools/call`s, coalesced to at most
/// one delivery per call per 100 ms while always delivering the final value.
pub trait McpProgressHook: Send + Sync {
    /// One progress update for `server`/`tool`: `progress` out of `total` when known.
    fn on_progress(
        &self,
        server: &str,
        tool: &str,
        progress: f64,
        total: Option<f64>,
        message: Option<&str>,
    );
}

/// Server→client request hooks attached to a live gateway.
#[derive(Default)]
pub struct McpServerHooks {
    /// Model-sampling handler (session provider driver).
    pub sampling: Option<Arc<dyn McpSamplingHook>>,
    /// User-elicitation handler (session question bridge).
    pub elicitation: Option<Arc<dyn McpElicitationHook>>,
    /// Progress handler for long-running `tools/call`s.
    pub progress: Option<Arc<dyn McpProgressHook>>,
}

/// Isolated Monty Python subset sandbox (`code` tool) with zero direct host OS/FS/network/env access,
/// bridging concurrent outbound `mcp_call(server, tool, params)` invocations with per-call authorization.
#[derive(Debug, Clone, Default)]
pub struct MontyCodeSandbox;

struct MontyStdoutBuffer {
    buf: String,
}

impl PrintWriterCallback for MontyStdoutBuffer {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.buf.push_str(&output);
        Ok(())
    }

    fn stdout_push(&mut self, ch: char) -> Result<(), MontyException> {
        self.buf.push(ch);
        Ok(())
    }
}

/// The MCP operation behind one bridged sandbox call.
enum McpCallKind {
    /// `tools/call` with JSON `arguments`.
    Tool { arguments: Value },
    /// `resources/read` of the target URI, each content bounded to `max_chars` characters.
    ReadResource { max_chars: usize },
    /// `prompts/get` with JSON `arguments`.
    GetPrompt { arguments: Value },
}

/// One outbound MCP operation bridged from the Monty sandbox: `target` is the tool name,
/// resource URI, or prompt name.
struct McpBridgeCall {
    call_id: u32,
    server: String,
    target: String,
    kind: McpCallKind,
}

impl McpBridgeCall {
    /// Name authorized for this call: the tool itself, or the `resources/read` / `prompts/get`
    /// pseudo-tool, which permission rules and approval prompts match like any `mcp` tool.
    fn auth_name(&self) -> &str {
        match self.kind {
            McpCallKind::Tool { .. } => &self.target,
            McpCallKind::ReadResource { .. } => MCP_READ_AUTH_NAME,
            McpCallKind::GetPrompt { .. } => MCP_PROMPT_AUTH_NAME,
        }
    }

    /// JSON-RPC method this call maps to.
    const fn operation(&self) -> &'static str {
        match self.kind {
            McpCallKind::Tool { .. } => "tools/call",
            McpCallKind::ReadResource { .. } => "resources/read",
            McpCallKind::GetPrompt { .. } => "prompts/get",
        }
    }
}

struct PendingMcpBatch {
    calls: Vec<McpBridgeCall>,
    reply_tx: oneshot::Sender<Vec<(u32, Result<Value, String>)>>,
}

/// Async authorizer for outbound MCP calls made from inside the Monty `code`
/// sandbox (prompts interactively when no explicit allow rule covers the call).
#[async_trait]
pub trait McpCallAuthorizer: Send + Sync {
    /// Authorizes one `server/tool` call, resolving prompts through the session
    /// approval ladder (or denying cleanly when no approval callback exists).
    async fn authorize_mcp(&self, server: &str, tool: &str) -> Result<(), ToolsError>;
}

#[async_trait]
impl McpCallAuthorizer for Arc<dyn McpCallAuthorizer> {
    async fn authorize_mcp(&self, server: &str, tool: &str) -> Result<(), ToolsError> {
        (**self).authorize_mcp(server, tool).await
    }
}

impl MontyCodeSandbox {
    /// Executes `python_code` inside an isolated Monty VM (`ResourceLimits` applied, all `OsCall`s denied).
    /// Supports `mcp_list()`, `mcp_servers()`, `mcp_resources()`, `mcp_prompts()`, concurrent `await mcp_call(...)`,
    /// `await mcp_read(...)`, and `await mcp_get_prompt(...)` (each with a `_sync` form).
    /// Every outbound MCP call is individually authorized via `authorize_mcp` before invoking `gateway`.
    ///
    /// # Errors
    /// Returns [`ToolsError::CodeSandbox`] on Python syntax/runtime errors or sandbox OS-call violations,
    /// or [`ToolsError::PermissionDenied`] if an MCP call is rejected.
    pub async fn execute(
        &self,
        python_code: &str,
        gateway: Option<Arc<dyn McpGateway>>,
        authorize_mcp: Arc<dyn McpCallAuthorizer>,
    ) -> Result<ToolOutput, ToolsError> {
        let gateway_for_vm = gateway.as_ref().map(Arc::clone);
        let (batch_tx, mut batch_rx) = mpsc::unbounded_channel::<PendingMcpBatch>();
        let code_owned = python_code.to_string();

        let vm_handle =
            std::thread::spawn(move || drive_monty_vm(code_owned, gateway_for_vm, &batch_tx));

        let mcp_counter = Arc::new(AtomicU32::new(0));

        // Service async MCP batches concurrently while the Monty thread awaits `reply_rx`!
        while let Some(batch) = batch_rx.recv().await {
            let mut futs = Vec::with_capacity(batch.calls.len());
            let mut immediate_errors: HashMap<u32, String> = HashMap::new();

            for call in batch.calls {
                let call_id = call.call_id;
                let server = call.server.clone();
                let auth_name = call.auth_name().to_string();
                // Unknown servers and unadvertised capabilities fail before any approval prompt.
                if let Some(gw) = gateway.as_ref()
                    && let Err(err) = gw.check_support(&server, call.operation())
                {
                    immediate_errors.insert(call_id, err.to_string());
                    continue;
                }
                if let Err(err) = authorize_mcp.authorize_mcp(&server, &auth_name).await {
                    immediate_errors.insert(call_id, err.to_string());
                    continue;
                }
                let Some(gw) = gateway.as_ref().map(Arc::clone) else {
                    immediate_errors.insert(
                        call_id,
                        format!("no MCP gateway configured for `{server}/{auth_name}`"),
                    );
                    continue;
                };
                let McpBridgeCall { target, kind, .. } = call;
                let counter = Arc::clone(&mcp_counter);
                futs.push(async move {
                    let res = match kind {
                        McpCallKind::Tool { arguments } => gw
                            .call_tool(&server, &target, arguments)
                            .await
                            .map_err(|e| e.to_string()),
                        McpCallKind::ReadResource { max_chars } => gw
                            .read_resource(&server, &target)
                            .await
                            .map(|mut result| {
                                bound_resource_result(&mut result, max_chars);
                                result
                            })
                            .map_err(|e| e.to_string()),
                        McpCallKind::GetPrompt { arguments } => gw
                            .get_prompt(&server, &target, arguments)
                            .await
                            .map(|mut result| {
                                bound_prompt_result(&mut result);
                                result
                            })
                            .map_err(|e| e.to_string()),
                    };
                    if res.is_ok() {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    (call_id, res)
                });
            }

            let mut resolved = futures::future::join_all(futs).await;
            for (cid, msg) in immediate_errors {
                resolved.push((cid, Err(msg)));
            }
            let _ = batch.reply_tx.send(resolved);
        }

        let (stdout, final_val) = vm_handle.join().map_err(|_| ToolsError::CodeSandbox {
            message: "Monty sandbox worker thread panicked".to_string(),
        })??;

        let mut output = stdout;
        if let Some(val) = final_val
            && !val.is_null()
        {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&serde_json::to_string(&val).unwrap_or_default());
        }

        Ok(ToolOutput::CodeExecution {
            output,
            mcp_calls: mcp_counter.load(Ordering::Relaxed),
        })
    }
}

fn drive_monty_vm(
    script: String,
    gateway: Option<Arc<dyn McpGateway>>,
    batch_tx: &mpsc::UnboundedSender<PendingMcpBatch>,
) -> Result<(String, Option<Value>), ToolsError> {
    let mut writer_cb = MontyStdoutBuffer { buf: String::new() };
    let mut print_writer = PrintWriter::Callback(&mut writer_cb);

    let limits = ResourceLimits::default()
        .max_feed_duration(MONTY_TIMEOUT)
        .max_total_sleep(Duration::from_secs(1))
        .max_memory(MONTY_MAX_MEMORY)
        .max_recursion_depth(80);

    let runner =
        MontyRun::new(script, "code.py", vec![], CompileOptions::default()).map_err(|e| {
            ToolsError::CodeSandbox {
                message: format!("Python parse error: {e}"),
            }
        })?;

    let tracker = ResourceTracker::new(limits);
    let mut progress = runner
        .start(vec![], tracker, print_writer.reborrow())
        .map_err(|e| ToolsError::CodeSandbox {
            message: format!("Python runtime error: {e}"),
        })?;

    let mut pending_calls: HashMap<u32, McpBridgeCall> = HashMap::new();

    loop {
        match progress {
            RunProgress::Complete(obj) => {
                let ret = (obj != MontyObject::none()).then(|| monty_to_json(obj.as_ref()));
                return Ok((writer_cb.buf, ret));
            }
            RunProgress::NameLookup(lookup) => {
                let result = match lookup.name.as_str() {
                    "mcp_list"
                    | "mcp_servers"
                    | "mcp_resources"
                    | "mcp_prompts"
                    | "mcp_call"
                    | "mcp_call_sync"
                    | "mcp_read"
                    | "mcp_read_sync"
                    | "mcp_get_prompt"
                    | "mcp_get_prompt_sync" => {
                        NameLookupResult::Value(MontyObject::function(lookup.name.clone(), None))
                    }
                    _ => NameLookupResult::Undefined,
                };
                progress = lookup
                    .resume(result, print_writer.reborrow())
                    .map_err(|e| ToolsError::CodeSandbox {
                        message: format!("Python runtime error: {e}"),
                    })?;
            }
            RunProgress::FunctionCall(call) => {
                let fn_name = call.function_name.clone();
                let args: Vec<Value> = call.args.args().map(monty_to_json).collect();

                match fn_name.as_str() {
                    "mcp_list" => {
                        let live_tool_list: Value = gateway
                            .as_ref()
                            .map(|gw| {
                                serde_json::to_value(gw.list_tools()).unwrap_or_else(|_| json!([]))
                            })
                            .unwrap_or_else(|| json!([]));
                        progress = call
                            .resume(
                                ExtFunctionResult::Return(json_to_monty(live_tool_list)),
                                print_writer.reborrow(),
                            )
                            .map_err(|e| ToolsError::CodeSandbox {
                                message: format!("Python runtime error: {e}"),
                            })?;
                    }
                    "mcp_servers" => {
                        let infos: Value = gateway
                            .as_ref()
                            .map(|gw| {
                                serde_json::to_value(gw.server_infos())
                                    .unwrap_or_else(|_| json!([]))
                            })
                            .unwrap_or_else(|| json!([]));
                        progress = call
                            .resume(
                                ExtFunctionResult::Return(json_to_monty(infos)),
                                print_writer.reborrow(),
                            )
                            .map_err(|e| ToolsError::CodeSandbox {
                                message: format!("Python runtime error: {e}"),
                            })?;
                    }
                    "mcp_resources" | "mcp_prompts" => {
                        let catalog: Value = gateway
                            .as_ref()
                            .map(|gw| {
                                let listed = if fn_name == "mcp_resources" {
                                    serde_json::to_value(gw.list_resources())
                                } else {
                                    serde_json::to_value(gw.list_prompts())
                                };
                                listed.unwrap_or_else(|_| json!([]))
                            })
                            .unwrap_or_else(|| json!([]));
                        progress = call
                            .resume(
                                ExtFunctionResult::Return(json_to_monty(catalog)),
                                print_writer.reborrow(),
                            )
                            .map_err(|e| ToolsError::CodeSandbox {
                                message: format!("Python runtime error: {e}"),
                            })?;
                    }
                    "mcp_call"
                    | "mcp_call_sync"
                    | "mcp_read"
                    | "mcp_read_sync"
                    | "mcp_get_prompt"
                    | "mcp_get_prompt_sync" => {
                        let bridged = parse_bridge_call(call.call_id, &fn_name, &args)?;
                        if fn_name.ends_with("_sync") {
                            let (reply_tx, reply_rx) = oneshot::channel();
                            batch_tx
                                .send(PendingMcpBatch {
                                    calls: vec![bridged],
                                    reply_tx,
                                })
                                .map_err(|_| ToolsError::CodeSandbox {
                                    message: "MCP bridge channel closed".to_string(),
                                })?;
                            let mut res_vec =
                                reply_rx
                                    .blocking_recv()
                                    .map_err(|_| ToolsError::CodeSandbox {
                                        message: "MCP bridge dropped reply".to_string(),
                                    })?;
                            let ext_res = match res_vec.pop() {
                                Some((_, Ok(val))) => ExtFunctionResult::Return(json_to_monty(val)),
                                Some((_, Err(msg))) => {
                                    if msg.contains("permission denied") {
                                        return Err(ToolsError::PermissionDenied { message: msg });
                                    }
                                    ExtFunctionResult::Error(MontyException::new(
                                        ExcType::RuntimeError,
                                        Some(msg),
                                    ))
                                }
                                None => ExtFunctionResult::Return(MontyObject::none()),
                            };
                            progress =
                                call.resume(ext_res, print_writer.reborrow()).map_err(|e| {
                                    ToolsError::CodeSandbox {
                                        message: format!("Python runtime error: {e}"),
                                    }
                                })?;
                        } else {
                            pending_calls.insert(call.call_id, bridged);
                            progress =
                                call.resume_pending(print_writer.reborrow()).map_err(|e| {
                                    ToolsError::CodeSandbox {
                                        message: format!("Python runtime error: {e}"),
                                    }
                                })?;
                        }
                    }
                    other => {
                        progress = call
                            .resume(
                                ExtFunctionResult::NotFound(other.to_string()),
                                print_writer.reborrow(),
                            )
                            .map_err(|e| ToolsError::CodeSandbox {
                                message: format!("Python runtime error: {e}"),
                            })?;
                    }
                }
            }
            RunProgress::ResolveFutures(state) => {
                let ids = state.pending_call_ids().to_vec();
                let mut calls = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(bridged) = pending_calls.remove(&id) {
                        calls.push(bridged);
                    }
                }
                let (reply_tx, reply_rx) = oneshot::channel();
                batch_tx
                    .send(PendingMcpBatch { calls, reply_tx })
                    .map_err(|_| ToolsError::CodeSandbox {
                        message: "MCP bridge channel closed".to_string(),
                    })?;
                let resolved = reply_rx
                    .blocking_recv()
                    .map_err(|_| ToolsError::CodeSandbox {
                        message: "MCP bridge dropped reply".to_string(),
                    })?;

                let mut ext_results = Vec::with_capacity(resolved.len());
                for (id, outcome) in resolved {
                    match outcome {
                        Ok(val) => {
                            ext_results.push((id, ExtFunctionResult::Return(json_to_monty(val))))
                        }
                        Err(msg) => {
                            if msg.contains("permission denied") {
                                return Err(ToolsError::PermissionDenied { message: msg });
                            }
                            ext_results.push((
                                id,
                                ExtFunctionResult::Error(MontyException::new(
                                    ExcType::RuntimeError,
                                    Some(msg),
                                )),
                            ));
                        }
                    }
                }
                progress = state
                    .resume(ext_results, print_writer.reborrow())
                    .map_err(|e| ToolsError::CodeSandbox {
                        message: format!("Python runtime error: {e}"),
                    })?;
            }
            RunProgress::OsCall(_) => {
                return Err(ToolsError::CodeSandbox {
                    message: "direct host OS/filesystem/env/network calls are prohibited inside the isolated `code` sandbox".to_string(),
                });
            }
        }
    }
}

/// Parses the arguments of a bridging function into the MCP operation it maps to.
fn parse_bridge_call(
    call_id: u32,
    fn_name: &str,
    args: &[Value],
) -> Result<McpBridgeCall, ToolsError> {
    let server = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ToolsError::invalid(format!("`{fn_name}(server, ...)` requires `server: str`"))
        })?
        .to_string();
    let target = args
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ToolsError::invalid(format!(
                "`{fn_name}` requires a `str` second argument ({})",
                match fn_name {
                    "mcp_read" | "mcp_read_sync" => "the resource URI",
                    "mcp_get_prompt" | "mcp_get_prompt_sync" => "the prompt name",
                    _ => "the tool name",
                }
            ))
        })?
        .to_string();
    let kind = match fn_name {
        "mcp_read" | "mcp_read_sync" => McpCallKind::ReadResource {
            max_chars: match args.get(2) {
                None | Some(Value::Null) => MCP_READ_DEFAULT_CHARS,
                Some(value) => value
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        ToolsError::invalid(
                            "`mcp_read(server, uri, max_chars)` requires a positive integer `max_chars`",
                        )
                    })?
                    .min(MCP_READ_MAX_CHARS as u64) as usize,
            },
        },
        "mcp_get_prompt" | "mcp_get_prompt_sync" => McpCallKind::GetPrompt {
            arguments: args.get(2).cloned().unwrap_or_else(|| json!({})),
        },
        _ => McpCallKind::Tool {
            arguments: args.get(2).cloned().unwrap_or_else(|| json!({})),
        },
    };
    Ok(McpBridgeCall {
        call_id,
        server,
        target,
        kind,
    })
}

/// Bounds a `resources/read` result for the model.
///
/// Every content in order keeps its `uri`, `mimeType`, and other small fields. Each `text` is
/// cut to at most `max_chars` characters and never more than the remaining
/// [`MCP_READ_TOTAL_CHARS`] budget; once the budget is spent the remaining contents are dropped
/// and counted in a top-level `contents_omitted` (present only when non-zero). Each base64
/// `blob` is replaced by `blob_omitted: true` and `blob_bytes` (its decoded size), because a
/// truncated base64 payload is undecodable and expensive in tokens. The result carries
/// `truncated: true` whenever anything was cut, dropped, or omitted. Returns whether it altered
/// the result.
pub fn bound_resource_result(result: &mut Value, max_chars: usize) -> bool {
    let Some(object) = result.as_object_mut() else {
        return false;
    };
    let Some(contents) = object.get_mut("contents").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut budget = MCP_READ_TOTAL_CHARS;
    let mut truncated = false;
    let mut omitted = 0usize;
    let mut kept: Vec<Value> = Vec::with_capacity(contents.len());
    for mut content in contents.drain(..) {
        if budget == 0 {
            omitted += 1;
            continue;
        }
        if let Value::Object(fields) = &mut content {
            if let Some(Value::String(text)) = fields.remove("text") {
                let limit = max_chars.min(budget);
                let length = text.chars().count();
                budget -= limit.min(length);
                if length > limit {
                    truncated = true;
                    fields.insert(
                        "text".to_string(),
                        Value::String(text.chars().take(limit).collect()),
                    );
                } else {
                    fields.insert("text".to_string(), Value::String(text));
                }
            }
            if let Some(Value::String(blob)) = fields.remove("blob") {
                truncated = true;
                fields.insert("blob_omitted".to_string(), Value::Bool(true));
                fields.insert(
                    "blob_bytes".to_string(),
                    Value::Number(Number::from(decoded_base64_len(&blob))),
                );
            }
        }
        kept.push(content);
    }
    *contents = kept;
    if omitted > 0 {
        object.insert(
            "contents_omitted".to_string(),
            Value::Number(Number::from(omitted)),
        );
    }
    if truncated || omitted > 0 {
        object.insert("truncated".to_string(), Value::Bool(true));
    }
    truncated || omitted > 0
}

/// Decoded byte size of a base64 string without allocating: `len * 3 / 4 - padding`.
fn decoded_base64_len(blob: &str) -> usize {
    let padding = blob
        .as_bytes()
        .iter()
        .rev()
        .take_while(|byte| **byte == b'=')
        .count()
        .min(2);
    (blob.len().saturating_mul(3) / 4).saturating_sub(padding)
}

/// Bounds the total text of a `prompts/get` result to [`MCP_PROMPT_MAX_BYTES`], marking it
/// `truncated: true` when anything was cut. Returns whether it cut.
pub fn bound_prompt_result(result: &mut Value) -> bool {
    let mut budget = MCP_PROMPT_MAX_BYTES;
    let mut truncated = false;
    if let Some(messages) = result.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            let Some(content) = message.get_mut("content") else {
                continue;
            };
            match content {
                Value::String(text) => truncated |= bound_text(text, &mut budget),
                Value::Array(blocks) => {
                    for block in blocks {
                        if block.get("type").and_then(Value::as_str) != Some("text") {
                            continue;
                        }
                        if let Some(Value::String(text)) = block.get_mut("text") {
                            truncated |= bound_text(text, &mut budget);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if truncated && let Some(object) = result.as_object_mut() {
        object.insert("truncated".to_string(), Value::Bool(true));
    }
    truncated
}

/// Cuts `text` to the remaining byte `budget` (on a char boundary); returns whether it cut.
fn bound_text(text: &mut String, budget: &mut usize) -> bool {
    if *budget == 0 && !text.is_empty() {
        text.clear();
        return true;
    }
    if text.len() > *budget {
        let mut cut = *budget;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        *budget = 0;
        return true;
    }
    *budget -= text.len();
    false
}

/// Catalog names of one server: resource URIs, templates, and prompt names.
#[derive(Default)]
struct CatalogNames<'a> {
    resources: Vec<&'a str>,
    templates: Vec<&'a str>,
    prompts: Vec<&'a str>,
}

/// Human-readable catalog lines for `/mcp` and `tekvra mcp test`, in server order: one
/// `resources: …` line per server advertising resources or templates (URIs, then templates) and
/// one `prompts: …` line per server advertising prompts; servers with neither contribute nothing.
/// Tools with a `title` contribute `tool — title` lines and tools with annotations contribute
/// `tool annotations: …` lines (only the `readOnly`/`destructive`/`idempotent`/`openWorld` hints).
pub fn mcp_catalog_lines(gateway: &dyn McpGateway) -> Vec<(String, String)> {
    let resources = gateway.list_resources();
    let templates = gateway.list_resource_templates();
    let prompts = gateway.list_prompts();
    let mut by_server: BTreeMap<&str, CatalogNames<'_>> = BTreeMap::new();
    for resource in &resources {
        by_server
            .entry(&resource.server)
            .or_default()
            .resources
            .push(&resource.uri);
    }
    for template in &templates {
        by_server
            .entry(&template.server)
            .or_default()
            .templates
            .push(&template.uri_template);
    }
    for prompt in &prompts {
        by_server
            .entry(&prompt.server)
            .or_default()
            .prompts
            .push(&prompt.name);
    }
    let mut lines: Vec<(String, String)> = by_server
        .into_iter()
        .flat_map(|(server, names)| {
            let resource_list: Vec<&str> = names
                .resources
                .iter()
                .chain(&names.templates)
                .copied()
                .collect();
            [
                (!resource_list.is_empty())
                    .then(|| format!("resources: {}", resource_list.join(", "))),
                (!names.prompts.is_empty())
                    .then(|| format!("prompts: {}", names.prompts.join(", "))),
            ]
            .into_iter()
            .flatten()
            .map(move |line| (server.to_string(), line))
        })
        .collect();
    for tool in gateway.list_tools() {
        if let Some(title) = tool.title.as_deref().filter(|t| !t.is_empty()) {
            lines.push((tool.server.clone(), format!("{} — {title}", tool.tool)));
        }
        if let Some(line) = annotation_line(&tool.annotations) {
            lines.push((
                tool.server.clone(),
                format!("{} annotations: {line}", tool.tool),
            ));
        }
    }
    lines
}

/// Renders the four 2025-era annotation hints (`readOnly`, `destructive`, `idempotent`,
/// `openWorld`) of an annotations object as `key=value` pairs; `None` when absent.
fn annotation_line(annotations: &Option<Value>) -> Option<String> {
    let object = annotations.as_ref()?.as_object()?;
    let mut pairs = Vec::with_capacity(4);
    for (key, hint) in [
        ("readOnlyHint", "readOnly"),
        ("destructiveHint", "destructive"),
        ("idempotentHint", "idempotent"),
        ("openWorldHint", "openWorld"),
    ] {
        if let Some(value) = object.get(key) {
            let rendered = value.as_bool().map_or_else(
                || value.to_string(),
                |b| if b { "true" } else { "false" }.to_string(),
            );
            pairs.push(format!("{hint}={rendered}"));
        }
    }
    (!pairs.is_empty()).then(|| pairs.join(" "))
}

/// `/mcp` status text: the tool summary (byte-identical to the tools-only rendering when no
/// server advertises resources, templates, or prompts), then the [`mcp_catalog_lines`].
pub fn format_mcp_status(gateway: &dyn McpGateway) -> String {
    let tools = gateway.list_tools();
    let mut text = if tools.is_empty() {
        "MCP gateway connected (0 tools advertised).".to_string()
    } else {
        let summary: Vec<String> = tools
            .iter()
            .map(|d| format!("{}/{}", d.server, d.tool))
            .collect();
        format!(
            "Connected MCP tools ({}): {}",
            tools.len(),
            summary.join(", ")
        )
    };
    for (server, line) in mcp_catalog_lines(gateway) {
        text.push('\n');
        text.push_str(&server);
        text.push(' ');
        text.push_str(&line);
    }
    for info in gateway.server_infos() {
        text.push_str(&format!(
            "\n{} protocol {}",
            info.server, info.protocol_version
        ));
        if let Some(instructions) = info.instructions.as_deref().filter(|t| !t.is_empty()) {
            text.push_str(&format!("\n{} instructions: {instructions}", info.server));
        }
    }
    for (server, status) in gateway.auth_statuses() {
        if status == McpAuthStatus::NotLoggedIn {
            text.push_str(&format!(
                "\n{server}: sign-in required — run `/mcp login {server}` here or {}",
                login_command(&server)
            ));
        }
    }
    text
}

fn json_to_monty(value: Value) -> MontyObject {
    match value {
        Value::Null => MontyObject::none(),
        Value::Bool(b) => MontyObject::bool(b),
        Value::Number(n) => n.as_i64().map_or_else(
            || MontyObject::float(n.as_f64().unwrap_or(0.0)),
            MontyObject::int,
        ),
        Value::String(s) => MontyObject::string(s),
        Value::Array(arr) => MontyObject::list(arr.into_iter().map(json_to_monty)),
        Value::Object(map) => MontyObject::dict(
            map.into_iter()
                .map(|(k, v)| (MontyObject::string(k), json_to_monty(v))),
        ),
    }
}

fn monty_to_json(obj: ObjectRef<'_>) -> Value {
    match obj.type_name() {
        "NoneType" => Some(Value::Null),
        "bool" => obj.as_bool().map(Value::Bool),
        "int" => Some(obj.as_int().map_or_else(
            || Value::String(obj.to_string()),
            |i| Value::Number(i.into()),
        )),
        "float" => obj
            .as_float()
            .map(|f| Number::from_f64(f).map_or(Value::Null, Value::Number)),
        "str" => obj.as_str().map(|s| Value::String(s.to_owned())),
        "list" | "tuple" => obj
            .items()
            .map(|items| Value::Array(items.into_iter().map(monty_to_json).collect())),
        "dict" => obj.pairs().map(|pairs| {
            Value::Object(
                pairs
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), monty_to_json(v)))
                    .collect::<Map<_, _>>(),
            )
        }),
        _ => None,
    }
    .unwrap_or_else(|| Value::String(obj.py_repr()))
}

#[cfg(test)]
mod bound_resource_tests {
    use serde_json::json;

    use super::{MCP_READ_TOTAL_CHARS, bound_resource_result};

    #[test]
    fn multi_text_contents_share_one_budget() {
        let text = "x".repeat(200 * 1024);
        let mut result = json!({
            "contents": (0..5)
                .map(|index| json!({
                    "uri": format!("demo://resource/{index}"),
                    "mimeType": "text/plain",
                    "text": text,
                }))
                .collect::<Vec<_>>()
        });
        assert!(bound_resource_result(&mut result, MCP_READ_TOTAL_CHARS));
        let contents = result["contents"].as_array().expect("contents");
        assert_eq!(contents.len(), 2);
        assert_eq!(
            contents[0]["text"].as_str().map(str::len),
            Some(200 * 1024),
            "the first content fits the budget"
        );
        assert_eq!(
            contents[1]["text"].as_str().map(str::len),
            Some(MCP_READ_TOTAL_CHARS - 200 * 1024),
            "the second content is cut to the remaining budget"
        );
        assert_eq!(result["contents_omitted"], json!(3));
        assert_eq!(result["truncated"], json!(true));
        assert_eq!(contents[0]["uri"], json!("demo://resource/0"));
        assert_eq!(contents[0]["mimeType"], json!("text/plain"));
    }

    #[test]
    fn per_content_cap_does_not_spend_the_whole_budget() {
        let mut result = json!({
            "contents": (0..5)
                .map(|index| json!({
                    "uri": format!("demo://resource/{index}"),
                    "text": "x".repeat(1_500),
                }))
                .collect::<Vec<_>>()
        });
        assert!(bound_resource_result(&mut result, 1_000));
        let contents = result["contents"].as_array().expect("contents");
        assert_eq!(
            contents.len(),
            5,
            "the per-content cap alone must not omit contents"
        );
        assert!(
            contents
                .iter()
                .all(|content| content["text"].as_str().map(str::len) == Some(1_000))
        );
        assert_eq!(result["truncated"], json!(true));
        assert!(result.get("contents_omitted").is_none());
    }

    #[test]
    fn blob_is_replaced_by_its_decoded_size() {
        let mut result = json!({
            "contents": [
                { "uri": "demo://image.png", "mimeType": "image/png", "blob": "iVBORw0KGgo=" }
            ]
        });
        assert!(bound_resource_result(&mut result, MCP_READ_TOTAL_CHARS));
        let content = &result["contents"][0];
        assert!(
            content.get("blob").is_none(),
            "base64 must never be returned"
        );
        assert_eq!(content["blob_omitted"], json!(true));
        assert_eq!(content["blob_bytes"], json!(8));
        assert_eq!(content["uri"], json!("demo://image.png"));
        assert_eq!(content["mimeType"], json!("image/png"));
        assert_eq!(result["truncated"], json!(true));
    }

    #[test]
    fn short_single_text_is_untouched() {
        let mut result = json!({
            "contents": [
                { "uri": "file:///README.md", "mimeType": "text/markdown", "text": "hello" }
            ]
        });
        assert!(!bound_resource_result(&mut result, 1024));
        assert_eq!(
            result,
            json!({
                "contents": [
                    { "uri": "file:///README.md", "mimeType": "text/markdown", "text": "hello" }
                ]
            })
        );
        assert!(result.get("contents_omitted").is_none());
        assert!(result.get("truncated").is_none());
    }

    #[test]
    fn mixed_collection_keeps_both_shapes() {
        let mut result = json!({
            "contents": [
                { "uri": "demo://a", "text": "text-body" },
                { "uri": "demo://b", "blob": "AA==" }
            ]
        });
        assert!(bound_resource_result(&mut result, MCP_READ_TOTAL_CHARS));
        assert_eq!(result["contents"][0]["text"], json!("text-body"));
        assert_eq!(result["contents"][1]["blob_bytes"], json!(1));
        assert_eq!(result["contents"][1]["blob_omitted"], json!(true));
    }
}

#[cfg(test)]
mod mcp_servers_bridge_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tekvra_protocol::ToolOutput;

    use crate::ToolsError;
    use crate::mcp_client::{MCP_SERVER_INSTRUCTIONS_MAX_CHARS, McpServerInfo};
    use crate::web_and_code::{
        McpCallAuthorizer, McpGateway, McpToolDescriptor, MontyCodeSandbox, format_mcp_status,
        mcp_catalog_lines,
    };

    struct StubGw;

    #[async_trait]
    impl McpGateway for StubGw {
        fn list_tools(&self) -> Vec<McpToolDescriptor> {
            vec![McpToolDescriptor {
                server: "docs".to_string(),
                tool: "read".to_string(),
                description: "Read".to_string(),
                input_schema: json!({ "type": "object" }),
                title: Some("Read a doc".to_string()),
                annotations: Some(json!({
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "openWorldHint": false,
                    "customHint": "ignored"
                })),
                output_schema: None,
            }]
        }

        async fn call_tool(
            &self,
            _server: &str,
            _tool: &str,
            _arguments: Value,
        ) -> Result<Value, ToolsError> {
            Err(ToolsError::invalid("not implemented in stub"))
        }

        fn server_infos(&self) -> Vec<McpServerInfo> {
            vec![McpServerInfo {
                server: "docs".to_string(),
                protocol_version: "2025-11-25".to_string(),
                server_name: "Docs".to_string(),
                server_version: "1.2.3".to_string(),
                instructions: Some("i".repeat(MCP_SERVER_INSTRUCTIONS_MAX_CHARS)),
            }]
        }
    }

    struct AllowAll;

    #[async_trait]
    impl McpCallAuthorizer for AllowAll {
        async fn authorize_mcp(&self, _server: &str, _tool: &str) -> Result<(), ToolsError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn mcp_servers_exposes_five_keys_and_bounded_instructions() {
        let out = MontyCodeSandbox
            .execute("mcp_servers()", Some(Arc::new(StubGw)), Arc::new(AllowAll))
            .await
            .expect("bridge executes mcp_servers()");
        let ToolOutput::CodeExecution { output, mcp_calls } = out else {
            panic!("expected CodeExecution output");
        };
        assert_eq!(mcp_calls, 0);
        let payload = output.lines().next_back().expect("non-empty output");
        let infos: Vec<Value> = serde_json::from_str(payload).expect("JSON list");
        assert_eq!(infos.len(), 1);
        let info = &infos[0];
        for key in [
            "server",
            "protocolVersion",
            "serverName",
            "serverVersion",
            "instructions",
        ] {
            assert!(info.get(key).is_some(), "missing key {key}");
        }
        assert_eq!(info["server"], json!("docs"));
        assert_eq!(
            info["instructions"].as_str().unwrap().chars().count(),
            MCP_SERVER_INSTRUCTIONS_MAX_CHARS
        );
    }

    #[test]
    fn catalog_and_status_render_title_annotations_protocol_and_instructions() {
        let lines = mcp_catalog_lines(&StubGw);
        assert_eq!(
            lines,
            vec![
                ("docs".to_string(), "read — Read a doc".to_string()),
                (
                    "docs".to_string(),
                    "read annotations: readOnly=true destructive=false openWorld=false".to_string()
                ),
            ]
        );
        let status = format_mcp_status(&StubGw);
        assert!(status.contains("\ndocs protocol 2025-11-25"));
        assert!(status.contains(&format!(
            "\ndocs instructions: {}",
            "i".repeat(MCP_SERVER_INSTRUCTIONS_MAX_CHARS)
        )));
    }
}
