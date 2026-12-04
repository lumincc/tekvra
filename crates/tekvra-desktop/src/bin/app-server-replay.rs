//! Scripted stdio JSON-RPC backend: replays a fixed recorded session over the same
//! wire surface as `tekvra app-server --listen stdio://` (design P-D5).
//!
//! Environment knobs (documented in docs/desktop-poc.md §2):
//! - `REPLAY_DELAY_MS` (default 25): delay before the first delta of a turn.
//! - `REPLAY_DELTA_DELAY_MS` (default 5): delay between consecutive deltas.
//! - `REPLAY_LONG=1`: long-run mode (500 assistant deltas, 40 command output deltas).
//! - `REPLAY_ELICIT=1`: adds a scripted `mcpServer/elicitation/request` step.

#![forbid(unsafe_code)]
#![deny(clippy::dbg_macro)]

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const THREAD_ID: &str = "thr_replay";
const MODEL_SPEC: &str = "replay/tekvra-sim";
const MODEL_NAME: &str = "tekvra-sim";
const REPLAY_CWD: &str = "/tmp/tekvra-replay-cwd";
const DIFF_TEXT: &str = "--- a/src/replay_demo.rs\n+++ b/src/replay_demo.rs\n@@ -1,3 +1,4 @@\n fn main() {\n-    println!(\"before\");\n+    println!(\"after\");\n+    replay_line_added_by_poc();\n }\n";
/// The turn's second mutated file: a file the turn created, so the changes view lists a
/// pre-image of `absent` and the reader renders an all-additions diff (phase 4).
const DIFF_TEXT_TWO: &str = "--- a/src/replay_two.rs\n+++ b/src/replay_two.rs\n@@ -0,0 +1,2 @@\n+pub fn created() {}\n+pub fn second() {}\n";
const COMMAND_LINE: &str = "echo replay-command";
const WARNING_SUMMARY: &str = "Tekvra enforces Bash AST decomposition and tool consent rather than an OS kernel process sandbox.";

/// Mutable shared state between the reader loop and turn threads.
struct ReplayState {
    out: mpsc::Sender<String>,
    pending: Mutex<HashMap<String, mpsc::SyncSender<Value>>>,
    initialized: AtomicBool,
    interrupt: AtomicBool,
    turn_running: AtomicBool,
    srv_req_counter: AtomicU64,
    turn_counter: AtomicU64,
    thread_json: Mutex<Value>,
    /// `desktop.recent_workspaces` persisted through `config/value/write` (task 6.2).
    recent_workspaces: Mutex<Vec<String>>,
    /// Mid-turn submissions waiting for the next turn boundary (task 6.4).
    queue: Mutex<Vec<Value>>,
    /// Scripted `thread/snapshot/list` manifests, one per turn that mutated a file
    /// (phase 4). They survive a revert the way the real snapshot store does.
    snapshots: Mutex<Vec<Value>>,
    /// Rollout record count the replay grows per completed turn, so `thread/revert`
    /// can report a shrinking `remainingRecords`.
    record_count: AtomicU64,
    queue_counter: AtomicU64,
    pending_counter: AtomicU64,
}

fn main() {
    let (out_tx, out_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        for line in out_rx {
            if writeln!(lock, "{line}").is_err() {
                break;
            }
            let _ = lock.flush();
        }
    });

    let state = Arc::new(ReplayState {
        out: out_tx,
        pending: Mutex::new(HashMap::new()),
        initialized: AtomicBool::new(false),
        interrupt: AtomicBool::new(false),
        turn_running: AtomicBool::new(false),
        srv_req_counter: AtomicU64::new(0),
        turn_counter: AtomicU64::new(0),
        thread_json: Mutex::new(thread_json(0, REPLAY_CWD)),
        recent_workspaces: Mutex::new(Vec::new()),
        queue: Mutex::new(Vec::new()),
        snapshots: Mutex::new(Vec::new()),
        record_count: AtomicU64::new(1),
        queue_counter: AtomicU64::new(0),
        pending_counter: AtomicU64::new(0),
    });

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
            send(
                &state.out,
                error_body(json!({ "id": 0 }), -32700, "Parse error"),
            );
            continue;
        };
        handle_frame(&state, frame);
    }
    // EOF: nothing to do; the writer thread drains and the process exits.
}

fn handle_frame(state: &Arc<ReplayState>, frame: Value) {
    let method = frame
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let id = frame.get("id").cloned();

    match (method, id) {
        // Notification ("initialized").
        (Some(_), None) => {
            if frame.get("method").and_then(Value::as_str) == Some("initialized") {
                state.initialized.store(true, Ordering::SeqCst);
            }
        }
        // Client response to a server-initiated request.
        (None, Some(id)) => {
            let key = json_id_key(&id);
            if let Some(key) = key
                && let Some(tx) = state.pending.lock().unwrap().remove(&key)
            {
                let _ = tx.send(frame.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        // Client request.
        (Some(method), Some(id)) => handle_request(state, method, id, frame.get("params").cloned()),
        (None, None) => {}
    }
}

fn handle_request(state: &Arc<ReplayState>, method: String, id: Value, params: Option<Value>) {
    if method == "initialize" {
        state.initialized.store(true, Ordering::SeqCst);
        send(
            &state.out,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "codexHome": "/tmp/tekvra-replay-home",
                    "platformFamily": "unix",
                    "platformOs": "linux",
                    "userAgent": "tekvra-replay/0.1.0",
                }
            }),
        );
        return;
    }

    if !state.initialized.load(Ordering::SeqCst) {
        send(
            &state.out,
            error_body(
                json!({ "id": id }),
                -32600,
                "Not initialized: call `initialize` before invoking domain methods",
            ),
        );
        return;
    }

    let params = params.unwrap_or_else(|| json!({}));
    let result = match method.as_str() {
        "thread/start" => Ok(thread_start(state, &params)),
        "thread/list" => Ok(json!({ "data": [state.thread_json.lock().unwrap().clone()] })),
        "thread/resume" => thread_resume(state, &params),
        "model/list" => Ok(model_list()),
        "turn/start" => turn_start(state, &params),
        "turn/interrupt" => {
            state.interrupt.store(true, Ordering::SeqCst);
            Ok(json!({}))
        }
        "turn/queue/list" => Ok(json!({ "data": state.queue.lock().unwrap().clone() })),
        // Phase 4 review loop: the same snapshot surface the real server answers, so the
        // desktop checklist exercises the changes view, the diff reader, and the revert
        // dialog against a scripted store.
        "thread/read" => Ok(json!({ "thread": state.thread_json.lock().unwrap().clone() })),
        "thread/snapshot/list" => {
            let mut manifests = state.snapshots.lock().unwrap().clone();
            // Newest first, exactly as the real store's ascending `seq` is reversed.
            manifests.reverse();
            Ok(json!({ "data": manifests }))
        }
        "thread/snapshot/read" => snapshot_read(state, &params),
        "thread/revert" => thread_revert(state, &params),
        "turn/queue/edit" => turn_queue_edit(state, &params),
        "thread/approvalPolicy/set" => Ok(json!({
            "approvalPolicy": params
                .get("approvalPolicy")
                .cloned()
                .unwrap_or_else(|| json!("on-request")),
        })),
        // Task 6.2 parity: trust and config surfaces the workspace picker drives.
        "project/trust/read" => Ok(json!({
            "trusted": true,
            "status": "trusted",
            "cwd": params.get("cwd").and_then(Value::as_str).unwrap_or(REPLAY_CWD),
        })),
        "project/trust/set" => {
            let trusted = params
                .get("trusted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({
                "trusted": trusted,
                "status": if trusted { "trusted" } else { "untrusted" },
                "cwd": params.get("cwd").and_then(Value::as_str).unwrap_or(REPLAY_CWD),
            }))
        }
        "config/read" => Ok(json!({
            "config": { "desktop": { "recent_workspaces": state.recent_workspaces.lock().unwrap().clone() } },
            "origins": {},
        })),
        "config/value/write" => {
            if params.get("keyPath").and_then(Value::as_str) == Some("desktop.recent_workspaces") {
                let mut recent = state.recent_workspaces.lock().unwrap();
                *recent = params
                    .get("value")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
            }
            Ok(json!({
                "filePath": format!("{REPLAY_CWD}/.tekvra/tekvra.toml"),
                "status": "ok",
                "version": "1",
            }))
        }
        other => Err((-32601, format!("unknown method `{other}`"))),
    };

    match result {
        Ok(result) => send(
            &state.out,
            json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        ),
        Err((code, message)) => send(&state.out, error_body(json!({ "id": id }), code, &message)),
    }
}

fn thread_start(state: &Arc<ReplayState>, params: &Value) -> Value {
    let sandbox = params
        .get("sandbox")
        .and_then(Value::as_str)
        .unwrap_or("workspace-write")
        .to_owned();
    let approval_policy = params
        .get("approvalPolicy")
        .cloned()
        .unwrap_or_else(|| json!("on-request"));
    let model = params
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(MODEL_SPEC)
        .rsplit('/')
        .next()
        .unwrap_or(MODEL_NAME)
        .to_owned();
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or(REPLAY_CWD)
        .to_owned();

    let thread = {
        let mut stored = state.thread_json.lock().unwrap();
        *stored = thread_json(now_secs(), &cwd);
        stored.clone()
    };

    send(
        &state.out,
        json!({ "jsonrpc": "2.0", "method": "thread/started", "params": { "thread": thread } }),
    );
    if sandbox != "danger-full-access" {
        send(
            &state.out,
            json!({
                "jsonrpc": "2.0",
                "method": "configWarning",
                "params": {
                    "summary": WARNING_SUMMARY,
                    "details": format!("Mapped requested sandbox policy ({sandbox}) onto Tekvra permission mode (Build)."),
                }
            }),
        );
    }

    json!({
        "approvalPolicy": approval_policy,
        "approvalsReviewer": "user",
        "cwd": cwd,
        "model": model,
        "modelProvider": "replay",
        "sandbox": { "type": sandbox },
        "thread": thread,
    })
}

fn thread_resume(state: &Arc<ReplayState>, params: &Value) -> Result<Value, (i64, String)> {
    let thread_id = params
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "missing `threadId`".to_owned()))?;
    if thread_id != THREAD_ID {
        return Err((-32602, format!("unknown thread `{thread_id}`")));
    }
    let stored_cwd = state
        .thread_json
        .lock()
        .unwrap()
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or(REPLAY_CWD)
        .to_owned();
    Ok(json!({
        "approvalPolicy": "on-request",
        "approvalsReviewer": "user",
        "cwd": stored_cwd,
        "model": MODEL_NAME,
        "modelProvider": "replay",
        "sandbox": { "type": "workspace-write" },
        "thread": state.thread_json.lock().unwrap().clone(),
    }))
}

fn model_list() -> Value {
    json!({
        "data": [{
            "id": MODEL_SPEC,
            "model": MODEL_NAME,
            "displayName": "Replay / tekvra-sim",
            "description": "Scripted replay model",
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [
                { "reasoningEffort": "medium", "description": "medium reasoning effort" }
            ],
            "hidden": false,
            "isDefault": true,
        }]
    })
}

fn turn_start(state: &Arc<ReplayState>, params: &Value) -> Result<Value, (i64, String)> {
    let _thread_id = params
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "missing `threadId`".to_owned()))?;
    let input = params
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| (-32602, "missing `input`".to_owned()))?;
    let user_text = input
        .first()
        .and_then(|i| i.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let turn_stub = json!({
        "id": format!(
            "turn_pending_{}",
            state.pending_counter.fetch_add(1, Ordering::SeqCst) + 1
        ),
        "items": [],
        "status": "queued",
        "error": null,
    });
    if state.turn_running.swap(true, Ordering::SeqCst) {
        // Mid-turn submission: the prompt queues for the next turn boundary (task 6.4).
        let n = state.queue_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let entry =
            json!({ "id": format!("q_{n}"), "text": user_text, "mode": "build", "held": false });
        let items = {
            let mut q = state.queue.lock().unwrap();
            q.push(entry);
            q.clone()
        };
        send(
            &state.out,
            json!({ "jsonrpc": "2.0", "method": "turn/queue/updated", "params": { "threadId": THREAD_ID, "items": items, "change": "changed" } }),
        );
        return Ok(json!({ "turn": turn_stub }));
    }
    state.interrupt.store(false, Ordering::SeqCst);
    let turn_no = state.turn_counter.fetch_add(1, Ordering::SeqCst) + 1;
    let turn_id = format!("turn_replay_{turn_no}");
    let user_item_id = format!("item_u{turn_no}");

    let turn_stub = json!({
        "id": turn_id,
        "items": [{
            "type": "userMessage",
            "id": user_item_id,
            "content": [{ "type": "text", "text": user_text, "textElements": [] }],
        }],
        "status": "inProgress",
        "error": null,
    });

    let st = Arc::clone(state);
    let turn_id_clone = turn_id.clone();
    let user_text_clone = user_text.clone();
    std::thread::spawn(move || {
        run_turn(&st, &turn_id_clone, turn_no, &user_text_clone);
        st.turn_running.store(false, Ordering::SeqCst);
        drain_queue(&st);
    });

    Ok(json!({ "turn": turn_stub }))
}

/// Runs the scripted turn sequence; the exact order is the fixed input documented in
/// docs/desktop-poc.md §2 and asserted by tests/replay_server.rs. Completed items are
/// archived into the stored thread so `thread/resume` restores them.
fn run_turn(state: &Arc<ReplayState>, turn_id: &str, turn_no: u64, user_text: &str) {
    let send = |v: Value| send(&state.out, v);
    let notif = |method: &str, params: Value| {
        send(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    };
    let item_started = |item: Value| {
        notif(
            "item/started",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "item": item, "startedAtMs": now_ms() }),
        );
    };
    let items: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![json!({
        "type": "userMessage",
        "id": format!("item_u{turn_no}"),
        "content": [{ "type": "text", "text": user_text, "textElements": [] }],
    })]));
    let items_c = Arc::clone(&items);
    let item_completed = move |item: Value| {
        items_c.lock().unwrap().push(item.clone());
        notif(
            "item/completed",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "item": item, "completedAtMs": now_ms() }),
        );
    };

    notif(
        "turn/started",
        json!({ "threadId": THREAD_ID, "turn": { "id": turn_id, "items": [], "status": "inProgress" } }),
    );
    if interrupted(state, turn_id) {
        archive_turn(state, turn_id, &items, "interrupted");
        return;
    }
    sleep_ms(env_u64("REPLAY_DELAY_MS", 25));

    // 1. Reasoning: item/started -> 3 summary deltas -> item/completed.
    let r_id = format!("item_r{turn_no}");
    item_started(json!({ "type": "reasoning", "id": r_id, "summary": [], "content": [] }));
    let reasoning_chunks = [
        "Work out the reply outline.",
        "Check the scripted flow.",
        "Draft the final text.",
    ];
    for chunk in reasoning_chunks {
        sleep_ms(env_u64("REPLAY_DELTA_DELAY_MS", 5));
        if interrupted(state, turn_id) {
            archive_turn(state, turn_id, &items, "interrupted");
            return;
        }
        notif(
            "item/reasoning/summaryTextDelta",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "itemId": r_id, "summaryIndex": 0, "delta": chunk }),
        );
    }
    item_completed(
        json!({ "type": "reasoning", "id": r_id, "summary": [reasoning_chunks.concat()], "content": [] }),
    );

    // 2. Assistant message: item/started -> deltas -> item/completed.
    let a_id = format!("item_a{turn_no}");
    item_started(json!({ "type": "agentMessage", "id": a_id, "text": "" }));
    let long = std::env::var("REPLAY_LONG").is_ok_and(|v| v == "1");
    let base = "This reply is streamed by the replay server in fixed protocol order. ";
    let markdown_reply = format!(
        "## Replay summary\n\n\
         The scripted turn covers these surfaces:\n\n\
         - streamed assistant text\n\
         - an approved command\n\
         - a file change\n\n\
         ```rust\nfn main() {{\n    println!(\"highlighted\");\n}}\n```\n\n\
         {base}"
    );
    let (text, chunk_count) = if long {
        // Task 6.7's long-stream scenario: five thousand assistant deltas.
        (base.repeat(1000), 5000usize)
    } else {
        (markdown_reply, 20usize)
    };
    for i in 0..chunk_count {
        sleep_ms(env_u64("REPLAY_DELTA_DELAY_MS", 5));
        if interrupted(state, turn_id) {
            archive_turn(state, turn_id, &items, "interrupted");
            return;
        }
        let start = text.len() * i / chunk_count;
        let end = text.len() * (i + 1) / chunk_count;
        notif(
            "item/agentMessage/delta",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "itemId": a_id, "delta": &text[start..end] }),
        );
    }
    item_completed(json!({ "type": "agentMessage", "id": a_id, "text": text }));

    // 3. Command execution with an approval gate.
    let c_id = format!("item_c{turn_no}");
    item_started(json!({
        "type": "commandExecution", "id": c_id, "command": "", "cwd": REPLAY_CWD,
        "commandActions": [], "status": "inProgress",
    }));
    let decision = ask_client(
        state,
        "item/commandExecution/requestApproval",
        json!({
            "threadId": THREAD_ID, "turnId": turn_id, "itemId": c_id, "startedAtMs": now_ms(),
            "approvalId": format!("appr_c{turn_no}"),
            "command": COMMAND_LINE, "cwd": REPLAY_CWD,
            "reason": "Tool `shell` requires approval",
        }),
    );
    if interrupted(state, turn_id) {
        archive_turn(state, turn_id, &items, "interrupted");
        return;
    }
    let decision = decision
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("decline")
        .to_owned();
    if decision == "accept" || decision == "acceptForSession" {
        let out_count = if long { 40 } else { 8 };
        let mut aggregated = String::new();
        for i in 1..=out_count {
            sleep_ms(env_u64("REPLAY_DELTA_DELAY_MS", 5));
            if interrupted(state, turn_id) {
                return;
            }
            let line = format!("line {i} of replay output\n");
            aggregated.push_str(&line);
            notif(
                "item/commandExecution/outputDelta",
                json!({ "threadId": THREAD_ID, "turnId": turn_id, "itemId": c_id, "delta": line }),
            );
        }
        item_completed(json!({
            "type": "commandExecution", "id": c_id, "command": COMMAND_LINE, "cwd": REPLAY_CWD,
            "commandActions": [], "status": "completed",
            "aggregatedOutput": aggregated, "exitCode": 0,
        }));
    } else {
        item_completed(json!({
            "type": "commandExecution", "id": c_id, "command": COMMAND_LINE, "cwd": REPLAY_CWD,
            "commandActions": [], "status": "declined",
        }));
    }

    // 4. File change with an approval gate, then a turn-level diff update.
    let f_id = format!("item_f{turn_no}");
    item_started(
        json!({ "type": "fileChange", "id": f_id, "changes": [], "status": "inProgress" }),
    );
    let decision = ask_client(
        state,
        "item/fileChange/requestApproval",
        json!({
            "threadId": THREAD_ID, "turnId": turn_id, "itemId": f_id, "startedAtMs": now_ms(),
            "reason": "Apply scripted edit", "grantRoot": REPLAY_CWD,
        }),
    );
    if interrupted(state, turn_id) {
        archive_turn(state, turn_id, &items, "interrupted");
        return;
    }
    let decision = decision
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("decline")
        .to_owned();
    if decision == "accept" || decision == "acceptForSession" {
        notif(
            "turn/diff/updated",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "diff": format!("{DIFF_TEXT}{DIFF_TEXT_TWO}") }),
        );
        item_completed(json!({
            "type": "fileChange", "id": f_id,
            "changes": [
                { "path": "src/replay_demo.rs", "diff": DIFF_TEXT, "kind": { "type": "update" } },
                { "path": "src/replay_two.rs", "diff": DIFF_TEXT_TWO, "kind": { "type": "add" } }
            ],
            "status": "completed",
        }));
        record_snapshot(state, turn_id);
    } else {
        item_completed(
            json!({ "type": "fileChange", "id": f_id, "changes": [], "status": "declined" }),
        );
    }

    // 5. Todos as a Codex-native dynamicToolCall (`todo_write`), started then completed.
    let t_id = format!("item_t{turn_no}");
    item_started(json!({
        "type": "dynamicToolCall", "id": t_id, "tool": "todo_write",
        "arguments": { "todos": [] }, "status": "inProgress",
    }));
    item_completed(json!({
        "type": "dynamicToolCall", "id": t_id, "tool": "todo_write",
        "status": "completed", "success": true,
        "arguments": { "todos": [
            { "content": "Stream the assistant message", "status": "completed" },
            { "content": "Run the approved command", "status": "completed" },
            { "content": "Apply the scripted edit", "status": "inProgress" },
            { "content": "Ask the user a question", "status": "pending" },
        ] },
    }));

    // 6. Blocking user input.
    let q_id = format!("item_q{turn_no}");
    let reply = ask_client(
        state,
        "item/tool/requestUserInput",
        json!({
            "threadId": THREAD_ID, "turnId": turn_id, "itemId": q_id, "isBlocking": true,
            "questions": [
                { "id": "q1", "header": "q1", "question": "Which flavor for the replay demo?" },
                { "id": "q2", "header": "q2", "question": "Optional note?" },
            ],
        }),
    );
    if interrupted(state, turn_id) {
        archive_turn(state, turn_id, &items, "interrupted");
        return;
    }
    let mut answer_parts: Vec<String> = Vec::new();
    if let Some(answers) = reply.get("answers").and_then(Value::as_object) {
        for (qid, val) in answers {
            let list = val
                .get("answers")
                .and_then(Value::as_array)
                .or_else(|| val.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            answer_parts.push(format!("{qid}={list}"));
        }
    }
    item_completed(json!({
        "type": "agentMessage", "id": q_id,
        "text": format!("Replay answers: {}", answer_parts.join("; ")),
    }));

    // 6. Optional MCP elicitation + progress notifications.
    if std::env::var("REPLAY_ELICIT").is_ok_and(|v| v == "1") {
        let e_id = format!("item_e{turn_no}");
        notif(
            "mcp/progress",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "server": "replay-mcp", "tool": "long_job", "progress": 1, "total": 2, "message": "indexing" }),
        );
        let _reply = ask_client(
            state,
            "mcpServer/elicitation/request",
            json!({ "serverName": "replay-mcp", "threadId": THREAD_ID, "turnId": turn_id }),
        );
        if interrupted(state, turn_id) {
            archive_turn(state, turn_id, &items, "interrupted");
            return;
        }
        notif(
            "mcp/progress",
            json!({ "threadId": THREAD_ID, "turnId": turn_id, "server": "replay-mcp", "tool": "long_job", "progress": 2, "total": 2, "message": null }),
        );
        item_completed(
            json!({ "type": "agentMessage", "id": e_id, "text": "Elicitation answered." }),
        );
    }

    // 7. Token usage updates (mid-turn and final).
    for n in [1u64, 2u64] {
        let breakdown = usage_breakdown(n);
        notif(
            "thread/tokenUsage/updated",
            json!({
                "threadId": THREAD_ID, "turnId": turn_id,
                "tokenUsage": {
                    "last": breakdown.clone(),
                    "total": breakdown,
                    "remainingBudget": null,
                }
            }),
        );
    }

    // 8. Completion.
    archive_turn(state, turn_id, &items, "completed");
    notif(
        "turn/completed",
        json!({ "threadId": THREAD_ID, "turn": { "id": turn_id, "items": [], "status": "completed", "error": null } }),
    );
}

/// Archives the finished turn (items and status) into the stored thread for `thread/resume`.
fn archive_turn(
    state: &Arc<ReplayState>,
    turn_id: &str,
    items: &Arc<Mutex<Vec<Value>>>,
    status: &str,
) {
    let mut stored = state.thread_json.lock().unwrap();
    if let Some(turns) = stored["turns"].as_array_mut() {
        turns.push(json!({
            "id": turn_id,
            "items": items.lock().unwrap().clone(),
            "status": status,
            "error": null,
        }));
    }
    if status == "completed" {
        // A completed turn appends a fixed batch of rollout records in the real store; the
        // replay mirrors the growth so `thread/revert` reports a shrinking count.
        state.record_count.fetch_add(12, Ordering::SeqCst);
        stored["updatedAt"] = json!(now_secs());
    }
}

/// Records the scripted snapshot manifest for a turn that mutated two workspace files.
///
/// The manifest describes the state captured before the turn's mutations: an existing file
/// with its pre-image digest and mode, and a file that did not exist yet.
fn record_snapshot(state: &Arc<ReplayState>, turn_id: &str) {
    let mut snapshots = state.snapshots.lock().unwrap();
    let seq = snapshots.len() as u64 + 1;
    snapshots.push(json!({
        "snapshotId": format!("snap_{seq:06}_replay"),
        "sessionId": THREAD_ID,
        "turnId": turn_id,
        "seq": seq,
        "workspaceRoot": REPLAY_CWD,
        "files": [
            {
                "path": "src/replay_demo.rs",
                "existed": true,
                "sha256": "3f786850e387550fdab836ed7e6dc881de23001b7f5b0b9db4f3a3a3a3a3a3a3",
                "mode": 420
            },
            { "path": "src/replay_two.rs", "existed": false }
        ]
    }));
}

/// `thread/snapshot/read`: the scripted per-path diff, mirroring the real handler's shape
/// (pre-image blob against the current workspace content, counts included).
fn snapshot_read(state: &Arc<ReplayState>, params: &Value) -> Result<Value, (i64, String)> {
    let snapshot_id = params
        .get("snapshotId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let known = [
        (
            "src/replay_demo.rs",
            DIFF_TEXT,
            json!({ "existed": true, "sha256": "3f786850e387550fdab836ed7e6dc881de23001b7f5b0b9db4f3a3a3a3a3a3a3", "mode": 420 }),
            2u64,
            1u64,
        ),
        (
            "src/replay_two.rs",
            DIFF_TEXT_TWO,
            json!({ "existed": false }),
            2u64,
            0u64,
        ),
    ];
    // The manifest must be one this backend recorded, so an unknown or stale snapshot id is
    // refused exactly as the real store refuses one.
    let manifest = state
        .snapshots
        .lock()
        .unwrap()
        .iter()
        .find(|m| m["snapshotId"].as_str() == Some(snapshot_id.as_str()))
        .cloned();
    let Some(manifest) = manifest else {
        return Err((
            -32602,
            format!("snapshot `{snapshot_id}` is unknown for thread `{THREAD_ID}`"),
        ));
    };
    for (known_path, diff, pre_image, additions, deletions) in known {
        if path != known_path {
            continue;
        }
        return Ok(json!({
            "threadId": THREAD_ID,
            "snapshotId": snapshot_id,
            "turnId": manifest["turnId"].clone(),
            "seq": manifest["seq"].clone(),
            "path": known_path,
            "existsInWorkspace": true,
            "existedBeforeTurn": pre_image["existed"],
            "unifiedDiff": diff,
            "additions": additions,
            "deletions": deletions,
        }));
    }
    Err((
        -32602,
        format!("path `{path}` is absent from snapshot `{snapshot_id}`"),
    ))
}

/// `thread/revert`: resolves the selector the way the storage resolver does (ASCII digits are
/// a 1-based turn index, anything else an exact turn id), rewinds the archived conversation
/// and the snapshot manifests of the reverted turns, and reports the outcome.
fn thread_revert(state: &Arc<ReplayState>, params: &Value) -> Result<Value, (i64, String)> {
    let selector = params
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("conversationAndFiles")
        .to_owned();
    if scope != "conversation" && scope != "conversationAndFiles" {
        return Err((
            -32602,
            format!(
                "Invalid params: `scope` must be `conversation` or `conversationAndFiles`, got `{scope}`"
            ),
        ));
    }
    let turn_ids: Vec<String> = {
        let thread = state.thread_json.lock().unwrap();
        thread["turns"]
            .as_array()
            .map(|turns| {
                turns
                    .iter()
                    .filter_map(|t| t.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let is_index = !selector.is_empty() && selector.bytes().all(|b| b.is_ascii_digit());
    let resolved = if is_index {
        let index: usize = selector.parse().unwrap_or(0);
        if index == 0 || index > turn_ids.len() {
            return Err((
                -32602,
                format!(
                    "turn index {selector} is out of range ({} turns)",
                    turn_ids.len()
                ),
            ));
        }
        turn_ids[index - 1].clone()
    } else if turn_ids.iter().any(|id| id == &selector) {
        selector.clone()
    } else {
        return Err((
            -32602,
            format!("turn `{selector}` not found in session rollout"),
        ));
    };
    let split = turn_ids.iter().position(|id| id == &resolved).unwrap_or(0);

    let restored_paths: Vec<Value> = if scope == "conversationAndFiles" {
        state
            .snapshots
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["turnId"].as_str().is_some_and(|t| t == resolved))
            .flat_map(|m| {
                m["files"]
                    .as_array()
                    .map(|files| {
                        files
                            .iter()
                            .filter_map(|f| f.get("path").cloned())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect()
    } else {
        Vec::new()
    };

    // The conversation rewinds: turns from the reverted one onwards leave the stored thread,
    // and the rollout record count shrinks with them. The snapshot manifests stay (the store
    // is append-only), and the client drops the reverted turn's paths from the changes view.
    {
        let mut thread = state.thread_json.lock().unwrap();
        if let Some(turns) = thread["turns"].as_array_mut() {
            turns.truncate(split);
        }
        thread["updatedAt"] = json!(now_secs());
    }
    let remaining = 1 + split as u64 * 12;
    state.record_count.store(remaining, Ordering::SeqCst);
    let branch = format!(
        "thr_abandoned_replay_{}",
        state.turn_counter.load(Ordering::SeqCst)
    );
    Ok(json!({
        "threadId": THREAD_ID,
        "turnId": resolved,
        "scope": scope,
        "restoredPaths": restored_paths,
        "remainingRecords": remaining,
        "preservedBranchSessionId": branch,
    }))
}

/// Emits an interrupted `turn/completed` if the flag is set; returns whether the turn should stop.
fn interrupted(state: &Arc<ReplayState>, turn_id: &str) -> bool {
    if !state.interrupt.load(Ordering::SeqCst) {
        return false;
    }
    send(
        &state.out,
        json!({
            "jsonrpc": "2.0", "method": "turn/completed",
            "params": { "threadId": THREAD_ID, "turn": { "id": turn_id, "items": [], "status": "interrupted", "error": null } }
        }),
    );
    true
}

/// Sends a server-initiated request and blocks until the client's correlated response.
/// An interrupt aborts a pending gate the way the real backend does: a slow client that
/// only sends `turn/interrupt` while the approval is outstanding still completes the
/// turn `interrupted` instead of hanging until the client's timeout.
fn ask_client(state: &Arc<ReplayState>, method: &str, params: Value) -> Value {
    let n = state.srv_req_counter.fetch_add(1, Ordering::SeqCst) + 1;
    let id = format!("srv_req_{n}");
    let (tx, rx) = mpsc::sync_channel::<Value>(1);
    state.pending.lock().unwrap().insert(id.clone(), tx);
    send(
        &state.out,
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    );
    loop {
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(value) => return value,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if state.interrupt.load(Ordering::SeqCst) {
                    state.pending.lock().unwrap().remove(&id);
                    return Value::Null;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Value::Null,
        }
    }
}

fn usage_breakdown(n: u64) -> Value {
    let (input, cached, output, reasoning) = if n == 1 {
        (120u64, 0u64, 310u64, 40u64)
    } else {
        (450u64, 120u64, 980u64, 150u64)
    };
    json!({
        "inputTokens": input, "cachedInputTokens": cached,
        "outputTokens": output, "reasoningOutputTokens": reasoning,
        "totalTokens": input + cached + output + reasoning,
    })
}

/// Runs the first non-held queued prompt as the next turn, repeating until the queue
/// holds only held prompts or empties (task 6.4). Runs on the turn thread.
fn drain_queue(state: &Arc<ReplayState>) {
    loop {
        let next = {
            let mut q = state.queue.lock().unwrap();
            let idx = q.iter().position(|p| !p["held"].as_bool().unwrap_or(false));
            idx.map(|i| q.remove(i))
        };
        let Some(entry) = next else {
            return;
        };
        let text = entry["text"].as_str().unwrap_or_default().to_owned();
        queue_updated(state, "changed", &json!({ "sent": { "text": text } }));
        state.turn_running.store(true, Ordering::SeqCst);
        state.interrupt.store(false, Ordering::SeqCst);
        let turn_no = state.turn_counter.fetch_add(1, Ordering::SeqCst) + 1;
        run_turn(state, &format!("turn_replay_{turn_no}"), turn_no, &text);
        state.turn_running.store(false, Ordering::SeqCst);
    }
}

/// Publishes a `turn/queue/updated` snapshot with the given change marker.
fn queue_updated(state: &Arc<ReplayState>, change: &str, extra: &Value) {
    let items = state.queue.lock().unwrap().clone();
    let mut params = json!({ "threadId": THREAD_ID, "items": items, "change": change });
    if extra != &json!("changed") {
        params["change"] = extra.clone();
    }
    send(
        &state.out,
        json!({ "jsonrpc": "2.0", "method": "turn/queue/updated", "params": params }),
    );
}

fn queue_index(queue: &[Value], id: Option<&str>) -> Result<usize, (i64, String)> {
    let id = id.ok_or_else(|| (-32602, "Invalid params: missing `edit.id`".to_owned()))?;
    queue
        .iter()
        .position(|p| p["id"].as_str() == Some(id))
        .ok_or_else(|| (-32602, format!("unknown queued prompt `{id}`")))
}

/// `turn/queue/edit`: one queue mutation per call; an unknown id is `-32602` and leaves
/// the queue unchanged.
fn turn_queue_edit(state: &Arc<ReplayState>, params: &Value) -> Result<Value, (i64, String)> {
    let edit = params
        .get("edit")
        .cloned()
        .ok_or_else(|| (-32602, "Invalid params: missing `edit`".to_owned()))?;
    let action = edit
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "Invalid params: missing `edit.action`".to_owned()))?
        .to_owned();
    let id = edit.get("id").and_then(Value::as_str).map(str::to_owned);

    let mut start_now: Option<String> = None;
    let mut change_marker = "changed";
    {
        let mut q = state.queue.lock().unwrap();
        match action.as_str() {
            "edit" => {
                let idx = queue_index(&q, id.as_deref())?;
                let text = edit
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (-32602, "Invalid params: missing `edit.text`".to_owned()))?;
                q[idx]["text"] = json!(text);
            }
            "move" => {
                let idx = queue_index(&q, id.as_deref())?;
                let pos = edit
                    .get("position")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| (-32602, "Invalid params: missing `edit.position`".to_owned()))?
                    as usize;
                let item = q.remove(idx);
                let pos = pos.min(q.len());
                q.insert(pos, item);
            }
            "remove" => {
                let idx = queue_index(&q, id.as_deref())?;
                q.remove(idx);
            }
            "set_held" => {
                let idx = queue_index(&q, id.as_deref())?;
                let held = edit
                    .get("held")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| (-32602, "Invalid params: missing `edit.held`".to_owned()))?;
                q[idx]["held"] = json!(held);
                if held {
                    change_marker = "held";
                }
            }
            "release_held" => {
                for prompt in q.iter_mut() {
                    prompt["held"] = json!(false);
                }
            }
            "send_now" => {
                let idx = queue_index(&q, id.as_deref())?;
                let item = q.remove(idx);
                let text = item["text"].as_str().unwrap_or_default().to_owned();
                if state.turn_running.load(Ordering::SeqCst) {
                    // Still running: the prompt becomes the next to drain.
                    q.insert(0, json!({ "id": item["id"], "text": text, "mode": item["mode"], "held": false }));
                } else {
                    start_now = Some(text);
                }
            }
            other => {
                return Err((-32602, format!("unknown queue action `{other}`")));
            }
        }
    }
    if let Some(text) = start_now {
        queue_updated(state, change_marker, &json!({ "sent": { "text": text } }));
        state.turn_running.store(true, Ordering::SeqCst);
        state.interrupt.store(false, Ordering::SeqCst);
        let turn_no = state.turn_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let st = Arc::clone(state);
        let turn_id = format!("turn_replay_{turn_no}");
        std::thread::spawn(move || {
            run_turn(&st, &turn_id, turn_no, &text);
            st.turn_running.store(false, Ordering::SeqCst);
            drain_queue(&st);
        });
        return Ok(json!({}));
    }
    queue_updated(state, change_marker, &json!("changed"));
    Ok(json!({}))
}

fn thread_json(now: i64, cwd: &str) -> Value {
    json!({
        "id": THREAD_ID,
        "sessionId": THREAD_ID,
        "projectId": "replay-project",
        "cliVersion": "0.1.1",
        "createdAt": now,
        "updatedAt": now,
        "cwd": cwd,
        "ephemeral": false,
        "modelProvider": "replay",
        "preview": "Scripted replay thread",
        "source": "appServer",
        "status": { "type": "idle" },
        "turns": [],
    })
}

/// Canonical key for a JSON-RPC id (raw string for `"id": "srv_req_1"`, decimal text for numbers).
fn json_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn error_body(mut frame: Value, code: i64, message: &str) -> Value {
    frame["error"] = json!({ "code": code, "message": message });
    frame["jsonrpc"] = json!("2.0");
    frame
}

fn send(out: &mpsc::Sender<String>, value: Value) {
    let _ = out.send(serde_json::to_string(&value).unwrap_or_default());
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn sleep_ms(ms: u64) {
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}
