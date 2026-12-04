//! Headless parity specification tests (`phase9-headless-parity` tasks 2.3, 3.1-3.3):
//! final `{"type":"result"}` record in every JSON mode, stop-reason/exit-code mapping,
//! the spend-cap `TurnRefused` hang fix, `interrupted` handling, and `--max-turns` /
//! `--allowed-tools` / `--disallowed-tools` validation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::routing::post;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use tekvra_config::{CliConfigOverrides, ConfigPaths, load_config};
use tekvra_core::{CompactionConfig, SessionBootstrap, spawn_session};
use tekvra_protocol::{PermissionMode, SessionCommand, SessionEvent};
use tekvra_providers::{
    AccountCandidate, AccountPool, HttpProviderDriver, ModelRouter, ProviderDriver,
    ProviderRegistry, SecretToken,
};
use tekvra_storage::StateIndex;

#[path = "../src/exec_runner.rs"]
#[allow(dead_code)]
mod headless_runner;

// ---------------------------------------------------------------------------
// Mock `/v1/responses` server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockResponsesState {
    bodies: Arc<Mutex<std::collections::VecDeque<Value>>>,
    delay: Duration,
}

async fn handle_responses(
    State(st): State<MockResponsesState>,
    axum::Json(_req_body): axum::Json<Value>,
) -> axum::Json<Value> {
    if !st.delay.is_zero() {
        tokio::time::sleep(st.delay).await;
    }
    let next = st
        .bodies
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop_front()
        .unwrap_or_else(|| text_response("UNEXPECTED_DEFAULT_REPLY"));
    axum::Json(next)
}

fn text_response(text: &str) -> Value {
    json!({
        "id": "resp_parity",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }]
        }],
        "usage": {
            "input_tokens": 40,
            "input_tokens_details": { "cached_tokens": 20 },
            "output_tokens": 12,
            "output_tokens_details": { "reasoning_tokens": 3 }
        }
    })
}

async fn spawn_mock_openai_server(replies: &[&str]) -> String {
    let bodies: std::collections::VecDeque<Value> = replies
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let mut body = text_response(text);
            body["id"] = json!(format!("resp_{i}"));
            body
        })
        .collect();
    let app = Router::new()
        .route("/v1/responses", post(handle_responses))
        .with_state(MockResponsesState {
            bodies: Arc::new(Mutex::new(bodies)),
            delay: Duration::ZERO,
        });
    serve(app).await
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock openai");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[derive(Clone)]
struct SlowState {
    started: Arc<AtomicBool>,
}

async fn handle_slow(State(st): State<SlowState>) -> axum::Json<Value> {
    st.started.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(30)).await;
    axum::Json(text_response("SLOW_REPLY_NEVER_USED"))
}

async fn spawn_slow_mock_openai_server() -> (String, Arc<AtomicBool>) {
    let started = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route("/v1/responses", post(handle_slow))
        .with_state(SlowState {
            started: Arc::clone(&started),
        });
    (serve(app).await, started)
}

// ---------------------------------------------------------------------------
// Test environment
// ---------------------------------------------------------------------------

struct TestEnv {
    _tmp: TempDir,
    ws: PathBuf,
    cfg_dir: PathBuf,
    state_dir: PathBuf,
}

async fn setup_env(replies: &[&str]) -> TestEnv {
    let base_url = spawn_mock_openai_server(replies).await;
    env_with_base_url(&base_url)
}

fn env_with_base_url(base_url: &str) -> TestEnv {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(
        cfg_dir.join("tekvra.toml"),
        "version = 2\nmodel = \"openai/gpt-5.4-codex\"\n",
    )
    .expect("write tekvra.toml");
    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"{base_url}\"\n"),
    )
    .expect("write providers.toml");
    TestEnv {
        _tmp: tmp,
        ws,
        cfg_dir,
        state_dir,
    }
}

impl TestEnv {
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tekvra"));
        cmd.current_dir(&self.ws)
            .env("TEKVRA_CONFIG_DIR", &self.cfg_dir)
            .env("TEKVRA_STATE_DIR", &self.state_dir)
            .env("OPENAI_API_KEY", "sk-test-headless-parity")
            .env("NO_PROXY", "127.0.0.1,localhost");
        cmd
    }

    async fn run(&self, args: &[&str]) -> std::process::Output {
        tokio::time::timeout(Duration::from_secs(30), self.command().args(args).output())
            .await
            .unwrap_or_else(|_| panic!("`tekvra {args:?}` did not finish within 30s"))
            .expect("run tekvra")
    }
}

fn stdout_lines(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

fn split_result(stdout: &[u8]) -> (Vec<Value>, Value) {
    let lines = stdout_lines(stdout);
    let (last, events) = lines.split_last().expect("at least the result line");
    let record: Value = serde_json::from_str(last).expect("final line parses as JSON");
    let events = events
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).expect("event line parses as JSON"))
        .collect();
    (events, record)
}

fn assert_result_shape(record: &Value) {
    assert_eq!(record["type"], "result");
    for field in [
        "text",
        "stop_reason",
        "num_turns",
        "duration_ms",
        "total_cost_usd",
        "usage",
        "error",
    ] {
        assert!(
            record.get(field).is_some(),
            "result record missing `{field}`: {record}"
        );
    }
    for field in [
        "input_tokens",
        "cached_input_tokens",
        "output_tokens",
        "reasoning_tokens",
        "cost_usd",
    ] {
        assert!(
            record["usage"].get(field).is_some(),
            "result usage missing `{field}`: {record}"
        );
    }
    assert!(record["duration_ms"].is_u64(), "{record}");
    assert!(record["num_turns"].is_u64(), "{record}");
    assert_eq!(
        record["total_cost_usd"].as_f64(),
        record["usage"]["cost_usd"].as_f64(),
        "{record}"
    );
}

// ---------------------------------------------------------------------------
// 3.3 — completed run: result record last, every earlier line is a SessionEvent
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_stream_json_run_ends_with_result_record_and_events_parse() {
    let env = setup_env(&["PARITY_COMPLETED_TEXT"]).await;
    let out = env
        .run(&[
            "exec",
            "--output-format",
            "stream-json",
            "Say the parity line",
        ])
        .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (events, record) = split_result(&out.stdout);
    for event in &events {
        serde_json::from_value::<SessionEvent>(event.clone())
            .unwrap_or_else(|e| panic!("non-final line is not a SessionEvent ({e}): {event}"));
    }
    assert_result_shape(&record);
    assert_eq!(record["stop_reason"], "completed");
    assert_eq!(record["num_turns"], 1);
    assert!(record["error"].is_null(), "{record}");
    assert_eq!(record["usage"]["cached_input_tokens"], 20);
    assert_eq!(record["usage"]["output_tokens"], 12);
    assert!(
        record["text"]
            .as_str()
            .is_some_and(|text| text.contains("PARITY_COMPLETED_TEXT")),
        "{record}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_flag_also_ends_with_result_record() {
    let env = setup_env(&["PARITY_JSON_TEXT"]).await;
    let out = env.run(&["exec", "--json", "hi"]).await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_, record) = split_result(&out.stdout);
    assert_result_shape(&record);
    assert_eq!(record["stop_reason"], "completed");
}

// ---------------------------------------------------------------------------
// 3.3 — schema violation under JSON mode
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_schema_violation_reports_schema_violation_and_exits_2() {
    let env = setup_env(&["this is not json"]).await;
    let schema_path = env._tmp.path().join("schema.json");
    std::fs::write(
        &schema_path,
        serde_json::to_string(&json!({
            "type": "object",
            "required": ["summary"],
            "properties": { "summary": { "type": "string" } }
        }))
        .expect("schema json"),
    )
    .expect("write schema");

    let out = env
        .run(&[
            "exec",
            "--json",
            "--output-schema",
            schema_path.to_str().expect("utf8"),
            "produce json",
        ])
        .await;
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_, record) = split_result(&out.stdout);
    assert_result_shape(&record);
    assert_eq!(record["stop_reason"], "schema_violation");
    assert!(record["error"].is_string(), "{record}");
}

// ---------------------------------------------------------------------------
// 3.3 — spend-cap TurnRefused must not hang
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_refused_reports_error_and_exits_1_without_hanging() {
    let env = setup_env(&["UNUSED"]).await;
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        env.command()
            .args([
                "-c",
                "agent.spend_limit_usd=0",
                "exec",
                "--json",
                "anything",
            ])
            .output(),
    )
    .await
    .expect("spend-cap refusal must not hang the runner")
    .expect("run tekvra");

    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_, record) = split_result(&out.stdout);
    assert_result_shape(&record);
    assert_eq!(record["stop_reason"], "error");
    assert_eq!(record["num_turns"], 0);
    assert!(
        record["error"]
            .as_str()
            .is_some_and(|error| error.contains("spend limit reached")),
        "{record}"
    );
}

// ---------------------------------------------------------------------------
// 3.3 — interrupted turn
// ---------------------------------------------------------------------------

fn spawn_inprocess_session(env: &TestEnv) -> tekvra_core::SessionHandle {
    std::fs::create_dir_all(env._tmp.path().join("home")).expect("mkdir home");
    let mut resolved = load_config(
        ConfigPaths {
            global_config_dir: env.cfg_dir.clone(),
            state_dir: env.state_dir.clone(),
            home_dir: Some(env._tmp.path().join("home")),
        },
        &env.ws,
        &CliConfigOverrides::default(),
    )
    .expect("load config");
    resolved.settings.agent.default_mode = PermissionMode::Auto;

    let mut registry = ProviderRegistry::new();
    registry.apply_custom_configs(&resolved.providers.providers);
    let router = ModelRouter::from_config(&resolved, registry);

    let mut pool = AccountPool::new(0.02);
    pool.add_account(AccountCandidate {
        provider: "openai".to_string(),
        name: "primary".to_string(),
        token: SecretToken::new("sk-test-headless-parity"),
        account_id: None,
        remaining_quota_ratio: 1.0,
        exhausted: false,
    });
    let driver: Arc<dyn ProviderDriver> = Arc::new(HttpProviderDriver::new(pool));
    let state_index = Arc::new(Mutex::new(
        StateIndex::open(&env.state_dir).expect("open state index"),
    ));

    spawn_session(SessionBootstrap {
        session_id: None,
        parent_session_id: None,
        initial_mode: None,
        model_override: None,
        workspace_root: env.ws.clone(),
        state_dir: env.state_dir.clone(),
        config: resolved,
        router,
        driver,
        state_index: Some(state_index),
        compaction: CompactionConfig::default(),
        mcp_gateway: None,
        plugin_executor: None,
        extra_plugin_tools: Vec::new(),
        allow_subagents: true,
        subagent_depth: 0,
        max_agent_turns: None,
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: None,
    })
    .expect("spawn session")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_turn_reports_interrupted_and_exits_nonzero() {
    let (base_url, started) = spawn_slow_mock_openai_server().await;
    let env = env_with_base_url(&base_url);
    let handle = spawn_inprocess_session(&env);

    let runner_handle = handle.clone();
    let task = tokio::spawn(async move {
        let mut buffer = Vec::new();
        let result = headless_runner::run_headless_exec_to(
            runner_handle,
            headless_runner::ExecRunOptions {
                prompt: Some("wait forever".to_string()),
                json_events: true,
                output_schema: None,
                output_file: None,
                input_format: "text".to_string(),
                output_format: "text".to_string(),
                mode: PermissionMode::Auto,
                images: Vec::new(),
            },
            &mut buffer,
        )
        .await;
        (buffer, result)
    });

    // Wait until the mock provider is actually serving the request, then interrupt the turn.
    for _ in 0..200 {
        if started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        started.load(Ordering::SeqCst),
        "provider request never reached the mock server"
    );
    handle
        .send(SessionCommand::InterruptTurn)
        .await
        .expect("send interrupt");

    let (buffer, result) = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("interrupted runner must finish promptly")
        .expect("runner task joins");
    assert!(
        result.is_err(),
        "an interrupted turn must be reported as a non-zero-exit error"
    );

    let (events, record) = split_result(&buffer);
    for event in &events {
        serde_json::from_value::<SessionEvent>(event.clone())
            .unwrap_or_else(|e| panic!("non-final line is not a SessionEvent ({e}): {event}"));
    }
    assert_result_shape(&record);
    assert_eq!(record["stop_reason"], "interrupted");
    assert_eq!(record["num_turns"], 1);
    assert!(record["error"].is_string(), "{record}");
}

// ---------------------------------------------------------------------------
// 3.3 — two stream-json prompts
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_stream_json_prompts_report_num_turns_two_and_exit_0() {
    let env = setup_env(&["FIRST_REPLY", "SECOND_REPLY"]).await;
    let mut child = env
        .command()
        .args([
            "exec",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn stream-json exec");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(b"{\"prompt\":\"first\"}\n{\"prompt\":\"second\"}\n")
            .await
            .expect("write prompts");
    }
    let out = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("two-prompt run times out")
        .expect("wait for exec");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (events, record) = split_result(&out.stdout);
    for event in &events {
        serde_json::from_value::<SessionEvent>(event.clone())
            .unwrap_or_else(|e| panic!("non-final line is not a SessionEvent ({e}): {event}"));
    }
    assert_result_shape(&record);
    assert_eq!(record["stop_reason"], "completed");
    assert_eq!(record["num_turns"], 2);
    assert_eq!(record["usage"]["output_tokens"], 24);
    assert!(
        record["text"]
            .as_str()
            .is_some_and(|text| text.contains("SECOND_REPLY")),
        "{record}"
    );
}

// ---------------------------------------------------------------------------
// 3.2 — text mode prints no result line
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_mode_prints_only_the_final_message() {
    let env = setup_env(&["TEXT_MODE_ONLY"]).await;
    let out = env.run(&["exec", "say text"]).await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), "TEXT_MODE_ONLY", "stdout={stdout:?}");
    assert!(
        !stdout.contains("\"type\":\"result\""),
        "text mode must not print a result record: {stdout:?}"
    );
}

// ---------------------------------------------------------------------------
// 2.3 — flag validation (usage errors exit 2)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_flags_validate_names_and_reject_zero_or_missing_prompt() {
    let env = setup_env(&["FLAGS_RUN_OK"]).await;

    let zero = env.run(&["exec", "--max-turns", "0", "hi"]).await;
    assert_eq!(zero.status.code(), Some(2), "0 must be a usage error");
    assert!(
        String::from_utf8_lossy(&zero.stderr).contains("--max-turns"),
        "stderr={}",
        String::from_utf8_lossy(&zero.stderr)
    );

    let non_number = env.run(&["exec", "--max-turns", "many", "hi"]).await;
    assert_eq!(non_number.status.code(), Some(2));

    let unknown = env
        .run(&["exec", "--allowed-tools", "no_such_tool", "hi"])
        .await;
    assert_eq!(unknown.status.code(), Some(2));
    let unknown_stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        unknown_stderr.contains("unknown tool `no_such_tool`")
            && unknown_stderr.contains("known tools:"),
        "stderr={unknown_stderr}"
    );

    let empty = env.run(&["exec", "--allowed-tools", "", "hi"]).await;
    assert_eq!(
        empty.status.code(),
        Some(2),
        "empty allowlist is a usage error"
    );

    let mcp = env
        .run(&["exec", "--allowed-tools", "server/tool", "hi"])
        .await;
    assert_eq!(mcp.status.code(), Some(2));
    let mcp_stderr = String::from_utf8_lossy(&mcp.stderr);
    assert!(
        mcp_stderr.contains("MCP") && mcp_stderr.contains("`code`"),
        "stderr={mcp_stderr}"
    );

    let resume_without_prompt = env.run(&["resume", "--last", "--max-turns", "2"]).await;
    assert_eq!(
        resume_without_prompt.status.code(),
        Some(2),
        "resume limits require --prompt"
    );

    let fork_without_prompt = env
        .run(&["fork", "thr_missing", "--allowed-tools", "file_read"])
        .await;
    assert_eq!(
        fork_without_prompt.status.code(),
        Some(2),
        "fork limits require --prompt"
    );

    // Comma-split and repeatable values are accepted on a real run.
    let accepted = env
        .run(&[
            "exec",
            "--json",
            "--max-turns",
            "2",
            "--allowed-tools",
            "file_read,file_grep",
            "--allowed-tools",
            "batch",
            "--disallowed-tools",
            "exec_command",
            "hi",
        ])
        .await;
    assert!(
        accepted.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let (_, record) = split_result(&accepted.stdout);
    assert_eq!(record["stop_reason"], "completed");
}
