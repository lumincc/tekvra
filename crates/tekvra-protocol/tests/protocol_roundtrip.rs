//! Round-trip serde and Codex v2 policy-mapping contract tests for `tekvra-protocol`.

use std::path::Path;

use tekvra_protocol::codex_v2::{
    CodexApprovalPolicy, CodexApprovalsReviewer, CodexSandboxMode, CodexSandboxPolicy, CodexThread,
    CodexThreadItem, CodexThreadStatus, CodexTurn, CodexTurnStatus, CodexUserInput,
    InitializeParams, InitializeResponse, JsonRpcId, JsonRpcRequest, map_codex_policy,
};
use tekvra_protocol::{
    ApprovalPrompt, ApprovalResolution, ApprovalScope, FileChangeKind, FileDiffEntry,
    GrantLifetime, InputDeliveryMode, PermissionMode, QUEUE_MAX_ITEM_BYTES, QUEUE_MAX_ITEMS,
    QueueChange, QueueEdit, QueuedPrompt, ScopeLadderOption, SessionCommand, SessionEvent,
    TokenUsage, ToolOutput,
};

#[test]
fn internal_session_and_tool_output_roundtrip() {
    let cmd = SessionCommand::SubmitInput {
        prompt: "run cargo test".to_string(),
        delivery: InputDeliveryMode::Guide,
        images: Vec::new(),
    };
    let encoded = serde_json::to_string(&cmd).expect("serialize SessionCommand");
    let decoded: SessionCommand =
        serde_json::from_str(&encoded).expect("deserialize SessionCommand");
    assert_eq!(decoded, cmd);

    // Legacy wire frames without `images` decode cleanly (additive field).
    let legacy: SessionCommand =
        serde_json::from_str(r#"{"command":"submit_input","prompt":"legacy","delivery":"next"}"#)
            .expect("legacy SubmitInput frame");
    assert_eq!(
        legacy,
        SessionCommand::SubmitInput {
            prompt: "legacy".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        }
    );

    let event = SessionEvent::ItemCompleted {
        thread_id: "thr_01".to_string(),
        turn_id: "turn_01".to_string(),
        item_id: "item_01".to_string(),
        text: "Applied patch".to_string(),
        tool_output: Some(ToolOutput::Diff {
            files: vec![FileDiffEntry {
                path: "src/lib.rs".into(),
                moved_from: None,
                change_kind: FileChangeKind::Update,
                unified_diff: "@@ -1 +1 @@\n-old\n+new\n".to_string(),
                old_text: Some("old".to_string()),
                new_text: Some("new".to_string()),
                additions: 1,
                deletions: 1,
            }],
            snapshot_id: Some("snap_abc".to_string()),
        }),
    };
    let json = serde_json::to_value(&event).expect("to_value SessionEvent");
    let roundtrip: SessionEvent = serde_json::from_value(json).expect("from_value SessionEvent");
    assert_eq!(roundtrip, event);

    let usage = TokenUsage {
        input_tokens: 1_000,
        cached_input_tokens: 950,
        output_tokens: 120,
        reasoning_tokens: 40,
        cost_usd: 0.012,
    };
    assert!((usage.cache_hit_ratio() - 0.95).abs() < 1e-9);
}

#[test]
fn compact_undo_and_multimodal_image_roundtrip() {
    let compact = SessionCommand::Compact;
    let encoded = serde_json::to_string(&compact).expect("serialize Compact");
    assert_eq!(encoded, r#"{"command":"compact"}"#);
    let decoded: SessionCommand = serde_json::from_str(&encoded).expect("deserialize Compact");
    assert_eq!(decoded, SessionCommand::Compact);

    let undo = SessionCommand::UndoLastTurn {
        scope: tekvra_protocol::RevertScope::ConversationAndFiles,
    };
    let undo_val = serde_json::to_value(&undo).expect("to_value UndoLastTurn");
    assert_eq!(undo_val["command"], "undo_last_turn");
    let undo_back: SessionCommand =
        serde_json::from_value(undo_val).expect("from_value UndoLastTurn");
    assert_eq!(undo_back, undo);

    let compaction_event = SessionEvent::CompactionCompleted {
        thread_id: "thr_01".to_string(),
        generation: 3,
        before_tokens: 12_500,
        after_tokens: 3_400,
    };
    let ev_val = serde_json::to_value(&compaction_event).expect("to_value CompactionCompleted");
    assert_eq!(ev_val["event"], "compaction_completed");
    let ev_back: SessionEvent =
        serde_json::from_value(ev_val).expect("from_value CompactionCompleted");
    assert_eq!(ev_back, compaction_event);

    let multimodal = SessionCommand::SubmitInput {
        prompt: "What is in this diagram?".to_string(),
        delivery: InputDeliveryMode::Next,
        images: vec![tekvra_protocol::InputImage {
            media_type: "image/png".to_string(),
            data_base64: "aGVsbG8=".to_string(),
            source_path: Some("assets/diagram.png".to_string()),
        }],
    };
    let mm_val = serde_json::to_value(&multimodal).expect("to_value multimodal SubmitInput");
    assert_eq!(mm_val["images"][0]["media_type"], "image/png");
    let mm_back: SessionCommand =
        serde_json::from_value(mm_val).expect("from_value multimodal SubmitInput");
    assert_eq!(mm_back, multimodal);

    // Diff entries omit null `old_text`/`new_text` for wire compactness but round-trip values.
    let diff = FileDiffEntry {
        path: "a.txt".into(),
        moved_from: None,
        change_kind: FileChangeKind::Add,
        unified_diff: String::new(),
        old_text: None,
        new_text: Some("body".to_string()),
        additions: 1,
        deletions: 0,
    };
    let diff_json = serde_json::to_value(&diff).expect("to_value diff");
    assert!(diff_json.get("old_text").is_none());
    assert_eq!(diff_json["new_text"], "body");
    let diff_back: FileDiffEntry = serde_json::from_value(diff_json).expect("from_value diff");
    assert_eq!(diff_back, diff);
}

#[test]
fn scope_ladder_broad_confirmation_rules() {
    let home = Path::new("/home/alice");
    assert!(
        ApprovalScope::CommandPrefix {
            tokens: vec!["cargo".to_string()]
        }
        .requires_broad_confirmation(Some(home))
    );
    assert!(
        !ApprovalScope::CommandPrefix {
            tokens: vec!["cargo".to_string(), "test".to_string()]
        }
        .requires_broad_confirmation(Some(home))
    );
    assert!(
        ApprovalScope::PathPrefix {
            path: "/etc/nginx".into()
        }
        .requires_broad_confirmation(Some(home))
    );
    assert!(
        !ApprovalScope::PathPrefix {
            path: "/home/alice/repo".into()
        }
        .requires_broad_confirmation(Some(home))
    );

    let prompt = ApprovalPrompt {
        approval_id: "ap_1".to_string(),
        item_id: "it_1".to_string(),
        tool_name: "exec_command".to_string(),
        summary: "cargo test -p tekvra-core".to_string(),
        cwd: Some("/home/alice/repo".into()),
        once_only: false,
        ladder: vec![ScopeLadderOption {
            label: "cargo *".to_string(),
            scope: ApprovalScope::CommandPrefix {
                tokens: vec!["cargo".to_string()],
            },
            broad_grant: true,
        }],
    };
    let resolution = ApprovalResolution::Approve {
        scope: Some(prompt.ladder[0].scope.clone()),
        lifetime: GrantLifetime::Project,
        confirmed_broad: true,
    };
    let encoded = serde_json::to_string(&resolution).expect("serialize resolution");
    let decoded: ApprovalResolution =
        serde_json::from_str(&encoded).expect("deserialize resolution");
    assert_eq!(decoded, resolution);
}

#[test]
fn codex_v2_dto_and_sandbox_mapping_roundtrip() {
    let req_raw = r#"{
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "codex-desktop",
                "title": "Codex Desktop",
                "version": "0.172.0"
            }
        }
    }"#;
    let rpc: JsonRpcRequest = serde_json::from_str(req_raw).expect("parse JsonRpcRequest");
    assert_eq!(rpc.id, JsonRpcId::Number(1));
    let init: InitializeParams =
        serde_json::from_value(rpc.params.expect("params")).expect("parse InitializeParams");
    assert_eq!(init.client_info.name, "codex-desktop");

    let init_resp = InitializeResponse {
        codex_home: "/home/alice/.config/tekvra".to_string(),
        platform_family: "unix".to_string(),
        platform_os: "linux".to_string(),
        user_agent: "tekvra/0.1.0".to_string(),
    };
    let resp_val = serde_json::to_value(&init_resp).expect("serialize InitializeResponse");
    assert_eq!(resp_val["codexHome"], "/home/alice/.config/tekvra");

    let thread = CodexThread {
        id: "thr_1".to_string(),
        session_id: "thr_1".to_string(),
        project_id: "proj_1".to_string(),
        cli_version: "0.1.0".to_string(),
        created_at: 1_700_000_000,
        updated_at: 1_700_000_010,
        cwd: "/workspace".to_string(),
        ephemeral: false,
        model_provider: "openai".to_string(),
        preview: "Hello Tekvra".to_string(),
        source: "appServer".to_string(),
        status: CodexThreadStatus::Idle,
        turns: vec![CodexTurn {
            id: "turn_1".to_string(),
            items: vec![CodexThreadItem::UserMessage {
                id: "item_u1".to_string(),
                content: vec![CodexUserInput::Text {
                    text: "Hello Tekvra".to_string(),
                    text_elements: Vec::new(),
                }],
            }],
            status: CodexTurnStatus::Completed,
            error: None,
        }],
        forked_from_id: None,
        name: Some("Bootstrap".to_string()),
    };
    let thread_json = serde_json::to_string(&thread).expect("serialize CodexThread");
    let thread_back: CodexThread =
        serde_json::from_str(&thread_json).expect("deserialize CodexThread");
    assert_eq!(thread_back, thread);

    // Sandbox mapping checks
    let ro = map_codex_policy(
        Some(CodexSandboxMode::ReadOnly),
        None,
        Some(&CodexApprovalPolicy::default()),
        None,
    );
    assert_eq!(ro.mode, PermissionMode::Plan);
    assert!(ro.warning.is_some());

    let yolo = map_codex_policy(
        None,
        Some(&CodexSandboxPolicy::DangerFullAccess),
        Some(&CodexApprovalPolicy::Simple(
            tekvra_protocol::codex_v2::CodexSimpleApprovalPolicy::Never,
        )),
        Some(CodexApprovalsReviewer::User),
    );
    assert_eq!(yolo.mode, PermissionMode::Yolo);
    assert!(yolo.warning.is_none());
}

#[test]
fn queue_edit_variants_and_edit_queue_command_roundtrip() {
    assert_eq!(QUEUE_MAX_ITEMS, 32);
    assert_eq!(QUEUE_MAX_ITEM_BYTES, 16 * 1024);

    let edits: [(QueueEdit, &str); 6] = [
        (
            QueueEdit::Edit {
                id: "q_01".to_string(),
                text: "edited prompt".to_string(),
            },
            "edit",
        ),
        (
            QueueEdit::Move {
                id: "q_02".to_string(),
                position: 0,
            },
            "move",
        ),
        (
            QueueEdit::Remove {
                id: "q_03".to_string(),
            },
            "remove",
        ),
        (
            QueueEdit::SetHeld {
                id: "q_04".to_string(),
                held: true,
            },
            "set_held",
        ),
        (QueueEdit::ReleaseHeld, "release_held"),
        (
            QueueEdit::SendNow {
                id: "q_05".to_string(),
            },
            "send_now",
        ),
    ];
    for (edit, action) in edits {
        let value = serde_json::to_value(&edit).expect("to_value QueueEdit");
        assert_eq!(value["action"], action, "{edit:?}");
        let back: QueueEdit = serde_json::from_value(value).expect("from_value QueueEdit");
        assert_eq!(back, edit);
    }

    let cmd = SessionCommand::EditQueue {
        edit: QueueEdit::SendNow {
            id: "q_05".to_string(),
        },
    };
    let cmd_value = serde_json::to_value(&cmd).expect("to_value EditQueue command");
    assert_eq!(cmd_value["command"], "edit_queue");
    assert_eq!(cmd_value["edit"]["action"], "send_now");
    let cmd_back: SessionCommand =
        serde_json::from_value(cmd_value).expect("from_value EditQueue command");
    assert_eq!(cmd_back, cmd);
}

#[test]
fn queue_updated_snapshot_roundtrips_with_every_change() {
    let items = vec![
        QueuedPrompt {
            id: "q_a".to_string(),
            text: "first prompt".to_string(),
            mode: PermissionMode::Plan,
            held: false,
        },
        QueuedPrompt {
            id: "q_b".to_string(),
            text: "second prompt".to_string(),
            mode: PermissionMode::ReadOnly,
            held: true,
        },
        QueuedPrompt {
            id: "q_c".to_string(),
            text: "third prompt".to_string(),
            mode: PermissionMode::Auto,
            held: false,
        },
    ];
    let event = SessionEvent::QueueUpdated {
        thread_id: "thr_01".to_string(),
        items: items.clone(),
        change: QueueChange::Changed,
    };
    let value = serde_json::to_value(&event).expect("to_value QueueUpdated");
    assert_eq!(value["event"], "queue_updated");
    assert_eq!(value["items"].as_array().map(Vec::len), Some(3));
    assert_eq!(value["items"][0]["mode"], "plan");
    assert_eq!(value["items"][1]["mode"], "read_only");
    assert_eq!(value["items"][1]["held"], true);
    assert_eq!(value["items"][2]["held"], false);
    assert_eq!(value["change"], "changed");
    let back: SessionEvent = serde_json::from_value(value).expect("from_value QueueUpdated");
    assert_eq!(back, event);

    for (change, expected) in [
        (QueueChange::Held, serde_json::json!("held")),
        (
            QueueChange::Sent {
                text: "first prompt".to_string(),
            },
            serde_json::json!({ "sent": { "text": "first prompt" } }),
        ),
    ] {
        let event = SessionEvent::QueueUpdated {
            thread_id: "thr_01".to_string(),
            items: items.clone(),
            change,
        };
        let value = serde_json::to_value(&event).expect("to_value QueueUpdated change");
        assert_eq!(value["change"], expected);
        let back: SessionEvent =
            serde_json::from_value(value).expect("from_value QueueUpdated change");
        assert_eq!(back, event);
    }
}
