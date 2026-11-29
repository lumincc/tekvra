//! Process-level CLI integration tests for `tekvra` (Task 7.3):
//! - `tekvra exec --output-schema <schema.json>` exits `0` on conforming JSON and `2` on schema mismatch
//! - `tekvra --no-plugins exec ...` suppresses Lua VM startup even when `experimental.lua_plugins = true`
//!   and `init.lua` throws an unconditional error

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::routing::post;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[derive(Clone)]
struct MockResponsesState {
    bodies: Arc<Mutex<VecDeque<Value>>>,
}

async fn handle_responses(
    State(st): State<MockResponsesState>,
    axum::Json(_req_body): axum::Json<Value>,
) -> axum::Json<Value> {
    let next = st
        .bodies
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop_front()
        .unwrap_or_else(|| {
            json!({
                "id": "resp_default",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "{\"summary\":\"ok\",\"passed\":true}" }]
                }],
                "usage": { "input_tokens": 20, "output_tokens": 10 }
            })
        });
    axum::Json(next)
}

async fn spawn_mock_openai_server(replies: Vec<&str>) -> String {
    let queue: VecDeque<Value> = replies
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            json!({
                "id": format!("resp_{i}"),
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text }]
                }],
                "usage": {
                    "input_tokens": 40,
                    "input_tokens_details": { "cached_tokens": 20 },
                    "output_tokens": 12
                }
            })
        })
        .collect();
    spawn_mock_openai_bodies(queue).await
}

async fn spawn_mock_openai_bodies(bodies: VecDeque<Value>) -> String {
    let app = Router::new()
        .route("/v1/responses", post(handle_responses))
        .with_state(MockResponsesState {
            bodies: Arc::new(Mutex::new(bodies)),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock openai");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_exec_output_schema_validation_and_no_plugins_flag() {
    let base_url = spawn_mock_openai_server(vec![
        // 0. Plain reply for the run with the broken `init.lua` (load isolation keeps startup alive)
        "POISON_ISOLATED_EXEC_SUCCESS",
        // 1. Valid JSON matching schema
        r#"{"summary":"All 21 OpenSpec tasks verified","passed":true}"#,
        // 2. Invalid JSON violating schema (`passed` is string instead of boolean!)
        r#"{"summary":"Broken schema","passed":"not_a_bool"}"#,
        // 3. Valid reply for `--no-plugins` invocation
        "NO_PLUGINS_EXEC_SUCCESS",
    ])
    .await;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    // Configure global `tekvra.toml` with `experimental.lua_plugins = true` AND a poisonous `init.lua`!
    std::fs::write(
        cfg_dir.join("tekvra.toml"),
        "version = 2\nmodel = \"openai/gpt-5.4-codex\"\n\n[experimental]\nlua_plugins = true\n",
    )
    .expect("write tekvra.toml");
    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"{base_url}\"\n"),
    )
    .expect("write providers.toml");
    std::fs::write(
        cfg_dir.join("init.lua"),
        "error('POISON_INIT_LUA_WAS_EXECUTED')\n",
    )
    .expect("write poison init.lua");

    let schema_path = tmp.path().join("report.schema.json");
    std::fs::write(
        &schema_path,
        serde_json::to_string_pretty(&json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "required": ["summary", "passed"],
            "properties": {
                "summary": { "type": "string" },
                "passed": { "type": "boolean" }
            },
            "additionalProperties": false
        }))
        .expect("schema json"),
    )
    .expect("write schema");

    let bin = env!("CARGO_BIN_EXE_tekvra");

    // 0. Sanity check: WITHOUT `--no-plugins`, `init.lua` runs and fails, but the failure is
    //    isolated to that plugin (its notice goes to stderr) and the exec still completes.
    let poison_out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-cli")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["exec", "test"])
        .output()
        .await
        .expect("run poison check");
    let poison_stdout = String::from_utf8_lossy(&poison_out.stdout);
    let poison_stderr = String::from_utf8_lossy(&poison_out.stderr);
    assert!(
        poison_out.status.success(),
        "expected the broken init.lua to be isolated, stdout={poison_stdout}, stderr={poison_stderr}"
    );
    assert!(
        poison_stderr.contains("Failed to load plugin")
            && poison_stderr.contains("POISON_INIT_LUA_WAS_EXECUTED"),
        "expected the plugin failure notice on stderr, stdout={poison_stdout}, stderr={poison_stderr}"
    );
    assert!(
        poison_stdout.contains("POISON_ISOLATED_EXEC_SUCCESS")
            && !poison_stdout.contains("POISON_INIT_LUA_WAS_EXECUTED"),
        "stdout={poison_stdout}"
    );

    // 1. `tekvra --no-plugins exec --output-schema <schema.json>` with valid response -> exit 0!
    let ok_out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-cli")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "exec",
            "--output-schema",
            schema_path.to_str().expect("utf8"),
            "Generate structured summary",
        ])
        .output()
        .await
        .expect("run valid exec");
    assert!(
        ok_out.status.success(),
        "expected exit 0, stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let parsed_stdout: Value =
        serde_json::from_slice(&ok_out.stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed_stdout["passed"], true);

    // 2. `tekvra --no-plugins exec --output-schema <schema.json>` with schema-violating response -> exit 2!
    let bad_out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-cli")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "exec",
            "--output-schema",
            schema_path.to_str().expect("utf8"),
            "Generate broken summary",
        ])
        .output()
        .await
        .expect("run invalid schema exec");
    assert_eq!(
        bad_out.status.code(),
        Some(2),
        "expected exit code 2 on JSON Schema validation failure, stderr={}",
        String::from_utf8_lossy(&bad_out.stderr)
    );

    // 3. Plain `tekvra --no-plugins exec "Say hi"` -> exit 0 and prints response!
    let plain_out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-cli")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--no-plugins", "exec", "Say hi"])
        .output()
        .await
        .expect("run plain --no-plugins exec");
    assert!(plain_out.status.success());
    assert!(
        String::from_utf8_lossy(&plain_out.stdout).contains("NO_PLUGINS_EXEC_SUCCESS"),
        "stdout={}",
        String::from_utf8_lossy(&plain_out.stdout)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_auth_login_device_code_loopback_pkce_and_startup_refresh_token_renewal() {
    use axum::http::StatusCode;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[derive(Clone)]
    struct OAuthMockState {
        polls: Arc<AtomicUsize>,
        refreshes: Arc<AtomicUsize>,
    }

    let oauth_state = OAuthMockState {
        polls: Arc::new(AtomicUsize::new(0)),
        refreshes: Arc::new(AtomicUsize::new(0)),
    };

    let app = Router::new()
        .route(
            "/device/code",
            post(|| async {
                axum::Json(json!({
                    "device_code": "dc_cli_999",
                    "user_code": "CLI-CODE",
                    "verification_uri": "http://127.0.0.1/verify",
                    "interval": 0
                }))
            }),
        )
        .route(
            "/oauth/token",
            post({
                let st = oauth_state.clone();
                move |body: String| {
                    let st = st.clone();
                    async move {
                        if body.contains("grant_type=refresh_token") {
                            st.refreshes.fetch_add(1, Ordering::SeqCst);
                            return (
                                StatusCode::OK,
                                axum::Json(json!({
                                    "access_token": "at_auto_refreshed_from_cli",
                                    "refresh_token": "rt_kept_v2",
                                    "expires_in": 3600
                                })),
                            );
                        }
                        if body.contains("device_code") {
                            let n = st.polls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    axum::Json(json!({ "error": "authorization_pending" })),
                                );
                            }
                            return (
                                StatusCode::OK,
                                axum::Json(json!({
                                    "access_token": "at_expired_soon",
                                    "refresh_token": "rt_cli_device",
                                    "expires_in": -120
                                })),
                            );
                        }
                        // Browser PKCE `authorization_code` exchange
                        (
                            StatusCode::OK,
                            axum::Json(json!({
                                "access_token": "at_pkce_browser_ok",
                                "refresh_token": "rt_pkce_browser",
                                "expires_in": 3600
                            })),
                        )
                    }
                }
            }),
        );

    let oauth_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oauth server");
    let oauth_addr = oauth_listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(oauth_listener, app).await;
    });
    let oauth_base = format!("http://{oauth_addr}");

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let bin = env!("CARGO_BIN_EXE_tekvra");

    // 1. `tekvra auth login --device-code` polls through `authorization_pending` and saves credentials.json!
    let dev_out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env(
            "TEKVRA_OAUTH_DEVICE_URL",
            format!("{oauth_base}/device/code"),
        )
        .env(
            "TEKVRA_OAUTH_TOKEN_URL",
            format!("{oauth_base}/oauth/token"),
        )
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "auth",
            "login",
            "--provider",
            "openai",
            "--account-name",
            "seat1",
            "--device-code",
        ])
        .output()
        .await
        .expect("run device-code login");
    assert!(
        dev_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dev_out.stderr)
    );
    let dev_stdout = String::from_utf8_lossy(&dev_out.stdout);
    assert!(dev_stdout.contains("CLI-CODE"));
    assert!(dev_stdout.contains("Authenticated `openai:seat1`"));

    // 2. `tekvra auth login --no-browser` binds loopback PKCE listener, accepts browser callback, and exchanges code!
    let mut child = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env(
            "TEKVRA_OAUTH_AUTHORIZE_URL",
            format!("{oauth_base}/oauth/authorize"),
        )
        .env(
            "TEKVRA_OAUTH_TOKEN_URL",
            format!("{oauth_base}/oauth/token"),
        )
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "auth",
            "login",
            "--provider",
            "openai",
            "--account-name",
            "browser_seat",
            "--no-browser",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn loopback login");

    let stdout_pipe = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout_pipe).lines();
    let first_line = reader
        .next_line()
        .await
        .expect("read line")
        .expect("authorize line");
    let auth_url_str = first_line
        .strip_prefix("Authorize in browser: ")
        .expect("Authorize prefix")
        .trim();
    let parsed_auth = tekvra_providers_url_query(auth_url_str);
    let redirect_uri = parsed_auth.get("redirect_uri").expect("redirect_uri");
    let state_param = parsed_auth.get("state").expect("state");

    let cb_client = tekvra_providers::build_oauth_http_client(redirect_uri).expect("cb client");
    let cb_resp = cb_client
        .get(format!(
            "{redirect_uri}?code=pkce_code_123&state={state_param}"
        ))
        .send()
        .await
        .expect("send callback");
    assert!(cb_resp.status().is_success());

    let wait_status = child.wait().await.expect("wait loopback login");
    assert!(wait_status.success());

    // 3. Verify startup auto-refresh of `seat1` (`expires_in = -120`) during `tekvra exec`!
    let mock_openai = spawn_mock_openai_server(vec!["AUTO_REFRESH_EXEC_OK"]).await;
    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"{mock_openai}\"\n"),
    )
    .expect("write providers.toml");

    let exec_out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env(
            "TEKVRA_OAUTH_TOKEN_URL",
            format!("{oauth_base}/oauth/token"),
        )
        .env_remove("OPENAI_API_KEY")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--no-plugins", "exec", "Verify refreshed token"])
        .output()
        .await
        .expect("run exec with auto-refresh");
    assert!(
        exec_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    assert!(
        oauth_state.refreshes.load(Ordering::SeqCst) >= 1,
        "expected expired OAuth credential to auto-refresh on startup"
    );
    let creds_raw =
        std::fs::read_to_string(state_dir.join("credentials.json")).expect("read credentials.json");
    assert!(creds_raw.contains("at_auto_refreshed_from_cli"));
    assert!(creds_raw.contains("at_pkce_browser_ok"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_exec_output_file_and_resume_last_and_fork_preserve_conversation() {
    use tekvra_storage::StateIndex;

    let base_url = spawn_mock_openai_server(vec![
        "FIRST_TURN_SAVED",
        "RESUMED_SECOND_TURN",
        "FORKED_TURN",
    ])
    .await;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    let out_file = tmp.path().join("nested").join("last_msg.txt");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"{base_url}\"\n"),
    )
    .expect("write providers.toml");

    let bin = env!("CARGO_BIN_EXE_tekvra");

    // 1. `tekvra exec -o <file> "Initial prompt"` writes `-o` file and persists session in StateIndex!
    let turn1 = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-resume")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "exec",
            "-o",
            out_file.to_str().expect("utf8"),
            "Initial prompt",
        ])
        .output()
        .await
        .expect("run turn 1");
    assert!(turn1.status.success());
    assert_eq!(
        std::fs::read_to_string(&out_file).expect("read -o file"),
        "FIRST_TURN_SAVED"
    );

    let idx = StateIndex::open(&state_dir).expect("open state index");
    let sessions_after_1 = idx.list_sessions(false, 10, 0).expect("list sessions");
    assert_eq!(sessions_after_1.len(), 1);
    let orig_id = sessions_after_1[0].id.clone();

    // 2. `tekvra resume --last --prompt "Follow-up prompt"` resumes `orig_id`!
    let turn2 = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-resume")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "resume",
            "--last",
            "--prompt",
            "Follow-up prompt",
        ])
        .output()
        .await
        .expect("run resume --last");
    assert!(
        turn2.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&turn2.stderr)
    );
    assert!(String::from_utf8_lossy(&turn2.stdout).contains("RESUMED_SECOND_TURN"));

    // 3. `tekvra fork <orig_id> --prompt "Branch prompt"` creates a second session with `parent_id = Some(orig_id)`!
    let forked = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-resume")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "fork",
            &orig_id,
            "--prompt",
            "Branch prompt",
        ])
        .output()
        .await
        .expect("run fork");
    assert!(
        forked.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&forked.stderr)
    );
    let fork_stdout = String::from_utf8_lossy(&forked.stdout);
    assert!(fork_stdout.contains("Forked session: thr_"));
    assert!(fork_stdout.contains("FORKED_TURN"));

    let sessions_after_fork = idx.list_sessions(false, 10, 0).expect("list sessions 2");
    assert_eq!(sessions_after_fork.len(), 2);
    assert!(
        sessions_after_fork
            .iter()
            .any(|s| s.parent_id.as_deref() == Some(orig_id.as_str())),
        "expected forked session to record parent_id={orig_id}"
    );
}

struct ThreeTurnSeed {
    _tmp: TempDir,
    ws: std::path::PathBuf,
    cfg_dir: std::path::PathBuf,
    state_dir: std::path::PathBuf,
    session_id: String,
    turn_ids: Vec<String>,
}

async fn seed_three_turn_session() -> ThreeTurnSeed {
    use tekvra_storage::{RolloutLog, RolloutRecord, StateIndex};

    let base_url =
        spawn_mock_openai_server(vec!["TURN_ONE_REPLY", "TURN_TWO_REPLY", "TURN_THREE_REPLY"])
            .await;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"{base_url}\"\n"),
    )
    .expect("write providers.toml");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let first = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-fork-turn")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--no-plugins", "exec", "First prompt"])
        .output()
        .await
        .expect("run turn 1");
    assert!(
        first.status.success(),
        "turn 1 stderr={}",
        String::from_utf8_lossy(&first.stderr)
    );

    let idx = StateIndex::open(&state_dir).expect("open state index");
    let session_id = idx
        .list_sessions(false, 1, 0)
        .expect("list sessions")
        .into_iter()
        .next()
        .expect("seeded session")
        .id;
    drop(idx);

    for prompt in ["Second prompt", "Third prompt"] {
        let out = Command::new(bin)
            .current_dir(&ws)
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .env("OPENAI_API_KEY", "sk-test-fork-turn")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--no-plugins", "resume", &session_id, "--prompt", prompt])
            .output()
            .await
            .expect("run follow-up turn");
        assert!(
            out.status.success(),
            "follow-up turn stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let records =
        RolloutLog::read_records_readonly(&state_dir, &session_id).expect("read parent rollout");
    let turn_ids: Vec<String> = records
        .iter()
        .filter_map(|rec| match rec {
            RolloutRecord::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(turn_ids.len(), 3, "expected 3 turns, got {turn_ids:?}");

    ThreeTurnSeed {
        _tmp: tmp,
        ws,
        cfg_dir,
        state_dir,
        session_id,
        turn_ids,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_fork_at_turn_json_slices_rollout_and_links_parent_turn() {
    use tekvra_storage::{RolloutLog, RolloutRecord, StateIndex};

    let seed = seed_three_turn_session().await;
    let bin = env!("CARGO_BIN_EXE_tekvra");
    let forked = Command::new(bin)
        .current_dir(&seed.ws)
        .env("TEKVRA_CONFIG_DIR", &seed.cfg_dir)
        .env("TEKVRA_STATE_DIR", &seed.state_dir)
        .env("OPENAI_API_KEY", "sk-test-fork-turn")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "fork",
            &seed.session_id,
            "--turn",
            "2",
            "--json",
        ])
        .output()
        .await
        .expect("run fork at turn");
    assert!(
        forked.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&forked.stderr)
    );

    let stdout = String::from_utf8_lossy(&forked.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "expected one JSON line, got {stdout:?}");
    let obj: Value = serde_json::from_str(lines[0]).expect("parse fork json");
    assert_eq!(obj["type"], "fork");
    assert_eq!(obj["parent_session_id"], seed.session_id.as_str());
    let expected_turn = seed.turn_ids[1].clone();
    assert_eq!(obj["forked_turn"], expected_turn.as_str());
    let child_id = obj["session_id"]
        .as_str()
        .expect("session_id is a string")
        .to_string();
    assert!(child_id.starts_with("thr_"), "child id={child_id}");
    assert_ne!(child_id, seed.session_id);

    let idx = StateIndex::open(&seed.state_dir).expect("open state index");
    let sessions = idx.list_sessions(false, 10, 0).expect("list sessions");
    assert_eq!(sessions.len(), 2);
    let child = sessions
        .iter()
        .find(|s| s.id == child_id)
        .expect("forked session row");
    assert_eq!(child.parent_id.as_deref(), Some(seed.session_id.as_str()));
    assert_eq!(
        child.forked_from_turn_id.as_deref(),
        Some(expected_turn.as_str())
    );

    let child_records =
        RolloutLog::read_records_readonly(&seed.state_dir, &child_id).expect("read child rollout");
    let child_turns: Vec<String> = child_records
        .iter()
        .filter_map(|rec| match rec {
            RolloutRecord::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(child_turns, seed.turn_ids[..2].to_vec());
    assert!(
        !child_records.iter().any(
            |rec| matches!(rec, RolloutRecord::TurnStarted { turn_id, .. } if turn_id == &seed.turn_ids[2])
        ),
        "fork must not contain turn 3"
    );
    match &child_records[0] {
        RolloutRecord::Header(hdr) => {
            assert_eq!(hdr.session_id, child_id);
            assert_eq!(
                hdr.parent_session_id.as_deref(),
                Some(seed.session_id.as_str())
            );
            assert_eq!(
                hdr.forked_from_turn_id.as_deref(),
                Some(expected_turn.as_str())
            );
        }
        other => panic!("expected child header, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_fork_at_unknown_turn_fails_without_creating_session() {
    use tekvra_storage::StateIndex;

    let seed = seed_three_turn_session().await;
    let bin = env!("CARGO_BIN_EXE_tekvra");

    let out_of_range = Command::new(bin)
        .current_dir(&seed.ws)
        .env("TEKVRA_CONFIG_DIR", &seed.cfg_dir)
        .env("TEKVRA_STATE_DIR", &seed.state_dir)
        .env("OPENAI_API_KEY", "sk-test-fork-turn")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--no-plugins", "fork", &seed.session_id, "--turn", "9"])
        .output()
        .await
        .expect("run fork --turn 9");
    assert!(!out_of_range.status.success());
    let stderr = String::from_utf8_lossy(&out_of_range.stderr);
    assert!(stderr.contains("turn 9"), "stderr={stderr}");
    assert!(stderr.contains("3 turns"), "stderr={stderr}");

    let unknown = Command::new(bin)
        .current_dir(&seed.ws)
        .env("TEKVRA_CONFIG_DIR", &seed.cfg_dir)
        .env("TEKVRA_STATE_DIR", &seed.state_dir)
        .env("OPENAI_API_KEY", "sk-test-fork-turn")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--no-plugins",
            "fork",
            &seed.session_id,
            "--turn",
            "turn_nope",
        ])
        .output()
        .await
        .expect("run fork --turn turn_nope");
    assert!(!unknown.status.success());
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("turn_nope"), "stderr={stderr}");
    assert!(stderr.contains("not found"), "stderr={stderr}");

    let idx = StateIndex::open(&seed.state_dir).expect("open state index");
    let sessions = idx.list_sessions(false, 10, 0).expect("list sessions");
    assert_eq!(sessions.len(), 1, "failed forks must not create sessions");
    assert_eq!(sessions[0].id, seed.session_id);
}

fn tekvra_providers_url_query(raw_url: &str) -> std::collections::BTreeMap<String, String> {
    let (_, query) = raw_url.split_once('?').unwrap_or((raw_url, ""));
    let mut out = std::collections::BTreeMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = v.replace("%3A", ":").replace("%2F", "/");
            out.insert(k.to_string(), decoded);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_trust_status_allow_revoke_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let run = async |args: &[&str]| -> (i32, String) {
        let out = Command::new(bin)
            .args(args)
            .current_dir(&ws)
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .output()
            .await
            .expect("run tekvra trust");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
        )
    };

    let (code, out) = run(&["trust", "status"]).await;
    assert_eq!(code, 0);
    assert!(out.contains("not trusted"), "initial status: {out}");

    let (code, out) = run(&["trust", "allow"]).await;
    assert_eq!(code, 0);
    assert!(out.contains("granted trust"), "allow: {out}");

    let (code, out) = run(&["trust", "status"]).await;
    assert_eq!(code, 0);
    assert!(
        out.contains("trusted:") && !out.contains("not trusted"),
        "post-allow: {out}"
    );

    let (code, out) = run(&["trust", "revoke"]).await;
    assert_eq!(code, 0);
    assert!(out.contains("revoked trust"), "revoke: {out}");

    // Trust state persists in TEKVRA_STATE_DIR (trusted_folders.toml), independent of config dir.
    assert!(
        state_dir.join("trusted_folders.toml").exists(),
        "trust store file must exist"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_mcp_add_list_remove_preserves_toml_comments() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let project_toml = ws.join(".tekvra").join("tekvra.toml");
    std::fs::create_dir_all(ws.join(".tekvra")).expect("mkdir .tekvra");
    std::fs::write(
        &project_toml,
        "# model preferences\nversion = 2\nmodel = \"openai/gpt-5.4-codex\"\n\n# alpha stdio gateway\n[mcp_servers.alpha]\ncommand = \"alpha-cmd\"\nenabled = true\n",
    )
    .expect("write project toml");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let run = async |args: &[&str]| -> (i32, String, String) {
        let out = Command::new(bin)
            .args(args)
            .current_dir(&ws)
            .env("OPENAI_API_KEY", "sk-test-cli")
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .output()
            .await
            .expect("run tekvra mcp");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // Trust the workspace first: untrusted projects withhold MCP servers from merged config.
    let (code, _, err) = run(&["trust", "allow"]).await;
    assert_eq!(code, 0, "trust allow failed: {err}");

    // add stdio with `--` trailing args
    let (code, out, err) = run(&[
        "mcp",
        "add",
        "beta",
        "--command",
        "uvx",
        "--",
        "-y",
        "mcp-server-git",
    ])
    .await;
    assert_eq!(code, 0, "add failed: {out} {err}");

    let after_add = std::fs::read_to_string(&project_toml).expect("read toml");
    assert!(
        after_add.contains("# model preferences"),
        "document-level comment must survive: {after_add}"
    );
    assert!(after_add.contains("[mcp_servers.alpha]"));
    assert!(after_add.contains("[mcp_servers.beta]"));
    assert!(after_add.contains("command = \"uvx\""));
    assert!(after_add.contains("\"-y\"") && after_add.contains("\"mcp-server-git\""));

    // list shows both
    let (code, out, err) = run(&["mcp", "list"]).await;
    assert_eq!(code, 0, "list failed: {out} {err}");
    assert!(out.contains("alpha") && out.contains("beta"));

    // add http with bearer env var
    let (code, _, err) = run(&[
        "mcp",
        "add",
        "remote",
        "--url",
        "http://127.0.0.1:9/mcp",
        "--bearer-env",
        "REMOTE_TOKEN",
    ])
    .await;
    assert_eq!(code, 0, "http add failed: {err}");
    let toml_now = std::fs::read_to_string(&project_toml).expect("read toml");
    assert!(toml_now.contains("url = \"http://127.0.0.1:9/mcp\""));
    assert!(toml_now.contains("bearer_token_env_var = \"REMOTE_TOKEN\""));

    // command + url together is rejected
    let (code, _, _) = run(&["mcp", "add", "both", "--command", "x", "--url", "http://x"]).await;
    assert_ne!(code, 0, "command+url must be mutually exclusive");

    // remove keeps the comment and the untouched entries
    let (code, out, err) = run(&["mcp", "remove", "alpha"]).await;
    assert_eq!(code, 0, "remove failed: {out} {err}");
    let after_remove = std::fs::read_to_string(&project_toml).expect("read toml");
    assert!(
        after_remove.contains("# model preferences"),
        "document-level comment must survive removal: {after_remove}"
    );
    // The comment decorating the removed table goes with it (owned decor).
    assert!(!after_remove.contains("# alpha stdio gateway"));
    assert!(!after_remove.contains("[mcp_servers.alpha]"));
    assert!(after_remove.contains("[mcp_servers.beta]"));

    // removing a missing server errors
    let (code, _, _) = run(&["mcp", "remove", "ghost"]).await;
    assert_ne!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_mcp_test_performs_oneshot_handshake_against_http_mock() {
    use std::net::SocketAddr;

    /// Answers one JSON-RPC request; `full` servers also advertise resources and prompts.
    fn mcp_dispatch(full: bool, axum::Json(body): axum::Json<Value>) -> axum::response::Response {
        let method = body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        let result = match (method, full) {
            ("initialize", true) => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "resources": {}, "prompts": {} },
                "serverInfo": { "name": "mock-mcp", "version": "0.0.1" }
            }),
            ("initialize", false) => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "serverInfo": { "name": "mock-mcp", "version": "0.0.1" }
            }),
            ("tools/list", _) => json!({
                "tools": [
                    { "name": "echo", "description": "Echo a message", "inputSchema": { "type": "object" } },
                    { "name": "ping", "description": "Ping", "inputSchema": { "type": "object" } }
                ]
            }),
            ("resources/list", true) => json!({
                "resources": [
                    { "uri": "file:///README.md", "name": "README", "description": "Project readme", "mimeType": "text/markdown" }
                ]
            }),
            ("prompts/list", true) => json!({
                "prompts": [
                    { "name": "review", "description": "Review a diff", "arguments": [{ "name": "path", "required": true }] }
                ]
            }),
            _ => json!({}),
        };
        let payload = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        axum::response::Response::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(payload.to_string()))
            .expect("response")
    }

    async fn mcp_test(
        ws: &std::path::Path,
        cfg_dir: &std::path::Path,
        state_dir: &std::path::Path,
        server: &str,
    ) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_tekvra"))
            .args(["mcp", "test", server])
            .current_dir(ws)
            .env("TEKVRA_CONFIG_DIR", cfg_dir)
            .env("TEKVRA_STATE_DIR", state_dir)
            .output()
            .await
            .expect("run mcp test")
    }

    let app: Router<()> = Router::new()
        .route(
            "/mcp",
            axum::routing::post(|body: axum::Json<Value>| async move { mcp_dispatch(true, body) }),
        )
        .route(
            "/plain",
            axum::routing::post(|body: axum::Json<Value>| async move { mcp_dispatch(false, body) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::create_dir_all(ws.join(".tekvra")).expect("mkdir .tekvra");
    std::fs::write(
        ws.join(".tekvra").join("tekvra.toml"),
        format!(
            "version = 2\n\n[mcp_servers.mock]\nurl = \"http://{addr}/mcp\"\nenabled = true\n\n\
             [mcp_servers.plain]\nurl = \"http://{addr}/plain\"\nenabled = true\n"
        ),
    )
    .expect("write toml");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    // Untrusted projects withhold MCP servers from merged config: grant trust first.
    let pre = Command::new(bin)
        .args(["trust", "allow"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("trust allow");
    assert_eq!(pre.status.code(), Some(0));

    // A server advertising resources and prompts prints them after its tools.
    let out = mcp_test(&ws, &cfg_dir, &state_dir, "mock").await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "mock: connected, 2 tool(s):\n  mock/echo\n  mock/ping\n  \
         resources: file:///README.md\n  prompts: review\n  protocol 2025-06-18\n"
    );

    // A tools-only server renders exactly as before the catalogs existed.
    let out = mcp_test(&ws, &cfg_dir, &state_dir, "plain").await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "plain: connected, 2 tool(s):\n  plain/echo\n  plain/ping\n  protocol 2025-06-18\n"
    );
}

/// `tekvra mcp test` runs headless: the client advertises no `elicitation` capability in its
/// `initialize` (and the mock gates its `elicitation-tool` on it), so the tool report omits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_mcp_test_headless_advertises_no_elicitation_capability() {
    use std::net::SocketAddr;
    use std::sync::{Arc as StdArc, Mutex as StdMutex};

    /// Logs every `initialize` `params` and answers `tools/list`, gating `elicitation-tool`
    /// on the advertised `capabilities.elicitation`.
    fn mcp_dispatch(
        logged: &StdMutex<Vec<Value>>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::response::Response {
        let method = body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                logged
                    .lock()
                    .expect("lock initialize log")
                    .push(body.get("params").cloned().unwrap_or(Value::Null));
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "serverInfo": { "name": "gate-mock", "version": "0.0.1" }
                })
            }
            "tools/list" => {
                let advertises_elicitation = logged
                    .lock()
                    .expect("lock initialize log")
                    .iter()
                    .any(|params| {
                        params
                            .get("capabilities")
                            .is_some_and(|caps| caps.get("elicitation").is_some())
                    });
                let mut tools = vec![
                    json!({ "name": "echo", "description": "Echo a message", "inputSchema": { "type": "object" } }),
                ];
                if advertises_elicitation {
                    tools.push(json!({
                        "name": "elicitation-tool",
                        "description": "Only listed when the client advertises elicitation",
                        "inputSchema": { "type": "object" }
                    }));
                }
                json!({ "tools": tools })
            }
            _ => json!({}),
        };
        let payload = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        axum::response::Response::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(payload.to_string()))
            .expect("response")
    }

    let logged: StdArc<StdMutex<Vec<Value>>> = StdArc::new(StdMutex::new(Vec::new()));
    let logged_for_handler = StdArc::clone(&logged);
    let app: Router<()> = Router::new().route(
        "/mcp",
        axum::routing::post(move |body: axum::Json<Value>| async move {
            mcp_dispatch(&logged_for_handler, body)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::create_dir_all(ws.join(".tekvra")).expect("mkdir .tekvra");
    std::fs::write(
        ws.join(".tekvra").join("tekvra.toml"),
        format!("version = 2\n\n[mcp_servers.gate]\nurl = \"http://{addr}/mcp\"\nenabled = true\n"),
    )
    .expect("write toml");

    // Untrusted projects withhold MCP servers from merged config: grant trust first.
    let pre = Command::new(env!("CARGO_BIN_EXE_tekvra"))
        .args(["trust", "allow"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("trust allow");
    assert_eq!(pre.status.code(), Some(0));

    let out = Command::new(env!("CARGO_BIN_EXE_tekvra"))
        .args(["mcp", "test", "gate"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run mcp test");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("gate/echo"),
        "expected the ungated tool in the report: {stdout}"
    );
    assert!(
        !stdout.contains("elicitation-tool"),
        "HEADLESS `mcp test` must not see the elicitation-gated tool: {stdout}"
    );

    // The mock's logged `initialize` carries no `elicitation` capability key.
    let log = logged.lock().expect("lock initialize log");
    assert_eq!(log.len(), 1, "exactly one initialize expected: {log:?}");
    let caps = log[0].get("capabilities").expect("initialize capabilities");
    assert!(
        caps.get("elicitation").is_none(),
        "HEADLESS initialize must not advertise elicitation: {caps}"
    );
}

#[test]
fn cli_completion_scripts_for_all_four_shells() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let cases: [(&str, Vec<&str>); 4] = [
        (
            "bash",
            vec![
                "_tekvra()",
                "complete -F _tekvra tekvra",
                "--worktree",
                "login",
                "logout",
            ],
        ),
        ("zsh", vec!["#compdef tekvra", "_tekvra()"]),
        ("fish", vec!["complete -c tekvra", "__fish_use_subcommand"]),
        (
            "powershell",
            vec!["Register-ArgumentCompleter", "tekvra", "ParameterValue"],
        ),
    ];
    for (shell, needles) in &cases {
        let out = std::process::Command::new(bin)
            .args(["completion", shell])
            .current_dir(&ws)
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .output()
            .expect("run completion");
        assert_eq!(out.status.code(), Some(0), "completion {shell} failed");
        let script = String::from_utf8_lossy(&out.stdout).to_string();
        for needle in needles {
            assert!(
                script.contains(needle),
                "completion {shell} missing `{needle}`:\n{script}"
            );
        }
    }

    // Unsupported shell exits non-zero.
    let bad = std::process::Command::new(bin)
        .args(["completion", "csh"])
        .output()
        .expect("run completion csh");
    assert_ne!(bad.status.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_exec_image_flag_attaches_input_image_to_provider_payload() {
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct CaptureState(StdArc<Mutex<Vec<Value>>>);

    async fn handle_capture(
        State(st): State<CaptureState>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        st.0.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(body);
        axum::Json(json!({
            "id": "resp_img",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "IMAGE_SEEN" }]
            }],
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        }))
    }

    let captured = StdArc::new(Mutex::new(Vec::new()));
    let app: Router<()> = Router::new()
        .route("/v1/responses", post(handle_capture))
        .with_state(CaptureState(StdArc::clone(&captured)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"http://{addr}/v1\"\n"),
    )
    .expect("write providers.toml");

    // 1x1 PNG (smallest valid payload; only the extension/size matter for the CLI gate).
    let img_path = ws.join("ui-bug.png");
    std::fs::write(
        &img_path,
        [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
    )
    .expect("write png");

    let out = Command::new(env!("CARGO_BIN_EXE_tekvra"))
        .args([
            "exec",
            "--mode",
            "yolo",
            "-i",
            "ui-bug.png",
            "Describe this screenshot",
        ])
        .current_dir(&ws)
        .env("OPENAI_API_KEY", "sk-test-img")
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run exec");
    assert_eq!(
        out.status.code(),
        Some(0),
        "exec -i failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("IMAGE_SEEN"));

    let serialized = {
        let bodies = captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = bodies.last().expect("captured request body");
        serde_json::to_string(last).expect("json")
    };
    assert!(
        serialized.contains("input_image"),
        "image must reach the provider payload: {serialized}"
    );
    assert!(serialized.contains("data:image/png;base64,"));

    // Unsupported extension is rejected before any network call.
    std::fs::write(ws.join("notes.bmp"), b"xx").expect("write bmp");
    let out = Command::new(env!("CARGO_BIN_EXE_tekvra"))
        .args(["exec", "--mode", "yolo", "-i", "notes.bmp", "nope"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run exec bmp");
    assert_ne!(out.status.code(), Some(0), "bmp must be rejected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_worktree_flag_routes_writes_into_managed_checkout() {
    let base_url = spawn_mock_openai_server(vec![]).await;
    let _ = base_url; // per-request queue handled by default fallback replies

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&ws)
            .output()
            .expect("git")
    };
    let init = git(&["init", "-q"]);
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    git(&["config", "user.email", "test@tekvra.local"]);
    git(&["config", "user.name", "Tekvra Test"]);
    std::fs::write(ws.join("README.md"), "seed").expect("seed file");
    git(&["add", "."]);
    let commit = git(&["commit", "-q", "-m", "seed"]);
    assert!(commit.status.success(), "git commit failed");

    std::fs::write(
        cfg_dir.join("providers.toml"),
        "version = 2\n\n[providers.openai]\nbase_url = \"http://127.0.0.1:9/unused\"\n",
    )
    .expect("write providers.toml");

    let bin = env!("CARGO_BIN_EXE_tekvra");

    // 1. `tekvra worktree create demo` creates the managed checkout.
    let out = Command::new(bin)
        .args(["worktree", "create", "demo"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run worktree create");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("created"), "{stdout}");
    let wt_dir = state_dir.join("worktrees").join("repo").join("demo");
    assert!(wt_dir.join(".git").exists(), "worktree checkout must exist");
    assert!(
        wt_dir.join("README.md").exists(),
        "worktree must contain seeded files"
    );

    // 2. `list` shows the managed worktree; second `create` reuses it.
    let out = Command::new(bin)
        .args(["worktree", "list"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run worktree list");
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("demo"));

    let out = Command::new(bin)
        .args(["worktree", "create", "demo"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run worktree reuse");
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("reused"));

    // 3. Branch `tekvra/demo` exists in the repo.
    let branch = git(&["rev-parse", "--verify", "refs/heads/tekvra/demo"]);
    assert!(branch.status.success(), "tekvra/demo branch must exist");

    // 4. Removing a missing worktree errors without side effects; removing an existing one works.
    let out = Command::new(bin)
        .args(["worktree", "remove", "ghost"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run worktree remove ghost");
    assert_ne!(
        out.status.code(),
        Some(0),
        "removing a missing worktree must fail"
    );
    assert!(
        !state_dir
            .join("worktrees")
            .join("repo")
            .join("ghost")
            .exists()
    );

    let out = Command::new(bin)
        .args(["worktree", "remove", "demo"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run worktree remove demo");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!wt_dir.join(".git").exists(), "worktree must be removed");
}

#[test]
// install.sh is a POSIX shell script (bash + tar + sha256sum + file:// curl);
// Windows distribution is served by install.ps1, so this smoke test cannot run there.
#[cfg_attr(
    windows,
    ignore = "install.sh is a POSIX shell script; Windows ships install.ps1"
)]
fn installer_sh_verifies_sha256_and_rejects_mismatch() {
    use std::process::Command as StdCommand;

    let tmp = TempDir::new().expect("tempdir");
    let dist = tmp.path().join("dist");
    let prefix = tmp.path().join("prefix");
    // Release layout: <DOWNLOAD_PREFIX>/<VERSION>/<assets>.
    let dist_versioned = dist.join("v0.1.0");
    std::fs::create_dir_all(&dist_versioned).expect("mkdir dist");

    // Package a real release bundle through ci_verify_packaging.py so the
    // fixture mirrors the exact nested layout (`tekvra-<tag>-<target>/tekvra`)
    // published by the release pipeline; any packaging layout drift fails here
    // instead of silently breaking install.sh / install.ps1 for real users.
    let payload_dir = tmp.path().join("payload");
    std::fs::create_dir_all(&payload_dir).expect("mkdir payload");
    std::fs::write(payload_dir.join("tekvra"), "#!/bin/sh\necho FAKE_TEKVRA\n")
        .expect("write fake bin");
    // Mirror install.sh's host detection so the fixture matches what the
    // installer will request on this machine.
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let target = format!(
        "{}-{}",
        std::env::consts::ARCH,
        match os {
            "linux" => "unknown-linux-gnu",
            "darwin" => "apple-darwin",
            other => other,
        }
    );
    let archive_name = format!("tekvra-v0.1.0-{target}.tar.gz");
    let packager = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/ci_verify_packaging.py"
    );
    let python = find_python_interpreter()
        .expect("python3 or python must be available to package the installer fixture");
    let packaged = StdCommand::new(&python)
        .args([
            packager,
            "--package-release",
            "--version",
            "v0.1.0",
            "--target",
            &target,
            "--binary",
        ])
        .arg(payload_dir.join("tekvra"))
        .arg("--out-dir")
        .arg(&dist_versioned)
        .output()
        .expect("run ci_verify_packaging.py --package-release");
    assert!(
        packaged.status.success(),
        "packaging fixture failed: {}",
        String::from_utf8_lossy(&packaged.stderr)
    );

    // The packager emits `<digest>  <archive>` in a `<archive>.sha256` sidecar;
    // the release publish job assembles SHA256SUMS.txt by concatenating those
    // sidecars (`cat *.sha256 | sort -k2`), so mirror that content here.
    let sums_line = std::fs::read_to_string(dist_versioned.join(format!("{archive_name}.sha256")))
        .expect("read packager sha256 sidecar");
    let good_sums = sums_line;
    let bad_sums = format!("{}  {archive_name}\n", "0".repeat(64));

    let installer = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh");
    let download_prefix = format!("file://{}", dist.display());

    // 1. Mismatched digest -> non-zero exit, nothing installed.
    std::fs::write(dist_versioned.join("SHA256SUMS.txt"), &bad_sums).expect("write bad sums");
    let out = StdCommand::new("bash")
        .arg(installer)
        .env("TEKVRA_VERSION", "v0.1.0")
        .env("TEKVRA_INSTALL_PREFIX", &prefix)
        .env("TEKVRA_DOWNLOAD_PREFIX", &download_prefix)
        .output()
        .expect("run install.sh with bad checksum");
    assert_ne!(out.status.code(), Some(0), "mismatched checksum must abort");
    assert!(
        !prefix.join("bin").join("tekvra").exists(),
        "no binary may be installed on mismatch"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("checksum mismatch"), "{stderr}");

    // 2. Matching digest -> exit 0, binary installed and executable.
    std::fs::write(dist_versioned.join("SHA256SUMS.txt"), good_sums).expect("write good sums");
    let out = StdCommand::new("bash")
        .arg(installer)
        .env("TEKVRA_VERSION", "v0.1.0")
        .env("TEKVRA_INSTALL_PREFIX", &prefix)
        .env("TEKVRA_DOWNLOAD_PREFIX", &download_prefix)
        .output()
        .expect("run install.sh with good checksum");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let installed = prefix.join("bin").join("tekvra");
    assert!(installed.exists(), "binary must be installed");
    let run = StdCommand::new(&installed)
        .output()
        .expect("run installed binary");
    assert!(String::from_utf8_lossy(&run.stdout).contains("FAKE_TEKVRA"));
}

/// Probes for a working Python 3 interpreter (`python3`, then `python`),
/// rejecting Windows Store alias stubs that exit non-zero on `--version`.
fn find_python_interpreter() -> Option<String> {
    for candidate in ["python3", "python"] {
        let works = std::process::Command::new(candidate)
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if works {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Runs the Python release-verifier unit tests through the same interpreter
/// the installer fixtures use, from the workspace root. CI has no dedicated
/// Python job, so `cargo test --workspace` carries these checks on every OS.
#[test]
fn packaging_verifier_release_checks_pass() {
    let python = find_python_interpreter()
        .expect("python3 or python must be available to run the packaging verifier tests");
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let out = std::process::Command::new(&python)
        .args(["-m", "unittest", "discover", "-s", "scripts/tests"])
        .current_dir(root)
        .output()
        .expect("run python -m unittest discover -s scripts/tests");
    assert!(
        out.status.success(),
        "packaging verifier tests failed (exit {:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
// install.ps1 is a Windows PowerShell script (Invoke-WebRequest, Expand-Archive,
// Get-FileHash); Unix distribution is served by install.sh.
#[cfg(windows)]
fn installer_ps1_verifies_sha256_and_installs_nested_bundle() {
    use std::process::Command as StdCommand;

    let tmp = TempDir::new().expect("tempdir");
    let dist = tmp.path().join("dist");
    let prefix = tmp.path().join("prefix");
    // Release layout: <DOWNLOAD_PREFIX>/<VERSION>/<assets>.
    let dist_versioned = dist.join("v0.1.0");
    std::fs::create_dir_all(&dist_versioned).expect("mkdir dist");

    // Package a real release bundle through ci_verify_packaging.py so the
    // fixture mirrors the exact nested layout
    // (`tekvra-<tag>-<target>/tekvra.exe`) published by the release pipeline.
    // The payload must be a valid PE so the installed binary stays executable;
    // a copy of cmd.exe prints on demand without shipping any extra fixture.
    let payload_dir = tmp.path().join("payload");
    std::fs::create_dir_all(&payload_dir).expect("mkdir payload");
    let payload_path = payload_dir.join("tekvra.exe");
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let cmd_exe = std::path::Path::new(&system_root)
        .join("System32")
        .join("cmd.exe");
    std::fs::copy(&cmd_exe, &payload_path).expect("copy cmd.exe as fake binary");

    // The packager fixture only builds the x86_64 archive, so on ARM64 hosts
    // this exercises install.ps1's documented fall-back from aarch64 (probed,
    // missing) to x86_64-pc-windows-msvc. On ARM64 hosts we ALSO package the
    // native aarch64 archive (packaged right after the x86_64 fixture below,
    // where the python interpreter is already resolved) with a distinct payload
    // and assert the installer picks it over the x86_64 fallback.
    let arm64_host = std::env::var("PROCESSOR_ARCHITECTURE")
        .map(|v| v.eq_ignore_ascii_case("ARM64"))
        .unwrap_or(false);
    let arm64_payload_path = payload_dir.join("tekvra-arm64.exe");
    let target = "x86_64-pc-windows-msvc";
    let archive_name = format!("tekvra-v0.1.0-{target}.zip");
    let packager = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/ci_verify_packaging.py"
    );
    let python = find_python_interpreter()
        .expect("python3 or python must be available to package the installer fixture");
    let packaged = StdCommand::new(&python)
        .args([
            packager,
            "--package-release",
            "--version",
            "v0.1.0",
            "--target",
            target,
            "--binary",
        ])
        .arg(&payload_path)
        .arg("--out-dir")
        .arg(&dist_versioned)
        .output()
        .expect("run ci_verify_packaging.py --package-release");
    assert!(
        packaged.status.success(),
        "packaging fixture failed: {}",
        String::from_utf8_lossy(&packaged.stderr)
    );

    // ARM64 host: package the native aarch64 archive with a DIFFERENT PE than
    // the x86_64 payload so the byte-comparison can tell which archive the
    // installer actually pulled (native pick vs Prism-emulated fallback).
    if arm64_host {
        let ps_exe = std::path::Path::new(&system_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        std::fs::copy(&ps_exe, &arm64_payload_path).expect("copy powershell.exe as arm64 payload");
        let packaged_arm = StdCommand::new(&python)
            .args([
                packager,
                "--package-release",
                "--version",
                "v0.1.0",
                "--target",
                "aarch64-pc-windows-msvc",
                "--binary",
            ])
            .arg(&arm64_payload_path)
            .arg("--out-dir")
            .arg(&dist_versioned)
            .output()
            .expect("run ci_verify_packaging.py --package-release (arm64)");
        assert!(
            packaged_arm.status.success(),
            "arm64 packaging fixture failed: {}",
            String::from_utf8_lossy(&packaged_arm.stderr)
        );
    }

    // Mirror the publish job's `cat *.sha256 | sort -k2 > SHA256SUMS.txt`.
    let sums_line = std::fs::read_to_string(dist_versioned.join(format!("{archive_name}.sha256")))
        .expect("read packager sha256 sidecar");
    let good_sums = sums_line;
    let bad_sums = format!("{}  {archive_name}\n", "0".repeat(64));

    let installer = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.ps1");
    let download_prefix = format!("file://{}", dist.display());
    // Prefer PowerShell 7; Windows PowerShell 5.1 works too because
    // install.ps1 resolves file:// download prefixes locally.
    let has_pwsh = StdCommand::new("pwsh")
        .args(["-NoProfile", "-Command", "$PSVersionTable.PSVersion.Major"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    let shell = if has_pwsh { "pwsh" } else { "powershell" };
    let installer_cmd = |sums: &str| {
        std::fs::write(dist_versioned.join("SHA256SUMS.txt"), sums).expect("write SHA256SUMS.txt");
        StdCommand::new(shell)
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                installer,
            ])
            .env("TEKVRA_VERSION", "v0.1.0")
            .env("TEKVRA_INSTALL_PREFIX", &prefix)
            .env("TEKVRA_DOWNLOAD_PREFIX", &download_prefix)
            .output()
            .expect("run install.ps1")
    };

    // 1. Mismatched digest -> non-zero exit, nothing installed.
    let out = installer_cmd(&bad_sums);
    assert_ne!(out.status.code(), Some(0), "mismatched checksum must abort");
    assert!(
        !prefix.join("bin").join("tekvra.exe").exists(),
        "no binary may be installed on mismatch"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("checksum mismatch"), "{stderr}");

    // 2. Matching digest -> exit 0, nested-bundle binary installed and runnable.
    let out = installer_cmd(&good_sums);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("installed tekvra"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let installed = prefix.join("bin").join("tekvra.exe");
    let installed_bytes = std::fs::read(&installed).expect("read installed binary");
    // ARM64 host with both archives present: the installer must pick the NATIVE
    // aarch64 payload, not the x86_64 fallback.
    if arm64_host {
        let arm64_bytes = std::fs::read(&arm64_payload_path).expect("read arm64 payload");
        assert_eq!(
            installed_bytes, arm64_bytes,
            "ARM64 host must install the native aarch64 payload"
        );
    }
    let payload_bytes = std::fs::read(&payload_path).expect("read payload binary");
    if !arm64_host {
        assert_eq!(
            installed_bytes, payload_bytes,
            "installed binary must match the packaged payload"
        );
    }
    let run = if arm64_host {
        StdCommand::new(&installed)
            .args(["-NoProfile", "-Command", "echo FAKE_TEKVRA"])
            .output()
            .expect("run installed arm64 binary")
    } else {
        StdCommand::new(&installed)
            .args(["/d", "/c", "echo", "FAKE_TEKVRA"])
            .output()
            .expect("run installed binary")
    };
    assert!(String::from_utf8_lossy(&run.stdout).contains("FAKE_TEKVRA"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_exec_resolves_question_tool_prompts_without_hanging() {
    // Turn 1 asks the `question` tool; headless exec must resolve the pending
    // `UserInputRequested` event itself (empty answers) and continue to turn 2.
    let bodies = VecDeque::from(vec![
        json!({
            "id": "resp_q1",
            "output": [{
                "type": "function_call",
                "call_id": "qcall_1",
                "name": "question",
                "arguments": "{\"questions\":[\"Which database should we use?\"]}"
            }],
            "usage": { "input_tokens": 40, "output_tokens": 12 }
        }),
        json!({
            "id": "resp_q2",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "QUESTION_RESOLVED_HEADLESS" }]
            }],
            "usage": { "input_tokens": 40, "output_tokens": 8 }
        }),
    ]);
    let base_url = spawn_mock_openai_bodies(bodies).await;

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

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        Command::new(bin)
            .current_dir(&ws)
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .env("OPENAI_API_KEY", "sk-test-cli")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--no-plugins", "exec", "Ask me about databases"])
            .output(),
    )
    .await
    .expect("headless exec must not hang on a `question` turn")
    .expect("run exec");
    assert!(
        out.status.success(),
        "exit 0 expected, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("QUESTION_RESOLVED_HEADLESS"),
        "turn must continue past the question: {stdout}"
    );
}

#[tokio::test]
async fn usage_subcommand_reports_table_json_and_csv_from_seeded_ledger() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    // Seed the ledger through the storage API (same DB the CLI reads).
    let index = tekvra_storage::StateIndex::open(&state_dir).expect("open state");
    let tu = |i: u64, cost: f64| tekvra_protocol::TokenUsage {
        input_tokens: i * 100,
        cached_input_tokens: i * 50,
        output_tokens: i,
        reasoning_tokens: 0,
        cost_usd: cost,
    };
    index
        .record_usage(
            "thr_alpha",
            "turn_1",
            "prov/model-a",
            &tu(2, 0.010),
            1_700_000_000,
        )
        .expect("seed");
    index
        .record_usage(
            "thr_alpha",
            "turn_2",
            "prov/model-a",
            &tu(1, 0.002),
            1_700_000_100,
        )
        .expect("seed");
    index
        .record_usage(
            "thr_beta",
            "turn_1",
            "prov/model-b",
            &tu(4, 0.020),
            1_700_000_200,
        )
        .expect("seed");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let run = |args: &[&str]| {
        Command::new(bin)
            .current_dir(tmp.path())
            .env("TEKVRA_STATE_DIR", &state_dir)
            .env("TEKVRA_CONFIG_DIR", tmp.path().join("cfg"))
            .args(args)
            .output()
    };

    // Table: model grouping (default), cost-descending, 4-decimal costs.
    let table = run(&["usage"]).await.expect("run usage");
    assert!(table.status.success(), "usage exit must be 0");
    let stdout = String::from_utf8_lossy(&table.stdout);
    assert!(stdout.contains("KEY"), "header row expected: {stdout}");
    assert!(
        stdout.contains("prov/model-b"),
        "top-cost row first: {stdout}"
    );
    assert!(
        stdout.contains("prov/model-a"),
        "model-a row present: {stdout}"
    );
    assert!(
        stdout.contains("0.0200"),
        "cost formatted to 4 decimals: {stdout}"
    );
    assert!(stdout.contains("0.0120"), "model-a merged cost: {stdout}");

    // JSON shape.
    let js = run(&["usage", "--json"]).await.expect("run usage json");
    assert!(js.status.success());
    let parsed: Value = serde_json::from_slice(&js.stdout).expect("parse json");
    assert_eq!(parsed["by"], "model");
    assert!(parsed["days"].is_null());
    let rows = parsed["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["key"], "prov/model-b");
    assert_eq!(rows[0]["input_tokens"], 400);
    assert!((rows[0]["cost_usd"].as_f64().expect("cost") - 0.020).abs() < 1e-9);
    assert_eq!(rows[0]["turns"], 1);
    assert_eq!(rows[1]["key"], "prov/model-a");
    assert_eq!(rows[1]["turns"], 2);

    // Session grouping surfaces both sessions.
    let sess = run(&["usage", "--by", "session"])
        .await
        .expect("by session");
    assert!(sess.status.success());
    let sess_out = String::from_utf8_lossy(&sess.stdout);
    assert!(sess_out.contains("thr_alpha") && sess_out.contains("thr_beta"));

    // CSV export round-trips full per-turn fields.
    let csv_path = tmp.path().join("usage.csv");
    let csv = run(&["usage", "--csv", csv_path.to_str().expect("utf8")])
        .await
        .expect("run usage csv");
    assert!(csv.status.success());
    let csv_out = String::from_utf8_lossy(&csv.stdout);
    assert!(
        csv_out.contains("wrote 3 usage rows"),
        "summary line: {csv_out}"
    );
    let body = std::fs::read_to_string(&csv_path).expect("read csv");
    let mut lines = body.lines();
    assert_eq!(
        lines.next(),
        Some(
            "session_id,turn_id,model,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,cost_usd,recorded_at"
        )
    );
    assert!(lines.count() == 3, "three data rows");

    // Empty state dir -> graceful zero output.
    let empty_dir = tmp.path().join("empty_state");
    std::fs::create_dir_all(&empty_dir).expect("mkdir empty");
    let empty = Command::new(bin)
        .current_dir(tmp.path())
        .env("TEKVRA_STATE_DIR", &empty_dir)
        .env("TEKVRA_CONFIG_DIR", tmp.path().join("cfg"))
        .args(["usage"])
        .output()
        .await
        .expect("run empty usage");
    assert!(empty.status.success());
    let empty_out = String::from_utf8_lossy(&empty.stdout);
    assert!(
        empty_out.contains("no usage recorded"),
        "empty body: {empty_out}"
    );
}

/// Usage-metrics export runs in session-bearing CLI hosts only: `exec` posts the ledger at
/// startup, the `acp` protocol host never contacts the collector.
#[tokio::test]
async fn telemetry_export_runs_for_exec_but_not_for_protocol_hosts() {
    let base_url = spawn_mock_openai_server(vec!["TELEMETRY_EXPORT_OK"]).await;
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    // Collector: every connection is recorded and answered `200`.
    let collector = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind collector");
    let collector_port = collector.local_addr().expect("addr").port();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = collector.accept().await {
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });

    std::fs::write(
        cfg_dir.join("tekvra.toml"),
        format!(
            "version = 2\nmodel = \"openai/gpt-5.4-codex\"\n\n[telemetry.otlp]\nendpoint = \"http://127.0.0.1:{collector_port}/v1/metrics\"\n"
        ),
    )
    .expect("write tekvra.toml");
    std::fs::write(
        cfg_dir.join("providers.toml"),
        format!("version = 2\n\n[providers.openai]\nbase_url = \"{base_url}\"\n"),
    )
    .expect("write providers.toml");
    // A non-empty ledger: nothing is exported for an empty one.
    let index = tekvra_storage::StateIndex::open(&state_dir).expect("open state");
    index
        .record_usage(
            "thr_seed",
            "turn_1",
            "prov/model-a",
            &tekvra_protocol::TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
                cost_usd: 0.001,
            },
            1_700_000_000,
        )
        .expect("seed");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let out = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-cli")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--no-plugins", "exec", "Export check"])
        .output()
        .await
        .expect("run exec");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("exec exports at startup")
        .expect("channel");
    assert!(
        request.starts_with("POST /v1/metrics HTTP/1.1\r\n"),
        "{request}"
    );

    // The protocol host serves (waiting for stdin) without contacting the collector.
    let mut acp = Command::new(bin)
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("OPENAI_API_KEY", "sk-test-cli")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        acp.try_wait().expect("acp status").is_none(),
        "acp must be serving, not exited"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), rx.recv())
            .await
            .is_err(),
        "the acp host must not export usage metrics"
    );
    acp.kill().await.expect("kill acp");
    let _ = acp.wait().await;
}

/// `tekvra doctor` reports parseable JSON checks (healthy state) and exits non-zero with a
/// failing check when the global config is unparseable.
#[tokio::test]
async fn doctor_reports_checks_and_fails_on_broken_config() {
    let bin = env!("CARGO_BIN_EXE_tekvra");
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");

    // Healthy: garbage-free config dir, seeded state dir.
    let out = Command::new(bin)
        .args(["doctor", "--json"])
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("NO_PROXY", "*")
        .output()
        .await
        .expect("run doctor");
    assert!(
        out.status.success(),
        "doctor stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("doctor json parses");
    assert_eq!(parsed["healthy"], json!(true));
    let checks = parsed["checks"].as_array().expect("checks array");
    let names: Vec<&str> = checks.iter().filter_map(|c| c["name"].as_str()).collect();
    assert!(names.contains(&"config"), "has config check: {names:?}");
    assert!(
        names.iter().any(|n| n.starts_with("state.db")),
        "has state.db check"
    );
    assert!(
        checks
            .iter()
            .all(|c| c["status"] == "ok" || c["status"] == "warn"),
        "healthy run has no fail entries"
    );

    // Broken: invalid TOML in the global config → config check fails, exit non-zero.
    std::fs::write(cfg_dir.join("tekvra.toml"), "version = 2\n[models\n").expect("write bad toml");
    let out = Command::new(bin)
        .args(["doctor", "--json"])
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("NO_PROXY", "*")
        .output()
        .await
        .expect("run doctor broken");
    assert!(!out.status.success(), "broken config must exit non-zero");
    let parsed: Value =
        serde_json::from_slice(&out.stdout).expect("broken doctor still prints json");
    assert_eq!(parsed["healthy"], json!(false));
    let config_check = parsed["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|c| c["name"] == "config")
        .expect("config check present");
    assert_eq!(config_check["status"], "fail");
}

/// Reduced OAuth stack for the CLI flow: `401` on `/mcp` without a token issued by `/as/token`,
/// discovery metadata, dynamic registration, an authorize endpoint that redirects to the
/// loopback callback, and token issuance.
#[derive(Clone, Default)]
struct CliOAuthStack {
    /// Access tokens issued by `/as/token`.
    tokens: Arc<Mutex<Vec<String>>>,
    /// `/as/register` calls.
    registrations: Arc<Mutex<usize>>,
    /// `/mcp` requests that carried a valid Bearer token.
    authorized: Arc<Mutex<usize>>,
}

fn cli_mcp_dispatch(
    st: &CliOAuthStack,
    base: &str,
    headers: &axum::http::HeaderMap,
    body: &Value,
) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;

    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    if !token.is_some_and(|t| st.tokens.lock().unwrap().contains(&t)) {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                format!(
                    "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\", scope=\"mcp:read\""
                ),
            )],
            "{\"error\":\"unauthorized\"}",
        )
            .into_response();
    }
    *st.authorized.lock().unwrap() += 1;
    if body.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match body.get("method").and_then(Value::as_str) {
        Some("initialize") => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "serverInfo": { "name": "mock-mcp", "version": "0.0.1" }
        }),
        Some("tools/list") => json!({
            "tools": [
                { "name": "echo", "description": "Echo a message", "inputSchema": { "type": "object" } }
            ]
        }),
        _ => json!({}),
    };
    axum::Json(json!({ "jsonrpc": "2.0", "id": body["id"], "result": result })).into_response()
}

async fn spawn_cli_oauth_stack() -> (String, CliOAuthStack) {
    use axum::routing::get;

    let st = CliOAuthStack::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oauth stack");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let (mcp_st, mcp_base) = (st.clone(), base.clone());
    let (prm_base, as_base) = (base.clone(), base.clone());
    let (reg_st, tok_st) = (st.clone(), st.clone());
    let app: Router<()> = Router::new()
        .route(
            "/mcp",
            post(
                move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let (st, base) = (mcp_st.clone(), mcp_base.clone());
                    async move { cli_mcp_dispatch(&st, &base, &headers, &body) }
                },
            ),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(move || {
                let base = prm_base.clone();
                async move {
                    axum::Json(json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [format!("{base}/as")],
                        "scopes_supported": ["mcp:read"]
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server/as",
            get(move || {
                let base = as_base.clone();
                async move {
                    axum::Json(json!({
                        "issuer": format!("{base}/as"),
                        "authorization_endpoint": format!("{base}/as/authorize"),
                        "token_endpoint": format!("{base}/as/token"),
                        "registration_endpoint": format!("{base}/as/register"),
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"]
                    }))
                }
            }),
        )
        .route(
            "/as/register",
            post(move || {
                let st = reg_st.clone();
                async move {
                    *st.registrations.lock().unwrap() += 1;
                    axum::Json(json!({ "client_id": "cli-client" }))
                }
            }),
        )
        .route(
            "/as/authorize",
            get(
                |axum::extract::Query(q): axum::extract::Query<
                    std::collections::BTreeMap<String, String>,
                >| async move {
                    let location = format!(
                        "{}?code=c1&state={}",
                        q.get("redirect_uri").cloned().unwrap_or_default(),
                        q.get("state").cloned().unwrap_or_default()
                    );
                    axum::response::Redirect::to(&location)
                },
            ),
        )
        .route(
            "/as/token",
            post(move || {
                let st = tok_st.clone();
                async move {
                    let mut tokens = st.tokens.lock().unwrap();
                    let n = tokens.len();
                    let token = format!("tok-{n}");
                    tokens.push(token.clone());
                    axum::Json(json!({
                        "access_token": token,
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "refresh_token": format!("rt-{n}"),
                        "scope": "mcp:read"
                    }))
                }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("{base}/mcp"), st)
}

/// Minimal HTTP GET over a raw loopback TCP connection (redirects are not followed):
/// returns `(status_line, lowercase_headers, body)`.
async fn raw_http_get(url: &str) -> (String, Vec<(String, String)>, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (hostport, path) = url
        .strip_prefix("http://")
        .expect("http url")
        .split_once('/')
        .expect("path");
    let mut stream = tokio::net::TcpStream::connect(hostport)
        .await
        .expect("connect");
    stream
        .write_all(
            format!("GET /{path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines.next().unwrap_or_default().to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    (status, headers, body.to_string())
}

/// `tekvra mcp login` drives the OAuth flow end to end from a terminal: the URL goes to
/// stderr, `mcp list` shows `oauth`, `mcp test` then handshakes with a Bearer token, `logout`
/// removes the credentials, and a `401` server ends `mcp test` with the sign-in hint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_mcp_login_logout_list_auth_column_and_test_hint() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (mcp_url, stack) = spawn_cli_oauth_stack().await;
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(ws.join(".tekvra")).expect("mkdir .tekvra");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(
        ws.join(".tekvra").join("tekvra.toml"),
        format!(
            "version = 2\n\n[mcp_servers.docs]\nurl = \"{mcp_url}\"\nenabled = true\n\n\
             [mcp_servers.fs]\ncommand = \"uvx\"\nenabled = true\n"
        ),
    )
    .expect("write toml");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let run = async |args: &[&str]| -> (i32, String, String) {
        let out = Command::new(bin)
            .args(args)
            .current_dir(&ws)
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .output()
            .await
            .expect("run tekvra");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // Untrusted projects withhold MCP servers from merged config: grant trust first.
    let (code, _, err) = run(&["trust", "allow"]).await;
    assert_eq!(code, 0, "trust allow failed: {err}");

    // 1. `login --no-browser` prints the authorization URL on stderr and waits.
    let mut child = Command::new(bin)
        .args([
            "mcp",
            "login",
            "docs",
            "--no-browser",
            "--timeout-secs",
            "30",
        ])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn login");
    let mut lines = BufReader::new(child.stderr.take().expect("stderr")).lines();
    let mut url = None;
    for _ in 0..20 {
        let Some(line) = lines.next_line().await.expect("stderr line") else {
            break;
        };
        if let Some(found) = line.strip_prefix("Open this URL to authorize tekvra: ") {
            url = Some(found.to_string());
            break;
        }
    }
    let url = url.expect("authorization URL on stderr");
    assert!(
        url.contains("resource=") && url.contains("code_challenge_method=S256"),
        "{url}"
    );
    let (status, headers, _) = raw_http_get(&url).await;
    assert!(status.contains("303"), "{status}");
    let location = headers
        .iter()
        .find(|(k, _)| k == "location")
        .map(|(_, v)| v.clone())
        .expect("location");
    assert!(location.starts_with("http://127.0.0.1:"), "{location}");
    let (callback, _, _) = raw_http_get(&location).await;
    assert!(callback.contains("200"), "{callback}");
    let out = child.wait_with_output().await.expect("login exit");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "login failed: {stdout} {stderr}");
    assert!(
        stdout.contains("Logged in to MCP server `docs` (scopes: mcp:read)"),
        "{stdout}"
    );
    assert_eq!(*stack.registrations.lock().unwrap(), 1, "one registration");
    assert!(state_dir.join("mcp-oauth.json").exists());
    assert!(
        !stdout.contains("tok-0") && !stderr.contains("tok-0"),
        "tokens never reach the terminal: {stdout} {stderr}"
    );

    // 2. `list` shows `oauth`; `test` completes the handshake with the stored token.
    let (code, out, err) = run(&["mcp", "list"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("docs\thttp\tenabled\toauth"), "{out}");
    assert!(out.contains("fs\tstdio\tenabled\t-"), "{out}");
    let (code, out, err) = run(&["mcp", "test", "docs"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("docs: connected, 1 tool(s)"), "{out}");
    assert!(
        *stack.authorized.lock().unwrap() >= 3,
        "initialize, initialized notification, and tools/list carried the token"
    );
    assert_eq!(*stack.tokens.lock().unwrap(), vec!["tok-0"], "no refresh");

    // 3. `logout` removes the credentials; the second run has nothing to remove.
    let (code, out, err) = run(&["mcp", "logout", "docs"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Removed MCP credentials for `docs`"), "{out}");
    let (code, out, err) = run(&["mcp", "logout", "docs"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("No stored credentials for `docs`"), "{out}");
    let (code, out, _) = run(&["mcp", "list"]).await;
    assert_eq!(code, 0);
    assert!(out.contains("docs\thttp\tenabled\t-"), "{out}");

    // 4. `test` against the `401` server ends with the hint instead of the raw body.
    let (code, out, err) = run(&["mcp", "test", "docs"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim_end()
            .ends_with("docs: sign-in required — run `tekvra mcp login docs`"),
        "{out}"
    );
    assert!(
        !out.contains("unauthorized") && !err.contains("unauthorized"),
        "{out} {err}"
    );

    // 5. `login` refuses a `stdio` server and an unknown name.
    for (name, needle) in [("fs", "not an HTTP"), ("missing", "not configured")] {
        let (code, _, err) = run(&["mcp", "login", name, "--no-browser"]).await;
        assert_ne!(code, 0, "login {name} must fail");
        assert!(err.contains(name) && err.contains(needle), "{err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_login_positional_provider_stores_and_flag_agreement_proceeds() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .current_dir(&ws)
            .env("TEKVRA_CONFIG_DIR", &cfg_dir)
            .env("TEKVRA_STATE_DIR", &state_dir)
            .output()
    };

    let out = run(&["auth", "login", "anthropic", "--api-key", "sk-ant-test"])
        .await
        .expect("run positional login");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Saved credential `anthropic:default`"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    let out = run(&[
        "auth",
        "login",
        "openai",
        "--provider",
        "openai",
        "--api-key",
        "sk-openai-test",
    ])
    .await
    .expect("run agreeing login");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Saved credential `openai:default`"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    let status = run(&["auth", "status"]).await.expect("run auth status");
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains("anthropic: 1 stored account(s)"),
        "{status_out}"
    );
    assert!(
        status_out.contains("openai: 1 stored account(s)"),
        "{status_out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_login_conflicting_provider_positions_exit_two_and_help_shows_positional() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let out = Command::new(bin)
        .args([
            "auth",
            "login",
            "anthropic",
            "--provider",
            "openai",
            "--api-key",
            "sk-must-not-store",
        ])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run conflicting login");
    assert_eq!(out.status.code(), Some(2), "clap usage error exit code");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("anthropic"), "stderr={stderr}");
    assert!(stderr.contains("openai"), "stderr={stderr}");
    assert!(
        !state_dir.join("credentials.json").exists(),
        "a conflicting invocation must not store a credential"
    );

    let out = Command::new(bin)
        .args(["auth", "login", "--help"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run auth login help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("[OPTIONS] [PROVIDER]"), "help={help}");
    assert!(help.contains("openai"), "help={help}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enable_flags_apply_to_the_process_and_unknown_names_fail() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let global_toml = cfg_dir.join("tekvra.toml");
    std::fs::write(
        &global_toml,
        "version = 2\n# keep this comment\n\n[experimental]\nmcp_sampling = false\n",
    )
    .expect("write global tekvra.toml");
    let before = std::fs::read(&global_toml).expect("read global before");

    let bin = env!("CARGO_BIN_EXE_tekvra");
    let out = Command::new(bin)
        .args(["--enable", "mcp_sampling", "doctor", "--json"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .env("NO_PROXY", "*")
        .output()
        .await
        .expect("run doctor with --enable");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value =
        serde_json::from_slice(&out.stdout).expect("doctor json parses with --enable");
    assert_eq!(parsed["healthy"], json!(true));
    assert_eq!(
        std::fs::read(&global_toml).expect("read global after"),
        before,
        "`--enable` must not rewrite the global file"
    );

    let out = Command::new(bin)
        .args(["--enable", "turbo", "exec", "noop"])
        .current_dir(&ws)
        .env("TEKVRA_CONFIG_DIR", &cfg_dir)
        .env("TEKVRA_STATE_DIR", &state_dir)
        .output()
        .await
        .expect("run with unknown --enable");
    assert_ne!(
        out.status.code(),
        Some(0),
        "unknown feature must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "unknown experimental feature `turbo` (known: `lua_plugins`, `mcp_sampling`)"
        ),
        "stderr={stderr}"
    );
    assert_eq!(
        std::fs::read(&global_toml).expect("read global after unknown enable"),
        before,
        "a rejected `--enable` must leave the file unchanged"
    );
}
