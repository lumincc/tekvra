//! Specification tests for bounded tool-call argument repair (design D1/D2).

use serde_json::{Value, json};
use tekvra_providers::driver::{
    CompletionRequest, ProviderMessage, REPAIRED_TOOL_ARGUMENTS_SUMMARY, RepairKind, RepairOutcome,
    build_anthropic_messages_payload, build_anthropic_messages_payload_with_repair,
    build_gemini_payload_with_repair, parse_tool_arguments, repair_tool_arguments,
};
use tekvra_providers::{
    AccountPool, HttpProviderDriver, MessagePart, MessageRole, ModelCapabilities,
};

fn code_request(arguments_json: &str, name: &str) -> CompletionRequest {
    CompletionRequest {
        conversation_id: "conv-repair".to_string(),
        messages: vec![ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::ToolCall {
                call_id: "call_1".to_string(),
                name: name.to_string(),
                arguments_json: arguments_json.to_string(),
            }],
        }],
        tools: Vec::new(),
        reasoning_effort: None,
        output_schema: None,
    }
}

#[test]
fn tool_arguments_fenced_object_with_trailing_comma_repairs_and_notices_once() {
    let raw = "```json\n{\"path\": \"src/lib.rs\",}\n```";
    let parsed = parse_tool_arguments(raw, true, "file_read");

    assert_eq!(parsed.value, json!({ "path": "src/lib.rs" }));
    let notice = parsed.notice.expect("fenced payload is repaired once");
    assert_eq!(notice.summary, REPAIRED_TOOL_ARGUMENTS_SUMMARY);
    assert_eq!(notice.details, "file_read, removed trailing commas");
}

#[test]
fn tool_arguments_trailing_comma_repairs() {
    let outcome = repair_tool_arguments("{\"path\": \"src/lib.rs\",}");
    match outcome {
        RepairOutcome::Repaired { value, kind } => {
            assert_eq!(value, json!({ "path": "src/lib.rs" }));
            assert_eq!(kind, RepairKind::TrailingCommas);
        }
        other => panic!("expected a trailing-comma repair, got {other:?}"),
    }

    let parsed = parse_tool_arguments("{\"paths\": [\"a\", \"b\",],}", true, "file_read");
    assert_eq!(parsed.value, json!({ "paths": ["a", "b"] }));
    assert_eq!(
        parsed.notice.expect("notice").details,
        "file_read, removed trailing commas"
    );
}

#[test]
fn tool_arguments_single_quoted_keys_and_values_repair() {
    let raw = "{'path': 'src/lib.rs', 'offset': 3}";
    let parsed = parse_tool_arguments(raw, true, "file_read");

    assert_eq!(parsed.value, json!({ "path": "src/lib.rs", "offset": 3 }));
    assert_eq!(
        parsed.notice.expect("notice").details,
        "file_read, converted single-quoted strings"
    );
}

#[test]
fn tool_arguments_truncated_object_is_closed() {
    let raw = "{\"path\": \"src/lib.rs\", \"old_string\": \"fn a(";
    let parsed = parse_tool_arguments(raw, true, "file_edit");

    assert_eq!(
        parsed.value,
        json!({ "path": "src/lib.rs", "old_string": "fn a(" })
    );
    assert_eq!(
        parsed.notice.expect("notice").details,
        "file_edit, closed unbalanced brackets/quotes"
    );

    // Nested open brackets close in reverse order.
    let nested = parse_tool_arguments("{\"items\": [1, {\"k\": [2", true, "custom");
    assert_eq!(nested.value, json!({ "items": [1, { "k": [2] }] }));
}

#[test]
fn tool_arguments_garbage_keeps_empty_object_without_notice() {
    for raw in [
        "{\"path\": arbitrary non-JSON text",
        "not json at all",
        "{'nested': 'it's broken'}",
        "",
    ] {
        let parsed = parse_tool_arguments(raw, true, "file_read");
        assert_eq!(parsed.value, json!({}), "garbage stays empty for {raw:?}");
        assert!(parsed.notice.is_none(), "no repair claimed for {raw:?}");
    }
}

#[test]
fn tool_arguments_valid_code_call_source_is_byte_identical() {
    let raw = "{\"source\":\"print('single')\\nprint(\\\"double\\\")\",\"language\":\"python\"}";
    let parsed = parse_tool_arguments(raw, true, "code");

    assert!(parsed.notice.is_none(), "valid payload is never 'repaired'");
    assert_eq!(parsed.value, serde_json::from_str::<Value>(raw).unwrap());
    assert_eq!(
        parsed.value.get("source").and_then(Value::as_str),
        Some("print('single')\nprint(\"double\")")
    );
}

#[test]
fn tool_arguments_switch_off_disables_all_four_repairs() {
    let cases = [
        "```json\n{\"path\": \"src/lib.rs\"}\n```",
        "{\"path\": \"src/lib.rs\",}",
        "{'path': 'src/lib.rs'}",
        "{\"path\": \"src/lib.rs",
    ];
    for raw in cases {
        let parsed = parse_tool_arguments(raw, false, "file_read");
        assert_eq!(parsed.value, json!({}), "switch off keeps {{}} for {raw:?}");
        assert!(parsed.notice.is_none(), "switch off emits no notice");
    }

    // Strictly valid payloads still pass through with the switch off.
    let parsed = parse_tool_arguments("{\"path\": \"src/lib.rs\"}", false, "file_read");
    assert_eq!(parsed.value, json!({ "path": "src/lib.rs" }));
    assert!(parsed.notice.is_none());
}

#[test]
fn tool_arguments_payload_builders_use_repaired_object() {
    let malformed = "```json\n{'path': 'src/lib.rs',}\n```";

    let anthropic_model = ModelCapabilities::resolve("anthropic", "claude-sonnet-4-5", None);
    let repaired = build_anthropic_messages_payload_with_repair(
        &anthropic_model,
        &code_request(malformed, "file_read"),
        true,
    );
    assert_eq!(
        repaired["messages"][0]["content"][0]["input"],
        json!({ "path": "src/lib.rs" })
    );

    let unrepaired = build_anthropic_messages_payload_with_repair(
        &anthropic_model,
        &code_request(malformed, "file_read"),
        false,
    );
    assert_eq!(unrepaired["messages"][0]["content"][0]["input"], json!({}));

    let gemini_repaired =
        build_gemini_payload_with_repair(&code_request(malformed, "file_read"), true);
    assert_eq!(
        gemini_repaired["contents"][0]["parts"][0]["functionCall"]["args"],
        json!({ "path": "src/lib.rs" })
    );

    let gemini_unrepaired =
        build_gemini_payload_with_repair(&code_request(malformed, "file_read"), false);
    assert_eq!(
        gemini_unrepaired["contents"][0]["parts"][0]["functionCall"]["args"],
        json!({})
    );
}

#[test]
fn tool_arguments_driver_defaults_to_repair_and_builder_can_disable_it() {
    let driver = HttpProviderDriver::new(AccountPool::default());
    assert!(driver.tool_json_repair(), "driver repairs by default");
    let off = HttpProviderDriver::new(AccountPool::default()).with_tool_json_repair(false);
    assert!(
        !off.tool_json_repair(),
        "construction switch disables repair"
    );

    // The plain payload builder keeps the repair-enabled default.
    let model = ModelCapabilities::resolve("anthropic", "claude-sonnet-4-5", None);
    let body = build_anthropic_messages_payload(
        &model,
        &code_request("```json\n{\"path\": \"src/lib.rs\"}\n```", "file_read"),
    );
    assert_eq!(
        body["messages"][0]["content"][0]["input"],
        json!({ "path": "src/lib.rs" })
    );
}
