//! Contract suite: `@modelcontextprotocol/server-everything` pinned to a release that still
//! answers `server/discover` with `-32601` (`LEGACY_SERVER_EVERYTHING_VERSION`), negotiating the
//! Phase 9 `2025-11-25` protocol era over stdio and Streamable HTTP through
//! [`ConfiguredMcpGateway`].
//!
//! Unlike [`crate`-sibling `mcp_contract_everything_spec`] (which drives a `2024-11-05`
//! handshake), this suite connects with the honest Phase 9 handshake: the gateway offers
//! `2025-11-25` and advertises only the capabilities the host actually serves (elicitation via
//! [`McpClientCapabilities::INTERACTIVE`], sampling via the config flag the harness enables).
//! The pinned server registers its capability-gated trigger tools only then, so elicitation and
//! sampling round trips are asserted directly rather than skipped.
//!
//! Deviations forced by the pinned server (verified against the legacy release, not
//! assumptions):
//! - `echo` declares no `outputSchema` and returns no `structuredContent`; the catalog's
//!   `get-structured-content` is the tool whose `structuredContent` is asserted.
//! - The multi-content resource is `demo://resource/collection/summer-specials` (there is no
//!   `demo://resource/list`); its five small contents exercise the per-content `truncated` cut.
//!   `contents_omitted` needs a read over the 256 KiB total budget, which no catalog resource
//!   reaches, so the omission counter is covered by unit tests, not here.
//! - The pinned server's `notifications/progress` frames carry `progress`/`total` only (no
//!   `message`), so the progress hook is asserted on the counter fields.

mod contract_support;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tekvra_tools::mcp_client::NegotiatedProtocolVersion;
use tekvra_tools::web_and_code::bound_resource_result;
use tekvra_tools::{McpGateway, McpProgressHook, McpServerHooks};

use contract_support::mcp_everything::{
    EverythingMode, LEGACY_SERVER_EVERYTHING_VERSION, McpConnectOptions, RecordingHooks,
    SAMPLING_TEXT, connect, spawn_everything_versioned,
};
use contract_support::{require_on_path, skip_case};

/// One `on_progress` delivery: `(tool, progress, total, message)`.
type ProgressEvent = (String, f64, Option<f64>, Option<String>);

/// Records `McpProgressHook::on_progress` deliveries for the long-running-operation case.
#[derive(Debug, Default, Clone)]
struct ProgressRecorder {
    events: Arc<Mutex<Vec<ProgressEvent>>>,
}

impl ProgressRecorder {
    fn snapshot(&self) -> Vec<ProgressEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl McpProgressHook for ProgressRecorder {
    fn on_progress(
        &self,
        server: &str,
        tool: &str,
        progress: f64,
        total: Option<f64>,
        message: Option<&str>,
    ) {
        let _ = server;
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                tool.to_string(),
                progress,
                total,
                message.map(str::to_string),
            ));
    }
}

/// The full 2025-era case set against one launched everything server.
async fn run_2025_era_contract(mode: EverythingMode, skip_line: &'static str) {
    let Some(_node) = require_on_path("node") else {
        return;
    };

    // Pin a release that still answers `server/discover` with `-32601`, so the gateway takes its
    // 2025-era `initialize` path; the republished 2.x line is dual-era and would negotiate
    // 2026-07-28 instead.
    let server = match spawn_everything_versioned(mode, LEGACY_SERVER_EVERYTHING_VERSION) {
        Ok(server) => server,
        Err(err) => {
            println!("{skip_line} ({err})");
            return;
        }
    };

    // --- (a) the handshake negotiates the 2025-11-25 era -----------------------
    // (The launch probe deliberately handshakes as a `2024-11-05` client; the gateway's own
    // `initialize` — asserted via `server_infos()` below — is what negotiates `2025-11-25`.)

    // The recorder is process-wide (tests may run after a sibling), so snapshot lengths and
    // compare offsets rather than asserting emptiness.
    let hooks = RecordingHooks::new();

    let gateway = match connect(&server, McpConnectOptions { elicitation: true }).await {
        Ok(gateway) => gateway,
        Err(err) => {
            println!("{skip_line} ({err})");
            return;
        }
    };

    let infos = gateway.server_infos();
    assert_eq!(infos.len(), 1, "exactly one server must be connected");
    let info = &infos[0];
    assert_eq!(info.server, "everything");
    assert_eq!(
        info.protocol_version,
        NegotiatedProtocolVersion::LATEST.as_str(),
        "`server_infos()` must report the negotiated version"
    );
    assert!(
        !info.server_name.is_empty(),
        "`server_infos()` must carry the server's `serverInfo.name`"
    );
    // On stdio the launch probe captured the full `initialize` result; cross-check the gateway's
    // handshake against it.
    if let Some(probe_name) = server
        .server_info()
        .and_then(|init| init.get("serverInfo"))
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
    {
        assert_eq!(info.server_name, probe_name);
    }
    let probe_instructions = server
        .server_info()
        .and_then(|init| init.get("instructions"))
        .and_then(Value::as_str);
    if let Some(probe_instructions) = probe_instructions {
        assert_eq!(info.instructions.as_deref(), Some(probe_instructions));
    }
    // Instructions differ per server release, so assert presence and the client's bound rather
    // than a pinned sentence (the launch-probe cross-check above already ties the bytes to the
    // server's own `initialize` result when it was captured).
    assert!(
        info.instructions
            .as_deref()
            .is_some_and(|text| !text.is_empty() && text.chars().count() <= 4096),
        "`server_infos()` must report the server's bounded `instructions`, got {:?}",
        info.instructions
    );

    // The honest handshake must have made the pinned server register the capability-gated
    // trigger tools.
    let tools = gateway.list_tools();
    let tool_names: Vec<&str> = tools.iter().map(|tool| tool.tool.as_str()).collect();
    for expected in [
        "echo",
        "get-structured-content",
        "trigger-elicitation-request",
        "trigger-sampling-request",
        "trigger-long-running-operation",
    ] {
        assert!(
            tool_names.contains(&expected),
            "the honest handshake must register `{expected}`, got {tool_names:?}"
        );
    }
    // `trigger-list-changed` exists only on the dual-era 2.x line; the legacy-only pin for this
    // suite predates it, so scenario (g) skips instead of failing when it is absent.
    let has_list_changed_trigger = tool_names.contains(&"trigger-list-changed");

    // --- (b) structuredContent reaches `call_tool` raw -------------------------
    let echo = gateway
        .call_tool("everything", "echo", json!({ "message": "contract echo" }))
        .await
        .expect("echo must succeed");
    assert_eq!(
        echo["content"][0]["text"],
        json!("Echo: contract echo"),
        "echo returns its text block raw"
    );

    let structured = gateway
        .call_tool(
            "everything",
            "get-structured-content",
            json!({ "location": "New York" }),
        )
        .await
        .expect("get-structured-content must succeed");
    let structured_content = structured
        .get("structuredContent")
        .expect("get-structured-content must return `structuredContent` raw");
    assert!(
        structured_content
            .get("temperature")
            .and_then(Value::as_f64)
            .is_some()
            && structured_content
                .get("conditions")
                .and_then(Value::as_str)
                .is_some()
            && structured_content
                .get("humidity")
                .and_then(Value::as_f64)
                .is_some(),
        "structuredContent must match the declared outputSchema, got {structured_content}"
    );

    // --- (c) bounded resource reads --------------------------------------------
    let resources = gateway.list_resources();
    let collection_uri = "demo://resource/collection/summer-specials";
    if resources
        .iter()
        .any(|resource| resource.uri == collection_uri)
    {
        // The raw gateway read keeps every content untouched (bounding happens on the `mcp_read`
        // surface, so the test applies the same public bound to the real result).
        let raw_collection = gateway
            .read_resource("everything", collection_uri)
            .await
            .expect("reading the collection must succeed");
        let raw_contents = raw_collection
            .get("contents")
            .and_then(Value::as_array)
            .expect("the collection read carries contents");
        assert!(
            raw_contents.len() > 1,
            "the collection read must be multi-content, got {} contents",
            raw_contents.len()
        );
        assert!(
            raw_collection.get("truncated").is_none(),
            "the raw gateway read must be unbounded"
        );

        let mut bounded = raw_collection.clone();
        assert!(
            bound_resource_result(&mut bounded, 40),
            "a tight per-content cap must alter the result"
        );
        assert_eq!(bounded["truncated"], json!(true));
        let bounded_contents = bounded["contents"].as_array().expect("contents kept");
        assert_eq!(
            bounded_contents.len(),
            raw_contents.len(),
            "a per-content cut alone must not omit contents"
        );
        assert!(
            bounded_contents
                .iter()
                .all(|content| content["uri"].is_string()),
            "every bounded content keeps its `uri`"
        );
    } else {
        skip_case(
            "mcp multi-content resource bound",
            "the legacy-only pin has no multi-content collection resource",
        );
    }

    // A single-content text read under the budget keeps its shape untouched.
    let doc_uri = "demo://resource/static/document/architecture.md";
    assert!(
        resources.iter().any(|resource| resource.uri == doc_uri),
        "the catalog must advertise static documents"
    );
    let doc = gateway
        .read_resource("everything", doc_uri)
        .await
        .expect("reading the document must succeed");
    let mut bounded_doc = doc.clone();
    assert!(
        !bound_resource_result(&mut bounded_doc, 64 * 1024),
        "a document under the budget must keep its shape"
    );
    assert_eq!(bounded_doc, doc);
    assert!(doc.get("truncated").is_none());
    assert_eq!(
        doc["contents"].as_array().map(Vec::len),
        Some(1),
        "the single text read keeps its one-content shape"
    );

    // --- (d) progress events for the long-running operation --------------------
    // `connect` attaches no progress hook, so replace the hook set with one that records.
    let progress = ProgressRecorder::default();
    gateway.set_server_hooks(Arc::new(McpServerHooks {
        sampling: Some(Arc::new(hooks.clone())),
        elicitation: Some(Arc::new(hooks.clone())),
        progress: Some(Arc::new(progress.clone())),
    }));

    let long = gateway
        .call_tool(
            "everything",
            "trigger-long-running-operation",
            json!({ "duration": 1, "steps": 3 }),
        )
        .await
        .expect("the long-running operation must succeed");
    let _ = long;
    let events = progress.snapshot();
    assert!(
        !events.is_empty(),
        "the gateway must deliver the server's progress notifications"
    );
    assert!(
        events
            .iter()
            .all(|(tool, _, _, _)| tool == "trigger-long-running-operation"),
        "every event must be correlated to the in-flight call, got {events:?}"
    );
    let last = events.last().expect("non-empty");
    assert_eq!(
        last.1, 3.0,
        "the final progress value must always be delivered"
    );
    assert_eq!(last.2, Some(3.0), "the server reports total = 3 steps");
    skip_case(
        "mcp progress message",
        "the legacy-only pin sends no `message` field on notifications/progress",
    );

    // --- (e) elicitation round trip --------------------------------------------
    let before_elicitations = hooks.elicitation_calls().len();
    let elicited = gateway
        .call_tool("everything", "trigger-elicitation-request", json!({}))
        .await
        .expect("the elicitation request must round-trip through the hook");
    let calls = hooks.elicitation_calls();
    assert_eq!(
        calls.len(),
        before_elicitations + 1,
        "exactly one elicitation request must reach the hook"
    );
    let request = &calls[before_elicitations];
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
    let elicited_text = elicited["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        elicited_text.contains("provided"),
        "the canned accept must round-trip, got {elicited_text:?}"
    );

    // --- (f) sampling: answered when allowed, refused when not -----------------
    let before_samplings = hooks.sampling_calls().len();
    let sampled = gateway
        .call_tool(
            "everything",
            "trigger-sampling-request",
            json!({ "prompt": "contract sampling probe", "maxTokens": 32 }),
        )
        .await
        .expect("sampling must be answered through the hook when allowed");
    let sampling_calls = hooks.sampling_calls();
    assert_eq!(
        sampling_calls.len(),
        before_samplings + 1,
        "exactly one sampling request must reach the hook"
    );
    assert!(
        sampling_calls[before_samplings]
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| !messages.is_empty()),
        "the sampling request must carry messages"
    );
    let sampled_text = sampled["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        sampled_text.contains(SAMPLING_TEXT),
        "the server must see the scripted completion, got {sampled_text:?}"
    );

    // Refused half: detach the sampling hook; the gateway answers `-32603` and the server
    // surfaces the refusal as a tool error. (`connect` always enables sampling, so this is the
    // only harness-reachable refusal path.)
    gateway.set_server_hooks(Arc::new(McpServerHooks {
        sampling: None,
        elicitation: Some(Arc::new(hooks.clone())),
        progress: Some(Arc::new(progress.clone())),
    }));
    let refused = gateway
        .call_tool(
            "everything",
            "trigger-sampling-request",
            json!({ "prompt": "refused probe", "maxTokens": 16 }),
        )
        .await;
    let err = refused.expect_err("sampling must be refused without a hook");
    let refused_message = err.to_string();
    assert!(
        refused_message.contains("sampling"),
        "the refusal must name sampling, got {refused_message}"
    );

    // --- (g) `tools/list_changed` refreshes the catalog with no reply frame -----
    if !has_list_changed_trigger {
        skip_case(
            "mcp tools/list_changed refresh",
            "the legacy-only pin predates the `trigger-list-changed` tool",
        );
        return;
    }
    let before_catalog: Vec<String> = gateway
        .list_tools()
        .iter()
        .map(|t| t.tool.clone())
        .collect();
    let changed = gateway
        .call_tool(
            "everything",
            "trigger-list-changed",
            json!({ "list": "tools" }),
        )
        .await
        .expect("trigger-list-changed must succeed");
    assert!(
        changed.get("content").and_then(Value::as_array).is_some(),
        "the trigger tool returns a normal result"
    );
    // The notification carries no reply frame; the gateway marks its catalog dirty and refreshes
    // it on the next call. The pinned server toggles no tool, so the observable is a completed
    // refresh that keeps the catalog consistent.
    let _flush = gateway
        .call_tool("everything", "echo", json!({ "message": "flush" }))
        .await
        .expect("the flush call must succeed");
    let after: Vec<String> = gateway
        .list_tools()
        .iter()
        .map(|t| t.tool.clone())
        .collect();
    assert_eq!(
        after, before_catalog,
        "the refresh must keep the catalog consistent"
    );
    assert!(!after.is_empty());
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn everything_2025_era_stdio_contract() {
    run_2025_era_contract(
        EverythingMode::Stdio,
        "contract: skipping mcp 2025-era stdio",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn everything_2025_era_http_contract() {
    run_2025_era_contract(
        EverythingMode::StreamableHttp,
        "contract: skipping mcp 2025-era http",
    )
    .await;
}
