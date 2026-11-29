//! Contract suite: the pinned `@modelcontextprotocol/server-everything` serving the Phase 9
//! `2026-07-28` protocol era, over stdio and Streamable HTTP, through [`ConfiguredMcpGateway`].
//!
//! The pinned server serves both eras from one process: its first message picks the era. The
//! launch probe in the harness performs the `initialize` handshake (2025 era), so the server is
//! ready; the gateway under test then opens with `server/discover` and must be detected as a
//! 2026-07-28 connection. Every case therefore asserts the recorded era before asserting any
//! behaviour that only the modern path can produce.
//!
//! Deviations forced by the pinned server (verified against 2.4.0, not assumptions):
//! - `trigger-elicitation-request` and `trigger-sampling-request` are written once for both eras
//!   with a multi-round-trip request: the first call answers `input_required`, the client
//!   fulfills it and re-issues the call. On a 2026-07-28 connection the client ignores inline
//!   server→client requests (design D7), so a completed call is itself the evidence that the
//!   round trip went through MRTR rather than an inline request.
//! - `trigger-list-changed` publishes `notifications/<list>/list_changed`; it does not alter the
//!   server's lists, which are static. "`list_tools` reflects the change" is therefore observed
//!   as: after the notification, the catalog still equals the server's current list (an
//!   independent refresh) and continues to answer calls — a broken listen stream cannot make a
//!   change appear, and a corrupted refresh is caught by the comparison.
//! - `trigger-list-changed` is exercised over Streamable HTTP, where the modern server delivers
//!   the notification only on a `subscriptions/listen` stream the client opened (on stdio the
//!   instance publishes unconditionally, so a missing stream would go unnoticed).

mod contract_support;

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tekvra_tools::McpGateway;
use tekvra_tools::mcp_client::{ConfiguredMcpGateway, NegotiatedProtocolVersion};

use contract_support::mcp_everything::{
    EverythingMode, EverythingServer, McpConnectOptions, RecordingHooks, SAMPLING_TEXT,
    SERVER_EVERYTHING_PACKAGE, SERVER_EVERYTHING_VERSION, SERVER_NAME, connect, server_config,
    spawn_everything,
};
use contract_support::require_on_path;

/// Budget for one modern round trip (a single request, or one MRTR round).
const ROUND_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on the post-notification poll for a refreshed catalog.
const LIST_CHANGE_POLL: Duration = Duration::from_secs(10);
/// Interval between catalog polls.
const LIST_CHANGE_INTERVAL: Duration = Duration::from_millis(250);

/// Tools the pinned server registers for every 2026-07-28 client (capability-gated tools are
/// listed up front in this era because the client's capabilities arrive per request).
const EXPECTED_TOOLS: [&str; 6] = [
    "echo",
    "trigger-elicitation-request",
    "trigger-sampling-request",
    "trigger-long-running-operation",
    "trigger-list-changed",
    "get-structured-content",
];

/// Launches the pinned server in `mode` and connects the gateway with recording hooks.
///
/// Prints exactly one counted `contract: skipping …` line and returns `None` when the suite cannot
/// run (gate off, no Node.js, launch failure, connect failure).
async fn connect_2026_era(
    mode: EverythingMode,
    skip_line: &'static str,
) -> Option<(EverythingServer, ConfiguredMcpGateway)> {
    let _node = require_on_path("node")?;

    let server = match spawn_everything(mode) {
        Ok(server) => server,
        Err(err) => {
            println!("{skip_line} ({err})");
            return None;
        }
    };

    let gateway = match connect(&server, McpConnectOptions { elicitation: true }).await {
        Ok(gateway) => gateway,
        Err(err) => {
            println!("{skip_line} ({err})");
            return None;
        }
    };

    Some((server, gateway))
}

/// The pinned package, named in failure messages so a contract break identifies the exact
/// server build it was measured against.
fn pin() -> String {
    format!("{SERVER_EVERYTHING_PACKAGE}@{SERVER_EVERYTHING_VERSION}")
}

/// Asserts the connect probe selected the 2026-07-28 era (no `initialize` handshake).
fn assert_2026_era(gateway: &ConfiguredMcpGateway) {
    let pin = pin();
    let infos = gateway.server_infos();
    assert_eq!(
        infos.len(),
        1,
        "exactly one server must be connected ({pin})"
    );
    assert_eq!(infos[0].server, SERVER_NAME, "server name ({pin})");
    assert_eq!(
        infos[0].protocol_version,
        NegotiatedProtocolVersion::V2026_07_28.as_str(),
        "the `server/discover` probe must select the 2026-07-28 era against {pin}, got {:?}",
        infos[0].protocol_version
    );
}

/// Tool names in the connected catalog.
fn tool_names(gateway: &ConfiguredMcpGateway) -> Vec<String> {
    gateway
        .list_tools()
        .iter()
        .map(|tool| tool.tool.clone())
        .collect()
}

/// Asserts the catalog carries every tool the modern era advertises.
fn assert_modern_catalog(gateway: &ConfiguredMcpGateway) {
    let pin = pin();
    let names = tool_names(gateway);
    for expected in EXPECTED_TOOLS {
        assert!(
            names.iter().any(|name| name == expected),
            "the 2026-07-28 catalog of {pin} must advertise `{expected}`, got {names:?}"
        );
    }
    assert!(
        names.iter().any(|name| name == "echo"),
        "the catalog of {pin} must contain `echo`, got {names:?}"
    );
}

/// Answers one `trigger-elicitation-request` round trip and asserts it used MRTR.
async fn assert_elicitation_round_trip(gateway: &ConfiguredMcpGateway, hooks: &RecordingHooks) {
    let before = hooks.elicitation_calls().len();
    let elicited = tokio::time::timeout(
        ROUND_TIMEOUT,
        gateway.call_tool(SERVER_NAME, "trigger-elicitation-request", json!({})),
    )
    .await
    .expect(
        "`trigger-elicitation-request` must complete within one round trip; a Modern connection \
         ignores inline server→client requests, so an unanswered inline form is the only way this \
         call can time out",
    )
    .expect("the elicitation round trip must succeed with the hook attached");

    let calls = hooks.elicitation_calls();
    assert_eq!(
        calls.len(),
        before + 1,
        "exactly one elicitation request must reach the hook through MRTR"
    );
    let request = &calls[before];
    assert!(
        request
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| !message.is_empty()),
        "the MRTR elicitation request must carry `message`, got {request:?}"
    );
    let properties = request
        .get("requestedSchema")
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
        .expect("the elicitation request carries a form `requestedSchema`");
    for field in ["name", "check", "email"] {
        assert!(
            properties.contains_key(field),
            "the form must ask for `{field}`, got {:?}",
            properties.keys().collect::<Vec<_>>()
        );
    }

    let summary = elicited["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        summary.contains("provided"),
        "the server must see the accepted form, got {summary:?}"
    );
}

/// Answers one `trigger-sampling-request` round trip and asserts it used MRTR.
async fn assert_sampling_round_trip(gateway: &ConfiguredMcpGateway, hooks: &RecordingHooks) {
    let before = hooks.sampling_calls().len();
    let sampled = tokio::time::timeout(
        ROUND_TIMEOUT,
        gateway.call_tool(
            SERVER_NAME,
            "trigger-sampling-request",
            json!({ "prompt": "contract sampling probe", "maxTokens": 32 }),
        ),
    )
    .await
    .expect(
        "`trigger-sampling-request` must complete within one round trip; on a Modern connection \
         only the MRTR path can answer it",
    )
    .expect("sampling must be answered through the hook under `experimental.mcp_sampling`");

    let calls = hooks.sampling_calls();
    assert_eq!(
        calls.len(),
        before + 1,
        "exactly one sampling request must reach the hook through MRTR"
    );
    assert!(
        calls[before]
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| !messages.is_empty()),
        "the sampling request must carry messages, got {:?}",
        calls[before]
    );

    let summary = sampled["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        summary.contains(SAMPLING_TEXT),
        "the server must see the scripted completion, got {summary:?}"
    );
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn stdio_server_everything_connects_in_the_2026_07_28_era() {
    let Some((server, gateway)) = connect_2026_era(
        EverythingMode::Stdio,
        "contract: skipping mcp 2026-era stdio",
    )
    .await
    else {
        return;
    };

    // The harness connects with `experimental.mcp_sampling` on and the per-server opt-in set;
    // sampling is answered only while both hold.
    assert_eq!(
        server_config(&server)["mcp_servers"][SERVER_NAME]["sampling"],
        json!(true),
        "the harness config must enable per-server sampling"
    );

    assert_2026_era(&gateway);
    assert_modern_catalog(&gateway);

    let hooks = RecordingHooks::new();
    assert_elicitation_round_trip(&gateway, &hooks).await;
    assert_sampling_round_trip(&gateway, &hooks).await;
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn streamable_http_server_everything_connects_in_the_2026_07_28_era() {
    let Some((server, gateway)) = connect_2026_era(
        EverythingMode::StreamableHttp,
        "contract: skipping mcp 2026-era http",
    )
    .await
    else {
        return;
    };

    assert_2026_era(&gateway);
    assert_modern_catalog(&gateway);

    let hooks = RecordingHooks::new();
    assert_elicitation_round_trip(&gateway, &hooks).await;
    assert_sampling_round_trip(&gateway, &hooks).await;

    // The whole call — not just one step — must fit in the configured `call_timeout`.
    let timeout_secs = server_config(&server)["mcp_servers"][SERVER_NAME]["tool_timeout_sec"]
        .as_u64()
        .expect("the harness config carries `tool_timeout_sec`");
    let call_timeout = Duration::from_secs(timeout_secs);

    let started = Instant::now();
    let long = tokio::time::timeout(
        call_timeout,
        gateway.call_tool(
            SERVER_NAME,
            "trigger-long-running-operation",
            json!({ "duration": 1, "steps": 3 }),
        ),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "`trigger-long-running-operation` must return within the {timeout_secs}s call timeout"
        )
    })
    .expect("the long-running operation must succeed over Streamable HTTP");
    assert!(
        started.elapsed() < call_timeout,
        "the long-running operation took {:?}, past the {timeout_secs}s call timeout",
        started.elapsed()
    );
    let text = long["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("Long running operation completed") && text.contains("Steps: 3"),
        "the long-running operation must report completion, got {text:?}"
    );
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn server_everything_list_changes_arrive_through_the_listen_stream() {
    // Streamable HTTP: the modern server publishes a list change only on a
    // `subscriptions/listen` stream the client opened.
    let Some((_server, gateway)) = connect_2026_era(
        EverythingMode::StreamableHttp,
        "contract: skipping mcp 2026-era list changes",
    )
    .await
    else {
        return;
    };

    assert_2026_era(&gateway);
    assert_modern_catalog(&gateway);

    let baseline = tool_names(&gateway);

    let changed = tokio::time::timeout(
        ROUND_TIMEOUT,
        gateway.call_tool(
            SERVER_NAME,
            "trigger-list-changed",
            json!({ "list": "tools" }),
        ),
    )
    .await
    .expect("`trigger-list-changed` must complete while the listen stream is open")
    .expect("`trigger-list-changed` must succeed");
    let changed_text = changed["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        changed_text.contains("notifications/tools/list_changed"),
        "the trigger must publish a tools list change, got {changed_text:?}"
    );

    // The notification only marks the catalog dirty; the next catalog-carrying call re-lists.
    // Compare that catalog against an independent refresh (the server's current list, which the
    // pinned server keeps static) within a bounded poll.
    let server_truth: Vec<String> =
        tokio::time::timeout(ROUND_TIMEOUT, gateway.refresh_server_catalog(SERVER_NAME))
            .await
            .expect("the explicit catalog refresh must complete")
            .expect("the explicit catalog refresh must succeed")
            .iter()
            .map(|tool| tool.tool.clone())
            .collect();

    let deadline = Instant::now() + LIST_CHANGE_POLL;
    let reflected = loop {
        tokio::time::timeout(
            ROUND_TIMEOUT,
            gateway.call_tool(
                SERVER_NAME,
                "echo",
                json!({ "message": "list-change flush" }),
            ),
        )
        .await
        .expect("a call must not wait on the listen stream")
        .expect("the flush call must succeed after a list change");
        let current = tool_names(&gateway);
        if current == server_truth {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "`list_tools` must reflect the server's current list within {LIST_CHANGE_POLL:?}; \
             got {current:?}, server has {server_truth:?}"
        );
        tokio::time::sleep(LIST_CHANGE_INTERVAL).await;
    };
    assert_eq!(
        reflected, server_truth,
        "the refreshed catalog must equal the server's current list"
    );
    assert_eq!(
        reflected, baseline,
        "the pinned server's lists are static, so the refresh keeps the catalog consistent"
    );
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn server_everything_resources_and_prompts_round_trip() {
    let Some((_server, gateway)) = connect_2026_era(
        EverythingMode::Stdio,
        "contract: skipping mcp 2026-era resources and prompts",
    )
    .await
    else {
        return;
    };

    assert_2026_era(&gateway);

    // --- resources: catalog, then a read ---------------------------------------
    let resources = gateway.list_resources();
    assert!(
        resources
            .iter()
            .any(|resource| resource.uri.starts_with("demo://resource/")),
        "`mcp_resources` must list `demo://resource/…`, got {:?}",
        resources
            .iter()
            .map(|resource| resource.uri.as_str())
            .collect::<Vec<_>>()
    );
    let doc_uri = "demo://resource/static/document/architecture.md";
    assert!(
        resources.iter().any(|resource| resource.uri == doc_uri),
        "the catalog must advertise `{doc_uri}`"
    );

    let read = tokio::time::timeout(ROUND_TIMEOUT, gateway.read_resource(SERVER_NAME, doc_uri))
        .await
        .expect("`mcp_read` must complete")
        .expect("`mcp_read` must succeed");
    let contents = read
        .get("contents")
        .and_then(Value::as_array)
        .expect("`resources/read` returns contents");
    assert_eq!(contents.len(), 1, "the document read keeps one content");
    assert!(
        contents[0]
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty()),
        "`mcp_read` must return non-empty text for {doc_uri}"
    );

    // --- prompts: catalog, then an expansion -----------------------------------
    let prompts = gateway.list_prompts();
    assert!(
        prompts.iter().any(|prompt| prompt.name == "simple-prompt"),
        "`mcp_prompts` must list `simple-prompt`, got {:?}",
        prompts
            .iter()
            .map(|prompt| prompt.name.as_str())
            .collect::<Vec<_>>()
    );

    let prompt = tokio::time::timeout(
        ROUND_TIMEOUT,
        gateway.get_prompt(SERVER_NAME, "simple-prompt", json!({})),
    )
    .await
    .expect("`mcp_get_prompt` must complete")
    .expect("`mcp_get_prompt` must succeed");
    let messages = prompt
        .get("messages")
        .and_then(Value::as_array)
        .expect("`prompts/get` returns messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0]["content"]["text"],
        json!("This is a simple prompt without arguments."),
        "`mcp_get_prompt` must expand `simple-prompt` verbatim"
    );
}
