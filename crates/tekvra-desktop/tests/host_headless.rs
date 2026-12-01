//! Headless host-layer tests: the `app_server` module drives the replay backend without
//! a webview and asserts correlation, ordering, server-request suspension and
//! resumption, fail-closed on child exit (pending requests included), clean shutdown,
//! the connection lifecycle events, in-place restart (in a new working directory too),
//! and sidecar-aware resolution.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::json;
use tekvra_desktop::app_server::{
    ConnectionEvent, Host, HostError, InboundMessage, SpawnConfig, resolve_binary_with,
};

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

    /// The next connection event, skipping any frames in between.
    fn next_connection(&self, timeout: Duration) -> ConnectionEvent {
        match self.wait_until(|m| m.connection().is_some(), timeout) {
            InboundMessage::Connection(event) => event,
            _ => unreachable!(),
        }
    }
}

fn replay_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_app-server-replay"))
}

fn callback_channel() -> (Arc<dyn Fn(InboundMessage) + Send + Sync>, Collector) {
    let (tx, rx) = mpsc::channel();
    let callback = Arc::new(move |msg: InboundMessage| {
        let _ = tx.send(msg);
    });
    (callback, Collector(rx))
}

fn spawn_config(
    callback: Arc<dyn Fn(InboundMessage) + Send + Sync>,
    binary: Option<PathBuf>,
) -> SpawnConfig {
    SpawnConfig {
        callback,
        binary,
        cwd: None,
    }
}

fn spawn_host() -> (Host, Collector) {
    let (callback, collector) = callback_channel();
    let host = Host::spawn(spawn_config(callback, Some(replay_binary())))
        .expect("spawn host against the replay backend");
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connecting
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connected
    );
    (host, collector)
}

#[test]
fn handshake_and_request_correlation() {
    let (host, collector) = spawn_host();
    assert!(host.is_connected());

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

    // The exit reaches the callback as `Disconnected` naming the exit.
    match collector.next_connection(TIMEOUT) {
        ConnectionEvent::Disconnected { cause } => {
            assert!(cause.starts_with("backend exited"), "{cause}");
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
    assert!(!host.is_connected());

    // Requests issued after the exit fail closed instead of hanging.
    let err = host
        .request_with_timeout("model/list", json!({}), Some(TIMEOUT))
        .expect_err("request after exit must fail");
    assert!(matches!(err, HostError::Closed(_)), "got: {err:?}");

    // A late respond also fails closed (there is no child to write to).
    let err = host
        .respond(&json!("srv_req_late"), json!({ "decision": "accept" }))
        .expect_err("respond after exit must fail");
    assert!(matches!(err, HostError::Closed(_)), "got: {err:?}");
}

#[test]
fn pending_requests_fail_closed_when_the_child_goes_away() {
    let (callback, collector) = callback_channel();
    let host = Arc::new(
        Host::spawn(spawn_config(
            callback,
            Some(PathBuf::from(env!("CARGO_BIN_EXE_app-server-fake"))),
        ))
        .expect("spawn the hanging fake backend"),
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connecting
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connected
    );

    // One request parks inside the backend; tearing the child down must settle it
    // closed well before its own timeout instead of leaving it hanging.
    let (done_tx, done_rx) = mpsc::channel();
    let pending_host = Arc::clone(&host);
    std::thread::spawn(move || {
        let outcome = pending_host.request_with_timeout(
            "thread/start",
            json!({}),
            Some(Duration::from_secs(30)),
        );
        let _ = done_tx.send(outcome);
    });
    std::thread::sleep(Duration::from_millis(300));

    let started = std::time::Instant::now();
    host.shutdown();
    let outcome = done_rx
        .recv_timeout(TIMEOUT)
        .expect("the pending request settled")
        .expect_err("a pending request must not succeed after the child is gone");
    assert!(matches!(outcome, HostError::Closed(_)), "got: {outcome:?}");
    assert!(
        started.elapsed() < TIMEOUT,
        "settled after {:?}",
        started.elapsed()
    );
    assert!(matches!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Disconnected { .. }
    ));
}

#[test]
fn clean_shutdown_is_repeatable() {
    let (host, collector) = spawn_host();
    host.shutdown();
    host.shutdown();
    assert!(matches!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Disconnected { .. }
    ));
    // Dropping the host must not hang: the Drop impl stops the (already dead) child.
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

#[test]
fn restart_after_child_exit_restores_a_connected_state() {
    let (host, collector) = spawn_host();
    host.shutdown();
    assert!(matches!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Disconnected { .. }
    ));

    host.restart().expect("restart");
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Restarting
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connecting
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connected
    );
    assert!(host.is_connected());
    assert_eq!(host.connection_event(), ConnectionEvent::Connected);

    // The fresh child answers requests and still forwards notifications.
    let result = host
        .request_with_timeout("model/list", json!({}), Some(TIMEOUT))
        .expect("request after restart");
    assert!(!result["data"].as_array().expect("data").is_empty());
    host.request_with_timeout(
        "thread/start",
        json!({ "sandbox": "danger-full-access" }),
        Some(TIMEOUT),
    )
    .expect("thread/start after restart");
    collector.wait_until(
        |m| matches!(m, InboundMessage::Notification { method, .. } if method == "thread/started"),
        TIMEOUT,
    );
}

#[test]
fn restart_with_new_options_recovers_from_a_failed_start_in_that_directory() {
    let (callback, collector) = callback_channel();
    let missing = std::env::temp_dir().join("tekvra-desktop-missing-backend");
    let host = Host::start(spawn_config(callback.clone(), Some(missing)));
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connecting
    );
    match collector.next_connection(TIMEOUT) {
        ConnectionEvent::Disconnected { cause } => {
            assert!(cause.contains("failed to spawn backend"), "{cause}");
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
    assert!(!host.is_connected());
    assert!(matches!(
        host.connection_event(),
        ConnectionEvent::Disconnected { .. }
    ));
    let err = host
        .request_with_timeout("model/list", json!({}), Some(TIMEOUT))
        .expect_err("no backend");
    assert!(matches!(err, HostError::Closed(_)), "{err:?}");

    // A workspace change restarts the backend in that directory (design D5): new options
    // replace the failed ones and the connection comes back.
    let workspace = tempfile::tempdir().expect("workspace dir");
    let mut config = spawn_config(callback, Some(replay_binary()));
    config.cwd = Some(workspace.path().to_path_buf());
    host.restart_with(config).expect("restart with new options");
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Restarting
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connecting
    );
    assert_eq!(
        collector.next_connection(TIMEOUT),
        ConnectionEvent::Connected
    );
    assert!(host.is_connected());
    assert_eq!(host.cwd(), Some(workspace.path().to_path_buf()));
    // The fresh child runs in that directory (`Command::current_dir`) and answers.
    host.request_with_timeout("thread/start", json!({}), Some(TIMEOUT))
        .expect("request after recovery");
}

#[test]
fn resolve_binary_with_prefers_env_then_sidecar_then_dev_path_then_path() {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .expect("test executable directory");
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let sidecar = exe_dir.join(format!("tekvra{exe_suffix}"));
    std::fs::copy(replay_binary(), &sidecar).expect("stage a sidecar beside the test executable");
    let on_path_dir = tempfile::tempdir().expect("PATH entry");
    let on_path = on_path_dir.path().join(format!("tekvra{exe_suffix}"));
    std::fs::copy(replay_binary(), &on_path).expect("stage a PATH candidate");

    // 1. The sidecar beside the executable wins over the dev path and PATH.
    assert_eq!(
        resolve_binary_with(None, Some(&exe_dir), &[on_path_dir.path().to_path_buf()])
            .expect("resolve"),
        sidecar
    );

    // 2. TEKVRA_BIN wins over the sidecar.
    assert_eq!(
        resolve_binary_with(Some(&replay_binary()), Some(&exe_dir), &[]).expect("resolve"),
        replay_binary()
    );

    // 3. A dangling TEKVRA_BIN is an error naming the variable, never a silent fallback.
    let missing = exe_dir.join("tekvra-desktop-missing");
    match resolve_binary_with(Some(&missing), Some(&exe_dir), &[]) {
        Err(HostError::Resolve(message)) => assert!(message.contains("TEKVRA_BIN"), "{message}"),
        other => panic!("expected HostError::Resolve, got {other:?}"),
    }

    // 4. Without env or sidecar, the crate-relative dev path (`target/release/<exe>`
    //    relative to the crate, which is the test's working directory) comes next when
    //    present; otherwise PATH.
    std::fs::remove_file(&sidecar).expect("remove the staged sidecar");
    let cwd_dev = Path::new("target/release").join(format!("tekvra{exe_suffix}"));
    let expected = if cwd_dev.is_file() {
        cwd_dev
    } else {
        on_path.clone()
    };
    assert_eq!(
        resolve_binary_with(None, Some(&exe_dir), &[on_path_dir.path().to_path_buf()])
            .expect("dev path or PATH"),
        expected
    );

    // 5. PATH is the last resort and is searched in order (an empty entry is skipped).
    let empty_dir = tempfile::tempdir().expect("empty exe dir");
    assert_eq!(
        resolve_binary_with(
            None,
            Some(empty_dir.path()),
            &[
                empty_dir.path().to_path_buf(),
                on_path_dir.path().to_path_buf()
            ]
        )
        .expect("PATH candidate"),
        on_path
    );
    assert!(matches!(
        resolve_binary_with(None, Some(empty_dir.path()), &[]),
        Err(HostError::Resolve(_))
    ));
}
