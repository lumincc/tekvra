//! Headless host-layer tests (task 3.2 verification): the `app_server` module drives the
//! replay backend without a webview and asserts correlation, ordering, server-request
//! suspension and resumption, fail-closed on child exit, and clean shutdown.

#![forbid(unsafe_code)]

use std::sync::mpsc;
use std::time::Duration;

use serde_json::json;
use tekvra_desktop::app_server::{Host, HostError, InboundMessage, SpawnConfig};

const TIMEOUT: Duration = Duration::from_secs(5);

/// Wraps a callback channel for receiving host inbound messages.
struct Collector(mpsc::Receiver<InboundMessage>);

impl Collector {
    /// Waits for the next message matching `pred`.
    fn wait_until(
        &self,
        pred: impl Fn(&InboundMessage) -> bool,
        timeout: Duration,
    ) -> InboundMessage {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .unwrap_or_default();
            if remaining.is_zero() {
                panic!("timed out waiting for an inbound message");
            }
            match self.0.recv_timeout(remaining) {
                Ok(msg) if pred(&msg) => return msg,
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for an inbound message")
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("callback channel closed"),
            }
        }
    }
}

fn spawn_host() -> (Host, Collector) {
    let (tx, rx) = mpsc::channel();
    let host = Host::spawn(SpawnConfig {
        callback: std::sync::Arc::new(move |msg| {
            let _ = tx.send(msg);
        }),
        binary: Some(std::path::PathBuf::from(env!(
            "CARGO_BIN_EXE_app-server-replay"
        ))),
    })
    .expect("spawn host against the replay backend");
    (host, Collector(rx))
}

#[test]
fn handshake_and_request_correlation() {
    let (host, collector) = spawn_host();

    let result = host
        .request_with_timeout(
            "thread/start",
            json!({ "sandbox": "danger-full-access" }),
            Some(TIMEOUT),
        )
        .expect("thread/start result");
    assert_eq!(result["thread"]["id"], "thr_replay");
    assert_eq!(result["model"], "tekvra-sim");

    // The thread/started notification reached the callback through the host.
    let msg = collector.wait_until(
        |m| matches!(m, InboundMessage::Notification { method, .. } if method == "thread/started"),
        TIMEOUT,
    );
    match msg {
        InboundMessage::Notification { params, .. } => {
            assert_eq!(params.expect("params")["thread"]["id"], "thr_replay");
        }
        _ => unreachable!(),
    }

    // A second request correlates with its own response (ids do not collide).
    let models = host
        .request_with_timeout("model/list", json!({}), Some(TIMEOUT))
        .expect("model/list result");
    assert!(!models["data"].as_array().expect("data").is_empty());
}

#[test]
fn server_requests_suspend_and_resume() {
    let (host, collector) = spawn_host();

    host.request_with_timeout(
        "thread/start",
        json!({ "sandbox": "danger-full-access" }),
        Some(TIMEOUT),
    )
    .expect("thread/start");
    host.request_with_timeout(
        "turn/start",
        json!({ "threadId": "thr_replay", "input": [{ "type": "text", "text": "hi" }] }),
        Some(TIMEOUT),
    )
    .expect("turn/start");

    // The command-approval request suspends the tool call: no output deltas arrive
    // while it is unanswered.
    let approval = collector.wait_until(
        |m| matches!(m, InboundMessage::ServerRequest { method, .. } if method == "item/commandExecution/requestApproval"),
        TIMEOUT,
    );
    let quiet = collector.0.recv_timeout(Duration::from_millis(150));
    if let Ok(InboundMessage::Notification { method, .. }) = quiet {
        panic!("a frame streamed while the approval was pending: {method}");
    }

    let InboundMessage::ServerRequest { id, .. } = approval else {
        unreachable!()
    };
    host.respond(&id, json!({ "decision": "accept" }))
        .expect("respond");

    // Resumption: output deltas flow right after the decision.
    collector.wait_until(
        |m| matches!(m, InboundMessage::Notification { method, .. } if method == "item/commandExecution/outputDelta"),
        TIMEOUT,
    );

    // File-change gate, then the blocking user-input gate.
    let file_approval = collector.wait_until(
        |m| matches!(m, InboundMessage::ServerRequest { method, .. } if method == "item/fileChange/requestApproval"),
        TIMEOUT,
    );
    let InboundMessage::ServerRequest { id, .. } = file_approval else {
        unreachable!()
    };
    host.respond(&id, json!({ "decision": "accept" }))
        .expect("respond");

    let user_input = collector.wait_until(
        |m| matches!(m, InboundMessage::ServerRequest { method, .. } if method == "item/tool/requestUserInput"),
        TIMEOUT,
    );
    let InboundMessage::ServerRequest { id, params, .. } = user_input else {
        unreachable!()
    };
    let q1 = params.expect("params")["questions"][0]["id"]
        .as_str()
        .expect("question id")
        .to_owned();
    host.respond(
        &id,
        json!({ "answers": { q1: { "answers": ["vanilla"] } } }),
    )
    .expect("respond");

    // The turn completes after every gate was answered.
    collector.wait_until(
        |m| matches!(m, InboundMessage::Notification { method, params, .. }
            if method == "turn/completed" && params.clone().unwrap_or_default()["turn"]["status"] == "completed"),
        TIMEOUT,
    );
}

#[test]
fn backend_exit_fails_closed() {
    let (host, collector) = spawn_host();
    host.request_with_timeout(
        "thread/start",
        json!({ "sandbox": "danger-full-access" }),
        Some(TIMEOUT),
    )
    .expect("thread/start");

    host.shutdown();

    // The exit event reaches the callback. (A SIGKILL shutdown reports no exit
    // code — the child died by signal, so only the event itself is asserted.)
    collector.wait_until(|m| matches!(m, InboundMessage::Exited { .. }), TIMEOUT);

    // Requests issued after the exit fail closed instead of hanging.
    let err = host
        .request_with_timeout("model/list", json!({}), Some(TIMEOUT))
        .expect_err("request after exit must fail");
    assert!(matches!(err, HostError::Closed(_)), "got: {err:?}");

    // A late respond also fails closed (stdin is gone).
    let err = host
        .respond(&json!("srv_req_late"), json!({ "decision": "accept" }))
        .expect_err("respond after exit must fail");
    assert!(matches!(err, HostError::Io(_)), "got: {err:?}");
}

#[test]
fn clean_shutdown_is_repeatable() {
    let (host, collector) = spawn_host();
    host.shutdown();
    host.shutdown();
    collector.wait_until(|m| matches!(m, InboundMessage::Exited { .. }), TIMEOUT);
    // Dropping the host must not hang: the Drop impl kills the (already dead) child.
    drop(host);
}

#[test]
fn json_rpc_error_response_maps_to_host_error() {
    let (host, _collector) = spawn_host();
    // The replay rejects a second thread/start-free domain call with a JSON-RPC error:
    // turn/start without `input` is -32602.
    let err = host
        .request_with_timeout(
            "turn/start",
            json!({ "threadId": "thr_replay" }),
            Some(TIMEOUT),
        )
        .expect_err("invalid params must be a JSON-RPC error");
    match err {
        HostError::Rpc(rpc) => assert_eq!(rpc.code, -32602),
        other => panic!("expected HostError::Rpc, got {other:?}"),
    }
}
