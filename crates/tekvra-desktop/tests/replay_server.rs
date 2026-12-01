//! Replay-backend integration tests (task 2.1 verification): the scripted sequence,
//! the decline path, mid-turn interruption, and long-run mode.

#![forbid(unsafe_code)]

mod common;

use std::time::Duration;

use common::{TestClient, count_notifications};
use serde_json::{Value, json};

const TURN_TIMEOUT: Duration = Duration::from_secs(10);

fn is_notification(method: &str) -> impl Fn(&Value) -> bool + '_ {
    move |f: &Value| f.get("method").and_then(Value::as_str) == Some(method)
}

fn is_server_request(method: &str) -> impl Fn(&Value) -> bool + '_ {
    move |f: &Value| {
        f.get("method").and_then(Value::as_str) == Some(method)
            && f.get("id").is_some_and(|id| id.is_string())
    }
}

/// Runs a turn to completion, answering every gate with `command_decision` and
/// `file_decision`; all frames stay in `client.frames()` for inspection.
fn run_turn_to_completion(client: &mut TestClient, command_decision: &str, file_decision: &str) {
    client.handshake();
    client.request("thread/start", json!({ "sandbox": "danger-full-access" }));
    client.wait_notification("thread/started");

    let turn_no = client.request(
        "turn/start",
        json!({ "threadId": "thr_replay", "input": [{ "type": "text", "text": "hello" }] }),
    );
    let result = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(turn_no),
        TURN_TIMEOUT,
    );
    let last = result.last().unwrap();
    assert!(last.get("error").is_none(), "turn/start failed: {last}");
    assert_eq!(last["result"]["turn"]["status"], "inProgress");

    // Command approval gate.
    let frames = client.wait_until(
        &is_server_request("item/commandExecution/requestApproval"),
        TURN_TIMEOUT,
    );
    let req_id = frames.last().unwrap()["id"].clone();
    client.respond(&req_id, json!({ "decision": command_decision }));

    // File-change approval gate.
    let frames = client.wait_until(
        &is_server_request("item/fileChange/requestApproval"),
        TURN_TIMEOUT,
    );
    let req_id = frames.last().unwrap()["id"].clone();
    client.respond(&req_id, json!({ "decision": file_decision }));

    // User-input gate.
    let frames = client.wait_until(
        &is_server_request("item/tool/requestUserInput"),
        TURN_TIMEOUT,
    );
    let params = frames.last().unwrap()["params"].clone();
    let q1 = params["questions"][0]["id"].as_str().unwrap().to_owned();
    let req_id = frames.last().unwrap()["id"].clone();
    client.respond(
        &req_id,
        json!({ "answers": { q1: { "answers": ["vanilla"] } } }),
    );

    // Completion.
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["turn"]["status"] == "completed"
        },
        TURN_TIMEOUT,
    );
}

#[test]
fn full_turn_accept_path_emits_scripted_order() {
    let mut client = TestClient::spawn(&[]);
    run_turn_to_completion(&mut client, "accept", "accept");
    let frames = client.frames();

    let methods: Vec<&str> = frames
        .iter()
        .filter_map(|f| f.get("method").and_then(Value::as_str))
        .collect();

    // Scripted order (cursor walk so repeated method names match stage by stage):
    // turn/started, reasoning started/deltas/completed, agent message started/deltas/
    // completed, command started/approval/output/completed, file change started/approval/
    // diff/completed, user-input request, answer card, usage x2, turn/completed.
    let expected: &[(&str, Option<&str>)] = &[
        ("turn/started", None),
        ("item/started", Some("reasoning")),
        ("item/reasoning/summaryTextDelta", None),
        ("item/completed", Some("reasoning")),
        ("item/started", Some("agentMessage")),
        ("item/agentMessage/delta", None),
        ("item/completed", Some("agentMessage")),
        ("item/started", Some("commandExecution")),
        ("item/commandExecution/requestApproval", None),
        ("item/commandExecution/outputDelta", None),
        ("item/completed", Some("commandExecution")),
        ("item/started", Some("fileChange")),
        ("item/fileChange/requestApproval", None),
        ("turn/diff/updated", None),
        ("item/completed", Some("fileChange")),
        ("item/tool/requestUserInput", None),
        ("item/completed", Some("agentMessage")),
        ("thread/tokenUsage/updated", None),
        ("turn/completed", None),
    ];
    let mut cursor = 0usize;
    for (method, item_type) in expected {
        let found = frames[cursor..].iter().position(|f| {
            f.get("method").and_then(Value::as_str) == Some(method)
                && match item_type {
                    None => true,
                    Some(t) => f["params"]["item"]["type"].as_str() == Some(t),
                }
        });
        assert!(
            found.is_some(),
            "expected {method} (item type {item_type:?}) after cursor {cursor}; got {methods:?}"
        );
        cursor += found.unwrap() + 1;
    }

    // The completed command item carries status, aggregated output, exit code.
    let command_done = frames
        .iter()
        .find(|f| {
            f.get("method").and_then(Value::as_str) == Some("item/completed")
                && f["params"]["item"]["type"] == "commandExecution"
        })
        .expect("command item/completed");
    assert_eq!(command_done["params"]["item"]["status"], "completed");
    assert_eq!(command_done["params"]["item"]["exitCode"], 0);
    assert!(command_done["params"]["item"]["aggregatedOutput"].is_string());

    // The diff notification carries the unified diff text.
    let diff = frames
        .iter()
        .find(|f| f.get("method").and_then(Value::as_str) == Some("turn/diff/updated"))
        .expect("diff");
    assert!(
        diff["params"]["diff"]
            .as_str()
            .unwrap()
            .contains("+++ b/src/replay_demo.rs")
    );

    // Two usage updates, then a completed turn.
    assert_eq!(count_notifications(&frames, "thread/tokenUsage/updated"), 2);
    assert_eq!(count_notifications(&frames, "turn/completed"), 1);
}

#[test]
fn decline_path_skips_output_and_diff() {
    let mut client = TestClient::spawn(&[]);
    run_turn_to_completion(&mut client, "decline", "decline");
    let frames = client.frames();

    assert_eq!(
        count_notifications(&frames, "item/commandExecution/outputDelta"),
        0
    );
    assert_eq!(count_notifications(&frames, "turn/diff/updated"), 0);

    let command_done = frames
        .iter()
        .find(|f| {
            f.get("method").and_then(Value::as_str) == Some("item/completed")
                && f["params"]["item"]["type"] == "commandExecution"
        })
        .expect("command item/completed");
    assert_eq!(command_done["params"]["item"]["status"], "declined");

    let file_done = frames
        .iter()
        .find(|f| {
            f.get("method").and_then(Value::as_str) == Some("item/completed")
                && f["params"]["item"]["type"] == "fileChange"
        })
        .expect("file item/completed");
    assert_eq!(file_done["params"]["item"]["status"], "declined");
}

#[test]
fn turn_interrupt_reports_interrupted() {
    let mut client = TestClient::spawn(&[]);
    client.handshake();
    client.request("thread/start", json!({ "sandbox": "danger-full-access" }));
    client.wait_notification("thread/started");

    client.request(
        "turn/start",
        json!({ "threadId": "thr_replay", "input": [{ "type": "text", "text": "hello" }] }),
    );
    // Interrupt as soon as the first reasoning delta streams.
    client.wait_until(
        &is_notification("item/reasoning/summaryTextDelta"),
        TURN_TIMEOUT,
    );
    client.request("turn/interrupt", json!({ "threadId": "thr_replay" }));

    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["turn"]["status"] == "interrupted"
        },
        TURN_TIMEOUT,
    );
    // Nothing may stream after the interruption: settle briefly, then require the
    // interrupted completion to be the final frame the backend ever emitted.
    std::thread::sleep(Duration::from_millis(200));
    let frames = client.frames();
    let last = frames.last().expect("at least one frame");
    assert!(
        last.get("method").and_then(Value::as_str) == Some("turn/completed")
            && last["params"]["turn"]["status"] == "interrupted",
        "notifications after interrupt: {:#?}",
        frames.last().unwrap()
    );
}

#[test]
fn long_run_mode_streams_5000_deltas() {
    let mut client = TestClient::spawn(&[("REPLAY_LONG", "1"), ("REPLAY_DELTA_DELAY_MS", "0")]);
    client.handshake();
    client.request("thread/start", json!({ "sandbox": "danger-full-access" }));
    client.wait_notification("thread/started");

    // Count agentMessage deltas until the turn completes (gates auto-accepted via
    // "acceptForSession" so the long command-output stream also runs).
    run_turn_to_completion(&mut client, "acceptForSession", "acceptForSession");
    let frames = client.frames();
    assert!(
        count_notifications(&frames, "item/agentMessage/delta") >= 5000,
        "long-run mode should stream >= 5000 assistant deltas"
    );
}

#[test]
fn domain_method_before_initialize_fails() {
    let mut client = TestClient::spawn(&[]);
    let id = client.request("thread/list", json!({}));
    let frame = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(id),
        Duration::from_secs(5),
    );
    let last = frame.last().unwrap();
    assert_eq!(last["error"]["code"], -32600);
}

/// Task 6.4: a mid-turn submission queues (turn/queue/updated), an unknown prompt id is
/// `-32602` with the queue unchanged, and a held prompt never drains at the boundary.
#[test]
fn mid_turn_submission_queues_and_unknown_edit_is_refused() {
    let mut client = TestClient::spawn(&[]);
    client.handshake();
    client.request("thread/start", json!({ "sandbox": "danger-full-access" }));
    client.wait_notification("thread/started");

    // Turn 1 starts and suspends at its command-approval gate (unanswered).
    client.request(
        "turn/start",
        json!({ "threadId": "thr_replay", "input": [{ "type": "text", "text": "first" }] }),
    );
    let gate_frames = client.wait_until(
        &is_server_request("item/commandExecution/requestApproval"),
        TURN_TIMEOUT,
    );
    let command_gate_id = gate_frames.last().unwrap()["id"].clone();

    // A mid-turn submission queues instead of running.
    client.request(
        "turn/start",
        json!({ "threadId": "thr_replay", "input": [{ "type": "text", "text": "second" }] }),
    );
    let updated = client.wait_until(&is_notification("turn/queue/updated"), TURN_TIMEOUT);
    let last = updated.last().unwrap();
    assert_eq!(last["params"]["items"][0]["text"], "second");
    assert_eq!(last["params"]["items"][0]["held"], false);

    // An unknown prompt id is -32602 and leaves the queue unchanged.
    let edit_id = client.request(
        "turn/queue/edit",
        json!({ "edit": { "action": "remove", "id": "q_999" } }),
    );
    let err = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(edit_id),
        TURN_TIMEOUT,
    );
    let last = err.last().unwrap();
    assert_eq!(last["error"]["code"], -32602, "{last}");
    assert!(
        last["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("unknown queued prompt")),
        "{last}"
    );
    let list_id = client.request("turn/queue/list", json!({}));
    let listed = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(list_id),
        TURN_TIMEOUT,
    );
    let last = listed.last().unwrap();
    assert_eq!(
        last["result"]["data"][0]["id"], "q_1",
        "queue unchanged: {last}"
    );
    assert_eq!(last["result"]["data"].as_array().map(Vec::len), Some(1));

    // Hold the queued prompt, then finish turn 1: the held prompt never drains.
    client.request(
        "turn/queue/edit",
        json!({ "edit": { "action": "set_held", "id": "q_1", "held": true } }),
    );
    client.wait_until(
        &|f: &Value| {
            is_notification("turn/queue/updated")(f) && f["params"]["items"][0]["held"] == true
        },
        TURN_TIMEOUT,
    );
    client.respond(&command_gate_id, json!({ "decision": "accept" }));
    let frames = client.wait_until(
        &is_server_request("item/fileChange/requestApproval"),
        TURN_TIMEOUT,
    );
    let req_id = frames.last().unwrap()["id"].clone();
    client.respond(&req_id, json!({ "decision": "accept" }));
    let frames = client.wait_until(
        &is_server_request("item/tool/requestUserInput"),
        TURN_TIMEOUT,
    );
    let params = frames.last().unwrap()["params"].clone();
    let q1 = params["questions"][0]["id"].as_str().unwrap().to_owned();
    let req_id = frames.last().unwrap()["id"].clone();
    client.respond(&req_id, json!({ "answers": { q1: { "answers": [] } } }));

    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["turn"]["status"] == "completed"
        },
        TURN_TIMEOUT,
    );
    // Grace period past the drain boundary: a wrongly-drained turn would emit its
    // own turn/completed within this window.
    std::thread::sleep(Duration::from_millis(300));
    let all_frames = client.frames();
    let completed_turns: Vec<&Value> = all_frames
        .iter()
        .filter(|f| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["turn"]["status"] == "completed"
        })
        .collect();
    assert_eq!(
        completed_turns.len(),
        1,
        "the held prompt never drains: {completed_turns:?}"
    );
    let queue_snapshots: Vec<&Value> = all_frames
        .iter()
        .filter(|f| is_notification("turn/queue/updated")(f))
        .collect();
    let last_snapshot = queue_snapshots.last().unwrap();
    assert_eq!(
        last_snapshot["params"]["items"][0]["id"], "q_1",
        "held prompt stays"
    );
    assert_eq!(last_snapshot["params"]["items"][0]["held"], true);
}
