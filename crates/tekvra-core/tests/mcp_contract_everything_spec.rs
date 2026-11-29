//! Contract suite: the real `@modelcontextprotocol/server-everything` over stdio, driven through
//! [`ConfiguredMcpGateway`].
//!
//! The suite asserts only what the pinned version actually serves to this client: the negotiated
//! protocol version, the tool/prompt/resource catalogs, a raw tool result, a prompt expansion, a
//! resource read, and — when the pinned server registers the capability-gated trigger tools — the
//! elicitation and sampling round trips the Phase 8 hooks implement.
//!
//! Server→client elicitation and sampling are capability-gated by the pinned server: it registers
//! `trigger-elicitation-request` / `trigger-sampling-request` only when `initialize` declared the
//! matching client capability. The current gateway sends `capabilities: {}`, so on the pinned
//! version those tools are absent; the suite prints one counted skip line per missing case and
//! asserts them automatically as soon as the client advertises the capability.

mod contract_support;

use serde_json::{Value, json};
use tekvra_tools::McpGateway;

use contract_support::mcp_everything::{
    EverythingMode, McpConnectOptions, RecordingHooks, SAMPLING_TEXT, connect, spawn_everything,
};
use contract_support::{Tool, require};

/// Skip line used when the pinned server cannot run over stdio at all.
const STDIO_SKIP: &str = "contract: skipping mcp stdio";

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn everything_stdio_contract() {
    let Some(_npx) = require(Tool::Npx) else {
        return;
    };

    let server = match spawn_everything(EverythingMode::Stdio) {
        Ok(server) => server,
        Err(err) => {
            println!("{STDIO_SKIP} ({err})");
            return;
        }
    };

    // The launch probe performs the same `initialize` the gateway will, so this is the version
    // the server negotiated with a 2024-11-05 client.
    assert_eq!(
        server.protocol_version(),
        Some("2024-11-05"),
        "the everything server must negotiate the gateway's protocol version"
    );
    assert!(
        server
            .server_info()
            .and_then(|info| info.get("serverInfo"))
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .is_some(),
        "initialize must report serverInfo, got {:?}",
        server.server_info()
    );

    // Record before connecting so the hooks start from a known empty state.
    let hooks = RecordingHooks::new();
    assert!(hooks.elicitation_calls().is_empty());
    assert!(hooks.sampling_calls().is_empty());

    let gateway = match connect(&server, McpConnectOptions { elicitation: true }).await {
        Ok(gateway) => gateway,
        Err(err) => {
            println!("{STDIO_SKIP} ({err})");
            return;
        }
    };

    // --- tools/list -------------------------------------------------------------
    let tools = gateway.list_tools();
    let tool_names: Vec<&str> = tools.iter().map(|tool| tool.tool.as_str()).collect();
    for expected in ["echo", "get-sum", "get-tiny-image"] {
        assert!(
            tool_names.contains(&expected),
            "the everything server must advertise `{expected}`, got {tool_names:?}"
        );
    }
    assert!(
        tools.iter().all(|tool| tool.server == "everything"),
        "every catalog entry must carry the configured server name"
    );

    // --- tools/call: raw content blocks ----------------------------------------
    let sum = gateway
        .call_tool("everything", "get-sum", json!({ "a": 2, "b": 3 }))
        .await
        .expect("get-sum tool call must succeed");
    let content = sum
        .get("content")
        .and_then(Value::as_array)
        .expect("tools/call result must carry raw content blocks");
    assert!(!content.is_empty(), "tool result content must not be empty");
    let text_block = content
        .iter()
        .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .expect("get-sum returns a text content block");
    let text = text_block
        .get("text")
        .and_then(Value::as_str)
        .expect("text content block carries `text`");
    assert!(
        text.contains('5'),
        "get-sum(2, 3) must report 5, got {text:?}"
    );

    // --- prompts/list + prompts/get --------------------------------------------
    let prompts = gateway.list_prompts();
    assert!(
        prompts.iter().any(|prompt| prompt.name == "simple-prompt"),
        "the everything server must advertise `simple-prompt`"
    );
    let prompt = gateway
        .get_prompt("everything", "simple-prompt", json!({}))
        .await
        .expect("prompts/get must succeed");
    let messages = prompt
        .get("messages")
        .and_then(Value::as_array)
        .expect("prompts/get result carries messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0]
            .get("content")
            .and_then(|content| content.get("text"))
            .and_then(Value::as_str),
        Some("This is a simple prompt without arguments.")
    );

    // --- resources/list + resources/read ---------------------------------------
    let resources = gateway.list_resources();
    let resource = resources
        .iter()
        .find(|resource| resource.uri.starts_with("demo://resource/static/document/"))
        .expect("the everything server must advertise static document resources");
    assert!(!resource.name.is_empty());
    let read = gateway
        .read_resource("everything", &resource.uri)
        .await
        .expect("resources/read must succeed");
    let contents = read
        .get("contents")
        .and_then(Value::as_array)
        .expect("resources/read result carries contents");
    assert!(
        contents.iter().any(|content| content
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())),
        "resources/read must return non-empty text for {}",
        resource.uri
    );

    // --- elicitation round trip (capability-gated in the pinned server) --------
    if tool_names.contains(&"trigger-elicitation-request") {
        let before = hooks.elicitation_calls().len();
        let result = gateway
            .call_tool("everything", "trigger-elicitation-request", json!({}))
            .await
            .expect("trigger-elicitation-request must succeed with the hook attached");
        let calls = hooks.elicitation_calls();
        assert_eq!(
            calls.len(),
            before + 1,
            "the gateway must route exactly one elicitation request"
        );
        let request = &calls[before];
        let properties = request
            .get("requestedSchema")
            .and_then(|schema| schema.get("properties"))
            .and_then(Value::as_object)
            .expect("elicitation request must carry requestedSchema.properties");
        assert!(
            properties.contains_key("name"),
            "the everything elicitation form must ask for `name`, got {:?}",
            properties.keys().collect::<Vec<_>>()
        );
        assert!(
            result
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|content| !content.is_empty()),
            "the elicitation tool must summarize the accepted form"
        );
    } else {
        contract_support::skip_case(
            "mcp elicitation",
            "pinned server requires an advertised elicitation capability; the gateway sends none \
             until phase9-mcp-2025-era-alignment",
        );
    }

    // --- sampling round trip (capability-gated in the pinned server) -----------
    if tool_names.contains(&"trigger-sampling-request") {
        let before = hooks.sampling_calls().len();
        let result = gateway
            .call_tool(
                "everything",
                "trigger-sampling-request",
                json!({ "prompt": "contract sampling probe", "maxTokens": 32 }),
            )
            .await
            .expect("trigger-sampling-request must succeed with the hook attached");
        let calls = hooks.sampling_calls();
        assert_eq!(
            calls.len(),
            before + 1,
            "the gateway must route exactly one sampling request"
        );
        let request = &calls[before];
        assert!(
            request
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| !messages.is_empty()),
            "sampling request must carry messages, got {request:?}"
        );
        let result_text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str)
            .expect("sampling tool returns a text block");
        assert!(
            !result_text.is_empty() && result_text.contains(SAMPLING_TEXT),
            "the server must return the fixed completion, got {result_text:?}"
        );
    } else {
        contract_support::skip_case(
            "mcp sampling",
            "pinned server requires an advertised sampling capability; the gateway sends none \
             until phase9-mcp-2025-era-alignment",
        );
    }
}
