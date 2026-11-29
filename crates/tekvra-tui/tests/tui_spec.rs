//! `ratatui::backend::TestBackend` UI specification tests for `tekvra-tui` (Task 6.1):
//! - Zero MPL-2.0 syntax assets
//! - Raw vs Filtered terminal `ToolOutput` toggling
//! - Scope-ladder selection & secondary broad-grant confirmation
//! - `/tasks` (`Ctrl-X`) subagent switcher & live steering
//! - Plugin keymaps (`tekvra.keymap.set`): chord dispatch without touching the composer draft

use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tekvra_core::{FrameSnapshot, SubagentEntry};
use tekvra_protocol::tools::{TodoItem, TodoStatus};
use tekvra_protocol::{
    ApprovalPrompt, ApprovalResolution, ApprovalScope, GrantLifetime, InputDeliveryMode,
    KeymapSpec, PermissionMode, QUEUE_MAX_ITEMS, QueueChange, QueueEdit, QueuedPrompt,
    ScopeLadderOption, SessionCommand, SessionEvent, TokenUsage, ToolOutput,
};
use tekvra_storage::RolloutRecord;
use tekvra_tui::app::todo_status_segment;
use tekvra_tui::{
    ActiveOverlay, BUILTIN_SLASH_COMMANDS, CodeHighlighter, MarkdownCommandSpec, PermissionsReport,
    SearchOverlayState, ToolCardState, TranscriptEntry, TuiApp, TuiCommand, TuiRuntimeHooks,
    build_completion_popup, render_tool_card,
};

fn render_screen_text(app: &TuiApp, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal.draw(|f| app.render(f)).expect("draw");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn permissive_syntax_highlighter_and_raw_filtered_terminal_toggle() {
    // 1. Ensure MPL-2.0 Rhai syntax asset is NOT bundled
    assert!(
        !CodeHighlighter::global().contains_excluded_syntax(),
        "MPL-2.0 Rhai syntax must not be bundled in tekvra-tui"
    );

    let mut app = TuiApp::new("thr_ui_01", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.apply_session_event(SessionEvent::ItemCompleted {
        thread_id: "thr_ui_01".to_string(),
        turn_id: "turn_1".to_string(),
        item_id: "call_pty_1".to_string(),
        text: "filtered".to_string(),
        tool_output: Some(ToolOutput::Terminal {
            command: "cargo test".to_string(),
            session_id: None,
            exit_code: Some(101),
            filtered_output: "FAILED auth::login [filtered: 320 -> 2 lines]".to_string(),
            raw_output: "RAW_COMPILER_NOISE_LINE_42\nFAILED auth::login".to_string(),
            output_id: Some("out_01".to_string()),
            was_filtered: true,
        }),
    });

    // Initially renders FILTERED view
    let initial_screen = render_screen_text(&app, 110, 28);
    assert!(initial_screen.contains("VIEW: FILTERED"));
    assert!(initial_screen.contains("FAILED auth::login"));
    assert!(!initial_screen.contains("RAW_COMPILER_NOISE_LINE_42"));

    // Press `r` to toggle to RAW view!
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    let raw_screen = render_screen_text(&app, 110, 28);
    assert!(raw_screen.contains("VIEW: RAW"));
    assert!(raw_screen.contains("RAW_COMPILER_NOISE_LINE_42"));
}

#[test]
fn scope_ladder_modal_enforces_broad_grant_confirmation_and_tasks_switcher_steers_subagent() {
    let mut app = TuiApp::new("thr_ui_02", "openai/gpt-5.4-codex", PermissionMode::Build);

    // 1. Emit `ApprovalRequested` with narrow exact rung [0] and broad single-binary rung [1]
    app.apply_session_event(SessionEvent::ApprovalRequested {
        thread_id: "thr_ui_02".to_string(),
        turn_id: "turn_1".to_string(),
        prompt: ApprovalPrompt {
            approval_id: "appr_99".to_string(),
            item_id: "call_99".to_string(),
            tool_name: "exec_command".to_string(),
            summary: "cargo test --workspace".to_string(),
            cwd: None,
            once_only: false,
            ladder: vec![
                ScopeLadderOption {
                    label: "Exact: `cargo test --workspace`".to_string(),
                    scope: ApprovalScope::ExactCommand {
                        command: "cargo test --workspace".to_string(),
                    },
                    broad_grant: false,
                },
                ScopeLadderOption {
                    label: "All `cargo *` commands".to_string(),
                    scope: ApprovalScope::CommandPrefix {
                        tokens: vec!["cargo".to_string()],
                    },
                    broad_grant: true,
                },
            ],
        },
    });

    // Move Down to broad `cargo *` rung, press Tab twice (`Once` -> `Conversation` -> `Project`)
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

    // First `Enter` on persistent broad grant MUST NOT immediately approve — it must show secondary confirmation!
    let first_enter = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(first_enter, TuiCommand::Noop);
    let confirm_screen = render_screen_text(&app, 110, 28);
    assert!(confirm_screen.contains("CONFIRM BROAD GRANT"));

    // Second `Enter` confirms `confirmed_broad = true` and emits `ResolveApproval`!
    let second_enter = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        second_enter,
        TuiCommand::Session(SessionCommand::ResolveApproval {
            approval_id: "appr_99".to_string(),
            resolution: ApprovalResolution::Approve {
                scope: Some(ApprovalScope::CommandPrefix {
                    tokens: vec!["cargo".to_string()],
                }),
                lifetime: GrantLifetime::Project,
                confirmed_broad: true,
            },
        })
    );

    // 2. Open `/tasks` (`Ctrl-X`), switch to subagent `task_abc`, and send live `Replace` steering!
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        TuiCommand::OpenTasksOverlay
    );
    app.open_tasks_overlay(vec![SubagentEntry {
        task_id: "task_abc".to_string(),
        parent_session_id: "thr_ui_02".to_string(),
        role: "fast".to_string(),
        model: "openai/gpt-5.4-mini".to_string(),
        background: true,
        status: "running".to_string(),
        summary: "Auditing auth module".to_string(),
        depth: 1,
        worktree_path: None,
        worktree_branch: Some("tekvra/task_abc".to_string()),
        base_commit: None,
        diff_summary: None,
    }]);
    app.apply_session_event(SessionEvent::ItemCompleted {
        thread_id: "task_abc".to_string(),
        turn_id: "sub_turn_1".to_string(),
        item_id: "sub_msg_1".to_string(),
        text: "SUBAGENT_LIVE_TRANSCRIPT_LINE".to_string(),
        tool_output: None,
    });
    // Also seed the assistant message start before completion or verify subagent transcript entry:
    app.apply_session_event(SessionEvent::SteeringInjected {
        thread_id: "task_abc".to_string(),
        turn_id: "sub_turn_1".to_string(),
        reason: "note".to_string(),
        message: "SUBAGENT_BANNER_MARKER".to_string(),
    });

    // Highlight `task_abc` (Down), toggle delivery to `Replace` (Tab), type `"focus on jwt"`, press Enter!
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    for ch in "focus on jwt".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let steer_cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        steer_cmd,
        TuiCommand::SteerSubagent {
            task_id: "task_abc".to_string(),
            prompt: "focus on jwt".to_string(),
            delivery: InputDeliveryMode::Replace,
        }
    );

    // Now the TUI is viewing `task_abc`'s transcript!
    assert_eq!(app.viewing_subagent.as_deref(), Some("task_abc"));
    let sub_screen = render_screen_text(&app, 110, 28);
    assert!(sub_screen.contains("Subagent Transcript (task_abc)"));
    assert!(sub_screen.contains("SUBAGENT_BANNER_MARKER"));
}

#[test]
fn utf8_cjk_composer_cursor_editing_and_slash_commands_with_plugin_dispatch() {
    use tekvra_core::ReviewTarget;

    let mut app = TuiApp::new("thr_ui_03", "openai/gpt-5.4-codex", PermissionMode::Build);

    // 1. UTF-8 multi-byte CJK cursor movement, insertion, Delete, Backspace, and Ctrl-J newline
    for ch in "你好世界".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE));
    assert_eq!(app.input_buffer, "你好A世界");

    app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
    assert_eq!(app.input_buffer, "你好A界");

    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(app.input_buffer, "你好界");

    app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
    assert_eq!(app.input_buffer, "你\n好界");

    // Clear composer via End + Backspaces
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;

    // 2. `/model` and `/mode` slash commands update status bar and emit SessionCommand
    for ch in "/model anthropic/claude-sonnet-4-5".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::SwitchModel {
            model: "anthropic/claude-sonnet-4-5".to_string(),
        })
    );
    assert_eq!(app.active_model, "anthropic/claude-sonnet-4-5");

    for ch in "/mode plan".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::SetMode {
            mode: PermissionMode::Plan,
        })
    );
    assert_eq!(app.mode, PermissionMode::Plan);

    // 3. `/mcp` and `/review base main`
    for ch in "/mcp".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::ShowMcpStatus
    );
    app.apply_mcp_status("Connected MCP servers: stdio_srv (upper)");

    for ch in "/review base main".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::RunReview {
            target: ReviewTarget::BaseBranch {
                branch: "main".to_string(),
            },
        }
    );

    // 4. Custom Luau slash command `/hello tekvra`
    for ch in "/hello tekvra".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::InvokePluginCommand {
            name: "hello".to_string(),
            args: "tekvra".to_string(),
        }
    );
    app.apply_plugin_command_result("hello", Ok(Some("GREETINGS_FROM_LUAU:tekvra".to_string())));

    let screen = render_screen_text(&app, 120, 30);
    assert!(screen.contains("anthropic/claude-sonnet-4-5"));
    assert!(screen.contains("mode=Plan"));
    assert!(screen.contains("Connected MCP servers: stdio_srv"));
    assert!(screen.contains("GREETINGS_FROM_LUAU:tekvra"));

    // 5. `/mcp` renders the sign-in hint line of `format_mcp_status` unmodified, and a narrow
    //    terminal wraps it without losing a character.
    let hint = "docs: sign-in required — run `tekvra mcp login docs`";
    app.apply_mcp_status(format!(
        "Connected MCP tools (2): stdio_srv/upper, stdio_srv/lower\n\n{hint}"
    ));
    let wide = render_screen_text(&app, 120, 30);
    assert!(wide.contains(hint), "{wide}");
    let rows: Vec<String> = render_screen_text(&app, 50, 30)
        .lines()
        .map(|row| row.trim_matches(|c: char| c == '│' || c == ' ').to_string())
        .collect();
    let start = rows
        .iter()
        .position(|row| row.contains("docs: sign-in required"))
        .expect("hint start row");
    let mut rejoined = rows[start].split("] ").last().unwrap().to_string();
    for row in &rows[start + 1..] {
        assert!(rejoined.len() < hint.len(), "hint did not wrap: {rejoined}");
        rejoined.push(' ');
        rejoined.push_str(row);
        if rejoined.contains("login docs`") {
            break;
        }
    }
    assert_eq!(rejoined, hint, "{}", rows[start..].join("\n"));
}

#[test]
fn fuzzy_slash_and_at_file_completion_excludes_secrets_and_sessions_picker_resumes_or_forks() {
    use std::path::PathBuf;
    use tekvra_storage::SessionSummary;

    let mut app = TuiApp::new("thr_main_01", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_workspace_files(vec![
        ".git/config".to_string(),
        ".env".to_string(),
        ".env.production".to_string(),
        "secrets/prod.pem".to_string(),
        "crates/tekvra-core/src/session.rs".to_string(),
        "crates/tekvra-tui/src/app.rs".to_string(),
        "README.md".to_string(),
    ]);
    app.set_extra_slash_commands(vec![(
        "deploy".to_string(),
        "Run Luau deploy helper".to_string(),
    )]);

    // Verify secret & `.git` paths were scrubbed from `workspace_files`
    assert_eq!(
        app.workspace_files,
        vec![
            "README.md".to_string(),
            "crates/tekvra-core/src/session.rs".to_string(),
            "crates/tekvra-tui/src/app.rs".to_string(),
        ]
    );

    // 1. Slash command fuzzy completion (`/dep` -> Tab completes `/deploy `)
    for ch in "/dep".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(app.completion.is_some());
    let popup_screen = render_screen_text(&app, 120, 30);
    assert!(popup_screen.contains("/deploy"));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input_buffer, "/deploy ");
    assert!(app.completion.is_none());

    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();

    // 2. `@file` fuzzy completion mid-sentence (`Inspect @core/session` -> Enter inserts `@crates/tekvra-core/src/session.rs `)
    for ch in "Inspect @core/session".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(
        app.completion.is_some(),
        "expected @file popup for `@core/session`"
    );
    let file_popup_screen = render_screen_text(&app, 120, 30);
    assert!(file_popup_screen.contains("@crates/tekvra-core/src/session.rs"));
    assert!(!file_popup_screen.contains(".env"));
    assert!(!file_popup_screen.contains("prod.pem"));

    // Pressing Enter while `@file` popup is active inserts the path without prematurely submitting!
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert_eq!(
        app.input_buffer,
        "Inspect @crates/tekvra-core/src/session.rs "
    );

    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();

    // 3. `/sessions` opens interactive session picker and supports Resume & Fork (`Tab`/`f`)
    for ch in "/sessions".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::OpenSessionsOverlay
    );

    app.open_sessions_overlay(vec![
        SessionSummary {
            id: "thr_recent_1".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: PathBuf::from("/repo"),
            project_id: "p1".to_string(),
            model: "openai/gpt-5.4-codex".to_string(),
            title: Some("Refactor MCP client".to_string()),
            preview: "Refactor MCP".to_string(),
            archived: false,
            created_at: 100,
            updated_at: 200,
        },
        SessionSummary {
            id: "thr_older_2".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: PathBuf::from("/repo"),
            project_id: "p1".to_string(),
            model: "anthropic/claude-sonnet-4-5".to_string(),
            title: None,
            preview: "Audit OAuth PKCE".to_string(),
            archived: false,
            created_at: 50,
            updated_at: 120,
        },
    ]);

    let sessions_screen = render_screen_text(&app, 120, 30);
    assert!(sessions_screen.contains("Refactor MCP client"));
    assert!(sessions_screen.contains("Audit OAuth PKCE"));

    // Navigate Down to `thr_older_2`, toggle Fork mode (`Tab`), and press Enter!
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::SwitchSession {
            session_id: "thr_older_2".to_string(),
            fork: true,
            fork_turn: None,
        }
    );
}

#[test]
fn fork_command_parses_optional_turn_and_renders_usage_for_malformed_input() {
    let mut app = TuiApp::new("thr_ui_fork", "openai/gpt-5.4-codex", PermissionMode::Build);

    // `/fork <id> <turn>` carries the raw turn selector through to the host callback.
    assert_eq!(
        submit_text(&mut app, "/fork thr_a 2", KeyModifiers::NONE),
        TuiCommand::SwitchSession {
            session_id: "thr_a".to_string(),
            fork: true,
            fork_turn: Some("2".to_string()),
        }
    );

    // Bare `/fork <id>` copies the whole session.
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    assert_eq!(
        submit_text(&mut app, "/fork thr_a", KeyModifiers::NONE),
        TuiCommand::SwitchSession {
            session_id: "thr_a".to_string(),
            fork: true,
            fork_turn: None,
        }
    );

    // Zero or more than two arguments print usage and dispatch nothing.
    for command in ["/fork", "/fork a b c"] {
        app.input_buffer.clear();
        app.cursor_byte_pos = 0;
        assert_eq!(
            submit_text(&mut app, command, KeyModifiers::NONE),
            TuiCommand::Noop
        );
        assert!(
            last_banner(&app)
                .expect("usage banner")
                .contains("/fork <id> [turn]"),
            "usage banner for `{command}`: {:?}",
            last_banner(&app)
        );
    }

    // `/help` advertises the optional turn argument.
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    assert_eq!(
        submit_text(&mut app, "/help", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    assert!(
        last_banner(&app)
            .expect("help banner")
            .contains("/fork <id> [turn]"),
        "help banner: {:?}",
        last_banner(&app)
    );
}

#[test]
fn undo_compact_and_skill_commands_route_to_session_runner() {
    let mut app = TuiApp::new("thr_ui_10", "openai/gpt-5.4-codex", PermissionMode::Build);

    for ch in "/undo".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::UndoLastTurn {
            scope: tekvra_protocol::RevertScope::ConversationAndFiles,
        })
    );

    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/compact".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::Compact)
    );

    // `/skill <name> [prompt]` is passed through verbatim to the session runner
    // (which expands SKILL.md instructions against the developer-prefix-invariant frame).
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/skill review-api Audit the HTTP handlers".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let submitted = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match submitted {
        TuiCommand::Session(SessionCommand::SubmitInput {
            prompt,
            delivery,
            images,
        }) => {
            assert_eq!(prompt, "/skill review-api Audit the HTTP handlers");
            assert_eq!(delivery, InputDeliveryMode::Next);
            assert!(images.is_empty());
        }
        other => panic!("expected SubmitInput passthrough, got {other:?}"),
    }

    // Unknown `/trust <bogus>` reports usage without dispatching.
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/trust bogus".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    // `/trust status` dispatches the trust hook command.
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/trust status".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::RunTrust {
            action: tekvra_tui::TrustUiCommand::Status,
        }
    );
}

#[test]
fn skill_name_completion_fuzzy_filters_discovered_skills() {
    let mut app = TuiApp::new("thr_ui_11", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_discovered_skills(vec![
        ("review-api".to_string(), "API review checklist".to_string()),
        ("refactor".to_string(), "Refactor helpers".to_string()),
    ]);

    for ch in "/skill rev".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(app.completion.is_some(), "expected /skill argument popup");
    let screen = render_screen_text(&app, 120, 30);
    assert!(screen.contains("review-api"));
    assert!(
        !screen.contains("refactor"),
        "non-matching skill must be filtered out"
    );

    // Enter accepts the highlighted skill into the composer without submitting.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert_eq!(app.input_buffer, "/skill review-api");
}

#[test]
fn reload_skills_dispatches_reload_and_emits_refresh_command_with_or_without_hook() {
    let mut app = TuiApp::new(
        "thr_ui_reload_skills_01",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );

    // `/reload` is still dispatched as the plugin-reload command.
    assert_eq!(
        submit_text(&mut app, "/reload", KeyModifiers::NONE),
        TuiCommand::ReloadPlugins
    );

    // Skills refresh whether or not a plugin hook exists; without one no banner is pushed.
    let mut hooks = TuiRuntimeHooks::default();
    assert_eq!(
        hooks.reload_plugins(&mut app),
        SessionCommand::RefreshSkills
    );
    assert_eq!(last_banner(&app), None);

    // With a hook the plugin report is pushed first and the refresh still follows.
    let mut hooks = TuiRuntimeHooks {
        on_reload_plugins: Some(Box::new(|| {
            Ok("Reloaded 1 plugin(s) (vm_active=true)".to_string())
        })),
        ..TuiRuntimeHooks::default()
    };
    assert_eq!(
        hooks.reload_plugins(&mut app),
        SessionCommand::RefreshSkills
    );
    assert_eq!(
        last_banner(&app),
        Some("Reloaded 1 plugin(s) (vm_active=true)")
    );
}

#[test]
fn reload_skills_event_refreshes_completion_and_banners_the_diff() {
    let thread = "thr_ui_reload_skills_02";
    let mut app = TuiApp::new(thread, "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_discovered_skills(vec![
        ("alpha".to_string(), "Alpha".to_string()),
        ("beta".to_string(), "Beta".to_string()),
    ]);

    // A changed roster: the banner names the added and removed skills.
    app.apply_session_event(SessionEvent::SkillRosterUpdated {
        thread_id: thread.to_string(),
        skills: vec![
            ("alpha".to_string(), "Alpha".to_string()),
            ("gamma".to_string(), "Gamma".to_string()),
        ],
        added: vec!["gamma".to_string()],
        removed: vec!["beta".to_string()],
        withheld: 0,
    });
    assert_eq!(
        last_banner(&app),
        Some("Reloaded skills: 2 available (added: gamma; removed: beta)")
    );
    assert_eq!(app.skills.len(), 2);

    // `/skill gam` now completes the newly added skill.
    type_text(&mut app, "/skill gam");
    assert!(app.completion.is_some(), "expected /skill argument popup");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert_eq!(app.input_buffer, "/skill gamma");

    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();

    // An unchanged roster with withheld project skills.
    app.apply_session_event(SessionEvent::SkillRosterUpdated {
        thread_id: thread.to_string(),
        skills: vec![
            ("alpha".to_string(), "Alpha".to_string()),
            ("gamma".to_string(), "Gamma".to_string()),
        ],
        added: Vec::new(),
        removed: Vec::new(),
        withheld: 2,
    });
    assert_eq!(
        last_banner(&app),
        Some(
            "Skills unchanged (2 available); 2 project skill(s) withheld until the folder is trusted"
        )
    );
}

#[test]
fn reload_skills_help_text_mentions_rediscovering_skills() {
    let reload = BUILTIN_SLASH_COMMANDS
        .iter()
        .find(|(name, _, _)| *name == "reload")
        .expect("reload help entry");
    assert!(
        reload.2.contains("rediscover skills"),
        "help text must mention skills: {}",
        reload.2
    );
}

#[test]
fn bare_model_command_opens_fuzzy_picker_modal() {
    let mut app = TuiApp::new("thr_ui_12", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_model_catalog(
        vec![
            ("openai/gpt-4o".to_string(), "OpenAI GPT-4o".to_string()),
            (
                "anthropic/claude-sonnet-4-5".to_string(),
                "Anthropic Claude".to_string(),
            ),
        ],
        128_000,
    );

    for ch in "/model".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    let screen = render_screen_text(&app, 120, 30);
    assert!(screen.contains("Model Picker"));
    assert!(screen.contains("openai/gpt-4o"));
    assert!(screen.contains("anthropic/claude-sonnet-4-5"));

    // Fuzzy filter narrows the list; Enter dispatches SwitchModel and closes the modal.
    for ch in "claude".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let filtered = render_screen_text(&app, 120, 30);
    assert!(
        !filtered.contains("openai/gpt-4o"),
        "filter must hide non-matching models"
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::SwitchModel {
            model: "anthropic/claude-sonnet-4-5".to_string(),
        })
    );
    assert_eq!(app.active_model, "anthropic/claude-sonnet-4-5");

    // With no catalog, bare `/model` stays a banner instead of a modal.
    let mut bare = TuiApp::new("thr_ui_12b", "openai/gpt-5.4-codex", PermissionMode::Build);
    for ch in "/model".chars() {
        bare.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        bare.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert!(matches!(bare.overlay, tekvra_tui::ActiveOverlay::None));
}

#[test]
fn copy_command_extracts_latest_reply_and_code_block() {
    use tekvra_tui::TranscriptEntry;
    let mut app = TuiApp::new("thr_ui_13", "openai/gpt-5.4-codex", PermissionMode::Build);

    // No assistant output yet -> error banner, no dispatch.
    for ch in "/copy".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );

    app.main_transcript.push(TranscriptEntry::AssistantMessage {
        item_id: "item_1".to_string(),
        reasoning: String::new(),
        markdown: "Here is the patch:\n```rust\nSELECTED_CODE_BODY\n```".to_string(),
    });

    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/copy code".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let copied = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match copied {
        TuiCommand::CopyToClipboard { text, label } => {
            assert_eq!(text, "SELECTED_CODE_BODY");
            assert_eq!(label, "code block");
        }
        other => panic!("expected CopyToClipboard, got {other:?}"),
    }

    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/copy".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    match app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        TuiCommand::CopyToClipboard { text, label } => {
            assert!(text.contains("Here is the patch:"));
            assert_eq!(label, "reply");
        }
        other => panic!("expected full-reply CopyToClipboard, got {other:?}"),
    }

    // `/copy code` without any fence reports a soft error.
    app.main_transcript.push(TranscriptEntry::AssistantMessage {
        item_id: "item_2".to_string(),
        reasoning: String::new(),
        markdown: "plain prose only".to_string(),
    });
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.refresh_completions();
    for ch in "/copy code".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
}

#[test]
fn mouse_wheel_scrolls_transcript_without_touching_composer() {
    let mut app = TuiApp::new("thr_ui_14", "openai/gpt-5.4-codex", PermissionMode::Build);
    for ch in "hello world".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.scroll_offset = 10;

    let down = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollDown,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(app.handle_mouse(down), TuiCommand::Noop);
    assert_eq!(app.scroll_offset, 13);
    assert_eq!(app.input_buffer, "hello world");

    let up = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollUp,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(up);
    app.handle_mouse(up);
    assert_eq!(app.scroll_offset, 7);
    assert_eq!(app.cursor_byte_pos, "hello world".len());
}

#[test]
fn compaction_banner_and_status_bar_render_telemetry() {
    let mut app = TuiApp::new("thr_ui_15", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_model_catalog(Vec::new(), 128_000);
    app.apply_session_event(SessionEvent::CompactionCompleted {
        thread_id: "thr_ui_15".to_string(),
        generation: 3,
        before_tokens: 1_000,
        after_tokens: 400,
    });
    let screen = render_screen_text(&app, 120, 30);
    assert!(
        screen.contains("Context compacted to generation 3"),
        "compaction banner must render: {screen}"
    );
    assert!(screen.contains("1000 -> 400"));

    // Status bar context-utilization percentage against the model context window.
    app.apply_session_event(SessionEvent::TokenUsageUpdated {
        turn_id: "turn_1".to_string(),
        thread_id: "thr_ui_15".to_string(),
        usage: tekvra_protocol::TokenUsage {
            input_tokens: 64_000,
            cached_input_tokens: 32_000,
            output_tokens: 1_000,
            reasoning_tokens: 0,
            cost_usd: 0.25,
        },
    });
    let with_usage = render_screen_text(&app, 140, 30);
    assert!(
        with_usage.contains("ctx 50%"),
        "status bar must show ctx%: {with_usage}"
    );
    assert!(with_usage.contains("cache 50%"));
}

#[test]
fn question_modal_answers_prompts_and_search_enter_jumps_to_session() {
    let mut app = TuiApp::new("thr_ui_11", "openai/gpt-5.4-codex", PermissionMode::Build);

    // 1. `UserInputRequested` opens the Question modal listing both prompts.
    let ask = |app: &mut TuiApp| {
        app.apply_session_event(SessionEvent::UserInputRequested {
            thread_id: "thr_ui_11".to_string(),
            turn_id: "turn_q".to_string(),
            item_id: "q_abc".to_string(),
            questions: vec![
                ("q0".to_string(), "Which database?".to_string()),
                ("q1".to_string(), "Migrate now?".to_string()),
            ],
        });
    };
    ask(&mut app);
    let screen = render_screen_text(&app, 90, 24);
    assert!(screen.contains("Which database?"), "{screen}");
    assert!(screen.contains("Migrate now?"));

    // Type `sqlite` on q0, Tab to q1, type `yes`, Enter submits both drafts.
    for ch in "sqlite".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    for ch in "yes".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let submit = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        submit,
        TuiCommand::Session(SessionCommand::ResolveUserInput {
            item_id: "q_abc".to_string(),
            answers: std::collections::BTreeMap::from([
                ("q0".to_string(), vec!["sqlite".to_string()]),
                ("q1".to_string(), vec!["yes".to_string()]),
            ]),
        })
    );
    assert!(matches!(app.overlay, ActiveOverlay::None));

    // 2. Esc dismisses the modal but STILL resolves (empty drafts) so the turn cannot hang.
    ask(&mut app);
    let dismiss = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        dismiss,
        TuiCommand::Session(SessionCommand::ResolveUserInput {
            item_id: "q_abc".to_string(),
            answers: std::collections::BTreeMap::new(),
        })
    );

    // 3. `/search` results jump: Enter on a selected hit switches to that session.
    app.overlay = ActiveOverlay::Search(SearchOverlayState {
        query: "needle".to_string(),
        hits: vec![tekvra_storage::HistorySearchHit {
            session_id: "thr_old_42".to_string(),
            turn_id: "turn_7".to_string(),
            role: "assistant".to_string(),
            snippet: "needle in haystack".to_string(),
        }],
        selected: 0,
    });
    let jump = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        jump,
        TuiCommand::SwitchSession {
            session_id: "thr_old_42".to_string(),
            fork: false,
            fork_turn: None,
        }
    );
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn type_text(app: &mut TuiApp, text: &str) {
    for ch in text.chars() {
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
}

fn submit_text(app: &mut TuiApp, text: &str, modifiers: KeyModifiers) -> TuiCommand {
    type_text(app, text);
    app.handle_key(KeyEvent::new(KeyCode::Enter, modifiers))
}

fn last_banner(app: &TuiApp) -> Option<&str> {
    app.main_transcript
        .iter()
        .rev()
        .find_map(|entry| match entry {
            TranscriptEntry::SystemBanner { text, .. } => Some(text.as_str()),
            _ => None,
        })
}

#[test]
fn plugin_keymap_chord_dispatches_its_command_without_touching_the_draft() {
    let mut app = TuiApp::new(
        "thr_ui_km_01",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    app.set_plugin_keymaps(vec![
        KeymapSpec::parse("n", "<C-g>", "/mcp").expect("spec"),
        KeymapSpec::parse("i", "<A-F4>", "/tasks").expect("spec"),
    ]);

    // Normal-mode bindings only fire while the composer is empty.
    type_text(&mut app, "draft");
    assert!(matches!(app.handle_key(ctrl('g')), TuiCommand::Noop));
    assert_eq!(app.input_buffer, "draft");

    // Insert-mode bindings fire while editing and leave the draft intact.
    let alt_f4 = KeyEvent::new(KeyCode::F(4), KeyModifiers::ALT);
    assert!(matches!(
        app.handle_key(alt_f4),
        TuiCommand::OpenTasksOverlay
    ));
    assert_eq!(app.input_buffer, "draft");

    // Matching ignores Shift and letter case.
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    let shifted = KeyEvent::new(
        KeyCode::Char('G'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(matches!(app.handle_key(shifted), TuiCommand::ShowMcpStatus));
    assert!(app.input_buffer.is_empty());
}

#[test]
fn plugin_keymap_latest_registration_wins_and_clears_the_completion_popup() {
    let mut app = TuiApp::new(
        "thr_ui_km_02",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    app.set_plugin_keymaps(vec![
        KeymapSpec::parse("*", "<C-g>", "/mcp").expect("spec"),
        KeymapSpec::parse("*", "<C-g>", "/tasks").expect("spec"),
    ]);

    type_text(&mut app, "/mo");
    assert!(app.completion.is_some(), "slash completion popup expected");
    assert!(matches!(
        app.handle_key(ctrl('g')),
        TuiCommand::OpenTasksOverlay
    ));
    assert!(app.completion.is_none());
    assert_eq!(app.input_buffer, "/mo");

    // A bound command with arguments reaches the plugin host with its arguments intact.
    app.set_plugin_keymaps(vec![
        KeymapSpec::parse("*", "<F9>", "/ping 42").expect("spec"),
    ]);
    match app.handle_key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE)) {
        TuiCommand::InvokePluginCommand { name, args } => {
            assert_eq!((name.as_str(), args.as_str()), ("ping", "42"));
        }
        other => panic!("expected plugin command, got {other:?}"),
    }
    assert_eq!(app.input_buffer, "/mo");
}

#[test]
fn help_lists_plugin_keys_only_when_registered() {
    let mut app = TuiApp::new(
        "thr_ui_km_03",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    let _ = submit_text(&mut app, "/help", KeyModifiers::NONE);
    assert!(
        !last_banner(&app)
            .expect("help banner")
            .contains("Plugin keys")
    );

    app.set_plugin_keymaps(vec![
        KeymapSpec::parse("n", "<C-g>", "/review").expect("spec"),
        KeymapSpec::parse("*", "<F9>", "/mcp status").expect("spec"),
    ]);
    let _ = submit_text(&mut app, "/help", KeyModifiers::NONE);
    let help = last_banner(&app).expect("help banner");
    assert!(
        help.contains("Plugin keys: <C-g> → /review (n), <F9> → /mcp status (*)"),
        "{help}"
    );
}

#[test]
fn enter_delivery_modes_survive_the_slash_dispatch_extraction() {
    let mut app = TuiApp::new(
        "thr_ui_km_04",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    app.turn_running = true;
    for (modifiers, expected) in [
        (KeyModifiers::ALT, InputDeliveryMode::Replace),
        (KeyModifiers::NONE, InputDeliveryMode::Guide),
    ] {
        match submit_text(&mut app, "steer me", modifiers) {
            TuiCommand::Session(SessionCommand::SubmitInput {
                delivery, prompt, ..
            }) => {
                assert_eq!(delivery, expected);
                assert_eq!(prompt, "steer me");
            }
            other => panic!("expected submit, got {other:?}"),
        }
        assert!(app.input_buffer.is_empty());
    }
    app.turn_running = false;
    match submit_text(&mut app, "fresh prompt", KeyModifiers::NONE) {
        TuiCommand::Session(SessionCommand::SubmitInput { delivery, .. }) => {
            assert_eq!(delivery, InputDeliveryMode::Next);
        }
        other => panic!("expected submit, got {other:?}"),
    }
}

#[test]
fn sync_plugin_registrations_refreshes_commands_and_keymaps_after_reload() {
    type Registry = (Vec<(String, String)>, Vec<KeymapSpec>);
    let registry: Arc<Mutex<Registry>> = Arc::default();
    let for_cmds = Arc::clone(&registry);
    let for_keys = Arc::clone(&registry);
    let mut hooks = TuiRuntimeHooks {
        plugin_slash_commands: Some(Box::new(move || for_cmds.lock().unwrap().0.clone())),
        plugin_keymaps: Some(Box::new(move || for_keys.lock().unwrap().1.clone())),
        ..TuiRuntimeHooks::default()
    };
    let mut app = TuiApp::new(
        "thr_ui_km_05",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    hooks.sync_plugin_registrations(&mut app);
    assert!(app.extra_slash_commands.is_empty() && app.keymaps.is_empty());

    // `/reload` registers a command and a key: the next sync must reflect both.
    *registry.lock().unwrap() = (
        vec![("ping".to_string(), "Ping the host".to_string())],
        vec![KeymapSpec::parse("n", "<C-g>", "/ping").expect("spec")],
    );
    hooks.sync_plugin_registrations(&mut app);
    assert_eq!(
        app.extra_slash_commands,
        vec![("ping".to_string(), "Ping the host".to_string())]
    );
    assert_eq!(app.keymaps.len(), 1);
    match app.handle_key(ctrl('g')) {
        TuiCommand::InvokePluginCommand { name, args } => {
            assert_eq!((name.as_str(), args.as_str()), ("ping", ""));
        }
        other => panic!("expected plugin command, got {other:?}"),
    }
}

#[test]
fn mcp_progress_status_line_is_latest_wins_cleared_on_completion_and_mcp_banner_is_multiline() {
    use tekvra_tui::format_mcp_progress;

    const THREAD: &str = "thr_ui_mcp_01";
    let mut app = TuiApp::new(THREAD, "openai/gpt-5.4-codex", PermissionMode::Build);
    let progress =
        |value: f64, total: Option<f64>, message: Option<&str>| SessionEvent::McpProgress {
            thread_id: THREAD.to_string(),
            turn_id: "turn_mcp_01".to_string(),
            server: "docs".to_string(),
            tool: "long_job".to_string(),
            progress: value,
            total,
            message: message.map(str::to_string),
        };

    // Latest wins, rendered in the status bar.
    app.apply_session_event(progress(1.0, Some(3.0), None));
    assert_eq!(app.mcp_progress.as_deref(), Some("mcp docs/long_job: 1/3"));
    app.apply_session_event(progress(2.0, Some(3.0), Some("indexing")));
    assert_eq!(
        app.mcp_progress.as_deref(),
        Some("mcp docs/long_job: 2/3 indexing")
    );
    let screen = render_screen_text(&app, 120, 30);
    assert!(
        screen.contains("mcp docs/long_job: 2/3 indexing"),
        "{screen}"
    );
    assert!(
        !screen.contains("1/3"),
        "stale progress must be replaced: {screen}"
    );

    // Completion clears the line; fractional values keep their decimals, optional parts drop.
    app.apply_session_event(SessionEvent::TurnCompleted {
        thread_id: THREAD.to_string(),
        turn_id: "turn_mcp_01".to_string(),
        status: "completed".to_string(),
        error: None,
    });
    assert_eq!(app.mcp_progress, None);
    let screen = render_screen_text(&app, 120, 30);
    assert!(!screen.contains("mcp docs/long_job"), "{screen}");
    assert_eq!(
        format_mcp_progress("docs", "long_job", 0.5, None, Some("")),
        "mcp docs/long_job: 0.5"
    );

    // `/mcp` catalogs render on their own lines under the tool summary.
    app.apply_mcp_status(
        "Connected MCP tools (1): docs/lookup\n\
         docs resources: file:///README.md, file:///{+path}\n\
         docs prompts: review",
    );
    let screen = render_screen_text(&app, 120, 30);
    assert!(
        screen.contains("Connected MCP tools (1): docs/lookup"),
        "{screen}"
    );
    assert!(
        screen.contains("docs resources: file:///README.md, file:///{+path}"),
        "{screen}"
    );
    assert!(screen.contains("docs prompts: review"), "{screen}");
}

#[test]
fn mcp_login_and_logout_dispatch_and_notices_render_as_banners() {
    use tekvra_tui::{McpAuthAction, TuiNotice};

    let mut app = TuiApp::new(
        "thr_ui_mcp_02",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    match submit_text(&mut app, "/mcp login docs", KeyModifiers::NONE) {
        TuiCommand::McpAuth { action, server } => {
            assert_eq!((action, server.as_str()), (McpAuthAction::Login, "docs"));
        }
        other => panic!("expected login, got {other:?}"),
    }
    match submit_text(&mut app, "/mcp   logout  linear ", KeyModifiers::NONE) {
        TuiCommand::McpAuth { action, server } => {
            assert_eq!((action, server.as_str()), (McpAuthAction::Logout, "linear"));
        }
        other => panic!("expected logout, got {other:?}"),
    }
    assert_eq!(
        submit_text(&mut app, "/mcp", KeyModifiers::NONE),
        TuiCommand::ShowMcpStatus
    );
    assert_eq!(
        submit_text(&mut app, "/mcp status", KeyModifiers::NONE),
        TuiCommand::ShowMcpStatus
    );

    // Malformed input prints usage and starts nothing.
    assert_eq!(
        submit_text(&mut app, "/mcp login", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    assert!(
        last_banner(&app).is_some_and(|text| text.contains("`/mcp login <server>`")),
        "{:?}",
        app.main_transcript.last()
    );
    assert_eq!(
        submit_text(&mut app, "/mcp signin docs", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    assert!(
        last_banner(&app)
            .is_some_and(|text| text.contains("status | login <server> | logout <server>")),
        "{:?}",
        app.main_transcript.last()
    );

    // Host notices (authorization URL, outcome) render as `mcp` banners.
    app.apply_notice(TuiNotice {
        tag: "mcp".to_string(),
        text: "MCP `docs`: open this URL to authorize tekvra:\nhttps://as.example/authorize"
            .to_string(),
        completed_login: None,
    });
    app.apply_notice(TuiNotice {
        tag: "mcp".to_string(),
        text: "Signed in to MCP `docs`: connected with 2 tool(s)".to_string(),
        completed_login: Some("docs".to_string()),
    });
    let screen = render_screen_text(&app, 120, 30);
    assert!(screen.contains("https://as.example/authorize"), "{screen}");
    assert!(screen.contains("connected with 2 tool(s)"), "{screen}");
}

fn focused_card_show_raw(app: &TuiApp) -> bool {
    app.main_transcript
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::ToolCard(card) => Some(card.show_raw_output),
            _ => None,
        })
        .expect("tool card present")
}

#[test]
fn ctrl_o_aliases_r_toggle_with_a_draft_and_is_ignored_under_overlays() {
    let mut app = TuiApp::new(
        "thr_ui_ctrlo_01",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    app.apply_session_event(SessionEvent::ItemCompleted {
        thread_id: "thr_ui_ctrlo_01".to_string(),
        turn_id: "turn_1".to_string(),
        item_id: "call_pty_ctrl_o".to_string(),
        text: "filtered".to_string(),
        tool_output: Some(ToolOutput::Terminal {
            command: "cargo test".to_string(),
            session_id: None,
            exit_code: Some(1),
            filtered_output: "FILTERED_VIEW".to_string(),
            raw_output: "RAW_VIEW".to_string(),
            output_id: Some("out_ctrl_o".to_string()),
            was_filtered: true,
        }),
    });
    app.selected_tool_card = Some(0);
    type_text(&mut app, "hello");

    assert_eq!(app.handle_key(ctrl('o')), TuiCommand::Noop);
    assert!(focused_card_show_raw(&app));
    assert_eq!(app.input_buffer, "hello");
    assert_eq!(app.cursor_byte_pos, "hello".len());

    assert_eq!(app.handle_key(ctrl('o')), TuiCommand::Noop);
    assert!(!focused_card_show_raw(&app));
    assert_eq!(app.input_buffer, "hello");

    // An active overlay keeps precedence and the card is untouched.
    app.open_tasks_overlay(Vec::new());
    assert!(matches!(app.overlay, ActiveOverlay::Tasks(_)));
    assert_eq!(app.handle_key(ctrl('o')), TuiCommand::Noop);
    assert!(!focused_card_show_raw(&app));
    assert!(matches!(app.overlay, ActiveOverlay::Tasks(_)));
    assert_eq!(app.input_buffer, "hello");
}

#[test]
fn help_roster_drives_help_banner_completion_and_dispatch() {
    // Every roster entry is offered by `/` completion.
    for &(name, _args, _desc) in BUILTIN_SLASH_COMMANDS {
        let query = format!("/{name}");
        let popup = build_completion_popup(&query, query.len(), &[], &[], &[], 64)
            .unwrap_or_else(|| panic!("{query} must complete"));
        assert!(
            popup
                .candidates
                .iter()
                .any(|candidate| candidate.label == query),
            "{query} missing from {}",
            popup
                .candidates
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // `/mem` offers `memory` with its description.
    let popup = build_completion_popup("/mem", 4, &[], &[], &[], 10).expect("memory completion");
    let memory = popup
        .candidates
        .iter()
        .find(|candidate| candidate.label == "/memory")
        .expect("memory candidate");
    assert!(
        memory.description.contains("memory path and content"),
        "{}",
        memory.description
    );

    for &(name, args, _desc) in BUILTIN_SLASH_COMMANDS {
        // `/help` renders every entry from the roster, arguments included.
        let mut app = TuiApp::new(
            "thr_ui_roster_help",
            "openai/gpt-5.4-codex",
            PermissionMode::Build,
        );
        assert_eq!(
            submit_text(&mut app, "/help", KeyModifiers::NONE),
            TuiCommand::Noop
        );
        let help = last_banner(&app).expect("help banner");
        let usage = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        assert!(help.contains(&usage), "`{usage}` missing from: {help}");

        // Every entry is dispatched by the built-in dispatcher, never routed to a plugin or
        // the model as a plain prompt.
        let mut app = TuiApp::new(
            "thr_ui_roster_dispatch",
            "openai/gpt-5.4-codex",
            PermissionMode::Build,
        );
        let command = submit_text(&mut app, &format!("/{name}"), KeyModifiers::NONE);
        match command {
            TuiCommand::InvokePluginCommand { name, .. } => {
                panic!("/{name} fell through to plugin command `{name}`")
            }
            TuiCommand::Session(SessionCommand::SubmitInput { prompt, .. }) => {
                panic!("/{name} was sent to the model as `{prompt}`")
            }
            _ => {}
        }
    }
}

#[test]
fn mode_usage_help_and_completion_list_readonly() {
    let mut app = TuiApp::new(
        "thr_ui_mode_ro",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    assert_eq!(
        submit_text(&mut app, "/mode bogus", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let usage = last_banner(&app).expect("usage banner");
    assert!(usage.contains("<plan|readonly|build|auto|yolo>"), "{usage}");

    assert_eq!(
        submit_text(&mut app, "/help", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let help = last_banner(&app).expect("help banner");
    assert!(help.contains("<plan|readonly|build|auto|yolo>"), "{help}");

    let popup = build_completion_popup("/mo", 3, &[], &[], &[], 10).expect("mode completion");
    let mode = popup
        .candidates
        .iter()
        .find(|candidate| candidate.label == "/mode")
        .expect("mode candidate");
    assert!(
        mode.description.contains("readonly"),
        "{}",
        mode.description
    );

    assert_eq!(
        submit_text(&mut app, "/mode readonly", KeyModifiers::NONE),
        TuiCommand::Session(SessionCommand::SetMode {
            mode: PermissionMode::ReadOnly,
        })
    );
    assert_eq!(app.mode, PermissionMode::ReadOnly);
}

#[test]
fn keymap_reserved_ctrl_o_is_rejected_and_names_the_builtin_toggle() {
    let err = KeymapSpec::parse("n", "<C-o>", "/review")
        .expect_err("Ctrl-O must stay reserved for the built-in toggle");
    assert!(err.contains("reserved for"), "{err}");
    assert!(err.contains("Ctrl-O"), "{err}");
    assert!(err.contains("Raw/Filtered tool-output toggle"), "{err}");
    // The `Alt` variant stays available to plugins.
    assert!(KeymapSpec::parse("n", "<A-o>", "/review").is_ok());
}

fn todo_item(content: &str, status: TodoStatus, active_form: Option<&str>) -> TodoItem {
    TodoItem {
        content: content.to_string(),
        status,
        active_form: active_form.map(str::to_string),
    }
}

fn todo_line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn todo_card_lines(todos: Vec<TodoItem>, collapsed: bool) -> Vec<String> {
    let mut card = ToolCardState::new("call_todo", "todo_write", ToolOutput::TodoList { todos });
    card.collapsed = collapsed;
    render_tool_card(&card, false)
        .iter()
        .map(todo_line_text)
        .collect()
}

fn todo_tool_card(call_id: &str, todos: Vec<TodoItem>) -> RolloutRecord {
    RolloutRecord::ToolCard {
        turn_id: "turn_1".to_string(),
        call_id: call_id.to_string(),
        tool_name: "todo_write".to_string(),
        output: ToolOutput::TodoList { todos },
    }
}

fn todo_item_completed(app: &mut TuiApp, todos: Vec<TodoItem>) {
    app.apply_session_event(SessionEvent::ItemCompleted {
        thread_id: app.session_id.clone(),
        turn_id: "turn_1".to_string(),
        item_id: "call_todo".to_string(),
        text: "Todo list stored".to_string(),
        tool_output: Some(ToolOutput::TodoList { todos }),
    });
}

#[test]
fn todo_card_renders_glyphs_active_form_and_completed_count() {
    let todos = vec![
        todo_item("Read the spec", TodoStatus::Completed, None),
        todo_item("Write the code", TodoStatus::Completed, None),
        todo_item(
            "Write the tests",
            TodoStatus::InProgress,
            Some("Running tests"),
        ),
        todo_item("Commit", TodoStatus::Pending, None),
    ];
    let lines = todo_card_lines(todos, false);
    assert_eq!(lines[0], "▾ [todo_write] Todos 2/4 completed");
    let body = lines[1..].join("\n");
    assert!(body.contains("☑ Read the spec"), "{body}");
    assert!(body.contains("☑ Write the code"), "{body}");
    assert!(body.contains("◉ Running tests"), "{body}");
    assert!(body.contains("☐ Commit"), "{body}");

    // An in-progress item without `activeForm` falls back to its content.
    let lines = todo_card_lines(
        vec![todo_item("Fallback content", TodoStatus::InProgress, None)],
        false,
    );
    assert!(lines[1].contains("◉ Fallback content"), "{}", lines[1]);
}

#[test]
fn todo_card_caps_lines_truncates_items_and_collapses() {
    let mut todos: Vec<TodoItem> = (0..30)
        .map(|i| todo_item(&format!("item {i}"), TodoStatus::Pending, None))
        .collect();
    todos[0].content = "x".repeat(150);
    let lines = todo_card_lines(todos, false);
    // Header + 20 capped item lines + "… N more" trailer.
    assert_eq!(lines.len(), 1 + 20 + 1, "{lines:?}");
    assert!(lines.last().unwrap().contains("… 10 more"), "{lines:?}");
    // Each item line is cut to 100 characters plus the ellipsis.
    let first = lines[1].trim_start_matches("  │ ☐ ");
    assert!(first.ends_with('…'), "{first}");
    assert_eq!(first.chars().count(), 101, "{first}");
    assert!(
        !lines.iter().any(|line| line.contains("item 20")),
        "{lines:?}"
    );

    // Collapsing hides the item body but keeps the header.
    let collapsed = todo_card_lines(vec![todo_item("only", TodoStatus::Pending, None)], true);
    assert_eq!(collapsed.len(), 1, "{collapsed:?}");
    assert!(collapsed[0].contains("Todos 0/1 completed"));
}

#[test]
fn todo_card_empty_list_says_cleared() {
    let lines = todo_card_lines(Vec::new(), false);
    assert_eq!(lines, vec!["▾ [todo_write] Todos cleared".to_string()]);
}

#[test]
fn todo_badge_empty_without_running_turn_or_active_item() {
    let todos = vec![
        todo_item("done", TodoStatus::Completed, None),
        todo_item("later", TodoStatus::Pending, None),
    ];
    assert_eq!(todo_status_segment(&todos, false), "");
    assert_eq!(todo_status_segment(&todos, true), "");
}

#[test]
fn todo_badge_shows_active_form_while_running_and_cuts_long_labels() {
    let active = vec![todo_item(
        "Write the code",
        TodoStatus::InProgress,
        Some("Running tests"),
    )];
    assert_eq!(todo_status_segment(&active, true), " | ⦿ Running tests");

    let fallback = vec![todo_item("Write the code", TodoStatus::InProgress, None)];
    assert_eq!(todo_status_segment(&fallback, true), " | ⦿ Write the code");

    let long = vec![todo_item(&"y".repeat(200), TodoStatus::InProgress, None)];
    let segment = todo_status_segment(&long, true);
    assert!(segment.ends_with('…'), "{segment}");
    assert_eq!(segment.chars().count(), 81, "{segment}");
}

#[test]
fn todo_badge_appears_on_status_row_only_while_the_turn_runs() {
    let mut app = TuiApp::new("thr_todo", "openai/gpt-5.4-codex", PermissionMode::Build);
    todo_item_completed(
        &mut app,
        vec![todo_item(
            "Write the code",
            TodoStatus::InProgress,
            Some("Running tests"),
        )],
    );
    let idle = render_screen_text(&app, 240, 28);
    assert!(!idle.contains("⦿"), "{idle}");

    app.apply_session_event(SessionEvent::TurnStarted {
        thread_id: "thr_todo".to_string(),
        turn_id: "turn_1".to_string(),
    });
    let running = render_screen_text(&app, 240, 28);
    assert!(running.contains("⦿ Running tests"), "{running}");

    app.apply_session_event(SessionEvent::TurnCompleted {
        thread_id: "thr_todo".to_string(),
        turn_id: "turn_1".to_string(),
        status: "completed".to_string(),
        error: None,
    });
    let finished = render_screen_text(&app, 240, 28);
    assert!(!finished.contains("⦿"), "{finished}");
}

#[test]
fn todo_resume_shows_latest_stored_list() {
    let records = vec![
        todo_tool_card(
            "call_1",
            vec![todo_item("old step", TodoStatus::Pending, None)],
        ),
        todo_tool_card(
            "call_2",
            vec![todo_item(
                "new step",
                TodoStatus::InProgress,
                Some("Doing new"),
            )],
        ),
    ];
    let mut app = TuiApp::new("thr_todo", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.load_main_rollout("thr_resumed", "openai/gpt-5.4-codex", &records);
    let todos = app.current_todos();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].content, "new step");
    assert_eq!(todos[0].active_form.as_deref(), Some("Doing new"));
    assert!(
        render_screen_text(&app, 120, 28).contains("[todo_write] Todos 0/1 completed"),
        "resumed card must be visible"
    );
}

#[test]
fn todo_fork_inherits_the_pre_fork_list() {
    let records = [
        todo_tool_card(
            "call_1",
            vec![todo_item("fork point", TodoStatus::Pending, None)],
        ),
        todo_tool_card(
            "call_2",
            vec![todo_item("after fork", TodoStatus::Pending, None)],
        ),
    ];
    let mut app = TuiApp::new("thr_todo", "openai/gpt-5.4-codex", PermissionMode::Build);
    // A fork slices the rollout through the fork point: only the first card remains.
    app.load_main_rollout("thr_fork", "openai/gpt-5.4-codex", &records[..1]);
    let todos = app.current_todos();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].content, "fork point");
}

#[test]
fn todo_session_switch_replaces_the_derived_list() {
    let mut app = TuiApp::new("thr_todo", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.load_main_rollout(
        "thr_one",
        "openai/gpt-5.4-codex",
        &[todo_tool_card(
            "call_1",
            vec![todo_item("first session", TodoStatus::Pending, None)],
        )],
    );
    assert_eq!(app.current_todos()[0].content, "first session");

    app.load_main_rollout("thr_two", "openai/gpt-5.4-codex", &[]);
    assert!(app.current_todos().is_empty());
    assert!(!render_screen_text(&app, 120, 28).contains("[todo_write]"));
}

#[test]
fn todo_revert_rewinds_to_the_last_list_before_the_reverted_turn() {
    let records = vec![
        todo_tool_card(
            "call_1",
            vec![todo_item("before revert", TodoStatus::Pending, None)],
        ),
        todo_tool_card(
            "call_2",
            vec![todo_item("reverted turn", TodoStatus::Pending, None)],
        ),
    ];
    let mut app = TuiApp::new("thr_todo", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.load_main_rollout("thr_revert", "openai/gpt-5.4-codex", &records);
    assert_eq!(app.current_todos()[0].content, "reverted turn");

    // Revert truncates the rollout at the turn boundary, so the panel re-derives the list.
    app.load_main_rollout("thr_revert", "openai/gpt-5.4-codex", &records[..1]);
    let todos = app.current_todos();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].content, "before revert");
}

#[test]
fn todo_reminder_steering_event_renders_as_a_banner() {
    let mut app = TuiApp::new("thr_todo", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.apply_session_event(SessionEvent::SteeringInjected {
        thread_id: "thr_todo".to_string(),
        turn_id: "turn_1".to_string(),
        reason: "todo_reminder".to_string(),
        message: "The todo list still has 2 open item(s), and `todo_write` did not update it"
            .to_string(),
    });
    let screen = render_screen_text(&app, 160, 28);
    assert!(screen.contains("[todo_reminder]"), "{screen}");
    assert!(screen.contains("still has 2 open item(s)"), "{screen}");
    assert_eq!(
        last_banner(&app),
        Some("The todo list still has 2 open item(s), and `todo_write` did not update it")
    );
    assert!(
        !screen.contains("[task]"),
        "reminder must not be labelled a task"
    );
}

// --- Phase 9: mid-turn message queue (`Up next`) -------------------------------------------

fn queued(id: &str, text: &str, mode: PermissionMode, held: bool) -> QueuedPrompt {
    QueuedPrompt {
        id: id.to_string(),
        text: text.to_string(),
        mode,
        held,
    }
}

fn last_banner_tag(app: &TuiApp) -> Option<&str> {
    app.main_transcript
        .iter()
        .rev()
        .find_map(|entry| match entry {
            TranscriptEntry::SystemBanner { tag, .. } => Some(tag.as_str()),
            _ => None,
        })
}

fn queue_overlay(app: &TuiApp) -> &tekvra_tui::QueueOverlayState {
    match &app.overlay {
        ActiveOverlay::Queue(queue) => queue,
        other => panic!("expected /queue overlay, got {other:?}"),
    }
}

fn start_turn(app: &mut TuiApp, thread_id: &str) {
    app.apply_session_event(SessionEvent::TurnStarted {
        thread_id: thread_id.to_string(),
        turn_id: "turn_1".to_string(),
    });
}

#[test]
fn ctrl_n_while_running_queues_the_draft_without_a_user_message() {
    let mut app = TuiApp::new("thr_q_01", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_01");
    type_text(&mut app, "summarize later");
    let cmd = app.handle_key(ctrl('n'));
    assert_eq!(
        cmd,
        TuiCommand::Session(SessionCommand::SubmitInput {
            prompt: "summarize later".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
    );
    assert!(app.input_buffer.is_empty());
    assert!(
        !app.main_transcript
            .iter()
            .any(|e| matches!(e, TranscriptEntry::UserMessage(t) if t == "summarize later")),
        "queued prompts render as a user message only when the session sends them"
    );
    assert_eq!(last_banner(&app), Some("Up next (1): summarize later"));
    assert_eq!(last_banner_tag(&app), Some("queue"));
}

#[test]
fn ctrl_n_with_an_empty_draft_is_a_noop() {
    let mut app = TuiApp::new("thr_q_02", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_02");
    assert_eq!(app.handle_key(ctrl('n')), TuiCommand::Noop);
    assert!(app.main_transcript.is_empty());
}

#[test]
fn ctrl_n_while_idle_sends_next_and_renders_the_user_message() {
    let mut app = TuiApp::new("thr_q_03", "openai/gpt-5.4-codex", PermissionMode::Build);
    type_text(&mut app, "fresh prompt");
    let cmd = app.handle_key(ctrl('n'));
    assert_eq!(
        cmd,
        TuiCommand::Session(SessionCommand::SubmitInput {
            prompt: "fresh prompt".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
    );
    assert!(matches!(
        app.main_transcript.last(),
        Some(TranscriptEntry::UserMessage(text)) if text == "fresh prompt"
    ));
}

#[test]
fn ctrl_n_runs_builtin_slash_commands_as_enter_does() {
    let mut app = TuiApp::new("thr_q_04", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_04");
    type_text(&mut app, "/mode plan");
    let cmd = app.handle_key(ctrl('n'));
    assert_eq!(
        cmd,
        TuiCommand::Session(SessionCommand::SetMode {
            mode: PermissionMode::Plan
        })
    );
}

#[test]
fn ctrl_n_queues_a_skill_prompt_as_next_without_an_optimistic_message() {
    let mut app = TuiApp::new("thr_q_05", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_05");
    type_text(&mut app, "/skill review audit");
    let cmd = app.handle_key(ctrl('n'));
    assert_eq!(
        cmd,
        TuiCommand::Session(SessionCommand::SubmitInput {
            prompt: "/skill review audit".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
    );
    assert!(
        !app.main_transcript
            .iter()
            .any(|e| matches!(e, TranscriptEntry::UserMessage(_)))
    );
    assert_eq!(last_banner(&app), Some("Up next (1): /skill review audit"));
}

#[test]
fn ctrl_n_in_a_subagent_view_keeps_guide_steering() {
    let mut app = TuiApp::new("thr_q_06", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_06");
    app.viewing_subagent = Some("task_abc".to_string());
    type_text(&mut app, "steer the worker");
    assert_eq!(
        app.handle_key(ctrl('n')),
        TuiCommand::SteerSubagent {
            task_id: "task_abc".to_string(),
            prompt: "steer the worker".to_string(),
            delivery: InputDeliveryMode::Guide,
        }
    );
    assert!(app.queue.is_empty());
}

#[test]
fn ctrl_n_oversized_draft_keeps_the_draft_and_dispatches_nothing() {
    let mut app = TuiApp::new("thr_q_07", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_07");
    let draft = "x".repeat(16 * 1024 + 1);
    app.input_buffer = draft.clone();
    app.cursor_byte_pos = draft.len();
    assert_eq!(app.handle_key(ctrl('n')), TuiCommand::Noop);
    assert_eq!(app.input_buffer, draft);
    assert_eq!(last_banner_tag(&app), Some("error"));
    assert!(last_banner(&app).is_some_and(|text| text.contains("16 KiB")));
    assert!(app.queue.is_empty());
}

#[test]
fn ctrl_n_with_a_full_queue_keeps_the_draft_and_dispatches_nothing() {
    let mut app = TuiApp::new("thr_q_08", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_08");
    app.queue = (0..QUEUE_MAX_ITEMS)
        .map(|i| queued(&format!("q_{i}"), "queued", PermissionMode::Build, false))
        .collect();
    type_text(&mut app, "one more");
    assert_eq!(app.handle_key(ctrl('n')), TuiCommand::Noop);
    assert_eq!(app.input_buffer, "one more");
    assert_eq!(last_banner_tag(&app), Some("error"));
    let limit = QUEUE_MAX_ITEMS.to_string();
    assert!(last_banner(&app).is_some_and(|text| text.contains(limit.as_str())));
    assert_eq!(app.queue.len(), QUEUE_MAX_ITEMS);
}

#[test]
fn queue_overlay_lists_order_modes_and_held_marker() {
    let mut app = TuiApp::new("thr_q_10", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.queue = vec![
        queued("q_1", "first prompt", PermissionMode::Plan, false),
        queued("q_2", "second prompt", PermissionMode::Plan, false),
        queued("q_3", "third prompt", PermissionMode::Build, true),
    ];
    assert_eq!(
        submit_text(&mut app, "/queue", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    assert_eq!(queue_overlay(&app).items.len(), 3);
    let screen = render_screen_text(&app, 200, 30);
    assert!(screen.contains("Plan ⚠ now Build"), "{screen}");
    assert!(screen.contains("[held]"), "{screen}");
    assert!(screen.contains("Enter: edit"), "{screen}");
    assert!(screen.contains("send now"), "{screen}");
    assert!(
        screen.find("first prompt").unwrap() < screen.find("second prompt").unwrap(),
        "{screen}"
    );
}

#[test]
fn queue_overlay_enter_edits_a_prompt_and_esc_cancels() {
    let mut app = TuiApp::new("thr_q_11", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.queue = vec![queued("q_1", "old text", PermissionMode::Build, false)];
    submit_text(&mut app, "/queue", KeyModifiers::NONE);
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert!(queue_overlay(&app).editing.is_some());
    for _ in 0.."old text".len() {
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    // An empty buffer never saves: Enter keeps editing.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert!(queue_overlay(&app).editing.is_some());
    type_text(&mut app, "new text");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::Edit {
                id: "q_1".to_string(),
                text: "new text".to_string(),
            },
        })
    );
    assert!(queue_overlay(&app).editing.is_none());

    // Esc cancels an edit without dispatching.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    type_text(&mut app, "ignored");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert!(queue_overlay(&app).editing.is_none());
    assert!(matches!(app.overlay, ActiveOverlay::Queue(_)));
}

#[test]
fn queue_overlay_reorders_removes_holds_releases_and_sends() {
    let mut app = TuiApp::new("thr_q_12", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.queue = vec![
        queued("q_1", "A", PermissionMode::Build, false),
        queued("q_2", "B", PermissionMode::Build, false),
    ];
    submit_text(&mut app, "/queue", KeyModifiers::NONE);
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::Move {
                id: "q_1".to_string(),
                position: 1,
            },
        })
    );
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::Move {
                id: "q_2".to_string(),
                position: 0,
            },
        })
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::Remove {
                id: "q_2".to_string(),
            },
        })
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::Remove {
                id: "q_2".to_string(),
            },
        })
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::SetHeld {
                id: "q_2".to_string(),
                held: true,
            },
        })
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::ReleaseHeld,
        })
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::EditQueue {
            edit: QueueEdit::SendNow {
                id: "q_2".to_string(),
            },
        })
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert!(matches!(app.overlay, ActiveOverlay::None));
}

#[test]
fn queue_overlay_rejects_noop_moves_at_the_ends() {
    let mut app = TuiApp::new("thr_q_13", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.queue = vec![
        queued("q_1", "A", PermissionMode::Build, false),
        queued("q_2", "B", PermissionMode::Build, false),
    ];
    submit_text(&mut app, "/queue", KeyModifiers::NONE);
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        TuiCommand::Noop
    );
}

#[test]
fn queue_slash_text_appends_like_ctrl_n() {
    let mut app = TuiApp::new("thr_q_14", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_14");
    assert_eq!(
        submit_text(&mut app, "/queue run the linter", KeyModifiers::NONE),
        TuiCommand::Session(SessionCommand::SubmitInput {
            prompt: "run the linter".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
    );
    assert_eq!(last_banner(&app), Some("Up next (1): run the linter"));
}

#[test]
fn queue_overlay_tracks_snapshots_and_clamps_the_selection() {
    let mut app = TuiApp::new("thr_q_15", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.apply_session_event(SessionEvent::QueueUpdated {
        thread_id: "thr_q_15".to_string(),
        items: vec![queued("q_1", "A", PermissionMode::Build, false)],
        change: QueueChange::Changed,
    });
    submit_text(&mut app, "/queue", KeyModifiers::NONE);
    assert_eq!(queue_overlay(&app).items.len(), 1);
    app.apply_session_event(SessionEvent::QueueUpdated {
        thread_id: "thr_q_15".to_string(),
        items: vec![
            queued("q_1", "A", PermissionMode::Build, false),
            queued("q_2", "B", PermissionMode::Build, false),
        ],
        change: QueueChange::Changed,
    });
    assert_eq!(queue_overlay(&app).items.len(), 2);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(queue_overlay(&app).selected, 1);
    app.apply_session_event(SessionEvent::QueueUpdated {
        thread_id: "thr_q_15".to_string(),
        items: vec![queued("q_1", "A", PermissionMode::Build, false)],
        change: QueueChange::Changed,
    });
    assert_eq!(queue_overlay(&app).items.len(), 1);
    assert_eq!(queue_overlay(&app).selected, 0);
}

#[test]
fn queue_visibility_status_bar_composer_help_and_completion() {
    let mut app = TuiApp::new("thr_q_20", "openai/gpt-5.4-codex", PermissionMode::Build);
    start_turn(&mut app, "thr_q_20");
    app.queue = vec![
        queued("q_1", "A", PermissionMode::Build, false),
        queued("q_2", "B", PermissionMode::Build, false),
        queued("q_3", "C", PermissionMode::Build, true),
    ];
    let screen = render_screen_text(&app, 240, 30);
    assert!(screen.contains("queue 3"), "{screen}");
    assert!(screen.contains("held 1"), "{screen}");
    assert!(screen.contains("Ctrl-N: Up next"), "{screen}");

    type_text(&mut app, "/q");
    let popup = app.completion.as_ref().expect("slash completion popup");
    assert!(
        popup.candidates.iter().any(|c| c.label == "/queue"),
        "{:?}",
        popup.candidates
    );
    app.completion = None;
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    submit_text(&mut app, "/help", KeyModifiers::NONE);
    let help = last_banner(&app).expect("help banner");
    assert!(help.contains("/queue"), "{help}");
}

#[test]
fn queue_sent_and_held_events_render_one_message_and_a_banner() {
    let mut app = TuiApp::new("thr_q_21", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.apply_session_event(SessionEvent::QueueUpdated {
        thread_id: "thr_q_21".to_string(),
        items: vec![queued("q_2", "B", PermissionMode::Build, false)],
        change: QueueChange::Sent {
            text: "A".to_string(),
        },
    });
    let screen = render_screen_text(&app, 160, 30);
    assert_eq!(screen.matches("› A").count(), 1, "{screen}");
    assert_eq!(app.queue.len(), 1);

    app.apply_session_event(SessionEvent::QueueUpdated {
        thread_id: "thr_q_21".to_string(),
        items: vec![
            queued("q_2", "B", PermissionMode::Build, true),
            queued("q_3", "C", PermissionMode::Build, true),
        ],
        change: QueueChange::Held,
    });
    assert_eq!(
        last_banner(&app),
        Some("2 queued prompts are held — `/queue` to review")
    );
    let screen = render_screen_text(&app, 240, 30);
    assert!(screen.contains("held 2"), "{screen}");
    assert!(!app.turn_running);
}

#[test]
fn load_queue_banners_held_prompts_without_starting_a_turn() {
    let mut app = TuiApp::new("thr_q_22", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.load_queue(&[
        queued("q_1", "A", PermissionMode::Build, true),
        queued("q_2", "B", PermissionMode::Build, true),
    ]);
    assert_eq!(app.queue.len(), 2);
    assert!(!app.turn_running);
    assert_eq!(
        last_banner(&app),
        Some("2 held prompts from a previous session — `/queue` to review (`a` releases all)")
    );
    let screen = render_screen_text(&app, 240, 30);
    assert!(screen.contains("held 2"), "{screen}");
}

#[test]
fn turn_refused_renders_a_warning_banner() {
    let mut app = TuiApp::new("thr_q_23", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.apply_session_event(SessionEvent::TurnRefused {
        thread_id: "thr_q_23".to_string(),
        reason: "Spend cap reached: $5.00 of $5.00".to_string(),
    });
    assert_eq!(last_banner_tag(&app), Some("warning"));
    assert_eq!(last_banner(&app), Some("Spend cap reached: $5.00 of $5.00"));
}

fn context_overlay(app: &TuiApp) -> &tekvra_tui::ContextOverlayState {
    match &app.overlay {
        ActiveOverlay::Context(context) => context,
        other => panic!("expected /context overlay, got {other:?}"),
    }
}

fn permissions_overlay(app: &TuiApp) -> &tekvra_tui::PermissionsOverlayState {
    match &app.overlay {
        ActiveOverlay::Permissions(permissions) => permissions,
        other => panic!("expected /permissions overlay, got {other:?}"),
    }
}

#[test]
fn context_overlay_reports_frame_composition_and_closes_read_only() {
    let mut app = TuiApp::new("thr_ctx_01", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_model_catalog(Vec::new(), 200_000);

    // Before the first request there is no snapshot: the overlay says so.
    assert_eq!(
        submit_text(&mut app, "/context", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let screen = render_screen_text(&app, 140, 40);
    assert!(
        screen
            .contains("no request yet — the frame snapshot appears after the first model request."),
        "{screen}"
    );
    assert_eq!(context_overlay(&app).frame, None);

    // Close: no state change.
    let transcript_before = app.main_transcript.len();
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiCommand::Noop
    );
    assert!(matches!(app.overlay, ActiveOverlay::None));
    assert_eq!(app.main_transcript.len(), transcript_before);

    // Scripted turn: user prompt + assistant reply.
    let _ = submit_text(&mut app, "hello", KeyModifiers::NONE);
    app.apply_session_event(SessionEvent::ItemStarted {
        thread_id: "thr_ctx_01".to_string(),
        turn_id: "turn_1".to_string(),
        item_id: "item_1".to_string(),
        kind: "agent_message".to_string(),
    });
    app.apply_session_event(SessionEvent::ItemCompleted {
        thread_id: "thr_ctx_01".to_string(),
        turn_id: "turn_1".to_string(),
        item_id: "item_1".to_string(),
        text: "hi".to_string(),
        tool_output: None,
    });
    let transcript_messages = app.main_transcript.len();
    assert_eq!(transcript_messages, 2);
    app.set_frame_snapshot(Some(FrameSnapshot {
        generation: 3,
        developer_hash: "abcdef0123456789abcdef".to_string(),
        message_hashes: Vec::new(),
        tools_hash: "0123456789abcdef0123".to_string(),
        uses_apply_patch: true,
        developer_prefix_bytes: 4096,
        tools_bytes: 2048,
        message_count: transcript_messages,
        message_bytes: 8192,
        estimated_tokens: 3000,
    }));

    assert_eq!(
        submit_text(&mut app, "/context", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let lines = context_overlay(&app).lines();
    assert!(lines.len() <= 40, "{lines:?}");
    let text = lines.join("\n");
    assert!(text.contains("model: openai/gpt-5.4-codex"), "{text}");
    assert!(text.contains("context window: 200000 tokens"), "{text}");
    assert!(
        text.contains("developer prefix: 4096 B (hash abcdef01)"),
        "{text}"
    );
    assert!(
        text.contains("tools: 2048 B · family apply_patch (hash 01234567)"),
        "{text}"
    );
    assert!(text.contains("messages: 2 · 8192 B"), "{text}");
    assert!(
        text.contains("estimated tokens: 3000 · 1.5% of window"),
        "{text}"
    );
    assert!(
        text.contains("compaction trigger: 160000 tokens (80% of window)"),
        "{text}"
    );
    assert!(text.contains("generation: 3"), "{text}");
    assert!(text.contains("session: thr_ctx_01"), "{text}");

    let screen = render_screen_text(&app, 140, 40);
    assert!(screen.contains("developer prefix: 4096 B"), "{screen}");

    // Closing leaves every session field untouched.
    let usage_before = app.usage;
    let mode_before = app.mode;
    let generation_before = app.frame_snapshot.as_ref().map(|s| s.generation);
    let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(app.overlay, ActiveOverlay::None));
    assert_eq!(app.usage, usage_before);
    assert_eq!(app.mode, mode_before);
    assert_eq!(
        app.frame_snapshot.as_ref().map(|s| s.generation),
        generation_before
    );
    assert_eq!(app.main_transcript.len(), transcript_messages);
}

#[test]
fn usage_overlay_matches_status_cost_caps_rollup_and_refreshes_on_open() {
    let mut app = TuiApp::new(
        "thr_usage_01",
        "openai/gpt-5.4-codex",
        PermissionMode::Build,
    );
    app.set_model_catalog(Vec::new(), 200_000);
    app.usage = TokenUsage {
        input_tokens: 12_345,
        cached_input_tokens: 2_000,
        output_tokens: 678,
        reasoning_tokens: 90,
        cost_usd: 0.1234,
    };
    let calls = Arc::new(Mutex::new(0usize));
    let counter = Arc::clone(&calls);
    app.set_usage_report(Box::new(move || {
        let mut n = counter.lock().unwrap();
        *n += 1;
        format!("ROLLUP_CALL_{n}\nmodel-a 1 2 3 4 $0.5000")
    }));

    // The status bar renders the same `${:.4}` cost the overlay does.
    let status_screen = render_screen_text(&app, 140, 30);
    assert!(status_screen.contains("$0.1234"), "{status_screen}");

    assert_eq!(
        submit_text(&mut app, "/usage", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let screen = render_screen_text(&app, 140, 40);
    assert_eq!(screen.matches("$0.1234").count(), 2, "{screen}");
    assert!(screen.contains("cost: $0.1234"), "{screen}");
    assert_eq!(screen.matches("ROLLUP_CALL_1").count(), 1, "{screen}");
    assert!(screen.contains("global rollup (tekvra usage):"), "{screen}");

    // Reopening calls the host again and shows the refreshed text.
    let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        submit_text(&mut app, "/usage", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let refreshed = render_screen_text(&app, 140, 40);
    assert!(refreshed.contains("ROLLUP_CALL_2"), "{refreshed}");
    assert!(!refreshed.contains("ROLLUP_CALL_1"), "{refreshed}");

    // The rollup body is bounded even if a host returns too many lines.
    let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.set_usage_report(Box::new(|| {
        (0..35)
            .map(|i| format!("row-{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }));
    assert_eq!(
        submit_text(&mut app, "/usage", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let capped = match &app.overlay {
        ActiveOverlay::Usage(usage) => usage.lines().join("\n"),
        other => panic!("expected /usage overlay, got {other:?}"),
    };
    assert!(capped.contains("row-29"), "{capped}");
    assert!(!capped.contains("row-30"), "{capped}");
    assert!(capped.contains("… 5 more rollup lines"), "{capped}");
    assert_eq!(*calls.lock().unwrap(), 2);
}

#[test]
fn permissions_overlay_shows_mode_rules_grants_and_trust() {
    let mut app = TuiApp::new("thr_perm_01", "openai/gpt-5.4-codex", PermissionMode::Auto);
    app.set_permissions_report(Box::new(|| PermissionsReport {
        rules: vec![
            "deny exec_command `rm -rf *` [global]".to_string(),
            "allow exec_command `cargo test` [project]".to_string(),
        ],
        grants: vec![
            "project prefix `cargo test`".to_string(),
            "global url `https://example.com`".to_string(),
        ],
        trust: "trusted /work/repo".to_string(),
        untrusted_note: None,
    }));
    assert_eq!(
        submit_text(&mut app, "/permissions", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let screen = render_screen_text(&app, 140, 40);
    assert!(screen.contains("mode: Auto"), "{screen}");
    assert!(
        screen.contains("deny exec_command `rm -rf *` [global]"),
        "{screen}"
    );
    assert!(
        screen.contains("allow exec_command `cargo test` [project]"),
        "{screen}"
    );
    assert!(screen.contains("project prefix `cargo test`"), "{screen}");
    assert!(screen.contains("trust: trusted /work/repo"), "{screen}");

    // Closing changes nothing.
    let usage_before = app.usage;
    let mode_before = app.mode;
    let transcript_before = app.main_transcript.len();
    let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(app.overlay, ActiveOverlay::None));
    assert_eq!(app.usage, usage_before);
    assert_eq!(app.mode, mode_before);
    assert_eq!(app.main_transcript.len(), transcript_before);
}

#[test]
fn permissions_overlay_untrusted_withholds_project_rules_and_caps_the_list() {
    let mut app = TuiApp::new("thr_perm_02", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_permissions_report(Box::new(|| PermissionsReport {
        rules: vec!["deny exec_command `git push --force` [global]".to_string()],
        grants: Vec::new(),
        trust: "untrusted /work/repo".to_string(),
        untrusted_note: Some(
            "project rules other than `deny` and project commands are withheld until the folder is trusted; project `deny` rules remain enforced."
                .to_string(),
        ),
    }));
    assert_eq!(
        submit_text(&mut app, "/permissions", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    let screen = render_screen_text(&app, 160, 40);
    assert!(screen.contains("trust: untrusted /work/repo"), "{screen}");
    assert!(screen.contains("project commands are withheld"), "{screen}");
    assert!(
        screen.contains("deny exec_command `git push --force` [global]"),
        "{screen}"
    );
    assert!(!screen.contains("[project]"), "{screen}");

    // 45 rules collapse to 40 rows plus `… 5 more`.
    let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.set_permissions_report(Box::new(|| PermissionsReport {
        rules: (0..45)
            .map(|i| format!("deny tool{i} `pattern{i}` [global]"))
            .collect(),
        grants: Vec::new(),
        trust: "trusted /work/repo".to_string(),
        untrusted_note: None,
    }));
    let _ = submit_text(&mut app, "/permissions", KeyModifiers::NONE);
    let lines = permissions_overlay(&app).lines();
    assert_eq!(
        lines.iter().filter(|line| line.starts_with("  ")).count(),
        40,
        "{lines:?}"
    );
    assert!(lines.iter().any(|line| line == "… 5 more"), "{lines:?}");
    assert!(
        !lines.iter().any(|line| line.contains("tool44")),
        "{lines:?}"
    );
}

fn markdown_spec(
    name: &str,
    description: &str,
    argument_hint: &str,
    body: &str,
) -> MarkdownCommandSpec {
    MarkdownCommandSpec {
        name: name.to_string(),
        description: description.to_string(),
        argument_hint: argument_hint.to_string(),
        body: body.to_string(),
        scope: "project".to_string(),
    }
}

#[test]
fn markdown_commands_expand_dispatch_complete_and_list_in_help() {
    let mut app = TuiApp::new("thr_md_01", "openai/gpt-5.4-codex", PermissionMode::Build);
    app.set_extra_slash_commands(vec![("deploy".to_string(), "Deploy it".to_string())]);
    app.set_markdown_commands(vec![
        markdown_spec(
            "review-diff",
            "Review the diff",
            "<branch>",
            "Review the diff against $ARGUMENTS and list issues by file.",
        ),
        markdown_spec("release", "Draft release notes", "", "Draft release notes."),
        markdown_spec("usage", "Shadowed built-in", "", "Should never run."),
        markdown_spec("deploy", "Shadowed plugin", "", "Should never run."),
    ]);

    // Precedence: built-in and plugin names win; colliding Markdown commands are dropped once.
    assert_eq!(
        app.active_markdown_commands
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        vec!["review-diff", "release"]
    );
    let conflicts: Vec<&str> = app
        .main_transcript
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::SystemBanner { text, .. }
                if text.contains("command_name_conflict") =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(conflicts.len(), 2, "{conflicts:?}");
    assert!(
        conflicts.iter().any(|text| text.contains("`usage`")),
        "{conflicts:?}"
    );
    assert!(
        conflicts
            .iter()
            .any(|text| text.contains("`deploy`") && text.contains("plugin")),
        "{conflicts:?}"
    );

    // Completion and `/help` come from the same dynamic roster.
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    type_text(&mut app, "/rev");
    let popup = app.completion.as_ref().expect("markdown completion popup");
    assert!(
        popup
            .candidates
            .iter()
            .any(|candidate| candidate.label == "/review-diff"),
        "{:?}",
        popup.candidates
    );
    app.input_buffer.clear();
    app.cursor_byte_pos = 0;
    app.completion = None;
    let _ = submit_text(&mut app, "/help", KeyModifiers::NONE);
    let help = last_banner(&app).expect("help banner");
    assert!(help.contains("Custom commands:"), "{help}");
    assert!(
        help.contains("/review-diff <branch> — Review the diff"),
        "{help}"
    );
    assert!(help.contains("/release — Draft release notes"), "{help}");

    // `$ARGUMENTS` substitution submits the exact expanded prompt through `SubmitInput`.
    match submit_text(&mut app, "/review-diff main", KeyModifiers::NONE) {
        TuiCommand::Session(SessionCommand::SubmitInput {
            prompt, delivery, ..
        }) => {
            assert_eq!(
                prompt,
                "Review the diff against main and list issues by file."
            );
            assert_eq!(delivery, InputDeliveryMode::Next);
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }
    assert!(matches!(
        app.main_transcript.last(),
        Some(TranscriptEntry::UserMessage(text))
            if text == "Review the diff against main and list issues by file."
    ));

    // Empty arguments replace `$ARGUMENTS` with the empty string.
    match submit_text(&mut app, "/review-diff", KeyModifiers::NONE) {
        TuiCommand::Session(SessionCommand::SubmitInput { prompt, .. }) => {
            assert_eq!(prompt, "Review the diff against  and list issues by file.");
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }

    // Shadows: the plugin command still routes to the plugin host; the built-in opens its overlay.
    assert_eq!(
        submit_text(&mut app, "/deploy prod", KeyModifiers::NONE),
        TuiCommand::InvokePluginCommand {
            name: "deploy".to_string(),
            args: "prod".to_string(),
        }
    );
    assert_eq!(
        submit_text(&mut app, "/usage", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    assert!(matches!(app.overlay, ActiveOverlay::Usage(_)));
}

#[test]
fn shell_block_dispatches_streams_binds_cancels_and_renders() {
    let mut app = TuiApp::new("thr_sh_01", "openai/gpt-5.4-codex", PermissionMode::Build);
    type_text(&mut app, "!cargo test");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::RunShell {
            command_line: "cargo test".to_string(),
        })
    );
    assert!(app.input_buffer.is_empty());
    assert!(matches!(
        app.main_transcript.last(),
        Some(TranscriptEntry::ShellBlock { command, running: true, shell_id, .. })
            if command == "cargo test" && shell_id.is_empty()
    ));

    // The actor's leading empty `ShellOutput` binds the id before any text arrives.
    app.apply_session_event(SessionEvent::ShellOutput {
        shell_id: "sh_1".to_string(),
        chunk: String::new(),
    });
    assert_eq!(app.running_shell_id(), Some("sh_1".to_string()));
    app.apply_session_event(SessionEvent::ShellOutput {
        shell_id: "sh_1".to_string(),
        chunk: "running 2 tests\n".to_string(),
    });
    app.apply_session_event(SessionEvent::ShellOutput {
        shell_id: "sh_1".to_string(),
        chunk: "test result: ok\n".to_string(),
    });
    let running_screen = render_screen_text(&app, 120, 30);
    assert!(
        running_screen.contains("cargo test [running…]"),
        "{running_screen}"
    );
    assert!(
        running_screen.contains("running 2 tests"),
        "{running_screen}"
    );
    assert!(
        running_screen.contains("test result: ok"),
        "{running_screen}"
    );

    // `Ctrl-C` while the block runs cancels that shell instead of interrupting or quitting.
    assert_eq!(
        app.handle_key(ctrl('c')),
        TuiCommand::Session(SessionCommand::CancelShell {
            shell_id: "sh_1".to_string(),
        })
    );
    app.apply_session_event(SessionEvent::ShellCompleted {
        shell_id: "sh_1".to_string(),
        exit_code: None,
        status: "cancelled".to_string(),
    });
    assert_eq!(app.running_shell_id(), None);
    let cancelled_screen = render_screen_text(&app, 120, 30);
    assert!(
        cancelled_screen.contains("cargo test [cancelled]"),
        "{cancelled_screen}"
    );
    assert!(
        cancelled_screen.contains("test result: ok"),
        "{cancelled_screen}"
    );

    // A second shell finishes with its exit code, and nothing leaks into the next prompt.
    type_text(&mut app, "!echo hi");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiCommand::Session(SessionCommand::RunShell {
            command_line: "echo hi".to_string(),
        })
    );
    app.apply_session_event(SessionEvent::ShellOutput {
        shell_id: "sh_2".to_string(),
        chunk: String::new(),
    });
    app.apply_session_event(SessionEvent::ShellOutput {
        shell_id: "sh_2".to_string(),
        chunk: "hi\n".to_string(),
    });
    app.apply_session_event(SessionEvent::ShellCompleted {
        shell_id: "sh_2".to_string(),
        exit_code: Some(0),
        status: "completed".to_string(),
    });
    let finished_screen = render_screen_text(&app, 120, 30);
    assert!(
        finished_screen.contains("echo hi [exit 0]"),
        "{finished_screen}"
    );

    match submit_text(&mut app, "next question", KeyModifiers::NONE) {
        TuiCommand::Session(SessionCommand::SubmitInput { prompt, .. }) => {
            assert_eq!(prompt, "next question");
            assert!(!prompt.contains("cargo test"));
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }

    // A bare `!` is a usage banner and never reaches the actor.
    assert_eq!(
        submit_text(&mut app, "!", KeyModifiers::NONE),
        TuiCommand::Noop
    );
    assert!(
        last_banner(&app)
            .expect("usage banner")
            .contains("Usage: `!<command>`")
    );
}
