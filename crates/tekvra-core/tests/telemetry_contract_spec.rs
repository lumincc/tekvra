//! Contract suite for the OTLP/HTTP JSON export (`phase9-real-implementation-contract-tests`
//! task 4.1, design D4): a real `otelcol-contrib` receives the metrics and traces a real scripted
//! session produces, and its own `debug` exporter output is parsed to prove acceptance.
//!
//! Runs only when `TEKVRA_CONTRACT_TESTS=1` and an `otelcol-contrib` binary is on `PATH`;
//! otherwise `contract_support::require` prints one skip line and the test returns.

mod contract_support;

use std::collections::{BTreeMap, VecDeque};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use contract_support::{Tool, require};
use serde_json::json;
use tekvra_config::{CliConfigOverrides, ConfigPaths, OtlpConfig, TrustStore, load_config};
use tekvra_core::{CompactionConfig, SessionBootstrap, spawn_session};
use tekvra_protocol::{
    InputDeliveryMode, PermissionMode, SessionCommand, SessionEvent, TokenUsage,
};
use tekvra_providers::{
    CompletionRequest, CompletionResponse, MessagePart, MessageRole, ModelCapabilities,
    ModelRouter, ProviderDefinition, ProviderDriver, ProviderError, ProviderMessage,
    ProviderRegistry, StreamDelta,
};
use tekvra_storage::StateIndex;
use tekvra_tools::telemetry::{OtlpExporter, install_trace_collector};
use tempfile::TempDir;
use tokio::process::{Child, Command};

/// Collector readiness budget (design D4).
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// The debug exporter is synchronous, but give a busy CI runner room to flush.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(30);

/// Scripted provider: answers each turn from a fixed queue and records the requests.
#[derive(Default)]
struct ScriptedDriver {
    requests: Mutex<Vec<(String, CompletionRequest)>>,
    script: Mutex<VecDeque<CompletionResponse>>,
}

impl ScriptedDriver {
    fn from_queue(items: Vec<CompletionResponse>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            script: Mutex::new(items.into()),
        })
    }
}

#[async_trait]
impl ProviderDriver for ScriptedDriver {
    async fn complete(
        &self,
        _provider: &ProviderDefinition,
        model: &ModelCapabilities,
        request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.requests
            .lock()
            .expect("lock")
            .push((model.spec.clone(), request.clone()));
        Ok(self
            .script
            .lock()
            .expect("lock")
            .pop_front()
            .expect("scripted response"))
    }
}

fn text_resp(text: &str) -> CompletionResponse {
    CompletionResponse {
        assistant_message: ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                text: text.to_string(),
                cache_breakpoint: false,
            }],
        },
        stream_deltas: vec![StreamDelta::TextDelta(text.to_string())],
        usage: TokenUsage {
            input_tokens: 120,
            cached_input_tokens: 100,
            output_tokens: 30,
            reasoning_tokens: 0,
            cost_usd: 0.001,
        },
        served_by_account: "mock".to_string(),
    }
}

fn tool_call_resp(call_id: &str, name: &str, args: serde_json::Value) -> CompletionResponse {
    CompletionResponse {
        assistant_message: ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::ToolCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments_json: args.to_string(),
            }],
        },
        stream_deltas: Vec::new(),
        usage: TokenUsage {
            input_tokens: 150,
            cached_input_tokens: 120,
            output_tokens: 40,
            reasoning_tokens: 15,
            cost_usd: 0.002,
        },
        served_by_account: "mock".to_string(),
    }
}

/// Builds a trusted workspace plus the state index the session will write usage into.
fn scripted_bootstrap(
    tmp: &TempDir,
    driver: Arc<dyn ProviderDriver>,
) -> (SessionBootstrap, Arc<Mutex<StateIndex>>) {
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let index = Arc::new(Mutex::new(
        StateIndex::open(&state_dir).expect("open state index"),
    ));
    let mut trust = TrustStore::load(&state_dir).expect("load trust");
    trust.grant_trust(&ws).expect("grant trust");

    let mut resolved = load_config(
        ConfigPaths {
            global_config_dir: cfg_dir,
            state_dir: state_dir.clone(),
            home_dir: Some(ws.clone()),
        },
        &ws,
        &CliConfigOverrides::default(),
    )
    .expect("load config");
    resolved.settings.agent.default_mode = PermissionMode::Auto;

    let mut reg = ProviderRegistry::new();
    reg.apply_custom_configs(&resolved.providers.providers);
    let router = ModelRouter::from_config(&resolved, reg);

    let bootstrap = SessionBootstrap {
        session_id: None,
        parent_session_id: None,
        initial_mode: None,
        model_override: None,
        workspace_root: ws,
        state_dir,
        config: resolved,
        router,
        driver,
        state_index: Some(Arc::clone(&index)),
        compaction: CompactionConfig::default(),
        mcp_gateway: None,
        plugin_executor: None,
        extra_plugin_tools: Vec::new(),
        allow_subagents: true,
        subagent_depth: 0,
        max_agent_turns: None,
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: None,
    };
    (bootstrap, index)
}

async fn wait_for_turn_complete(rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>) -> String {
    loop {
        if let Ok(SessionEvent::TurnCompleted { status, .. }) = rx.recv().await {
            return status;
        }
    }
}

/// A port the collector can bind, chosen by binding `127.0.0.1:0` and dropping the listener.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    listener.local_addr().expect("local addr").port()
}

fn collector_config(port: u16) -> String {
    format!(
        r#"receivers:
  otlp:
    protocols:
      http:
        endpoint: 127.0.0.1:{port}
exporters:
  debug:
    verbosity: detailed
service:
  pipelines:
    metrics:
      receivers: [otlp]
      exporters: [debug]
    traces:
      receivers: [otlp]
      exporters: [debug]
"#
    )
}

fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn spawn_collector(binary: &Path, config_path: &Path, log_path: &Path) -> Child {
    let stdout = std::fs::File::create(log_path).expect("create collector log");
    let stderr = stdout.try_clone().expect("clone collector log");
    Command::new(binary)
        .arg("--config")
        .arg(config_path)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true)
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", binary.display()))
}

/// Polls the collector's own output and the receiver port for up to [`READY_TIMEOUT`].
async fn wait_until_ready(child: &mut Child, port: u16, log_path: &Path) {
    let deadline = Instant::now() + READY_TIMEOUT;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    loop {
        if let Some(status) = child.try_wait().expect("poll collector") {
            let output = read_log(log_path);
            panic!(
                "otelcol-contrib exited before becoming ready ({status})\n--- output ---\n{output}"
            );
        }
        let output = read_log(log_path);
        if output.contains("Everything is ready")
            || output.contains("Begin running and processing data")
        {
            return;
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("otelcol-contrib was not ready within 10 s\n--- output ---\n{output}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// zap JSON-escapes the whole `otlptext` payload into one line; undo that for parsing.
fn unescape_log(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `Label   : value` on an `otlptext` line.
fn text_field<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(label)?;
    let rest = rest.trim_start().strip_prefix(':')?;
    Some(rest.trim())
}

/// Span `(name, trace_id)` pairs from the `debug` exporter's detailed `otlptext` output.
fn collector_spans(raw: &str) -> Vec<(String, String)> {
    let mut spans = Vec::new();
    let mut trace_id: Option<String> = None;
    for line in unescape_log(raw).lines() {
        let line = line.trim_start();
        if line.starts_with("Span #") {
            trace_id = None;
            continue;
        }
        if let Some(id) = text_field(line, "Trace ID") {
            trace_id = (!id.is_empty()).then(|| id.to_string());
            continue;
        }
        if let Some(name) = text_field(line, "Name")
            && let Some(id) = trace_id.take()
        {
            spans.push((name.to_string(), id));
        }
    }
    spans
}

const METRIC_NAMES: [&str; 3] = ["tekvra.llm.tokens", "tekvra.llm.cost", "tekvra.llm.turns"];

/// True once the collector logged every metric family and a `turn`/`tool …` span pair.
fn collector_reported(output: &str) -> bool {
    let metrics = METRIC_NAMES
        .iter()
        .all(|name| output.contains(&format!("Name: {name}")));
    let spans = collector_spans(output);
    let turn = spans
        .iter()
        .find(|(name, id)| name == "turn" && id.len() == 32);
    let tool = turn.and_then(|(_, id)| {
        spans
            .iter()
            .find(|(name, trace)| name.starts_with("tool ") && trace == id)
    });
    metrics && tool.is_some()
}

fn export_config(endpoint: &str) -> OtlpConfig {
    OtlpConfig {
        endpoint: endpoint.to_string(),
        interval_secs: 1,
        headers: BTreeMap::new(),
        auth_token_env_var: None,
        timeout_secs: 30,
        traces: true,
        traces_endpoint: None,
    }
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn real_collector_accepts_session_metrics_and_turn_and_tool_spans() {
    let Some(ctx) = require(Tool::Otelcol) else {
        return;
    };

    let tmp = TempDir::new().expect("tempdir");
    let port = free_port();
    let config_path = tmp.path().join("otelcol.yaml");
    std::fs::write(&config_path, collector_config(port)).expect("write collector config");
    let log_path: PathBuf = tmp.path().join("otelcol.log");
    let mut collector = spawn_collector(&ctx.path, &config_path, &log_path);
    wait_until_ready(&mut collector, port, &log_path).await;

    // The span sink is a `OnceLock`: install it before the session so the turn and tool spans
    // are recorded.
    let sink = install_trace_collector();
    sink.drain();

    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("contract_t1", "file_read", json!({ "path": "notes.txt" })),
        text_resp("read it"),
    ]);
    let (bootstrap, index) =
        scripted_bootstrap(&tmp, Arc::clone(&driver) as Arc<dyn ProviderDriver>);
    let workspace = bootstrap.workspace_root.clone();
    std::fs::write(workspace.join("notes.txt"), "hello\n").expect("notes");
    let state_dir = bootstrap.state_dir.clone();
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut events = handle.subscribe();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "read notes.txt".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    let status = tokio::time::timeout(Duration::from_secs(30), wait_for_turn_complete(&mut events))
        .await
        .expect("the scripted turn finished");
    assert_eq!(status, "completed", "the scripted turn must succeed");
    drop(handle);

    let endpoint = format!("http://127.0.0.1:{port}/v1/metrics");
    let exporter = OtlpExporter::new(&export_config(&endpoint), &state_dir).expect("exporter");
    let report = tokio::time::timeout(Duration::from_secs(30), exporter.export_once(&index))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the OTLP export did not finish within 30 s\n--- otelcol-contrib output ---\n{}",
                read_log(&log_path)
            )
        })
        .unwrap_or_else(|e| {
            panic!(
                "the real collector rejected the export: {e}\n--- otelcol-contrib output ---\n{}",
                read_log(&log_path)
            )
        });
    assert!(
        report.models >= 1,
        "the session ledger must hold at least one model row: {report:?}\n--- otelcol-contrib \
         output ---\n{}",
        read_log(&log_path)
    );
    assert!(
        report.spans >= 2,
        "the turn and its tool call must export as spans: {report:?}\n--- otelcol-contrib \
         output ---\n{}",
        read_log(&log_path)
    );

    // Wait for the debug exporter to flush, then stop the collector before asserting.
    let deadline = Instant::now() + OUTPUT_TIMEOUT;
    let mut output = read_log(&log_path);
    while !collector_reported(&output) {
        if Instant::now() >= deadline {
            panic!(
                "the collector did not report the expected metrics and spans within 30 s\n--- \
                 otelcol-contrib output ---\n{output}"
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        output = read_log(&log_path);
    }
    let _ = collector.kill().await;
    let _ = collector.wait().await;

    for name in METRIC_NAMES {
        assert!(
            output.contains(&format!("Name: {name}")),
            "the collector output is missing the `{name}` metric family\n--- otelcol-contrib \
             output ---\n{output}"
        );
    }
    let spans = collector_spans(&output);
    let (turn_name, turn_trace) = spans
        .iter()
        .find(|(name, trace)| name == "turn" && trace.len() == 32)
        .unwrap_or_else(|| {
            panic!(
                "no `turn` span with a 32-hex trace id\n--- otelcol-contrib output ---\n{output}"
            )
        });
    assert_eq!(turn_name, "turn");
    let (tool_name, tool_trace) = spans
        .iter()
        .find(|(name, trace)| name.starts_with("tool ") && trace == turn_trace)
        .unwrap_or_else(|| {
            panic!(
                "no `tool …` span sharing the `turn` trace id {turn_trace}\n--- otelcol-contrib \
                 output ---\n{output}"
            )
        });
    assert!(
        tool_name.starts_with("tool "),
        "the child span must be named `tool …`: {tool_name}"
    );
    assert_eq!(tool_trace, turn_trace);
}
