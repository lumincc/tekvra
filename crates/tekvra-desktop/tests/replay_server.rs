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

/// Task 3.1 (phase 4): the replay backend scripts the review loop end to end — a mutating
/// turn records a manifest, `thread/snapshot/list` reports it newest first, one path reads
/// back its unified diff with counts, and `thread/revert` rewinds the conversation in both
/// scopes while refusing an unmatched selector.
#[test]
fn snapshot_list_read_and_revert_cover_the_review_loop() {
    let mut client = TestClient::spawn(&[]);
    client.handshake();
    client.request("thread/start", json!({ "sandbox": "danger-full-access" }));
    client.wait_notification("thread/started");

    // One turn, every gate accepted: the file-change step records the manifest.
    run_turn_to_completion(&mut client, "accept", "accept");
    let turn_id = client
        .frames()
        .iter()
        .rev()
        .find(|f| f.get("method").and_then(Value::as_str) == Some("turn/completed"))
        .expect("turn/completed")["params"]["turn"]["id"]
        .as_str()
        .expect("turn id")
        .to_owned();

    // A second turn records a second manifest, so the list is newest first.
    client.request(
        "turn/start",
        json!({ "threadId": "thr_replay", "input": [{ "type": "text", "text": "again" }] }),
    );
    let frames = client.wait_until(
        &is_server_request("item/commandExecution/requestApproval"),
        TURN_TIMEOUT,
    );
    client.respond(
        &frames.last().unwrap()["id"],
        json!({ "decision": "acceptForSession" }),
    );
    let frames = client.wait_until(
        &is_server_request("item/fileChange/requestApproval"),
        TURN_TIMEOUT,
    );
    client.respond(
        &frames.last().unwrap()["id"],
        json!({ "decision": "acceptForSession" }),
    );
    let frames = client.wait_until(
        &is_server_request("item/tool/requestUserInput"),
        TURN_TIMEOUT,
    );
    let q1 = frames.last().unwrap()["params"]["questions"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let req_id = frames.last().unwrap()["id"].clone();
    client.respond(
        &req_id,
        json!({ "answers": { q1: { "answers": ["vanilla"] } } }),
    );
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["turn"]["status"] == "completed"
        },
        TURN_TIMEOUT,
    );

    // `thread/snapshot/list`: two manifests, newest first, each with its two mutated paths.
    let second_turn_id = client
        .frames()
        .iter()
        .rev()
        .find(|f| f.get("method").and_then(Value::as_str) == Some("turn/completed"))
        .expect("turn/completed")["params"]["turn"]["id"]
        .as_str()
        .expect("turn id")
        .to_owned();
    let list_id = client.request("thread/snapshot/list", json!({ "threadId": "thr_replay" }));
    let listed = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(list_id),
        TURN_TIMEOUT,
    );
    let manifests = listed.last().unwrap()["result"]["data"]
        .as_array()
        .expect("manifests")
        .clone();
    assert_eq!(manifests.len(), 2, "{manifests:?}");
    assert_eq!(manifests[0]["seq"], json!(2), "{manifests:?}");
    assert_eq!(manifests[1]["seq"], json!(1), "{manifests:?}");
    assert_eq!(
        manifests[0]["turnId"], second_turn_id,
        "the newest manifest belongs to the newest turn"
    );
    assert_eq!(
        manifests[1]["turnId"], turn_id,
        "the oldest manifest belongs to the first turn"
    );
    let newest = &manifests[0];
    let files = newest["files"].as_array().expect("files");
    let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
    assert_eq!(
        paths,
        vec!["src/replay_demo.rs", "src/replay_two.rs"],
        "{newest}"
    );
    assert_eq!(files[0]["existed"], json!(true), "{newest}");
    assert_eq!(files[1]["existed"], json!(false), "{newest}");
    let snapshot_id = newest["snapshotId"]
        .as_str()
        .expect("snapshot id")
        .to_owned();

    // `thread/snapshot/read`: the pre-image diff of one path with its counts.
    let read_id = client.request(
        "thread/snapshot/read",
        json!({ "threadId": "thr_replay", "snapshotId": snapshot_id, "path": "src/replay_demo.rs" }),
    );
    let read = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(read_id),
        TURN_TIMEOUT,
    );
    let read = &read.last().unwrap()["result"];
    assert_eq!(read["turnId"], manifests[0]["turnId"], "{read}");
    assert_eq!(read["existedBeforeTurn"], json!(true), "{read}");
    assert_eq!(read["additions"], json!(2), "{read}");
    assert_eq!(read["deletions"], json!(1), "{read}");
    assert!(
        read["unifiedDiff"]
            .as_str()
            .is_some_and(|d| d.contains("+++ b/src/replay_demo.rs")),
        "{read}"
    );

    // A path the manifest never captured is -32602.
    let bad_id = client.request(
        "thread/snapshot/read",
        json!({ "threadId": "thr_replay", "snapshotId": snapshot_id, "path": "../../etc/passwd" }),
    );
    let bad = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(bad_id),
        TURN_TIMEOUT,
    );
    assert_eq!(bad.last().unwrap()["error"]["code"], json!(-32602));

    // An unmatched selector refuses the revert and changes nothing.
    let refused = client.request(
        "thread/revert",
        json!({ "threadId": "thr_replay", "turnId": "turn_nope" }),
    );
    let refused = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(refused),
        TURN_TIMEOUT,
    );
    assert_eq!(refused.last().unwrap()["error"]["code"], json!(-32602));

    // `thread/revert` with files: the newest turn's paths are restored and the conversation
    // rewound past it.
    let files_revert = client.request(
        "thread/revert",
        json!({ "threadId": "thr_replay", "turnId": manifests[0]["turnId"], "scope": "conversationAndFiles" }),
    );
    let files_revert = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(files_revert),
        TURN_TIMEOUT,
    );
    let files_revert = &files_revert.last().unwrap()["result"];
    assert_eq!(
        files_revert["scope"],
        json!("conversationAndFiles"),
        "{files_revert}"
    );
    assert_eq!(
        files_revert["turnId"], manifests[0]["turnId"],
        "{files_revert}"
    );
    assert_eq!(
        files_revert["restoredPaths"],
        json!(["src/replay_demo.rs", "src/replay_two.rs"]),
        "{files_revert}"
    );
    assert!(
        files_revert["preservedBranchSessionId"]
            .as_str()
            .is_some_and(|id| id.starts_with("thr_abandoned_")),
        "{files_revert}"
    );

    // `thread/revert` with the conversation scope: no path is touched and the conversation
    // rewinds to its first turn's boundary.
    let conversation = client.request(
        "thread/revert",
        json!({ "threadId": "thr_replay", "turnId": "1", "scope": "conversation" }),
    );
    let conversation = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(conversation),
        TURN_TIMEOUT,
    );
    let conversation = &conversation.last().unwrap()["result"];
    assert_eq!(
        conversation["scope"],
        json!("conversation"),
        "{conversation}"
    );
    assert_eq!(conversation["restoredPaths"], json!([]), "{conversation}");
    assert!(
        conversation["preservedBranchSessionId"]
            .as_str()
            .is_some_and(|id| id.starts_with("thr_abandoned_")),
        "{conversation}"
    );
    assert_eq!(conversation["remainingRecords"], json!(1), "{conversation}");

    // The conversation rewound: the reverted turns are gone from the stored thread, and the
    // manifests the store recorded still answer.
    let read_id = client.request("thread/read", json!({ "threadId": "thr_replay" }));
    let thread = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(read_id),
        TURN_TIMEOUT,
    );
    let turns = thread.last().unwrap()["result"]["thread"]["turns"]
        .as_array()
        .expect("turns");
    assert_eq!(turns.len(), 0, "{turns:?}");
    let list_id = client.request("thread/snapshot/list", json!({ "threadId": "thr_replay" }));
    let listed = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(list_id),
        TURN_TIMEOUT,
    );
    assert_eq!(
        listed.last().unwrap()["result"]["data"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "the snapshot store keeps the manifests it recorded"
    );
}

/// Phase 5: two sessions run concurrently. Two threads start in two different workspaces,
/// both turns stream at once, `thread/loaded/read` reports each session's own state, and
/// interrupting one leaves the other running until it finishes on its own.
#[test]
fn two_sessions_run_concurrently_and_stay_isolated() {
    let mut client = TestClient::spawn(&[]);
    client.handshake();

    // Session A in one workspace, session B in another: each gets its own thread id.
    let start_a = client.request(
        "thread/start",
        json!({ "sandbox": "danger-full-access", "cwd": "/ws/alpha" }),
    );
    let result_a = client.wait_result(start_a, "thread/start alpha");
    let thread_a = result_a["thread"]["id"]
        .as_str()
        .expect("thread a id")
        .to_owned();
    let start_b = client.request(
        "thread/start",
        json!({ "sandbox": "danger-full-access", "cwd": "/ws/beta" }),
    );
    let result_b = client.wait_result(start_b, "thread/start beta");
    let thread_b = result_b["thread"]["id"]
        .as_str()
        .expect("thread b id")
        .to_owned();
    assert_ne!(thread_a, thread_b, "each session names its own thread");

    // Both turns run at once: each suspends on its own command-approval gate.
    client.request(
        "turn/start",
        json!({ "threadId": thread_a, "input": [{ "type": "text", "text": "alpha turn" }] }),
    );
    wait_turn_started(&client, &thread_a);
    client.request(
        "turn/start",
        json!({ "threadId": thread_b, "input": [{ "type": "text", "text": "beta turn" }] }),
    );
    wait_turn_started(&client, &thread_b);
    let gate_a = client.wait_until(
        &|f: &Value| {
            is_server_request("item/commandExecution/requestApproval")(f)
                && f["params"]["threadId"].as_str() == Some(thread_a.as_str())
        },
        TURN_TIMEOUT,
    );
    let gate_b = client.wait_until(
        &|f: &Value| {
            is_server_request("item/commandExecution/requestApproval")(f)
                && f["params"]["threadId"].as_str() == Some(thread_b.as_str())
        },
        TURN_TIMEOUT,
    );
    // A's gate is left unanswered until the interrupt; B's is answered from its captured id.
    let _ = gate_a;
    let gate_b_id = gate_b.last().unwrap()["id"].clone();

    // Each loaded session reports its own workspace, its own turn, and its own queue depth.
    let loaded_a = client.request("thread/loaded/read", json!({ "threadId": thread_a }));
    let loaded_b = client.request("thread/loaded/read", json!({ "threadId": thread_b }));
    let read_a = client.wait_result(loaded_a, "thread/loaded/read alpha");
    let read_b = client.wait_result(loaded_b, "thread/loaded/read beta");
    assert_eq!(read_a["workspaceRoot"], "/ws/alpha");
    assert_eq!(read_a["status"], "running");
    assert_eq!(read_a["turnInProgress"], true);
    assert_eq!(read_a["queuedPromptCount"], 0);
    assert_eq!(read_b["workspaceRoot"], "/ws/beta");
    assert_eq!(read_b["status"], "running");

    // A mid-turn submission queues inside its own session, not the other one's.
    client.request(
        "turn/start",
        json!({ "threadId": thread_b, "input": [{ "type": "text", "text": "queued beta" }] }),
    );
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/queue/updated")
                && f["params"]["threadId"].as_str() == Some(thread_b.as_str())
                && f["params"]["items"][0]["text"] == "queued beta"
        },
        TURN_TIMEOUT,
    );
    let read_b_queued = client.request("thread/loaded/read", json!({ "threadId": thread_b }));
    let state_b = client.wait_result(read_b_queued, "thread/loaded/read beta queued");
    assert_eq!(state_b["queuedPromptCount"], 1);

    // Interrupting A stops only A: B keeps streaming until its own turn completes.
    client.request("turn/interrupt", json!({ "threadId": thread_a }));
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["threadId"].as_str() == Some(thread_a.as_str())
                && f["params"]["turn"]["status"] == "interrupted"
        },
        TURN_TIMEOUT,
    );
    let read_a_idle = client.request("thread/loaded/read", json!({ "threadId": thread_a }));
    let state_a = client.wait_result(read_a_idle, "thread/loaded/read alpha idle");
    assert_eq!(state_a["status"], "idle");
    assert_eq!(state_a["turnInProgress"], false);

    // Unloading one session leaves the other one loaded, and the unloaded thread stays
    // resumable in its stored workspace.
    let unload_a = client.request("thread/loaded/unload", json!({ "threadId": thread_a }));
    let unloaded = client.wait_result(unload_a, "thread/loaded/unload alpha");
    assert_eq!(unloaded["unloaded"], true);
    let reload_a = client.request("thread/loaded/read", json!({ "threadId": thread_a }));
    let error = client.wait_until(
        &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(reload_a),
        TURN_TIMEOUT,
    );
    assert_eq!(
        error.last().unwrap()["error"]["code"],
        -32602,
        "an unloaded thread is no longer loaded"
    );
    let resume_a = client.request("thread/resume", json!({ "threadId": thread_a }));
    let resumed = client.wait_result(resume_a, "thread/resume alpha");
    assert_eq!(resumed["cwd"], "/ws/alpha");

    // B runs to completion on its own terms, then drains its queued prompt at the boundary.
    // Its command gate was captured before A was interrupted, so that gate is answered from
    // the captured id; every later gate arrives fresh and is answered as it shows up.
    client.respond(&gate_b_id, json!({ "decision": "accept" }));
    let file_b = client.wait_until(
        &|f: &Value| {
            is_server_request("item/fileChange/requestApproval")(f)
                && f["params"]["threadId"].as_str() == Some(thread_b.as_str())
        },
        TURN_TIMEOUT,
    );
    client.respond(
        &file_b.last().unwrap()["id"],
        json!({ "decision": "accept" }),
    );
    let input_b = client.wait_until(
        &|f: &Value| {
            is_server_request("item/tool/requestUserInput")(f)
                && f["params"]["threadId"].as_str() == Some(thread_b.as_str())
        },
        TURN_TIMEOUT,
    );
    let question_b = input_b.last().unwrap()["params"]["questions"][0]["id"]
        .as_str()
        .expect("question id")
        .to_owned();
    client.respond(
        &input_b.last().unwrap()["id"],
        json!({ "answers": { question_b: { "answers": ["beta"] } } }),
    );
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["threadId"].as_str() == Some(thread_b.as_str())
                && f["params"]["turn"]["status"] == "completed"
        },
        TURN_TIMEOUT,
    );
    // The queued prompt drained into a second turn on the same thread: answer it too.
    answer_turn_gates(&mut client, &thread_b);
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/completed")
                && f["params"]["threadId"].as_str() == Some(thread_b.as_str())
                && f["params"]["turn"]["status"] == "completed"
        },
        TURN_TIMEOUT,
    );
    let read_b_final = client.request("thread/loaded/read", json!({ "threadId": thread_b }));
    let final_b = client.wait_result(read_b_final, "thread/loaded/read beta final");
    assert_eq!(final_b["status"], "idle");
    assert_eq!(final_b["queuedPromptCount"], 0);

    // Every event frame names one of the two threads: nothing crossed between sessions.
    let frames = client.frames();
    for frame in &frames {
        if let Some(thread_id) = frame
            .get("params")
            .and_then(|p| p.get("threadId"))
            .and_then(Value::as_str)
        {
            assert!(
                thread_id == thread_a || thread_id == thread_b,
                "frame names a foreign thread: {frame}"
            );
        }
    }
}

/// Waits until the turn on `thread` has started streaming.
fn wait_turn_started(client: &TestClient, thread: &str) {
    client.wait_until(
        &|f: &Value| {
            f.get("method").and_then(Value::as_str) == Some("turn/started")
                && f["params"]["threadId"].as_str() == Some(thread)
        },
        TURN_TIMEOUT,
    );
}

/// Answers one turn's gates (command approval, file-change approval, user input) so the turn
/// on `thread` runs to completion.
fn answer_turn_gates(client: &mut TestClient, thread: &str) {
    let gate = client.wait_until(
        &|f: &Value| {
            is_server_request("item/commandExecution/requestApproval")(f)
                && f["params"]["threadId"].as_str() == Some(thread)
        },
        TURN_TIMEOUT,
    );
    client.respond(&gate.last().unwrap()["id"], json!({ "decision": "accept" }));
    let file = client.wait_until(
        &|f: &Value| {
            is_server_request("item/fileChange/requestApproval")(f)
                && f["params"]["threadId"].as_str() == Some(thread)
        },
        TURN_TIMEOUT,
    );
    client.respond(&file.last().unwrap()["id"], json!({ "decision": "accept" }));
    let input = client.wait_until(
        &|f: &Value| {
            is_server_request("item/tool/requestUserInput")(f)
                && f["params"]["threadId"].as_str() == Some(thread)
        },
        TURN_TIMEOUT,
    );
    let question = input.last().unwrap()["params"]["questions"][0]["id"]
        .as_str()
        .expect("question id")
        .to_owned();
    client.respond(
        &input.last().unwrap()["id"],
        json!({ "answers": { question: { "answers": ["replay"] } } }),
    );
}
