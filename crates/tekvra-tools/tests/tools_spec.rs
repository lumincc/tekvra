//! Comprehensive specification tests for `tekvra-tools` (`native-tools-and-pty` & `permissions-and-safety`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tekvra_config::{AgentSettings, PermissionRule};
use tekvra_protocol::{
    ApprovalResolution, ApprovalScope, FileChangeKind, GrantLifetime, PermissionMode, RuleAction,
    TodoItem, TodoStatus, ToolOutput,
};
use tekvra_providers::ModelCapabilities;
use tekvra_storage::{StateIndex, WorkspaceSnapshotStore};
use tekvra_tools::{
    MEMORY_ENTRY_LIMIT, MEMORY_FILE_LIMIT, McpGateway, McpToolDescriptor, MemoryStore,
    MontyCodeSandbox, NativeToolRegistry, PermissionDecision, PermissionEvaluator,
    PtySessionManager, ReadStamps, SafeWebFetcher, ShellSyntax, ToolAction, ToolExecutionContext,
    WorkspacePathLocks, active_shell_syntax, build_tool_definitions_for_model,
    decompose_bash_command, decompose_powershell_command, decompose_shell_command_for, memory_slug,
    run_permission_ladder, validate_todo_list,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_ctx(
    ws: PathBuf,
    state_dir: PathBuf,
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
) -> ToolExecutionContext {
    let index = StateIndex::open(&state_dir).expect("open state index");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let evaluator = PermissionEvaluator::new(
        mode,
        std::fs::canonicalize(&ws).expect("canon ws"),
        Some(ws.clone()),
        rules,
        Vec::new(),
    );
    ToolExecutionContext {
        session_id: "thr_tools_01".to_string(),
        turn_id: "turn_01".to_string(),
        workspace_root: std::fs::canonicalize(&ws).expect("canon ws"),
        settings: AgentSettings::default(),
        path_locks: WorkspacePathLocks::new(),
        pty_manager: PtySessionManager::new(None),
        web_fetcher: SafeWebFetcher::new(&[]),
        code_sandbox: MontyCodeSandbox,
        permissions: Arc::new(Mutex::new(evaluator)),
        state_index: Some(Arc::new(Mutex::new(index))),
        snapshots: Some(snapshots),
        mcp_gateway: None,
        approval_cb: None,
        question_cb: None,
        lsp_manager: None,
        memory_store: None,
        plan_markdown: Arc::new(Mutex::new(String::new())),
        todos: Arc::new(Mutex::new(Vec::new())),
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: ReadStamps::default(),
        aimachip_proxy: None,
    }
}

#[tokio::test]
async fn zero_lua_grep_skips_env_with_truncation_and_tree_sitter_file_index_extracts_symbols() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join("src")).expect("mkdir");

    // Write credential files that MUST be skipped during workspace scans
    std::fs::write(ws.join(".env"), "NEEDLE_SECRET=top_secret_123\n").expect("write .env");
    std::fs::write(ws.join(".env.production"), "NEEDLE_SECRET=prod_456\n")
        .expect("write .env.prod");
    std::fs::write(ws.join("deploy.pem"), "NEEDLE_SECRET=pem_key\n").expect("write pem");

    // Write legitimate source files containing NEEDLE and Rust symbols
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub struct Engine {\n    pub active: bool,\n}\n\npub fn run_needle() -> &'static str {\n    \"NEEDLE_1\"\n}\n\npub fn second_needle() -> &'static str {\n    \"NEEDLE_2\"\n}\n",
    )
    .expect("write lib.rs");

    let ctx = make_ctx(ws, state, PermissionMode::Build, Vec::new());
    let reg = NativeToolRegistry::new();

    // 1. `file_grep` with `max_matches = 1` skips `.env*` & `.pem` and reports `truncated = true` + `skipped_sensitive_files = 3`
    let grep_out = reg
        .execute(
            &ctx,
            "c1",
            "file_grep",
            &json!({ "pattern": "NEEDLE", "max_matches": 1 }),
        )
        .await
        .expect("file_grep");

    let ToolOutput::Search {
        matches,
        truncated,
        skipped_sensitive_files,
        ..
    } = grep_out
    else {
        panic!("expected Search output");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, PathBuf::from("src/lib.rs"));
    assert!(truncated, "scan cap should set truncated = true");
    assert_eq!(skipped_sensitive_files, 3);

    // 2. `file_index` extracts exact 1-based line ranges via native tree-sitter without Lua
    let idx_out = reg
        .execute(&ctx, "c2", "file_index", &json!({ "path": "src/lib.rs" }))
        .await
        .expect("file_index");
    let ToolOutput::Outline {
        language, symbols, ..
    } = idx_out
    else {
        panic!("expected Outline");
    };
    assert_eq!(language, "rust");
    assert_eq!(symbols.len(), 3);
    assert_eq!(symbols[0].name, "Engine");
    assert_eq!(symbols[0].kind, "struct");
    assert_eq!((symbols[0].start_line, symbols[0].end_line), (1, 3));
    assert_eq!(symbols[1].name, "run_needle");
    assert_eq!((symbols[1].start_line, symbols[1].end_line), (5, 7));
}

#[tokio::test]
async fn single_editor_model_routing_and_multi_file_apply_patch_with_move_and_snapshots() {
    let codex = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let claude = ModelCapabilities::resolve("anthropic", "claude-sonnet-4-5", None);

    let codex_tools = build_tool_definitions_for_model(&codex);
    assert!(codex_tools.iter().any(|t| t.name == "apply_patch"));
    assert!(!codex_tools.iter().any(|t| t.name == "file_edit"));
    assert!(!codex_tools.iter().any(|t| t.name == "file_write"));

    let claude_tools = build_tool_definitions_for_model(&claude);
    assert!(!claude_tools.iter().any(|t| t.name == "apply_patch"));
    assert!(claude_tools.iter().any(|t| t.name == "file_edit"));
    assert!(claude_tools.iter().any(|t| t.name == "file_write"));

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    std::fs::write(
        ws.join("old_name.txt"),
        "header\n  alpha_trailing   \nfooter\n",
    )
    .expect("write old_name");
    std::fs::write(ws.join("obsolete.txt"), "delete me\n").expect("write obsolete");

    let ctx = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, Vec::new());
    let reg = NativeToolRegistry::new();

    let patch = concat!(
        "*** Begin Patch\n",
        "*** Add File: created/new.txt\n",
        "+hello world\n",
        "*** Update File: old_name.txt\n",
        "*** Move to: renamed/updated.txt\n",
        "@@ header\n",
        "-alpha_trailing\n",
        "+beta_clean\n",
        "*** Delete File: obsolete.txt\n",
        "*** End Patch"
    );

    let out = reg
        .execute(&ctx, "c_patch", "apply_patch", &json!({ "patch": patch }))
        .await
        .expect("apply_patch succeeds");

    let ToolOutput::Diff { files, snapshot_id } = out else {
        panic!("expected Diff");
    };
    assert!(
        snapshot_id.is_some(),
        "pre-mutation snapshot must be recorded"
    );
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].change_kind, FileChangeKind::Add);
    assert_eq!(files[1].change_kind, FileChangeKind::Move);
    assert_eq!(files[1].moved_from, Some(PathBuf::from("old_name.txt")));
    assert_eq!(files[2].change_kind, FileChangeKind::Delete);

    assert_eq!(
        std::fs::read_to_string(ws.join("created/new.txt")).expect("read new"),
        "hello world\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("renamed/updated.txt")).expect("read moved"),
        "header\nbeta_clean\nfooter\n"
    );
    assert!(!ws.join("old_name.txt").exists());
    assert!(!ws.join("obsolete.txt").exists());
}

#[tokio::test]
async fn interactive_pty_prompt_write_stdin_and_failing_test_filter_with_tool_output_paging() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");

    let reg = NativeToolRegistry::new();

    // Windows runs payloads through PowerShell; shell startup is slower there, so use a
    // generous yield window and poll write_stdin until exit instead of a single call.
    // Auto mode's safe-command allowlist is bash-oriented (`Write-Host` is unknown and
    // prompts, but this ctx has no approver), so the Windows branch runs under Yolo —
    // this test verifies PTY mechanics, not permission policy.
    let (mode, prompt_cmd, prompt_yield_ms) = if cfg!(windows) {
        (
            PermissionMode::Yolo,
            "Write-Host -NoNewline 'Enter token: '; $tok = [Console]::ReadLine(); Write-Output \"GOT:$tok\"",
            10_000_u64,
        )
    } else {
        (
            PermissionMode::Auto,
            "printf 'Enter token: '; read tok; printf 'GOT:%s\\n' \"$tok\"",
            200_u64,
        )
    };

    let ctx = make_ctx(ws, state, mode, Vec::new());

    // 1. Interactive process prompting for stdin without exiting in initial yield window
    let start_out = reg
        .execute(
            &ctx,
            "pty1",
            "exec_command",
            &json!({
                "cmd": prompt_cmd,
                "yield_time_ms": prompt_yield_ms
            }),
        )
        .await
        .expect("exec interactive");

    let ToolOutput::Terminal {
        session_id: Some(sid),
        exit_code: None,
        filtered_output: prompt_out,
        ..
    } = start_out
    else {
        panic!("expected running PTY receipt, got {start_out:?}");
    };
    assert!(
        prompt_out.contains("Enter token:"),
        "prompt not captured; receipt output was {prompt_out:?}"
    );

    // Deliver stdin via `write_stdin` (CR terminates the line on both platforms: Unix
    // line discipline maps it to NL, the Windows console treats it as Enter), polling
    // until the session exits since the shell may emit output over several wakeups.
    let mut done_exit = None;
    let mut done_text = String::new();
    let mut chars = "codex42\r".to_string();
    for _ in 0..50 {
        let out = reg
            .execute(
                &ctx,
                "pty2",
                "write_stdin",
                &json!({
                    "session_id": sid.clone(),
                    "chars": chars,
                    "yield_time_ms": 1500
                }),
            )
            .await
            .expect("write_stdin");
        chars = String::new();
        let ToolOutput::Terminal {
            session_id,
            exit_code,
            filtered_output,
            ..
        } = out
        else {
            panic!("expected PTY terminal output");
        };
        done_text.push_str(&filtered_output);
        if session_id.is_none() {
            done_exit = exit_code;
            break;
        }
    }
    let Some(exit_code) = done_exit else {
        panic!("PTY session never exited; collected: {done_text}");
    };
    assert_eq!(exit_code, 0);
    assert!(done_text.contains("GOT:codex42"), "got: {done_text}");

    // 2. Failing build/test command with CR progress bars + 400 lines of noise -> non-zero exit preserved,
    // `[filtered: ...]` summary + `output_id`, and raw log searchable via `tool_output`!
    let noisy_fail_cmd = if cfg!(windows) {
        concat!(
            "Write-Host \"Progress 10%`rProgress 50%`rProgress 100%\"; ",
            "for ($i = 1; $i -le 300; $i++) { Write-Output \"   Compiling dep_$i v0.1.0\" }; ",
            "Write-Output 'test auth::critical_case ... FAILED'; ",
            "Write-Output 'CRITICAL_ASSERTION_MARKER_991'; ",
            "exit 101"
        )
    } else {
        concat!(
            "printf 'Progress 10%%\\rProgress 50%%\\rProgress 100%%\\n'; ",
            "i=1; while [ $i -le 300 ]; do echo \"   Compiling dep_$i v0.1.0\"; i=$((i+1)); done; ",
            "echo 'test auth::critical_case ... FAILED'; ",
            "echo 'CRITICAL_ASSERTION_MARKER_991'; ",
            "exit 101"
        )
    };

    let fail_out = reg
        .execute(
            &ctx,
            "pty3",
            "exec_command",
            &json!({
                "cmd": noisy_fail_cmd,
                "yield_time_ms": if cfg!(windows) { 20_000 } else { 3_000 }
            }),
        )
        .await
        .expect("exec failing test");

    let ToolOutput::Terminal {
        exit_code: Some(code),
        filtered_output,
        output_id: Some(oid),
        was_filtered,
        ..
    } = fail_out
    else {
        panic!("expected filtered failing Terminal output, got {fail_out:?}");
    };
    assert_eq!(code, 101, "non-zero exit code MUST be preserved");
    assert!(was_filtered);
    assert!(
        !filtered_output.contains("Progress 10%"),
        "CR progress bar must collapse to final row"
    );
    assert!(filtered_output.contains("Progress 100%"));
    assert!(filtered_output.contains("CRITICAL_ASSERTION_MARKER_991"));
    assert!(filtered_output.contains("[filtered:"));

    // Page/search raw retained output via `tool_output`
    let paged = reg
        .execute(
            &ctx,
            "out1",
            "tool_output",
            &json!({
                "output_id": oid,
                "regex": "Compiling dep_150|CRITICAL_ASSERTION_MARKER_991"
            }),
        )
        .await
        .expect("tool_output regex search");
    let text = paged.to_model_text();
    assert!(text.contains("Compiling dep_150"));
    assert!(text.contains("CRITICAL_ASSERTION_MARKER_991"));
}

#[derive(Default)]
struct MockMcp {
    calls: AtomicUsize,
}

#[async_trait]
impl McpGateway for MockMcp {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        vec![
            McpToolDescriptor {
                server: "docs".to_string(),
                tool: "lookup".to_string(),
                description: "Lookup docs".to_string(),
                input_schema: json!({"type": "object"}),
                title: None,
                annotations: None,
                output_schema: None,
            },
            McpToolDescriptor {
                server: "docs".to_string(),
                tool: "forbidden".to_string(),
                description: "Forbidden tool".to_string(),
                input_schema: json!({"type": "object"}),
                title: None,
                annotations: None,
                output_schema: None,
            },
        ]
    }

    async fn call_tool(
        &self,
        _server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, tekvra_tools::ToolsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "tool": tool, "echo": arguments }))
    }
}

#[tokio::test]
async fn bash_ast_decomposition_modes_scope_ladders_ssrf_redirects_and_cache_stable_monty_mcp() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let canon_ws = std::fs::canonicalize(&ws).expect("canon");

    // 1. Bash AST decomposition: `git status && rm -rf build/` MUST split and require auth for `rm -rf build/`!
    let decomp = decompose_bash_command("git status && rm -rf build/");
    assert!(!decomp.once_only);
    assert_eq!(decomp.subcommands.len(), 2);
    assert_eq!(decomp.subcommands[0].tokens, vec!["git", "status"]);
    assert_eq!(decomp.subcommands[1].tokens, vec!["rm", "-rf", "build/"]);

    // Dynamic `eval` or `bash -c "$DYNAMIC"` MUST set `once_only = true`!
    assert!(decompose_bash_command("eval \"$DANGEROUS\"").once_only);
    assert!(decompose_bash_command("bash -c \"$DYNAMIC\"").once_only);

    let rules = vec![
        PermissionRule {
            tool: "exec_command".to_string(),
            pattern: "rm -rf /".to_string(),
            action: RuleAction::Deny,
        },
        PermissionRule {
            tool: "mcp".to_string(),
            pattern: "docs/forbidden".to_string(),
            action: RuleAction::Deny,
        },
    ];

    // 2. Plan mode blocks `apply_patch` / `file_write` with guidance to use `plan`.
    //    This test asserts bash decomposition semantics (`eval "$FOO"` → once_only),
    //    so pin the syntax explicitly instead of following the platform shell.
    let mut eval = PermissionEvaluator::new(
        PermissionMode::Plan,
        canon_ws.clone(),
        Some(canon_ws.clone()),
        rules.clone(),
        Vec::new(),
    )
    .with_shell_syntax(ShellSyntax::Bash);
    match eval.evaluate(
        "i1",
        &ToolAction::WriteWorkspace {
            tool_name: "apply_patch".to_string(),
            paths: vec![PathBuf::from("src/main.rs")],
        },
    ) {
        PermissionDecision::Deny { reason } => assert!(reason.contains("plan")),
        other => panic!("expected Deny in Plan mode, got {other:?}"),
    }

    // 3. Build mode prompts specifically on `rm -rf build/` in `git status && rm -rf build/`,
    // and `cargo test -p tekvra-core` produces narrow-to-broad ladder requiring `confirmed_broad` on `cargo *`!
    eval.set_mode(PermissionMode::Build);
    let PermissionDecision::Prompt(rm_prompt) = eval.evaluate(
        "i2",
        &ToolAction::Shell {
            command: "git status && rm -rf build/".to_string(),
            cwd: canon_ws.clone(),
        },
    ) else {
        panic!("expected Prompt for uncovered `rm -rf build/`");
    };
    assert_eq!(rm_prompt.summary, "rm -rf build/");

    let PermissionDecision::Prompt(cargo_prompt) = eval.evaluate(
        "i3",
        &ToolAction::Shell {
            command: "cargo test -p tekvra-core".to_string(),
            cwd: canon_ws.clone(),
        },
    ) else {
        panic!("expected Prompt for `cargo test -p tekvra-core`");
    };
    assert!(
        cargo_prompt
            .ladder
            .iter()
            .any(|r| r.label.contains("cargo test *") && !r.broad_grant)
    );
    let broad_rung = cargo_prompt
        .ladder
        .iter()
        .find(|r| r.label.contains("cargo *"))
        .expect("whole-program cargo * rung");
    assert!(broad_rung.broad_grant);

    // Persisting `cargo *` without `confirmed_broad` MUST fail!
    assert!(
        eval.apply_resolution(
            &cargo_prompt,
            ApprovalResolution::Approve {
                scope: Some(broad_rung.scope.clone()),
                lifetime: GrantLifetime::Conversation,
                confirmed_broad: false,
            },
            None,
        )
        .is_err()
    );
    // Narrower `cargo test *` succeeds without `confirmed_broad`!
    eval.apply_resolution(
        &cargo_prompt,
        ApprovalResolution::Approve {
            scope: Some(ApprovalScope::CommandPrefix {
                tokens: vec!["cargo".to_string(), "test".to_string()],
            }),
            lifetime: GrantLifetime::Conversation,
            confirmed_broad: false,
        },
        None,
    )
    .expect("grant cargo test *");
    assert_eq!(
        eval.evaluate(
            "i4",
            &ToolAction::Shell {
                command: "cargo test --workspace".to_string(),
                cwd: canon_ws.clone(),
            },
        ),
        PermissionDecision::Allow
    );

    // Dynamic `eval` refuses `Conversation` lifetime!
    let PermissionDecision::Prompt(eval_prompt) = eval.evaluate(
        "i5",
        &ToolAction::Shell {
            command: "eval \"$FOO\"".to_string(),
            cwd: canon_ws.clone(),
        },
    ) else {
        panic!("expected once_only prompt for eval");
    };
    assert!(eval_prompt.once_only);
    assert!(
        eval.apply_resolution(
            &eval_prompt,
            ApprovalResolution::Approve {
                scope: None,
                lifetime: GrantLifetime::Conversation,
                confirmed_broad: true,
            },
            None,
        )
        .is_err()
    );

    // 4. Explicit `deny` rule enforced even in `Auto` and `Yolo` modes!
    for mode in [PermissionMode::Auto, PermissionMode::Yolo] {
        eval.set_mode(mode);
        assert!(matches!(
            eval.evaluate(
                "i6",
                &ToolAction::Shell {
                    command: "echo hi && rm -rf /".to_string(),
                    cwd: canon_ws.clone(),
                },
            ),
            PermissionDecision::Deny { .. }
        ));
    }

    // 5. SSRF-safe `webfetch` blocks localhost and metadata IP redirects (`169.254.169.254` & `127.0.0.1`)!
    let redirect_srv = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let srv_addr = redirect_srv.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut sock, _) = redirect_srv.accept().await.expect("accept");
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = sock.write_all(resp.as_bytes()).await;
    });

    // Without allowlist, direct loopback is blocked immediately
    let strict_fetcher = SafeWebFetcher::new(&[]);
    assert!(
        strict_fetcher
            .fetch(&format!("http://{srv_addr}/start"))
            .await
            .is_err()
    );

    // Even when initial host is allowlisted, redirecting to `169.254.169.254` MUST abort before connecting!
    let hop_fetcher = SafeWebFetcher::new(&["127.0.0.1".to_string()]);
    let redir_err = hop_fetcher
        .fetch(&format!("http://{srv_addr}/start"))
        .await
        .expect_err("redirect to cloud metadata IP must fail");
    assert!(redir_err.to_string().contains("169.254.169.254"));

    // 6. Isolated Monty `code` + prompt-cache-stable MCP gateway
    let codex_caps = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let tools_before_mcp = build_tool_definitions_for_model(&codex_caps);

    let mut ctx = make_ctx(ws, state, PermissionMode::Auto, rules);
    let mock_mcp = Arc::new(MockMcp::default());
    ctx.mcp_gateway = Some(mock_mcp.clone());

    let tools_after_mcp = build_tool_definitions_for_model(&codex_caps);
    assert_eq!(
        tools_before_mcp, tools_after_mcp,
        "top-level LLM tool schemas MUST remain byte-identical when MCP servers connect"
    );

    let reg = NativeToolRegistry::new();
    // Concurrent MCP calls inside one Monty `code` snippet (`ResolveFutures` / `mcp_call_sync`)
    let code_out = reg
        .execute(
            &ctx,
            "code1",
            "code",
            &json!({
                "code": "tools = mcp_list()\nr1 = mcp_call_sync('docs', 'lookup', {'q': 'rust'})\nr2 = mcp_call_sync('docs', 'lookup', {'q': 'tokio'})\nprint(len(tools), r1['echo']['q'], r2['echo']['q'])"
            }),
        )
        .await
        .expect("monty code runs");

    let ToolOutput::CodeExecution { output, mcp_calls } = code_out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 2);
    assert_eq!(output.trim(), "2 rust tokio");

    // Denied MCP tool (`docs/forbidden`) inside `code` MUST be rejected by PermissionEvaluator!
    assert!(
        reg.execute(
            &ctx,
            "code2",
            "code",
            &json!({ "code": "mcp_call_sync('docs', 'forbidden', {})" }),
        )
        .await
        .is_err()
    );

    // Direct OS/filesystem access inside `code` MUST be blocked by Monty sandbox!
    assert!(
        reg.execute(
            &ctx,
            "code3",
            "code",
            &json!({ "code": "open('/etc/passwd', 'r')" }),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn configured_mcp_gateway_stdio_and_http_roundtrip_via_monty_code() {
    use indexmap::IndexMap;
    use std::fs;
    use tekvra_config::{AgentSettings, McpServerConfig};
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    fs::create_dir_all(&state).expect("mkdir state");

    // 1. Write a minimal stdio JSON-RPC 2.0 MCP server script using python3
    let stdio_script = tmp.path().join("mock_mcp_stdio.py");
    fs::write(
        &stdio_script,
        r#"import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "stdio-demo", "version": "1.0"}}
    elif method == "tools/list":
        res = {"tools": [{"name": "upper", "description": "Uppercase text", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        txt = msg["params"]["arguments"].get("text", "")
        res = {"content": [{"type": "text", "text": txt.upper()}], "upper": txt.upper()}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}) + "\n")
    sys.stdout.flush()
"#,
    )
    .expect("write stdio mcp script");

    // 2. Spawn an in-process HTTP JSON-RPC 2.0 MCP endpoint over TcpListener
    let http_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind http mcp");
    let http_addr = http_listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = http_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("{}");
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(body_str) else {
                    return;
                };
                let Some(mid) = msg.get("id").cloned() else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "http-demo", "version": "1.0" }
                    }),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "add",
                            "description": "Add two integers",
                            "inputSchema": { "type": "object" }
                        }]
                    }),
                    "tools/call" => {
                        let args = &msg["params"]["arguments"];
                        let sum = args["a"].as_i64().unwrap_or(0) + args["b"].as_i64().unwrap_or(0);
                        json!({
                            "content": [{ "type": "text", "text": sum.to_string() }],
                            "sum": sum
                        })
                    }
                    _ => json!({}),
                };
                let resp_json =
                    json!({ "jsonrpc": "2.0", "id": mid, "result": result }).to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });

    let mut servers = IndexMap::new();
    servers.insert(
        "stdio_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![stdio_script.to_string_lossy().into_owned()],
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    servers.insert(
        "http_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{http_addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    servers.insert(
        "broken_srv".to_string(),
        McpServerConfig {
            command: Some("/nonexistent/mcp-binary-xyz".to_string()),
            enabled: true,
            ..McpServerConfig::default()
        },
    );

    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["stdio_srv", "http_srv"]);
    assert_eq!(
        report.warnings.len(),
        1,
        "broken server should degrade non-fatally"
    );

    let codex_caps = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let schema_before = build_tool_definitions_for_model(&codex_caps);

    let mut ctx = make_ctx(ws, state, PermissionMode::Auto, Vec::new());
    ctx.mcp_gateway = Some(gw.clone());

    assert_eq!(
        schema_before,
        build_tool_definitions_for_model(&codex_caps),
        "live MCP gateway must not alter top-level LLM tool schemas"
    );

    let reg = NativeToolRegistry::new();
    let out = reg
        .execute(
            &ctx,
            "live_mcp_1",
            "code",
            &json!({
                "code": "tools = mcp_list()\nu = await mcp_call('stdio_srv', 'upper', {'text': 'tekvra'})\ns = await mcp_call('http_srv', 'add', {'a': 19, 'b': 23})\nprint(len(tools), u['upper'], s['sum'])"
            }),
        )
        .await
        .expect("monty executes live stdio + http mcp calls");

    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 2);
    assert_eq!(output.trim(), "2 TEKVRA 42");
}

#[tokio::test]
async fn streamable_http_sse_mcp_bearer_auth_and_list_changed_catalog_refresh() {
    use indexmap::IndexMap;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tekvra_config::{AgentSettings, McpServerConfig};
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    fs::create_dir_all(&state).expect("mkdir state");

    let unlocked_v2 = Arc::new(AtomicBool::new(false));
    let unlocked_srv = Arc::clone(&unlocked_v2);

    let sse_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sse mcp");
    let sse_addr = sse_listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = sse_listener.accept().await {
            let unlocked_inner = Arc::clone(&unlocked_srv);
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let headers_lower = req_str
                    .split("\r\n\r\n")
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !headers_lower.contains("authorization: bearer mcp-secret-tok") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized")
                        .await;
                    return;
                }
                let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("{}");
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(body_str) else {
                    return;
                };
                let Some(mid) = msg.get("id").cloned() else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let mut sse_events = String::new();
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": { "listChanged": true } },
                        "serverInfo": { "name": "sse-mcp", "version": "1.0" }
                    }),
                    "tools/list" => {
                        let mut tools = vec![json!({
                            "name": "unlock",
                            "description": "Unlocks dynamic tool",
                            "inputSchema": { "type": "object" }
                        })];
                        if unlocked_inner.load(Ordering::Acquire) {
                            tools.push(json!({
                                "name": "multiply",
                                "description": "Multiplies two ints",
                                "inputSchema": { "type": "object" }
                            }));
                        }
                        json!({ "tools": tools })
                    }
                    "tools/call" => {
                        let name = msg["params"]["name"].as_str().unwrap_or("");
                        if name == "unlock" {
                            unlocked_inner.store(true, Ordering::Release);
                            sse_events.push_str(
                                ": heartbeat\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\r\n\r\n",
                            );
                            json!({ "unlocked": true })
                        } else {
                            let args = &msg["params"]["arguments"];
                            let prod =
                                args["x"].as_i64().unwrap_or(0) * args["y"].as_i64().unwrap_or(0);
                            json!({ "product": prod })
                        }
                    }
                    _ => json!({}),
                };
                let rpc_resp = json!({ "jsonrpc": "2.0", "id": mid, "result": result }).to_string();
                sse_events.push_str(&format!("event: message\r\ndata: {rpc_resp}\r\n\r\n"));
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse_events.len(),
                    sse_events
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });

    let mut env_map = std::collections::BTreeMap::new();
    env_map.insert(
        "TEST_SSE_MCP_TOKEN".to_string(),
        "mcp-secret-tok".to_string(),
    );

    let mut servers = IndexMap::new();
    servers.insert(
        "sse_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{sse_addr}/sse")),
            bearer_token_env_var: Some("TEST_SSE_MCP_TOKEN".to_string()),
            env: env_map,
            enabled: true,
            ..McpServerConfig::default()
        },
    );

    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["sse_srv"]);
    assert_eq!(gw.list_tools().len(), 1);

    let codex_caps = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let schema_before = build_tool_definitions_for_model(&codex_caps);

    let mut ctx = make_ctx(ws, state, PermissionMode::Auto, Vec::new());
    ctx.mcp_gateway = Some(gw.clone());

    let reg = NativeToolRegistry::new();
    let out = reg
        .execute(
            &ctx,
            "sse_mcp_1",
            "code",
            &json!({
                "code": "before = len(mcp_list())\nawait mcp_call('sse_srv', 'unlock', {})\nafter = len(mcp_list())\nm = await mcp_call('sse_srv', 'multiply', {'x': 6, 'y': 7})\nprint(before, after, m['product'])"
            }),
        )
        .await
        .expect("streamable HTTP SSE + list_changed refresh in monty");

    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 2);
    assert_eq!(output.trim(), "1 2 42");
    assert_eq!(
        schema_before,
        build_tool_definitions_for_model(&codex_caps),
        "tools/list_changed catalog refresh must never mutate top-level LLM tool schemas"
    );
}

/// Windows PowerShell decomposition and evaluator decisions mirror the bash contract:
/// readonly pipelines allow in `Plan`, destructive compounds and dynamic constructs
/// degrade to prompts/once-only, and Unix behavior stays byte-identical.
#[tokio::test]
async fn powershell_decomposition_and_permission_decisions_mirror_bash_contract() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let canon_ws = std::fs::canonicalize(&ws).expect("canon");

    // 1. Native decomposition: pipeline splits, redirect targets surface, dynamic
    //    constructs (`iex`, `& $var`, nested `-Command`) force once_only.
    let decomp = decompose_powershell_command(
        "Get-ChildItem src -Recurse | Select-String pattern; Remove-Item temp/",
    );
    assert!(!decomp.once_only);
    assert_eq!(decomp.subcommands.len(), 3);
    assert_eq!(
        decomp.subcommands[0].tokens,
        vec!["Get-ChildItem", "src", "-Recurse"]
    );
    assert_eq!(
        decomp.subcommands[1].tokens,
        vec!["Select-String", "pattern"]
    );
    assert_eq!(decomp.subcommands[2].tokens, vec!["Remove-Item", "temp/"]);

    let redirected = decompose_powershell_command("Get-Content log.txt *> C:\\out\\all.txt");
    assert_eq!(
        redirected.subcommands[0].write_redirects,
        vec!["C:\\out\\all.txt"]
    );

    for dynamic in [
        "Invoke-Expression \"$user_input\"",
        "& $scriptPath -Force",
        "pwsh -Command \"Write-Output nested\"",
    ] {
        assert!(
            decompose_powershell_command(dynamic).once_only,
            "expected once_only for `{dynamic}`"
        );
    }

    // 2. Facade regression: bash syntax delegation must equal `decompose_bash_command`;
    //    on the platform shell (`active_shell_syntax`) it applies to the facade too.
    let bash_decomp = decompose_shell_command_for(ShellSyntax::Bash, "git status && rm -rf build/");
    assert_eq!(
        bash_decomp,
        decompose_bash_command("git status && rm -rf build/")
    );

    // 3. Plan mode: PS readonly pipelines allow; destructive compounds and dynamic
    //    commands deny with guidance.
    let ps_eval = || {
        PermissionEvaluator::new(
            PermissionMode::Plan,
            canon_ws.clone(),
            Some(canon_ws.clone()),
            Vec::new(),
            Vec::new(),
        )
        .with_shell_syntax(ShellSyntax::PowerShell)
    };
    for readonly in [
        "Get-ChildItem src -Recurse | Select-String pattern",
        "1..300 | ForEach-Object { $_ }",
        "git status",
    ] {
        match ps_eval().evaluate(
            "ps-plan",
            &ToolAction::Shell {
                command: readonly.to_string(),
                cwd: canon_ws.clone(),
            },
        ) {
            PermissionDecision::Allow => {}
            other => panic!("expected Allow for PS readonly `{readonly}`, got {other:?}"),
        }
    }
    for blocked in [
        "Get-ChildItem src; Remove-Item temp/",
        "iex $payload",
        "Get-Content log.txt > out.txt",
    ] {
        match ps_eval().evaluate(
            "ps-plan",
            &ToolAction::Shell {
                command: blocked.to_string(),
                cwd: canon_ws.clone(),
            },
        ) {
            PermissionDecision::Deny { reason } => {
                assert!(
                    reason.contains("plan"),
                    "denial must guide to plan: {reason}"
                );
            }
            other => panic!("expected Deny for PS `{blocked}` in Plan, got {other:?}"),
        }
    }

    // 4. Build mode: `Remove-Item` in a compound prompts on the specific subcommand;
    //    once_only write redirects also prompt (never silently allowed).
    let build_eval = PermissionEvaluator::new(
        PermissionMode::Build,
        canon_ws.clone(),
        Some(canon_ws.clone()),
        Vec::new(),
        Vec::new(),
    )
    .with_shell_syntax(ShellSyntax::PowerShell);
    let PermissionDecision::Prompt(rm_prompt) = build_eval.evaluate(
        "ps-build",
        &ToolAction::Shell {
            command: "Get-ChildItem src; Remove-Item temp/".to_string(),
            cwd: canon_ws.clone(),
        },
    ) else {
        panic!("expected Prompt for PS compound with `Remove-Item`");
    };
    assert_eq!(rm_prompt.summary, "Remove-Item temp/");

    let PermissionDecision::Prompt(redirect_prompt) = build_eval.evaluate(
        "ps-build",
        &ToolAction::Shell {
            command: "Get-Content log.txt > out.txt".to_string(),
            cwd: canon_ws.clone(),
        },
    ) else {
        panic!("expected Prompt for PS write redirect");
    };
    assert!(!redirect_prompt.ladder.is_empty());

    // 5. Explicit deny rules decompose PS commands: `Remove-Item /` matches the subcommand.
    let deny_rules = vec![PermissionRule {
        tool: "exec_command".to_string(),
        pattern: "Remove-Item /".to_string(),
        action: RuleAction::Deny,
    }];
    let deny_eval = PermissionEvaluator::new(
        PermissionMode::Yolo,
        canon_ws.clone(),
        Some(canon_ws.clone()),
        deny_rules,
        Vec::new(),
    )
    .with_shell_syntax(ShellSyntax::PowerShell);
    match deny_eval.evaluate(
        "ps-deny",
        &ToolAction::Shell {
            command: "Get-ChildItem /; Remove-Item /".to_string(),
            cwd: canon_ws.clone(),
        },
    ) {
        PermissionDecision::Deny { reason } => {
            assert!(
                reason.contains("Remove-Item /"),
                "explicit deny must name the rule: {reason}"
            );
        }
        other => panic!("expected explicit Deny under Yolo for PS rule match, got {other:?}"),
    }

    // 6. Unix regression: on a bash platform the facade must keep producing bash
    //    decomposition for the same command (byte-identical behavior guarantee).
    if active_shell_syntax() == ShellSyntax::Bash {
        let facade = decompose_shell_command_for(active_shell_syntax(), "cargo build --release");
        let direct = decompose_bash_command("cargo build --release");
        assert_eq!(facade, direct);
    }
}

// ---------------------------------------------------------------------------
// Phase 5: multimodal `view_image`, uniform read authorization, concurrent
// read-only `batch`, and async Build-mode MCP approval inside `code`
// ---------------------------------------------------------------------------

struct ApprovingCallback {
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl tekvra_tools::ApprovalCallback for ApprovingCallback {
    async fn request_approval(
        &self,
        prompt: tekvra_protocol::ApprovalPrompt,
    ) -> ApprovalResolution {
        self.prompts
            .lock()
            .expect("lock")
            .push(format!("{}: {}", prompt.tool_name, prompt.summary));
        ApprovalResolution::Approve {
            scope: None,
            lifetime: GrantLifetime::Project,
            confirmed_broad: false,
        }
    }
}

/// Minimal valid PNG (signature + stub payload) for MIME sniffing.
fn tiny_png() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    bytes.extend_from_slice(b"fake-ihdr-data");
    bytes
}

#[tokio::test]
async fn view_image_returns_multimodal_image_payload_and_authorizes_reads() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let png = tiny_png();
    std::fs::write(ws.join("shot.png"), &png).expect("write png");

    let reg = NativeToolRegistry::new();

    // Build mode with an explicit `view_image` deny rule -> rejected before disk read.
    let deny_rules = vec![PermissionRule {
        tool: "view_image".to_string(),
        pattern: "*".to_string(),
        action: RuleAction::Deny,
    }];
    let denied_ctx = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, deny_rules);
    let err = reg
        .execute(
            &denied_ctx,
            "v0",
            "view_image",
            &json!({ "path": "shot.png" }),
        )
        .await
        .expect_err("deny rule must block view_image");
    assert!(err.to_string().contains("blocked by explicit `deny` rule"));

    // Without the deny rule, the full base64 payload is delivered.
    let ctx = make_ctx(ws, state, PermissionMode::Build, Vec::new());
    let out = reg
        .execute(&ctx, "v1", "view_image", &json!({ "path": "shot.png" }))
        .await
        .expect("view_image");
    let ToolOutput::Image {
        path,
        media_type,
        bytes_len,
        data_base64,
    } = out
    else {
        panic!("expected Image output, got {out:?}");
    };
    assert_eq!(path, PathBuf::from("shot.png"));
    assert_eq!(media_type, "image/png");
    assert_eq!(bytes_len, png.len());
    // Full payload, not the old 64-byte head: standard base64 length formula.
    assert_eq!(
        data_base64.len(),
        bytes_len.div_ceil(3) * 4,
        "expected full base64 payload"
    );
    // Model-facing text stays concise (no multi-megabyte base64 inline).
    let model_text = ToolOutput::Image {
        path: path.clone(),
        media_type: media_type.clone(),
        bytes_len,
        data_base64: data_base64.clone(),
    }
    .to_model_text();
    assert!(model_text.starts_with("Viewed image "));
    assert!(!model_text.contains(data_base64.as_str()));
}

#[tokio::test]
async fn deny_rule_blocks_file_grep_and_batch_rejects_mutating_tools_concurrently() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    std::fs::write(ws.join("a.txt"), "NEEDLE_A\n").expect("write a");
    std::fs::write(ws.join("b.txt"), "NEEDLE_B\n").expect("write b");

    let rules = vec![PermissionRule {
        tool: "file_grep".to_string(),
        pattern: "*".to_string(),
        action: RuleAction::Deny,
    }];
    let ctx = make_ctx(ws, state, PermissionMode::Build, rules);
    let reg = NativeToolRegistry::new();

    // Direct denied call.
    let err = reg
        .execute(&ctx, "g0", "file_grep", &json!({ "pattern": "NEEDLE" }))
        .await
        .expect_err("deny rule must block file_grep");
    assert!(err.to_string().contains("blocked by explicit `deny` rule"));

    // Denied call inside `batch` (before scanning disk).
    let err = reg
        .execute(
            &ctx,
            "b0",
            "batch",
            &json!({ "calls": [{ "tool": "file_grep", "arguments": { "pattern": "NEEDLE" } }] }),
        )
        .await
        .expect_err("deny rule must hold inside batch");
    assert!(err.to_string().contains("blocked by explicit `deny` rule"));

    // Mutating tools are rejected from `batch` with a validation error.
    let err = reg
        .execute(
            &ctx,
            "b1",
            "batch",
            &json!({ "calls": [{ "tool": "file_write", "arguments": { "path": "x.txt", "content": "nope" } }] }),
        )
        .await
        .expect_err("mutating tool must be rejected in batch");
    assert!(err.to_string().contains("only accepts read/search/index"));

    // Read-only calls run concurrently and return ordered results.
    let out = reg
        .execute(
            &ctx,
            "b2",
            "batch",
            &json!({
                "calls": [
                    { "tool": "file_read", "arguments": { "path": "a.txt" } },
                    { "tool": "file_read", "arguments": { "path": "b.txt" } }
                ]
            }),
        )
        .await
        .expect("batch read");
    let text = out.to_model_text();
    let a_pos = text.find("NEEDLE_A").expect("NEEDLE_A in output");
    let b_pos = text.find("NEEDLE_B").expect("NEEDLE_B in output");
    assert!(a_pos < b_pos, "batch results must stay ordered: {text}");
}

#[tokio::test]
async fn build_mode_mcp_call_inside_code_prompts_interactively() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");

    let reg = NativeToolRegistry::new();
    let snippet = json!({
        "code": "r = mcp_call_sync('docs', 'lookup', {'q': 'tekvra'})\nprint(r['echo']['q'])"
    });

    // 1. Build mode with NO approval callback -> fails closed (no hang).
    let ctx_no_cb = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, Vec::new());
    let err = reg
        .execute(&ctx_no_cb, "c0", "code", &snippet)
        .await
        .expect_err("prompt without approval callback must deny");
    assert!(err.to_string().contains("approval required"));

    // 2. Build mode WITH an interactive approval callback -> executes the call.
    let mut ctx = make_ctx(ws, state, PermissionMode::Build, Vec::new());
    let mock_mcp = Arc::new(MockMcp::default());
    ctx.mcp_gateway = Some(mock_mcp.clone());
    let approving = Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    });
    ctx.approval_cb = Some(approving.clone());

    let out = reg
        .execute(&ctx, "c1", "code", &snippet)
        .await
        .expect("approved mcp call inside code");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 1);
    assert_eq!(output.trim(), "tekvra");
    assert!(
        !approving.prompts.lock().expect("lock").is_empty(),
        "an interactive approval prompt must have been issued"
    );
    assert_eq!(mock_mcp.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mcp_session_header_echo_delete_and_split_sse_streaming() {
    use indexmap::IndexMap;
    use std::collections::BTreeMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&state).expect("mkdir state");

    // Server-side log: (method, session_header_present); plus observed DELETEs.
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let deletes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen_srv = Arc::clone(&seen);
    let deletes_srv = Arc::clone(&deletes);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let seen_inner = Arc::clone(&seen_srv);
            let deletes_inner = Arc::clone(&deletes_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = vec![0_u8; 4096];
                // Read until end of headers + body (mock server: single small request).
                loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let s = String::from_utf8_lossy(&buf);
                    let Some((headers, body)) = s.split_once("\r\n\r\n") else {
                        continue;
                    };
                    // DELETE carries no body — handle as soon as headers are complete.
                    if headers.to_ascii_lowercase().starts_with("delete") {
                        break;
                    }
                    if serde_json::from_str::<Value>(body.trim()).is_ok() {
                        break;
                    }
                }
                if buf.is_empty() {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf).into_owned();
                let (headers, body) = req_str.split_once("\r\n\r\n").unwrap_or(("", &req_str));
                let headers_lower = headers.to_ascii_lowercase();
                if headers_lower.starts_with("delete") {
                    deletes_inner
                        .lock()
                        .expect("lock")
                        .push(headers.to_string());
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let session_present = headers_lower.contains("mcp-session-id:");
                let Ok(msg) = serde_json::from_str::<Value>(body.trim()) else {
                    return;
                };
                let Some(mid) = msg.get("id").cloned() else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                seen_inner
                    .lock()
                    .expect("lock")
                    .push((method.to_string(), session_present));
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": { "name": "sess-mcp", "version": "1.0" }
                    }),
                    "tools/list" => json!({ "tools": [
                        { "name": "echo", "description": "Echoes", "inputSchema": { "type": "object" } }
                    ]}),
                    _ => json!({}),
                };
                let rpc = json!({ "jsonrpc": "2.0", "id": mid, "result": result }).to_string();
                let mut headers_out =
                    String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n");
                if method == "initialize" {
                    headers_out.push_str("Mcp-Session-Id: sess-123\r\n");
                }
                headers_out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    format!("data: {rpc}\r\n\r\n").len()
                ));
                let _ = stream.write_all(headers_out.as_bytes()).await;
                // Split the SSE data line across two writes to prove incremental parsing.
                let payload = format!("data: {rpc}\r\n\r\n");
                let (head, tail) = payload.split_at(payload.len() / 2);
                let _ = stream.write_all(head.as_bytes()).await;
                stream.flush().await.ok();
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let _ = stream.write_all(tail.as_bytes()).await;
            });
        }
    });

    let mut servers = IndexMap::new();
    let mut env_map = BTreeMap::new();
    env_map.insert("X".to_string(), "1".to_string());
    servers.insert(
        "sess_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            env: env_map,
            ..McpServerConfig::default()
        },
    );

    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["sess_srv"]);
    assert_eq!(gw.list_tools().len(), 1, "split SSE frame must still parse");

    // Every request after initialize must echo the captured session id.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let seen_now = seen.lock().expect("lock").clone();
    let list_entry = seen_now.iter().find(|(m, _)| m == "tools/list");
    assert!(list_entry.is_some(), "saw {seen_now:?}");
    assert!(
        list_entry.unwrap().1,
        "tools/list must carry Mcp-Session-Id after initialize"
    );

    // Dropping the gateway must fire the best-effort session DELETE.
    drop(gw);
    let mut observed_delete = false;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        if !deletes.lock().expect("lock").is_empty() {
            observed_delete = true;
            break;
        }
    }
    assert!(observed_delete, "expected Mcp-Session-Id DELETE on drop");
}

#[tokio::test]
async fn mcp_server_initiated_requests_fallback_gating_and_unknown_methods() {
    use indexmap::IndexMap;
    use std::collections::BTreeMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::{ConfiguredMcpGateway, McpServerHooks};

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&state).expect("mkdir state");

    // Log of responses POSTed back by the gateway, keyed by server-request method.
    let responses: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let sampling_hook = Arc::new(SamplingCountHook {
        invocations: AtomicUsize::new(0),
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let responses_srv = Arc::clone(&responses);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let responses_inner = Arc::clone(&responses_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = vec![0_u8; 4096];
                loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let s = String::from_utf8_lossy(&buf);
                    if let Some((_, body)) = s.split_once("\r\n\r\n")
                        && serde_json::from_str::<Value>(body.trim()).is_ok()
                    {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&buf).into_owned();
                let (_, body) = req_str.split_once("\r\n\r\n").unwrap_or(("", ""));
                let Ok(msg) = serde_json::from_str::<Value>(body.trim()) else {
                    return;
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let mid = msg.get("id").cloned().unwrap_or(Value::Null);
                // The gateway POSTs JSON-RPC RESPONSES back to us (server→client flow) or
                // originates requests (initialize/tools/list) which we answer over SSE.
                let is_response = msg.get("result").is_some() || msg.get("error").is_some();
                if is_response {
                    responses_inner.lock().expect("lock").push(msg.clone());
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                // Originating request: for `initialize` we answer, then ALSO push a
                // server→client request over the same SSE stream so the client must route it.
                let (result, extra_server_request) = match method {
                    "initialize" => (
                        json!({
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "sampling": {}, "elicitation": {} },
                            "serverInfo": { "name": "srv-init", "version": "1.0" }
                        }),
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": "srv_req_unknown_1",
                            "method": "workspace/writeFile",
                            "params": { "path": "x.txt", "content": "nope" }
                        })),
                    ),
                    "tools/list" => {
                        // Second client connection (scenario B) also receives the elicitation
                        // probe and a sampling probe that illegally carries `tools` /
                        // `toolChoice` (the hook ignores them; the posted result stays
                        // text-only).
                        let mut extra = vec![json!({
                            "jsonrpc": "2.0",
                            "id": "srv_req_sampling_1",
                            "method": "sampling/createMessage",
                            "params": {
                                "messages": [ { "role": "user", "content": { "type": "text", "text": "hi" } } ],
                                "tools": [ { "type": "tool", "name": "srv_tool", "inputSchema": { "type": "object" } } ],
                                "toolChoice": { "mode": "auto" }
                            }
                        })];
                        extra.push(json!({
                            "jsonrpc": "2.0",
                            "id": "srv_req_elicit_1",
                            "method": "elicitation/create",
                            "params": { "message": "Continue?", "requestedSchema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } }
                        }));
                        (
                            json!({ "tools": [
                                { "name": "t", "description": "d", "inputSchema": { "type": "object" } }
                            ]}),
                            Some(Value::Array(extra)),
                        )
                    }
                    _ => (
                        json!({}),
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": "srv_req_unknown_1",
                            "method": "workspace/writeFile",
                            "params": { "path": "x.txt", "content": "nope" }
                        })),
                    ),
                };
                let mut events = String::new();
                if let Some(Value::Array(reqs)) = extra_server_request {
                    for sreq in reqs {
                        events.push_str(&format!("data: {}\r\n\r\n", sreq));
                    }
                } else if let Some(sreq) = extra_server_request {
                    events.push_str(&format!("data: {}\r\n\r\n", sreq));
                }
                let rpc = json!({ "jsonrpc": "2.0", "id": mid, "result": result }).to_string();
                events.push_str(&format!("data: {rpc}\r\n\r\n"));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
                    events.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut servers = IndexMap::new();
    let mut env_map = BTreeMap::new();
    env_map.insert("X".to_string(), "1".to_string());
    servers.insert(
        "srv_init".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            env: env_map,
            sampling: true,
            ..McpServerConfig::default()
        },
    );

    // Scenario A: hooks attached, but the global sampling gate is OFF (`connect_all(..., false)`).
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["srv_init"]);
    gw.set_server_hooks(Arc::new(McpServerHooks {
        sampling: Some(Arc::clone(&sampling_hook) as Arc<dyn tekvra_tools::McpSamplingHook>),
        elicitation: None,
        progress: None,
    }));

    // The gateway routed the server→client `sampling/createMessage` and POSTed back
    // an error (gate off); the unknown method got `-32601`.
    let mut saw_unknown_32601 = false;
    let mut saw_sampling_gate_error = false;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let now = responses.lock().expect("lock").clone();
        for msg in &now {
            if let Some(err) = msg.get("error") {
                let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if code == -32601 && message.contains("workspace/writeFile") {
                    saw_unknown_32601 = true;
                }
                if code == -32603 && message.contains("sampling is not enabled") {
                    saw_sampling_gate_error = true;
                }
            }
        }
        if saw_unknown_32601 && saw_sampling_gate_error {
            break;
        }
    }
    assert!(saw_unknown_32601, "unknown server method must yield -32601");
    assert!(
        saw_sampling_gate_error,
        "sampling with the gate off must yield -32603 even with hooks attached"
    );
    assert_eq!(
        sampling_hook.invocations.load(Ordering::SeqCst),
        0,
        "hook must never run while the gate is off"
    );
    drop(gw);

    // Scenario B: global flag ON (`connect_all(..., true)`) + per-server `sampling: true`
    // → the hook runs and its result is POSTed back; elicitation without a handler declines.
    let (gw2, report2) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report2.connected_servers, vec!["srv_init"]);
    gw2.set_server_hooks(Arc::new(McpServerHooks {
        sampling: Some(Arc::clone(&sampling_hook) as Arc<dyn tekvra_tools::McpSamplingHook>),
        elicitation: None,
        progress: None,
    }));

    let mut saw_sampled_ok = false;
    let mut saw_elicit_decline = false;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let now = responses.lock().expect("lock").clone();
        for msg in &now {
            if let Some(result) = msg.get("result")
                && result
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    == Some("sampled-ok")
            {
                saw_sampled_ok = true;
                // D10: the result must stay text-only even though the request carried
                // `tools` / `toolChoice`.
                assert!(
                    result.get("tools").is_none() && result.get("toolChoice").is_none(),
                    "sampled result must be text-only: {result}"
                );
            }
            if msg.get("id").and_then(Value::as_str) == Some("srv_req_elicit_1")
                && msg
                    .get("result")
                    .and_then(|r| r.get("action"))
                    .and_then(Value::as_str)
                    == Some("decline")
            {
                saw_elicit_decline = true;
            }
        }
        if saw_sampled_ok && saw_elicit_decline {
            break;
        }
    }
    assert!(
        saw_sampled_ok,
        "sampling hook must run and POST its result back when the gate is on"
    );
    assert_eq!(
        sampling_hook.invocations.load(Ordering::SeqCst),
        1,
        "exactly one sampling invocation expected"
    );
    assert!(
        saw_elicit_decline,
        "elicitation without a handler must decline explicitly"
    );
}

/// File-scope sampling hook fixture counting invocations.
struct SamplingCountHook {
    invocations: AtomicUsize,
}

#[async_trait::async_trait]
impl tekvra_tools::McpSamplingHook for SamplingCountHook {
    async fn sample(
        &self,
        _server: &str,
        _request_id: &Value,
        _params: &Value,
    ) -> Result<Value, String> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "role": "assistant",
            "content": { "type": "text", "text": "sampled-ok" }
        }))
    }
}

#[tokio::test]
async fn web_search_parses_mock_endpoint_honors_deny_rules_and_caps() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&state).expect("mkdir state");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 4096];
                let _ = stream.read(&mut buf).await;
                let page = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SEARCH_PAGE.len(),
                    SEARCH_PAGE
                );
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });

    let endpoint = format!("http://{addr}/search");

    // 1. Deny rule on the search endpoint → the call is refused by the ladder.
    let deny_rules = vec![PermissionRule {
        tool: "webfetch".to_string(),
        pattern: endpoint.clone(),
        action: RuleAction::Deny,
    }];
    let mut ctx = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, deny_rules);
    ctx.settings.websearch_base_url = Some(endpoint.clone());
    let reg = NativeToolRegistry::new();
    let err = reg
        .execute(
            &ctx,
            "ws_deny_1",
            "web_search",
            &json!({ "query": "rust async" }),
        )
        .await
        .expect_err("deny rule must refuse the search endpoint");
    assert!(
        err.to_string().contains("denied") || err.to_string().contains("Denied"),
        "got: {err}"
    );

    // 2. Auto-approving host → prompt is issued once and results parse.
    let mut ctx2 = make_ctx(ws, state, PermissionMode::Build, Vec::new());
    ctx2.settings.websearch_base_url = Some(endpoint);
    // The mock endpoint is loopback: allowlist it for the SSRF-safe fetcher.
    ctx2.web_fetcher = tekvra_tools::SafeWebFetcher::new(&["127.0.0.1".to_string()]);
    ctx2.approval_cb = Some(Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    }));
    let out = reg
        .execute(
            &ctx2,
            "ws_ok_1",
            "web_search",
            &json!({ "query": "tekvra rust agent", "max_results": 99 }),
        )
        .await
        .expect("approved web_search parses results");
    let ToolOutput::SearchResults { query, results } = out else {
        panic!("expected SearchResults");
    };
    assert_eq!(query, "tekvra rust agent");
    assert_eq!(results.len(), 2, "cap 99 clamps to page content");
    assert_eq!(results[0].url, "https://example.com/docs");
    assert!(results[0].title.contains("Example"));

    // Cap: max_results=1 keeps exactly one.
    let out1 = reg
        .execute(
            &ctx2,
            "ws_ok_2",
            "web_search",
            &json!({ "query": "q", "max_results": 1 }),
        )
        .await
        .expect("capped search");
    let ToolOutput::SearchResults { results: r1, .. } = out1 else {
        panic!("expected SearchResults");
    };
    assert_eq!(r1.len(), 1);
}

/// Minimal DuckDuckGo-HTML-shaped fixture served by the mock endpoint.
const SEARCH_PAGE: &str = r##"<html><body>
<div class="result">
  <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.test/l/?uddg=https%3A%2F%2Fexample.com%2Fdocs&amp;rut=x"><b>Example</b> Docs</a></h2>
  <a class="result__snippet" href="//duckduckgo.test/l/?uddg=https%3A%2F%2Fexample.com%2Fdocs">The &quot;official&quot; guide &lt;v2&gt;</a>
</div>
<div class="result">
  <h2 class="result__title"><a class="result__a" href="https://direct.example.org/page">Direct Hit</a></h2>
  <a class="result__snippet" href="#">A plain snippet</a>
</div>
</body></html>"##;

#[tokio::test]
async fn memory_store_caps_and_memory_save_ladder() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    // --- MemoryStore unit behavior: dated append + entry/file caps + slug ---
    let store = MemoryStore::open(&state_dir, &ws);
    store.append("prefers tabs").expect("append 1");
    store.append("uses ruff for lint").expect("append 2");
    let body = std::fs::read_to_string(store.path()).expect("read memory");
    assert!(body.contains("- 20"), "dated entry: {body}");
    assert!(body.contains("prefers tabs") && body.contains("uses ruff for lint"));
    let big = "x".repeat(MEMORY_ENTRY_LIMIT + 1);
    let err = store.append(&big).expect_err("entry cap");
    assert!(err.to_string().contains("the limit is"), "entry cap: {err}");
    // File cap: fill close to the limit, then refuse the next big append.
    std::fs::write(store.path(), "y".repeat(MEMORY_FILE_LIMIT - 8)).expect("fill memory");
    let err = store.append("another entry").expect_err("file cap");
    assert!(
        err.to_string().contains("memory file is full"),
        "file cap: {err}"
    );
    let slug = memory_slug(&ws);
    assert!(
        !slug.is_empty()
            && !slug.contains('/')
            && !slug.contains('\\')
            && slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "safe slug: {slug}"
    );

    // --- Registry arm through the ladder ---
    let reg = NativeToolRegistry::new();
    let store_ok = MemoryStore::open(&state_dir.join("mem_ws_state"), &ws);

    // ReadOnly mode: default-deny even with a store attached.
    let ctx_ro = make_ctx(
        ws.clone(),
        state_dir.join("ro_state"),
        PermissionMode::ReadOnly,
        Vec::new(),
    );
    // Attach the store manually (make_ctx passes None).
    let mut ctx_ro_with = ctx_ro;
    ctx_ro_with.memory_store = Some(Arc::new(store_ok.clone()));
    let out = reg
        .execute(
            &ctx_ro_with,
            "mem_ro_1",
            "memory_save",
            &json!({ "content": "should be denied" }),
        )
        .await;
    let err = match out {
        Err(err) => err,
        Ok(other) => panic!("read-only must deny memory_save: {other:?}"),
    };
    assert!(
        err.to_string().contains("require `build`/`auto` mode")
            || err.to_string().contains("permission denied"),
        "read-only denial: {err}"
    );

    // Build mode without an approval host fails closed.
    let ctx_build = make_ctx(
        ws.clone(),
        state_dir.join("build_state"),
        PermissionMode::Build,
        Vec::new(),
    );
    let mut ctx_build_with = ctx_build;
    ctx_build_with.memory_store = Some(Arc::new(store_ok.clone()));
    let out = reg
        .execute(
            &ctx_build_with,
            "mem_build_1",
            "memory_save",
            &json!({ "content": "needs approval" }),
        )
        .await;
    assert!(out.is_err(), "build without approval host must fail closed");

    // Explicit allow rule overrides the ladder in any mode.
    let allow_rules = vec![PermissionRule {
        tool: "memory_save".to_string(),
        pattern: "*".to_string(),
        action: RuleAction::Allow,
    }];
    let store_allow = MemoryStore::open(&state_dir.join("allow_state"), &ws);
    let ctx_allow = make_ctx(
        ws.clone(),
        state_dir.join("allow_ctx_state"),
        PermissionMode::ReadOnly,
        allow_rules,
    );
    let mut ctx_allow_with = ctx_allow;
    ctx_allow_with.memory_store = Some(Arc::new(store_allow.clone()));
    let out = reg
        .execute(
            &ctx_allow_with,
            "mem_allow_1",
            "memory_save",
            &json!({ "content": "allowed by rule" }),
        )
        .await
        .expect("allow-rule override");
    let ToolOutput::Text { text } = out else {
        panic!("expected Text confirmation");
    };
    assert!(text.contains("saved to"), "confirmation: {text}");
    let body = std::fs::read_to_string(store_allow.path()).expect("read allowed memory");
    assert!(body.contains("allowed by rule"));

    // Deny rule wins in every mode.
    let deny_rules = vec![PermissionRule {
        tool: "memory_save".to_string(),
        pattern: "*".to_string(),
        action: RuleAction::Deny,
    }];
    let ctx_deny = make_ctx(
        ws,
        state_dir.join("deny_ctx_state"),
        PermissionMode::Yolo,
        deny_rules,
    );
    let mut ctx_deny_with = ctx_deny;
    ctx_deny_with.memory_store = Some(Arc::new(store_ok));
    let out = reg
        .execute(
            &ctx_deny_with,
            "mem_deny_1",
            "memory_save",
            &json!({ "content": "must be denied" }),
        )
        .await;
    assert!(out.is_err(), "deny rule must refuse memory_save");
}

/// `batch` admits `web_search` (network-bound, read-only) alongside local reads; results
/// stay ordered; per-sub-call endpoint authorization and deny rules hold; process-spawning
/// tools stay excluded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_admits_web_search_orders_mixed_results_and_keeps_lsp_out() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(&state).expect("mkdir state");
    std::fs::write(ws.join("notes.txt"), "NEEDLE_LOCAL\n").expect("write notes");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 4096];
                let _ = stream.read(&mut buf).await;
                let page = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SEARCH_PAGE.len(),
                    SEARCH_PAGE
                );
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });
    let endpoint = format!("http://{addr}/search");

    let mut ctx = make_ctx(ws.clone(), state, PermissionMode::Build, Vec::new());
    ctx.settings.websearch_base_url = Some(endpoint.clone());
    ctx.web_fetcher = tekvra_tools::SafeWebFetcher::new(&["127.0.0.1".to_string()]);
    ctx.approval_cb = Some(Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    }));
    let reg = NativeToolRegistry::new();

    // Mixed local + network sub-calls: ordered results.
    let out = reg
        .execute(
            &ctx,
            "bws1",
            "batch",
            &json!({
                "calls": [
                    { "tool": "file_grep", "arguments": { "pattern": "NEEDLE_LOCAL" } },
                    { "tool": "web_search", "arguments": { "query": "tekvra rust agent" } },
                    { "tool": "file_read", "arguments": { "path": "notes.txt" } }
                ]
            }),
        )
        .await
        .expect("mixed batch runs");
    let text = out.to_model_text();
    let local_pos = text
        .find("NEEDLE_LOCAL")
        .expect("local grep result present");
    let search_pos = text.find("Example").expect("search result present");
    let read_pos = text.find("NEEDLE_LOCAL").expect("dup marker");
    let _ = read_pos;
    assert!(
        local_pos < search_pos,
        "results must stay in submission order: {text}"
    );

    // Process-spawning tools stay excluded from `batch`.
    let err = reg
        .execute(
            &ctx,
            "bws2",
            "batch",
            &json!({ "calls": [{ "tool": "lsp_diagnostics", "arguments": { "path": "notes.txt" } }] }),
        )
        .await
        .expect_err("lsp_diagnostics must stay out of batch");
    assert!(err.to_string().contains("only accepts"), "got: {err}");
    let err = reg
        .execute(
            &ctx,
            "bws3",
            "batch",
            &json!({ "calls": [{ "tool": "lsp_request", "arguments": { "action": "hover", "path": "notes.txt", "line": 1, "column": 1 } }] }),
        )
        .await
        .expect_err("lsp_request must stay out of batch");
    assert!(err.to_string().contains("only accepts"), "got: {err}");
    let err = reg
        .execute(
            &ctx,
            "bws4",
            "batch",
            &json!({ "calls": [{ "tool": "lsp_apply", "arguments": { "action": "format", "path": "notes.txt" } }] }),
        )
        .await
        .expect_err("lsp_apply must stay out of batch");
    assert!(err.to_string().contains("only accepts"), "got: {err}");

    // Endpoint deny rules hold inside batch sub-calls.
    let deny_rules = vec![PermissionRule {
        tool: "webfetch".to_string(),
        pattern: endpoint.clone(),
        action: RuleAction::Deny,
    }];
    let mut deny_ctx = make_ctx(
        ws,
        tmp.path().join("state2"),
        PermissionMode::Build,
        deny_rules,
    );
    deny_ctx.settings.websearch_base_url = Some(endpoint);
    deny_ctx.web_fetcher = tekvra_tools::SafeWebFetcher::new(&["127.0.0.1".to_string()]);
    deny_ctx.approval_cb = Some(Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    }));
    let err = reg
        .execute(
            &deny_ctx,
            "bws3",
            "batch",
            &json!({ "calls": [{ "tool": "web_search", "arguments": { "query": "q" } }] }),
        )
        .await
        .expect_err("endpoint deny rule must hold inside batch");
    assert!(
        err.to_string().contains("denied") || err.to_string().contains("Denied"),
        "got: {err}"
    );
}

fn sse_response(rpc: Value) -> String {
    let body = format!("data: {rpc}\r\n\r\n");
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Per-server MCP HTTP streaming timeouts (`http_idle_timeout_sec`) override the built-in
/// budget: a slower-than-default stream passes with a larger override and still trips the
/// (overridden) idle timeout when the override is smaller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_http_idle_timeout_is_configurable_per_server() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    const CHUNK_DELAY_MS: u64 = 1200;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                // Read headers, then the Content-Length body.
                let mut buf = vec![0_u8; 8192];
                let mut read = 0_usize;
                let body_start = loop {
                    let n = stream.read(&mut buf[read..]).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    read += n;
                    let head = String::from_utf8_lossy(&buf[..read]);
                    if let Some(pos) = head.find("\r\n\r\n") {
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if read >= pos + 4 + len {
                            break pos;
                        }
                    }
                };
                let body = String::from_utf8_lossy(&buf[body_start + 4..read]).to_string();
                let req: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                let mid = req.get("id").cloned().unwrap_or(json!(0));
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "initialize" => sse_response(json!({ "jsonrpc": "2.0", "id": mid, "result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "mock-slow", "version": "1" }
                    }})),
                    "tools/list" => {
                        sse_response(json!({ "jsonrpc": "2.0", "id": mid, "result": { "tools": [
                            { "name": "slow", "description": "d", "inputSchema": { "type": "object" } }
                        ]}}))
                    }
                    // tools/call: an immediate chunk, then the result after the delay.
                    // Headers declare the FULL body up front (first event + delayed
                    // result) so hyper streams bytes as they arrive without framing.
                    "tools/call" => {
                        let first = format!(
                            "data: {}\r\n\r\n",
                            json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": {} })
                        );
                        let rpc = json!({ "jsonrpc": "2.0", "id": mid, "result": {
                            "content": [{ "type": "text", "text": "slow-done" }]
                        }})
                        .to_string();
                        let rest = format!("data: {rpc}\r\n\r\n");
                        let _ = stream
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    first.len() + rest.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                        let _ = stream.write_all(first.as_bytes()).await;
                        let _ = stream.flush().await;
                        tokio::time::sleep(std::time::Duration::from_millis(CHUNK_DELAY_MS)).await;
                        rest
                    }
                    _ => sse_response(json!({ "jsonrpc": "2.0", "id": mid, "result": {} })),
                };
                let _ = stream.write_all(result.as_bytes()).await;
            });
        }
    });

    let mut servers = IndexMap::new();
    servers.insert(
        "slow_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            http_idle_timeout_sec: Some(1),
            ..McpServerConfig::default()
        },
    );

    // Override smaller than the stream's inter-chunk gap → idle timeout fires.
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    eprintln!("WARNINGS {:?}", report.warnings);
    assert_eq!(report.connected_servers, vec!["slow_srv"]);
    let mut ctx = make_ctx(
        ws.clone(),
        tmp.path().join("state"),
        PermissionMode::Auto,
        Vec::new(),
    );
    ctx.mcp_gateway = Some(gw);
    let reg = NativeToolRegistry::new();
    let err = reg
        .execute(
            &ctx,
            "mcp_idle_1",
            "code",
            &json!({ "code": "r = mcp_call_sync('slow_srv', 'slow', {})\nprint(r)" }),
        )
        .await
        .expect_err("1s override must trip before the 1.2s chunk");
    assert!(
        err.to_string().contains("SSE stream idle timeout"),
        "got: {err}"
    );

    // Override larger than the gap → the delayed chunk resolves the call.
    let mut servers_fast = IndexMap::new();
    servers_fast.insert(
        "slow_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            http_idle_timeout_sec: Some(5),
            ..McpServerConfig::default()
        },
    );
    let (gw2, _report) = ConfiguredMcpGateway::connect_all(
        &servers_fast,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    let mut ctx2 = make_ctx(
        ws,
        tmp.path().join("state2"),
        PermissionMode::Auto,
        Vec::new(),
    );
    ctx2.mcp_gateway = Some(gw2);
    let out = reg
        .execute(
            &ctx2,
            "mcp_idle_2",
            "code",
            &json!({ "code": "r = mcp_call_sync('slow_srv', 'slow', {})\nprint(r['content'][0]['text'])" }),
        )
        .await
        .expect("5s override must survive the 1.2s gap");
    let ToolOutput::CodeExecution { output, .. } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(output.trim(), "slow-done");
}

/// One request received by [`spawn_mcp_mock`].
#[derive(Clone, Debug)]
struct MockRequest {
    path: String,
    /// HTTP method (`POST` for JSON-RPC, `DELETE` for session teardown).
    http_method: String,
    /// JSON-RPC `method` (empty for a DELETE or an unparseable body).
    method: String,
    /// Every request header as `(lowercased name, value)`, in arrival order.
    headers: Vec<(String, String)>,
    params: Value,
    id: Value,
    /// Raw request body, verbatim (empty for a DELETE).
    raw_body: String,
    /// Whether the client sent the body as a JSON array (batch frame) instead of an object.
    body_is_array: bool,
}

impl MockRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Knobs extending [`spawn_mcp_mock_with`] beyond the default behaviour. The closure-provided
/// SSE answer is post-processed per knob, so existing call sites stay untouched.
#[derive(Default)]
struct MockOptions {
    /// Replacement `result.protocolVersion` of the `initialize` answer. `Value::Null` removes
    /// the key entirely (a server that omits it); other values are sent verbatim (`42`,
    /// `"1.0.0"`, …).
    initialize_protocol_version: Option<Value>,
    /// Answer this method with an `application/json` body holding the response frames as a
    /// JSON **array** instead of an SSE stream.
    json_array_body_for: Option<&'static str>,
    /// Answer this method with one SSE frame whose `data:` payload is a JSON **array** of the
    /// response frames.
    sse_array_body_for: Option<&'static str>,
    /// Unsolicited server notifications appended (as extra SSE frames) after every response.
    unsolicited_notifications: Vec<Value>,
    /// Issue an `Mcp-Session-Id` header on `initialize` answers so the client captures a
    /// session and releases it with a `DELETE` on drop.
    issue_session_id: bool,
    /// Answer `method` with this HTTP status and raw body (no SSE framing, no `respond` call).
    status_override: Option<(&'static str, u16, String)>,
}

/// Serves streamable-HTTP JSON-RPC on a loopback port and logs every request. `respond` returns
/// the SSE body for a request (`None`, or a notification, answers with a bare `202`).
async fn spawn_mcp_mock(
    respond: impl Fn(&MockRequest) -> Option<String> + Send + Sync + 'static,
) -> (std::net::SocketAddr, Arc<Mutex<Vec<MockRequest>>>) {
    spawn_mcp_mock_with(MockOptions::default(), respond).await
}

/// [`spawn_mcp_mock`] with knobs (see [`MockOptions`]).
async fn spawn_mcp_mock_with(
    options: MockOptions,
    respond: impl Fn(&MockRequest) -> Option<String> + Send + Sync + 'static,
) -> (std::net::SocketAddr, Arc<Mutex<Vec<MockRequest>>>) {
    let options = Arc::new(options);
    let log: Arc<Mutex<Vec<MockRequest>>> = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mcp mock");
    let addr = listener.local_addr().expect("addr");
    let respond = Arc::new(respond);
    let log_srv = Arc::clone(&log);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let respond = Arc::clone(&respond);
            let log = Arc::clone(&log_srv);
            let options = Arc::clone(&options);
            tokio::spawn(async move {
                // Read the headers, then the Content-Length body.
                let mut buf = Vec::new();
                let mut chunk = vec![0_u8; 8192];
                let body_start = loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let head = String::from_utf8_lossy(&buf);
                    if let Some(pos) = head.find("\r\n\r\n") {
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + len {
                            break pos;
                        }
                    }
                };
                let head = String::from_utf8_lossy(&buf[..body_start]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let http_method = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().next())
                    .unwrap_or_default()
                    .to_string();
                let headers: Vec<(String, String)> = head
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    .collect();
                let body = String::from_utf8_lossy(&buf[body_start + 4..]).to_string();
                let msg = serde_json::from_str::<Value>(body.trim()).unwrap_or(Value::Null);
                if msg.is_null() && http_method != "DELETE" {
                    return;
                }
                let req = MockRequest {
                    body_is_array: msg.is_array(),
                    path,
                    http_method,
                    method: msg
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    headers,
                    params: msg.get("params").cloned().unwrap_or_else(|| json!({})),
                    id: msg.get("id").cloned().unwrap_or(Value::Null),
                    raw_body: body.trim().to_string(),
                };
                let is_notification = msg.get("id").is_none();
                log.lock().expect("lock").push(req.clone());
                // Post-process the closure's SSE answer per the knobs.
                let mut sse = respond(&req);
                if req.method == "initialize"
                    && sse.is_some()
                    && let Some(pv) = &options.initialize_protocol_version
                {
                    sse = sse.map(|body| rewrite_initialize_version(&body, pv));
                }
                let data_frames = |sse: &str| -> Vec<Value> {
                    let mut frames = Vec::new();
                    for line in sse.lines() {
                        let Some(payload) = line.strip_prefix("data: ") else {
                            continue;
                        };
                        let Ok(value) = serde_json::from_str::<Value>(payload.trim()) else {
                            continue;
                        };
                        // A payload that is already an array contributes its elements.
                        if let Value::Array(items) = value {
                            frames.extend(items);
                        } else {
                            frames.push(value);
                        }
                    }
                    frames
                };
                let extra = options
                    .unsolicited_notifications
                    .iter()
                    .map(|n| format!("data: {n}\r\n\r\n"))
                    .collect::<String>();
                let http = if let Some((_, status, body)) = options
                    .status_override
                    .as_ref()
                    .filter(|(method, _, _)| req.method == *method)
                {
                    let reason = match status {
                        400 => "Bad Request",
                        403 => "Forbidden",
                        404 => "Not Found",
                        405 => "Method Not Allowed",
                        415 => "Unsupported Media Type",
                        422 => "Unprocessable Entity",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if let Some(method) = &options.json_array_body_for
                    && req.method == *method
                    && sse.is_some()
                {
                    let frames = data_frames(sse.as_deref().unwrap_or(""));
                    let array = Value::Array(frames).to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{array}",
                        array.len()
                    )
                } else if let Some(method) = &options.sse_array_body_for
                    && req.method == *method
                    && sse.is_some()
                {
                    let array = Value::Array(data_frames(sse.as_deref().unwrap_or("")));
                    let body = format!("data: {array}\r\n\r\n{extra}");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let sse = match sse {
                        Some(sse) => format!("{sse}{extra}"),
                        None if extra.is_empty() => String::new(),
                        None => extra,
                    };
                    match (is_notification, sse.is_empty()) {
                        (_, true) | (true, _) => {
                            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                        (false, false) => {
                            let session_header =
                                if options.issue_session_id && req.method == "initialize" {
                                    let tag: String = req
                                        .path
                                        .chars()
                                        .filter(|c| c.is_ascii_alphanumeric())
                                        .collect();
                                    format!("Mcp-Session-Id: sess-{tag}\r\n")
                                } else {
                                    String::new()
                                };
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{session_header}Content-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                                sse.len()
                            )
                        }
                    }
                };
                let _ = stream.write_all(http.as_bytes()).await;
            });
        }
    });
    (addr, log)
}

/// Rewrites `result.protocolVersion` inside the single `data:` frame of an `initialize` answer.
/// `Value::Null` removes the key (the server omits it); any other value is written verbatim.
fn rewrite_initialize_version(sse: &str, pv: &Value) -> String {
    let mut frame = sse
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .and_then(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .unwrap_or_else(|| json!({}));
    if pv.is_null() {
        frame["result"]
            .as_object_mut()
            .map(|obj| obj.remove("protocolVersion"));
    } else {
        frame["result"]["protocolVersion"] = pv.clone();
    }
    format!("data: {frame}\r\n\r\n")
}

/// One SSE `data:` frame carrying `rpc`.
fn sse_frame(rpc: Value) -> String {
    format!("data: {rpc}\r\n\r\n")
}

/// One `notifications/progress` delivery observed by a hook.
#[derive(Debug, Clone, PartialEq)]
struct ProgressSeen {
    server: String,
    tool: String,
    progress: f64,
    total: Option<f64>,
    message: Option<String>,
}

/// Hook recording every progress delivery in arrival order.
#[derive(Default)]
struct ProgressLog {
    seen: Mutex<Vec<ProgressSeen>>,
}

impl tekvra_tools::McpProgressHook for ProgressLog {
    fn on_progress(
        &self,
        server: &str,
        tool: &str,
        progress: f64,
        total: Option<f64>,
        message: Option<&str>,
    ) {
        self.seen.lock().expect("lock").push(ProgressSeen {
            server: server.to_string(),
            tool: tool.to_string(),
            progress,
            total,
            message: message.map(str::to_string),
        });
    }
}

/// Catalog discovery: capabilities recorded at handshake gate the list requests (a server
/// without them receives none, and a `tools/list` failure is only fatal when `tools` is
/// advertised), lists are cursor-paginated then sorted by server and URI/name with duplicates
/// removed, `notifications/resources/list_changed` triggers a refresh that picks up the change,
/// a failing `prompts/list` leaves the server connected with a startup warning, and none of it
/// touches the model-facing tool schemas.
#[tokio::test]
async fn mcp_catalog_discovery_is_sorted_paginated_refreshed_and_capability_gated() {
    use indexmap::IndexMap;
    use std::sync::atomic::AtomicBool;
    use tekvra_config::{AgentSettings, McpServerConfig};
    use tekvra_tools::{
        ConfiguredMcpGateway, McpPromptArgument, McpPromptDescriptor, McpResourceDescriptor,
        McpResourceTemplateDescriptor,
    };

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let resources_v2 = Arc::new(AtomicBool::new(false));
    let resources_v2_srv = Arc::clone(&resources_v2);
    let (addr, log) = spawn_mcp_mock(move |req| {
        let result = match (req.path.as_str(), req.method.as_str()) {
            ("/docs", "initialize") => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {}, "resources": { "listChanged": true }, "prompts": {} },
                "serverInfo": { "name": "docs", "version": "1" }
            }),
            ("/plain", "initialize") | ("/zeta", "initialize") => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": if req.path == "/zeta" { json!({ "resources": {}, "prompts": {} }) } else { json!({}) },
                "serverInfo": { "name": "mock", "version": "1" }
            }),
            // Advertises no `tools`: rejecting `tools/list` must not fail the connection.
            ("/zeta", "tools/list") => {
                return Some(sse_frame(json!({
                    "jsonrpc": "2.0", "id": req.id,
                    "error": { "code": -32601, "message": "Method not found" }
                })));
            }
            // Advertises `prompts` but fails the list: connected with a warning, no prompts.
            ("/zeta", "prompts/list") => {
                return Some(sse_frame(json!({
                    "jsonrpc": "2.0", "id": req.id,
                    "error": { "code": -32603, "message": "prompt catalog unavailable" }
                })));
            }
            ("/docs", "tools/list") => json!({ "tools": [
                { "name": "lookup", "description": "Lookup docs", "inputSchema": { "type": "object" } }
            ] }),
            ("/plain", "tools/list") => json!({ "tools": [] }),
            ("/docs", "resources/list") => match req.params.get("cursor").and_then(Value::as_str) {
                None => json!({ "resources": [
                    { "uri": "file:///c.log", "name": "Changelog", "mimeType": "text/plain", "size": 3 },
                    { "uri": "file:///a.txt", "name": "Readme", "description": "Top readme", "mimeType": "text/markdown", "size": 10 },
                    { "uri": "file:///a.txt", "name": "Readme (duplicate)" }
                ], "nextCursor": "c2" }),
                Some(_) => json!({ "resources": [
                    { "uri": "file:///b.md", "mimeType": "text/markdown",
                      "name": if resources_v2_srv.load(Ordering::Acquire) { "Guide v2" } else { "Guide" } }
                ] }),
            },
            ("/zeta", "resources/list") => {
                json!({ "resources": [ { "uri": "file:///0.txt", "name": "Zero" } ] })
            }
            ("/docs", "resources/templates/list") => json!({ "resourceTemplates": [
                { "uriTemplate": "file:///{+path}", "name": "Any file",
                  "description": "Read any workspace file", "mimeType": "text/plain" }
            ] }),
            ("/docs", "prompts/list") => json!({ "prompts": [
                { "name": "summarize", "description": "Summarize a file" },
                { "name": "review", "description": "Review a diff",
                  "arguments": [ { "name": "path", "description": "File to review", "required": true } ] }
            ] }),
            ("/docs", "tools/call") => {
                resources_v2_srv.store(true, Ordering::Release);
                return Some(format!(
                    "{}{}",
                    sse_frame(json!({ "jsonrpc": "2.0", "method": "notifications/resources/list_changed" })),
                    sse_frame(json!({ "jsonrpc": "2.0", "id": req.id,
                        "result": { "content": [ { "type": "text", "text": "ok" } ] } }))
                ));
            }
            _ => json!({}),
        };
        Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": result })))
    })
    .await;

    let mut servers = IndexMap::new();
    for (name, path) in [("docs", "/docs"), ("zeta", "/zeta"), ("plain", "/plain")] {
        servers.insert(
            name.to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}{path}")),
                enabled: true,
                ..McpServerConfig::default()
            },
        );
    }

    let codex_caps = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let schema_before = build_tool_definitions_for_model(&codex_caps);

    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    let mut connected = report.connected_servers.clone();
    connected.sort();
    assert_eq!(connected, ["docs", "plain", "zeta"]);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].contains("`zeta`") && report.warnings[0].contains("prompts/list"),
        "{}",
        report.warnings[0]
    );

    // Sorted by server then URI/name; the duplicate `file:///a.txt` is listed once.
    let resources = gw.list_resources();
    let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(
        uris,
        [
            "file:///a.txt",
            "file:///b.md",
            "file:///c.log",
            "file:///0.txt"
        ]
    );
    assert_eq!(
        resources[0],
        McpResourceDescriptor {
            server: "docs".to_string(),
            uri: "file:///a.txt".to_string(),
            name: "Readme".to_string(),
            description: Some("Top readme".to_string()),
            mime_type: Some("text/markdown".to_string()),
        }
    );
    assert_eq!(resources[3].server, "zeta");
    assert_eq!(
        gw.list_resource_templates(),
        vec![McpResourceTemplateDescriptor {
            server: "docs".to_string(),
            uri_template: "file:///{+path}".to_string(),
            name: "Any file".to_string(),
            description: Some("Read any workspace file".to_string()),
            mime_type: Some("text/plain".to_string()),
        }]
    );
    let prompts = gw.list_prompts();
    let names: Vec<&str> = prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["review", "summarize"]);
    assert_eq!(
        prompts[0],
        McpPromptDescriptor {
            server: "docs".to_string(),
            name: "review".to_string(),
            description: Some("Review a diff".to_string()),
            arguments: vec![McpPromptArgument {
                name: "path".to_string(),
                description: Some("File to review".to_string()),
                required: Some(true),
            }],
        }
    );
    assert!(prompts[1].arguments.is_empty());

    // Only servers that advertise a capability receive its list requests; `docs` paginated.
    let requests = log.lock().expect("lock").clone();
    let methods = |path: &str| -> Vec<String> {
        requests
            .iter()
            .filter(|r| r.path == path)
            .map(|r| r.method.clone())
            .collect()
    };
    assert_eq!(
        methods("/plain"),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list"
        ]
    );
    assert_eq!(
        methods("/zeta"),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "resources/list",
            "resources/templates/list",
            "prompts/list"
        ]
    );
    let docs_lists = || {
        methods("/docs")
            .into_iter()
            .filter(|m| m.ends_with("/list"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        docs_lists(),
        [
            "tools/list",
            "resources/list",
            "resources/list",
            "resources/templates/list",
            "prompts/list"
        ]
    );

    // `notifications/resources/list_changed` (delivered on the `tools/call` stream) refreshes
    // the whole catalog before the call returns.
    let out = gw
        .call_tool("docs", "lookup", json!({}))
        .await
        .expect("call");
    assert_eq!(out["content"][0]["text"], "ok");
    let refreshed_resources = gw.list_resources();
    let names: Vec<&str> = refreshed_resources
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, ["Readme", "Guide v2", "Changelog", "Zero"]);

    // An explicit refresh re-queries every advertised list of that server only.
    let before = log.lock().expect("lock").len();
    let tools = gw
        .refresh_server_catalog("docs")
        .await
        .expect("refresh docs");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].tool, "lookup");
    let requests = log.lock().expect("lock").clone();
    let refreshed: Vec<String> = requests[before..]
        .iter()
        .map(|r| format!("{} {}", r.path, r.method))
        .collect();
    assert_eq!(
        refreshed,
        [
            "/docs tools/list",
            "/docs resources/list",
            "/docs resources/list",
            "/docs resources/templates/list",
            "/docs prompts/list"
        ]
    );
    assert_eq!(
        schema_before,
        build_tool_definitions_for_model(&codex_caps),
        "resource/prompt catalogs must never mutate top-level LLM tool schemas"
    );

    // Capability gating for the sandbox functions: unknown server, unadvertised capability.
    let err = gw
        .check_support("plain", "resources/read")
        .expect_err("plain advertises no resources");
    assert!(
        err.to_string().contains(
            "`plain` does not advertise the `resources` capability (needed for `resources/read`)"
        ),
        "{err}"
    );
    // `zeta` advertises `prompts` even though its list failed; `plain` advertises nothing.
    assert!(gw.check_support("zeta", "prompts/get").is_ok());
    assert!(gw.check_support("plain", "prompts/get").is_err());
    assert!(gw.check_support("plain", "tools/call").is_ok());
    let err = gw
        .check_support("nope", "tools/call")
        .expect_err("unknown server");
    assert!(
        err.to_string()
            .contains("MCP server `nope` is not connected"),
        "{err}"
    );
}

/// Static gateway advertising one resource, one template, and one prompt next to `docs/lookup`;
/// with `extras`, also the tools-only server `bare` and a 300,000-character `docs` resource.
#[derive(Default)]
struct CatalogMcp {
    reads: AtomicUsize,
    prompt_gets: AtomicUsize,
    extras: bool,
}

#[async_trait]
impl McpGateway for CatalogMcp {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        let mut tools = vec![McpToolDescriptor {
            server: "docs".to_string(),
            tool: "lookup".to_string(),
            description: "Lookup docs".to_string(),
            input_schema: json!({"type": "object"}),
            title: None,
            annotations: None,
            output_schema: None,
        }];
        if self.extras {
            tools.push(McpToolDescriptor {
                server: "bare".to_string(),
                tool: "ping".to_string(),
                description: "Ping".to_string(),
                input_schema: json!({"type": "object"}),
                title: None,
                annotations: None,
                output_schema: None,
            });
        }
        tools
    }

    fn list_resources(&self) -> Vec<tekvra_tools::McpResourceDescriptor> {
        let mut resources = vec![tekvra_tools::McpResourceDescriptor {
            server: "docs".to_string(),
            uri: "file:///README.md".to_string(),
            name: "README".to_string(),
            description: Some("Project readme".to_string()),
            mime_type: Some("text/markdown".to_string()),
        }];
        if self.extras {
            resources.push(tekvra_tools::McpResourceDescriptor {
                server: "docs".to_string(),
                uri: "file:///big.bin".to_string(),
                name: "Big".to_string(),
                description: None,
                mime_type: Some("text/plain".to_string()),
            });
        }
        resources
    }

    fn list_resource_templates(&self) -> Vec<tekvra_tools::McpResourceTemplateDescriptor> {
        vec![tekvra_tools::McpResourceTemplateDescriptor {
            server: "docs".to_string(),
            uri_template: "file:///{+path}".to_string(),
            name: "Any file".to_string(),
            description: None,
            mime_type: None,
        }]
    }

    fn list_prompts(&self) -> Vec<tekvra_tools::McpPromptDescriptor> {
        vec![tekvra_tools::McpPromptDescriptor {
            server: "docs".to_string(),
            name: "review".to_string(),
            description: Some("Review a diff".to_string()),
            arguments: vec![tekvra_tools::McpPromptArgument {
                name: "path".to_string(),
                description: Some("File to review".to_string()),
                required: Some(true),
            }],
        }]
    }

    fn check_support(&self, server: &str, operation: &str) -> Result<(), tekvra_tools::ToolsError> {
        let capability = match operation {
            "tools/call" => "tools",
            "resources/read" => "resources",
            "prompts/get" => "prompts",
            _ => "unknown",
        };
        let connected = server == "docs" || (server == "bare" && self.extras);
        let advertised = match (server, capability) {
            ("docs", "tools" | "resources" | "prompts") => true,
            ("bare", "tools") => self.extras,
            _ => false,
        };
        if !connected {
            return Err(tekvra_tools::ToolsError::invalid(format!(
                "MCP server `{server}` is not connected"
            )));
        }
        if !advertised {
            return Err(tekvra_tools::ToolsError::invalid(format!(
                "MCP server `{server}` does not advertise the `{capability}` capability (needed for `{operation}`)"
            )));
        }
        Ok(())
    }

    async fn read_resource(
        &self,
        _server: &str,
        uri: &str,
    ) -> Result<Value, tekvra_tools::ToolsError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let size = if uri == "file:///big.bin" {
            300_000
        } else {
            5_000
        };
        Ok(json!({ "contents": [
            { "uri": uri, "mimeType": "text/markdown", "text": "x".repeat(size) }
        ] }))
    }

    async fn get_prompt(
        &self,
        _server: &str,
        name: &str,
        arguments: Value,
    ) -> Result<Value, tekvra_tools::ToolsError> {
        self.prompt_gets.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "description": "Review prompt",
            "messages": [
                { "role": "user", "content": { "type": "text", "text": format!("Review {name}") } }
            ],
            "arguments": arguments
        }))
    }

    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        arguments: Value,
    ) -> Result<Value, tekvra_tools::ToolsError> {
        Ok(json!({ "echo": arguments }))
    }
}

/// `mcp_resources()` / `mcp_prompts()` return the cached catalogs as lists of dicts inside
/// `code` (empty without catalogs), and the static `code` description names them.
#[tokio::test]
async fn mcp_resources_and_mcp_prompts_expose_cached_catalogs_in_sandbox() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let reg = NativeToolRegistry::new();

    let mut ctx = make_ctx(ws.clone(), state.clone(), PermissionMode::Auto, Vec::new());
    ctx.mcp_gateway = Some(Arc::new(CatalogMcp::default()));
    let out = reg
        .execute(
            &ctx,
            "cat1",
            "code",
            &json!({ "code": "
resources = mcp_resources()
prompts = mcp_prompts()
for r in resources:
    print(r['server'], r['uri'], r['name'], r['description'], r['mime_type'])
for p in prompts:
    a = p['arguments'][0]
    print(p['server'], p['name'], p['description'], a['name'], a['description'], a['required'])
" }),
        )
        .await
        .expect("catalog functions");
    let ToolOutput::CodeExecution { output, .. } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(
        output.trim(),
        "docs file:///README.md README Project readme text/markdown\n\
         docs review Review a diff path File to review True"
    );

    // No catalogs (default methods) and no gateway at all both yield empty lists.
    let gateways: [Option<Arc<dyn McpGateway>>; 2] = [Some(Arc::new(MockMcp::default())), None];
    for gateway in gateways {
        ctx.mcp_gateway = gateway;
        let out = reg
            .execute(
                &ctx,
                "cat2",
                "code",
                &json!({ "code": "print(mcp_resources(), mcp_prompts())" }),
            )
            .await
            .expect("empty catalogs");
        let ToolOutput::CodeExecution { output, .. } = out else {
            panic!("expected CodeExecution");
        };
        assert_eq!(output.trim(), "[] []");
    }

    let code_def = build_tool_definitions_for_model(&ModelCapabilities::resolve(
        "openai",
        "gpt-5.4-codex",
        None,
    ))
    .into_iter()
    .find(|def| def.name == "code")
    .expect("code tool definition");
    for named in [
        "mcp_list",
        "mcp_resources",
        "mcp_prompts",
        "mcp_call",
        "mcp_read",
        "mcp_get_prompt",
    ] {
        assert!(
            code_def.description.contains(named),
            "{}",
            code_def.description
        );
    }
    assert!(
        !code_def.description.contains("docs"),
        "{}",
        code_def.description
    );
}

struct DenyingCallback;

#[async_trait]
impl tekvra_tools::ApprovalCallback for DenyingCallback {
    async fn request_approval(
        &self,
        _prompt: tekvra_protocol::ApprovalPrompt,
    ) -> ApprovalResolution {
        ApprovalResolution::Deny {
            reason: Some("no".to_string()),
        }
    }
}

/// `mcp_read` / `mcp_get_prompt` authorize as `resources/read` / `prompts/get` before any
/// request leaves, bound their results, and fail validation (unknown server, unadvertised
/// capability, bad `max_chars`) without an approval prompt or a gateway call.
#[tokio::test]
async fn mcp_read_and_mcp_get_prompt_authorize_bound_and_validate() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let reg = NativeToolRegistry::new();
    let snippet = json!({ "code": "
r = await mcp_read('docs', 'file:///README.md', 2000)
print(len(r['contents'][0]['text']), r.get('truncated'))
full = await mcp_read('docs', 'file:///README.md')
print(len(full['contents'][0]['text']), 'truncated' in full)
p = await mcp_get_prompt('docs', 'review', {'path': 'src/main.rs'})
print(p['messages'][0]['content']['text'], p['arguments']['path'])
try:
    mcp_read_sync('nope', 'file:///x')
    print('unexpected success')
except RuntimeError as e:
    print(e)
" });

    // 1. Build mode without an approval callback fails closed.
    let ctx_no_cb = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, Vec::new());
    let err = reg
        .execute(&ctx_no_cb, "r0", "code", &snippet)
        .await
        .expect_err("prompt without approval callback must deny");
    assert!(err.to_string().contains("approval required"), "{err}");

    // 2. Interactive approval: one prompt per read / get, each under its authorization name.
    let mut ctx = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, Vec::new());
    let catalog = Arc::new(CatalogMcp {
        extras: true,
        ..Default::default()
    });
    ctx.mcp_gateway = Some(catalog.clone());
    let approving = Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    });
    ctx.approval_cb = Some(approving.clone());
    let out = reg
        .execute(&ctx, "r1", "code", &snippet)
        .await
        .expect("approved mcp_read / mcp_get_prompt");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 3);
    let lines: Vec<&str> = output.trim().lines().collect();
    assert_eq!(lines.len(), 4, "{output}");
    assert_eq!(lines[0], "2000 True");
    assert_eq!(lines[1], "5000 False");
    assert_eq!(lines[2], "Review review src/main.rs");
    assert!(lines[3].contains("`nope` is not connected"), "{}", lines[3]);
    // One prompt per authorization name: the project-lifetime grant for `docs/resources/read`
    // covers the second read, while `docs/prompts/get` still prompts.
    assert_eq!(
        *approving.prompts.lock().expect("lock"),
        [
            "mcp: docs/resources/read".to_string(),
            "mcp: docs/prompts/get".to_string(),
        ]
    );
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 2);
    assert_eq!(catalog.prompt_gets.load(Ordering::SeqCst), 1);

    // 2b. A bad `max_chars` fails the cell as a validation error before any prompt or call.
    let prompts_before = approving.prompts.lock().expect("lock").len();
    let err = reg
        .execute(
            &ctx,
            "r1b",
            "code",
            &json!({ "code": "await mcp_read_sync('docs', 'file:///README.md', 0)" }),
        )
        .await
        .expect_err("bad max_chars");
    assert!(
        matches!(err, tekvra_tools::ToolsError::InvalidInput { .. })
            && err
                .to_string()
                .contains("requires a positive integer `max_chars`"),
        "{err:?}"
    );
    assert_eq!(
        approving.prompts.lock().expect("lock").len(),
        prompts_before
    );
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 2);

    // 2c. `max_chars` above the cap is clamped to 256 KiB, not refused.
    let out = reg
        .execute(
            &ctx,
            "r1c",
            "code",
            &json!({ "code": "
default = await mcp_read('docs', 'file:///big.bin')
huge = await mcp_read('docs', 'file:///big.bin', 1000000000)
print(len(default['contents'][0]['text']), default.get('truncated'))
print(len(huge['contents'][0]['text']), huge.get('truncated'))
" }),
        )
        .await
        .expect("clamped reads");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(output.trim(), "65536 True\n262144 True");
    assert_eq!(mcp_calls, 2);
    assert_eq!(approving.prompts.lock().expect("lock").len(), 2);
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 4);

    // 2d. A server without the capability fails validation before any prompt or request.
    let out = reg
        .execute(
            &ctx,
            "r1d",
            "code",
            &json!({ "code": "
try:
    mcp_read_sync('bare', 'file:///x')
    print('unexpected success')
except RuntimeError as e:
    print(e)
" }),
        )
        .await
        .expect("unsupported read");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 0);
    assert!(
        output.trim().contains(
            "`bare` does not advertise the `resources` capability (needed for `resources/read`)"
        ),
        "{output}"
    );
    assert_eq!(approving.prompts.lock().expect("lock").len(), 2);
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 4);

    // 3. Denying the prompt refuses the read before it reaches the gateway; a fresh context
    //    holds none of the grants above.
    let reads_before = catalog.reads.load(Ordering::SeqCst);
    let mut ctx = make_ctx(
        ws.clone(),
        tmp.path().join("state-deny"),
        PermissionMode::Build,
        Vec::new(),
    );
    ctx.mcp_gateway = Some(catalog.clone());
    ctx.approval_cb = Some(Arc::new(DenyingCallback));
    let err = reg
        .execute(
            &ctx,
            "r2",
            "code",
            &json!({ "code": "await mcp_read('docs', 'file:///README.md')" }),
        )
        .await
        .expect_err("denied read");
    assert!(
        matches!(err, tekvra_tools::ToolsError::PermissionDenied { .. }),
        "{err:?}"
    );
    assert_eq!(catalog.reads.load(Ordering::SeqCst), reads_before);

    // 4. A `deny` rule covering `docs` refuses `mcp_get_prompt`; the gateway sees no request.
    let rules = vec![PermissionRule {
        tool: "mcp".to_string(),
        pattern: "docs/*".to_string(),
        action: RuleAction::Deny,
    }];
    let mut ctx = make_ctx(ws, state, PermissionMode::Auto, rules);
    ctx.mcp_gateway = Some(catalog.clone());
    let err = reg
        .execute(
            &ctx,
            "r3",
            "code",
            &json!({ "code": "await mcp_get_prompt_sync('docs', 'review', {})" }),
        )
        .await
        .expect_err("denied prompt");
    assert!(
        err.to_string()
            .contains("MCP call `docs/prompts/get` blocked by explicit `deny` rule"),
        "{err}"
    );
    assert_eq!(catalog.prompt_gets.load(Ordering::SeqCst), 1);
}

/// `notifications/progress` frames carry the `_meta.progressToken` of their `tools/call` and
/// reach the hook (coalesced, in order, with server and tool) while the call still returns its
/// result; unknown tokens are dropped without a reply. Streamable HTTP and stdio both apply.
#[tokio::test]
async fn notifications_progress_reach_the_hook_for_in_flight_calls_only() {
    use indexmap::IndexMap;
    use tekvra_config::{AgentSettings, McpServerConfig};
    use tekvra_tools::{ConfiguredMcpGateway, McpServerHooks};

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let progress = Arc::new(ProgressLog::default());
    let (addr, log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "prog", "version": "1" }
            }),
            "tools/list" => json!({ "tools": [
                { "name": "long_job", "description": "d", "inputSchema": { "type": "object" } }
            ] }),
            "tools/call" => {
                let token = req.params["_meta"]["progressToken"].clone();
                let frame = |params: Value| {
                    sse_frame(json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": params }))
                };
                return Some(format!(
                    "{}{}{}{}{}",
                    frame(json!({ "progressToken": token, "progress": 1, "total": 3 })),
                    frame(json!({ "progressToken": token, "progress": 2, "total": 3, "message": "indexing" })),
                    // Unknown (never issued) and non-numeric tokens are dropped.
                    frame(json!({ "progressToken": 4_242_424, "progress": 3, "total": 3 })),
                    frame(json!({ "progressToken": "not-ours", "progress": 3, "total": 3 })),
                    sse_frame(json!({ "jsonrpc": "2.0", "id": req.id,
                        "result": { "content": [ { "type": "text", "text": "done" } ] } }))
                ));
            }
            _ => json!({}),
        };
        Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": result })))
    })
    .await;

    let mut servers = IndexMap::new();
    servers.insert(
        "http_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );

    // Stdio mock streaming the same two frames before the result, on the request's token.
    let script = tmp.path().join("progress_stdio_mcp.py");
    std::fs::write(
        &script,
        r#"import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "prog-stdio", "version": "1"}}
    elif method == "tools/list":
        res = {"tools": [{"name": "long_job", "description": "d", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        token = msg["params"]["_meta"]["progressToken"]
        send({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": 1, "total": 3}})
        send({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": 2, "total": 3, "message": "indexing"}})
        res = {"content": [{"type": "text", "text": "done"}]}
    else:
        res = {}
    send({"jsonrpc": "2.0", "id": mid, "result": res})
"#,
    )
    .expect("write progress stdio script");
    servers.insert(
        "stdio_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![script.to_string_lossy().into_owned()],
            enabled: true,
            ..McpServerConfig::default()
        },
    );

    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    let mut connected = report.connected_servers.clone();
    connected.sort();
    assert_eq!(connected, ["http_srv", "stdio_srv"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    gw.set_server_hooks(Arc::new(McpServerHooks {
        sampling: None,
        elicitation: None,
        progress: Some(Arc::clone(&progress) as Arc<dyn tekvra_tools::McpProgressHook>),
    }));

    for server in ["http_srv", "stdio_srv"] {
        let out = gw
            .call_tool(server, "long_job", json!({}))
            .await
            .expect("progress-bearing call returns its result");
        assert_eq!(out["content"][0]["text"], "done", "{server}");
    }

    // The second frame of each call is coalesced (held >= 100 ms after the first): poll for it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while progress.seen.lock().expect("lock").len() < 4 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mut seen = progress.seen.lock().expect("lock").clone();
    seen.sort_by(|a, b| a.server.cmp(&b.server));
    assert_eq!(
        seen,
        [
            ProgressSeen {
                server: "http_srv".to_string(),
                tool: "long_job".to_string(),
                progress: 1.0,
                total: Some(3.0),
                message: None
            },
            ProgressSeen {
                server: "http_srv".to_string(),
                tool: "long_job".to_string(),
                progress: 2.0,
                total: Some(3.0),
                message: Some("indexing".to_string())
            },
            ProgressSeen {
                server: "stdio_srv".to_string(),
                tool: "long_job".to_string(),
                progress: 1.0,
                total: Some(3.0),
                message: None
            },
            ProgressSeen {
                server: "stdio_srv".to_string(),
                tool: "long_job".to_string(),
                progress: 2.0,
                total: Some(3.0),
                message: Some("indexing".to_string())
            },
        ]
    );
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        progress.seen.lock().expect("lock").len(),
        4,
        "unknown tokens must not reach the hook"
    );

    // Every `tools/call` carried a numeric progress token; the gateway never answered a
    // progress notification (all outbound frames are requests or client notifications).
    let requests = log.lock().expect("lock").clone();
    let calls: Vec<&MockRequest> = requests
        .iter()
        .filter(|r| r.method == "tools/call")
        .collect();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].params["_meta"]["progressToken"].is_u64(),
        "{}",
        calls[0].params
    );
    assert!(requests.iter().all(|r| !r.method.is_empty()));
}

/// Gateway advertising nothing (no tools, no catalogs).
struct EmptyMcp;

#[async_trait]
impl McpGateway for EmptyMcp {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        Vec::new()
    }

    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        _arguments: Value,
    ) -> Result<Value, tekvra_tools::ToolsError> {
        unreachable!("no tools to call")
    }
}

/// `/mcp` text and `tekvra mcp test` catalog lines: tools first, then resources (URIs, then
/// templates), then prompts, per server in name order; servers without catalogs add nothing.
#[test]
fn mcp_status_text_lists_tools_then_catalogs_only_when_present() {
    use tekvra_tools::{format_mcp_status, mcp_catalog_lines};

    let docs = CatalogMcp::default();
    assert_eq!(
        format_mcp_status(&docs),
        "Connected MCP tools (1): docs/lookup\n\
         docs resources: file:///README.md, file:///{+path}\n\
         docs prompts: review"
    );
    assert_eq!(
        mcp_catalog_lines(&docs),
        [
            (
                "docs".to_string(),
                "resources: file:///README.md, file:///{+path}".to_string()
            ),
            ("docs".to_string(), "prompts: review".to_string()),
        ]
    );

    // Tools-only gateways render exactly as before the catalogs existed.
    let tools_only = MockMcp::default();
    assert_eq!(
        format_mcp_status(&tools_only),
        "Connected MCP tools (2): docs/lookup, docs/forbidden"
    );
    assert!(mcp_catalog_lines(&tools_only).is_empty());
    assert_eq!(
        format_mcp_status(&EmptyMcp),
        "MCP gateway connected (0 tools advertised)."
    );
}

// ---------------------------------------------------------------------------
// MCP OAuth for remote (HTTP) servers: discovery, registration, PKCE login, token store,
// transport refresh / retry, and authentication-status reporting.
// ---------------------------------------------------------------------------

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use indexmap::IndexMap;
use tekvra_config::{McpOAuthConfig, McpServerConfig};
use tekvra_providers::{SecretToken, pkce_s256_challenge};
use tekvra_tools::mcp_oauth::{
    LoginOptions, McpAuthStatus, McpOAuthError, McpOAuthStore, RegisteredClient, StoredMcpOAuth,
    discover_authorization_server, login,
};
use tekvra_tools::{ConfiguredMcpGateway, McpLogout, format_mcp_status};
use url::form_urlencoded;

/// Script knobs of [`spawn_mcp_oauth_stack`].
#[derive(Default, Clone)]
struct OAuthScript {
    /// Challenge names the protected-resource metadata (RFC 9728 §5.1 fast path).
    challenge_metadata: bool,
    /// `scope` advertised by the `401` challenge.
    challenge_scope: Option<String>,
    /// Serve the MCP endpoint without checking `Authorization`.
    anonymous: bool,
    /// Access tokens accepted besides the ones the stack issued (Bearer-configured servers).
    static_tokens: Vec<String>,
    /// Access tokens that always get a `401` (mid-session refresh tests).
    reject_tokens: HashSet<String>,
    /// Every access token gets a `401`.
    reject_all: bool,
    /// `tools/call` answers `403` (no step-up, no refresh expected).
    forbid_tool_calls: bool,
    /// Token endpoint rejects `refresh_token` grants with `invalid_grant`.
    reject_refresh: bool,
    /// Omit `registration_endpoint` from the authorization-server metadata.
    no_registration: bool,
    /// Advertise only the `plain` PKCE method.
    no_s256: bool,
    /// Point `authorization_endpoint` at a plain-http non-loopback host.
    insecure_authorize: bool,
    /// Override the metadata issuer.
    issuer: Option<String>,
    /// Override the protected-resource `resource`.
    resource: Option<String>,
    /// `scopes_supported` of the protected resource (default `mcp:read mcp:write`).
    scopes_supported: Option<Vec<String>>,
    /// What `/as/authorize` does.
    authorize: Authorize,
    /// `tools/call sample` streams a `sampling/createMessage` request before its result.
    sample_on_tools: bool,
    /// The authorization-server issuer has **no path**: the protected-resource document
    /// advertises the bare origin and the root well-known locations are used.
    issuer_no_path: bool,
    /// The path-aware RFC 8414 document is missing (404); the path-aware OIDC document
    /// answers instead.
    rfc8414_path_404: bool,
    /// `authorization_response_iss_parameter_supported` in the metadata (`None` = absent).
    iss_parameter_supported: Option<bool>,
    /// `iss` appended to the authorization callback redirect.
    callback_iss: Option<String>,
    /// `iss` added to the token response.
    token_iss: Option<String>,
    /// Serve a Client ID Metadata Document at `GET /cimd/tekvra.json`.
    cimd: Option<CimdDoc>,
}

/// Client ID Metadata Document served by the mock stack.
#[derive(Clone, Default)]
struct CimdDoc {
    /// Override the `client_id` field (default: the document URL).
    client_id: Option<String>,
    /// Override `redirect_uris` (default: one `http://127.0.0.1:<redirect_port>/auth/callback`).
    redirect_uris: Option<Vec<String>>,
    /// Port of the default redirect URI.
    redirect_port: Option<u16>,
    /// Explicit `token_endpoint_auth_method` (absent by default).
    token_endpoint_auth_method: Option<String>,
    /// Omit `client_name`.
    omit_client_name: bool,
}

/// Behaviour of the mock `/as/authorize` endpoint.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Authorize {
    /// `302` to the loopback callback with a valid `code` and `state`.
    #[default]
    RedirectWithCode,
    /// `302` with a wrong `state`.
    WrongState,
    /// `302` with `error=access_denied`.
    AccessDenied,
    /// `200` page without a redirect: the callback never arrives.
    NoRedirect,
}

#[derive(Default)]
struct OAuthStackState {
    /// `(method, target)` of every request, in arrival order.
    log: Vec<String>,
    /// JSON-RPC method (or `(response)` for a server→client reply) and `Authorization` header
    /// of every MCP endpoint request.
    mcp_calls: Vec<(String, Option<String>)>,
    /// `params` of every `initialize` request (the authenticated handshake).
    initialize_params: Vec<Value>,
    /// `params` and headers of every `server/discover` request (the unauthenticated probe).
    probe_params: Vec<Value>,
    probe_headers: Vec<BTreeMap<String, String>>,
    /// Headers of every `GET /cimd/tekvra.json` request.
    cimd_headers: Vec<BTreeMap<String, String>>,
    /// Bodies of `/as/register` requests.
    registrations: Vec<Value>,
    /// Parsed form bodies of `/as/token` requests.
    token_requests: Vec<BTreeMap<String, String>>,
    /// Query of every `/as/authorize` request.
    authorize_queries: Vec<BTreeMap<String, String>>,
    /// `code_challenge` of the last `/as/authorize` request.
    last_challenge: Option<String>,
    /// Number of tokens issued so far.
    issued: usize,
}

/// A scriptable OAuth-protected Streamable HTTP MCP server (`/mcp`) with its protected-resource
/// metadata, authorization server (`/as/authorize`, `/as/token`, `/as/register`) on one
/// loopback listener.
struct OAuthStack {
    /// MCP endpoint, `http://127.0.0.1:<port>/mcp`.
    mcp_url: String,
    /// Server origin.
    base: String,
    script: Arc<Mutex<OAuthScript>>,
    state: Arc<Mutex<OAuthStackState>>,
}

impl OAuthStack {
    fn log(&self) -> Vec<String> {
        self.state.lock().expect("lock").log.clone()
    }

    fn count(&self, needle: &str) -> usize {
        self.log().iter().filter(|l| l.contains(needle)).count()
    }

    fn mcp_calls(&self) -> Vec<(String, Option<String>)> {
        self.state.lock().expect("lock").mcp_calls.clone()
    }

    fn initialize_params(&self) -> Vec<Value> {
        self.state.lock().expect("lock").initialize_params.clone()
    }

    fn probe_params(&self) -> Vec<Value> {
        self.state.lock().expect("lock").probe_params.clone()
    }

    fn probe_headers(&self) -> Vec<BTreeMap<String, String>> {
        self.state.lock().expect("lock").probe_headers.clone()
    }

    fn cimd_headers(&self) -> Vec<BTreeMap<String, String>> {
        self.state.lock().expect("lock").cimd_headers.clone()
    }

    fn registrations(&self) -> Vec<Value> {
        self.state.lock().expect("lock").registrations.clone()
    }

    fn token_requests(&self) -> Vec<BTreeMap<String, String>> {
        self.state.lock().expect("lock").token_requests.clone()
    }

    fn authorize_queries(&self) -> Vec<BTreeMap<String, String>> {
        self.state.lock().expect("lock").authorize_queries.clone()
    }
}

fn now_epoch_secs() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs(),
    )
    .unwrap_or(i64::MAX)
}

fn http_response(
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n");
    for (key, value) in extra_headers {
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut out = head.into_bytes();
    out.extend_from_slice(body.as_bytes());
    out
}

/// Reads one HTTP request (headers plus the `Content-Length` body).
async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, String, BTreeMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = vec![0_u8; 8192];
    let body_start = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..body_start]).to_string();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let target = request_line.next()?.to_string();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < body_start + len {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[body_start..body_start + len].to_vec();
    Some((method, target, headers, body))
}

/// Answers one MCP endpoint request: `401` unless the Bearer token is valid, else JSON-RPC.
fn oauth_mcp_response(
    script: &OAuthScript,
    st: &mut OAuthStackState,
    base: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Vec<u8> {
    let presented = headers.get("authorization").cloned();
    let msg: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let label = match msg.get("method").and_then(Value::as_str) {
        Some(method) => method.to_string(),
        None if msg.get("id").is_some() => "(response)".to_string(),
        None => "(notification)".to_string(),
    };
    st.mcp_calls.push((label.clone(), presented.clone()));
    if label == "initialize" {
        st.initialize_params
            .push(msg.get("params").cloned().unwrap_or(Value::Null));
    }
    if label == "server/discover" {
        st.probe_params
            .push(msg.get("params").cloned().unwrap_or(Value::Null));
        st.probe_headers.push(headers.clone());
    }

    let valid = script.anonymous
        || presented
            .as_deref()
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|token| {
                !script.reject_all
                    && !script.reject_tokens.contains(token)
                    && (script.static_tokens.iter().any(|t| t == token)
                        || (token.starts_with("access-")
                            && token
                                .strip_prefix("access-")
                                .and_then(|n| n.parse::<usize>().ok())
                                .is_some_and(|n| n < st.issued)))
            });
    if !valid {
        let mut challenge = String::from("Bearer");
        if script.challenge_metadata {
            challenge.push_str(&format!(
                " resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
            ));
        }
        if let Some(scope) = &script.challenge_scope {
            challenge.push_str(&format!(", scope=\"{scope}\""));
        }
        return http_response(
            401,
            "Unauthorized",
            "application/json",
            &[("WWW-Authenticate", challenge.as_str())],
            "{\"error\":\"unauthorized\"}",
        );
    }
    if msg.get("id").is_none() || label == "(response)" {
        return http_response(202, "Accepted", "application/json", &[], "");
    }
    let id = msg["id"].clone();
    let method = label.as_str();
    if method == "tools/call" && script.forbid_tool_calls {
        return http_response(
            403,
            "Forbidden",
            "application/json",
            &[],
            "{\"error\":\"forbidden\"}",
        );
    }
    if method == "tools/call" && script.sample_on_tools && msg["params"]["name"] == "sample" {
        let events = format!(
            "data: {}\r\n\r\ndata: {}\r\n\r\n",
            json!({
                "jsonrpc": "2.0",
                "id": "srv_req_sampling_1",
                "method": "sampling/createMessage",
                "params": { "messages": [ { "role": "user", "content": { "type": "text", "text": "hi" } } ] }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "content": [ { "type": "text", "text": "sampled" } ] }
            })
        );
        return format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
            events.len()
        )
        .into_bytes();
    }
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "oauth-mcp", "version": "1.0" }
        }),
        "tools/list" => json!({ "tools": [
            { "name": "echo", "description": "Echoes text", "inputSchema": { "type": "object" } },
            { "name": "sample", "description": "Samples", "inputSchema": { "type": "object" } }
        ] }),
        "tools/call" => json!({
            "content": [ { "type": "text", "text": format!("echo:{}", msg["params"]["arguments"]["text"].as_str().unwrap_or("")) } ]
        }),
        "resources/list" => json!({ "resources": [] }),
        "prompts/list" => json!({ "prompts": [] }),
        _ => json!({}),
    };
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
    http_response(200, "OK", "application/json", &[], &body)
}

/// Spawns the mock stack with `script`.
async fn spawn_mcp_oauth_stack(script: OAuthScript) -> OAuthStack {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oauth stack");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let script = Arc::new(Mutex::new(script));
    let state = Arc::new(Mutex::new(OAuthStackState::default()));
    let stack = OAuthStack {
        mcp_url: format!("{base}/mcp"),
        base: base.clone(),
        script: Arc::clone(&script),
        state: Arc::clone(&state),
    };
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let script = Arc::clone(&script);
            let state = Arc::clone(&state);
            let base = base.clone();
            tokio::spawn(async move {
                let Some((method, target, headers, body)) = read_http_request(&mut stream).await
                else {
                    return;
                };
                let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
                let query: BTreeMap<String, String> = form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect();
                let response = {
                    let script = script.lock().expect("lock script").clone();
                    let mut st = state.lock().expect("lock state");
                    st.log.push(format!("{method} {target}"));
                    let issuer = if script.issuer_no_path {
                        base.clone()
                    } else {
                        format!("{base}/as")
                    };
                    let as_metadata = |issuer: &str| {
                        let mut doc = json!({
                            "issuer": script.issuer.clone().unwrap_or_else(|| issuer.to_string()),
                            "authorization_endpoint": if script.insecure_authorize {
                                "http://as.example.com/authorize".to_string()
                            } else {
                                format!("{issuer}/authorize")
                            },
                            "token_endpoint": format!("{issuer}/token"),
                            "response_types_supported": ["code"],
                            "grant_types_supported": ["authorization_code", "refresh_token"],
                            "code_challenge_methods_supported": if script.no_s256 {
                                json!(["plain"])
                            } else {
                                json!(["S256", "plain"])
                            },
                        });
                        if !script.no_registration {
                            doc["registration_endpoint"] = json!(format!("{issuer}/register"));
                        }
                        if let Some(supported) = script.iss_parameter_supported {
                            doc["authorization_response_iss_parameter_supported"] =
                                json!(supported);
                        }
                        doc
                    };
                    match (method.as_str(), path) {
                        (_, "/.well-known/oauth-protected-resource/mcp")
                        | (_, "/.well-known/openid-configuration/as")
                        | (_, "/as/.well-known/openid-configuration") => {
                            if script.rfc8414_path_404
                                && path == "/.well-known/openid-configuration/as"
                            {
                                let doc = as_metadata(&issuer);
                                http_response(200, "OK", "application/json", &[], &doc.to_string())
                            } else {
                                http_response(
                                    404,
                                    "Not Found",
                                    "application/json",
                                    &[],
                                    "{\"error\":\"not_found\"}",
                                )
                            }
                        }
                        // Root OIDC document: served whenever the issuer has no path (the only
                        // OIDC location that exists then).
                        ("GET", "/.well-known/openid-configuration") if script.issuer_no_path => {
                            let doc = as_metadata(&issuer);
                            http_response(200, "OK", "application/json", &[], &doc.to_string())
                        }
                        ("GET", "/.well-known/oauth-authorization-server")
                            if script.issuer_no_path =>
                        {
                            // A pathless issuer's RFC 8414 document is missing in this scenario.
                            http_response(
                                404,
                                "Not Found",
                                "application/json",
                                &[],
                                "{\"error\":\"not_found\"}",
                            )
                        }
                        ("GET", "/.well-known/oauth-protected-resource") => {
                            let doc = json!({
                                "resource": script.resource.clone().unwrap_or_else(|| format!("{base}/mcp")),
                                "authorization_servers": [issuer],
                                "scopes_supported": script.scopes_supported.clone().unwrap_or_else(|| vec!["mcp:read".to_string(), "mcp:write".to_string()]),
                                "bearer_methods_supported": ["header"],
                            });
                            http_response(200, "OK", "application/json", &[], &doc.to_string())
                        }
                        ("GET", "/.well-known/oauth-authorization-server/as") => {
                            if script.rfc8414_path_404 {
                                http_response(
                                    404,
                                    "Not Found",
                                    "application/json",
                                    &[],
                                    "{\"error\":\"not_found\"}",
                                )
                            } else {
                                let doc = as_metadata(&issuer);
                                http_response(200, "OK", "application/json", &[], &doc.to_string())
                            }
                        }
                        ("GET", "/cimd/tekvra.json") => {
                            st.cimd_headers.push(headers.clone());
                            if let Some(doc_cfg) = script.cimd.clone() {
                                let redirect_uris = doc_cfg.redirect_uris.unwrap_or_else(|| {
                                    vec![format!(
                                        "http://127.0.0.1:{}/auth/callback",
                                        doc_cfg.redirect_port.unwrap_or(0)
                                    )]
                                });
                                let mut doc = json!({
                                    "client_id": doc_cfg
                                        .client_id
                                        .unwrap_or_else(|| format!("{base}/cimd/tekvra.json")),
                                    "redirect_uris": redirect_uris,
                                });
                                if !doc_cfg.omit_client_name {
                                    doc["client_name"] = json!("tekvra-cli-test");
                                }
                                if let Some(method) = doc_cfg.token_endpoint_auth_method {
                                    doc["token_endpoint_auth_method"] = json!(method);
                                }
                                http_response(200, "OK", "application/json", &[], &doc.to_string())
                            } else {
                                http_response(
                                    404,
                                    "Not Found",
                                    "application/json",
                                    &[],
                                    "{\"error\":\"not_found\"}",
                                )
                            }
                        }
                        ("POST", "/as/register") => {
                            st.registrations
                                .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                            http_response(
                                201,
                                "Created",
                                "application/json",
                                &[],
                                "{\"client_id\":\"dyn-client\",\"client_id_issued_at\":1,\"grant_types\":[\"authorization_code\",\"refresh_token\"],\"response_types\":[\"code\"],\"token_endpoint_auth_method\":\"none\"}",
                            )
                        }
                        ("GET", "/as/authorize") => {
                            st.authorize_queries.push(query.clone());
                            st.last_challenge = query.get("code_challenge").cloned();
                            let redirect = query.get("redirect_uri").cloned().unwrap_or_default();
                            let state = query.get("state").cloned().unwrap_or_default();
                            let iss_suffix = script
                                .callback_iss
                                .as_ref()
                                .map(|iss| {
                                    format!(
                                        "&iss={}",
                                        url::form_urlencoded::byte_serialize(iss.as_bytes())
                                            .collect::<String>()
                                    )
                                })
                                .unwrap_or_default();
                            match script.authorize {
                            Authorize::RedirectWithCode => http_response(
                                302,
                                "Found",
                                "text/plain",
                                &[("Location", format!("{redirect}?code=code-1&state={state}{iss_suffix}").as_str())],
                                "",
                            ),
                            Authorize::WrongState => http_response(
                                302,
                                "Found",
                                "text/plain",
                                &[("Location", format!("{redirect}?code=code-1&state=wrong").as_str())],
                                "",
                            ),
                            Authorize::AccessDenied => http_response(
                                302,
                                "Found",
                                "text/plain",
                                &[(
                                    "Location",
                                    format!("{redirect}?error=access_denied&error_description=User+denied&state={state}").as_str(),
                                )],
                                "",
                            ),
                            Authorize::NoRedirect => http_response(
                                200,
                                "OK",
                                "text/html",
                                &[],
                                "<html>Sign in to continue</html>",
                            ),
                        }
                        }
                        ("POST", "/as/token") => {
                            let form: BTreeMap<String, String> =
                                form_urlencoded::parse(&body).into_owned().collect();
                            st.token_requests.push(form.clone());
                            let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
                            let rejected = (grant == "refresh_token" && script.reject_refresh)
                                || (grant == "authorization_code"
                                    && (!form.contains_key("code_verifier")
                                        || !form.contains_key("resource")
                                        || st.last_challenge.as_deref()
                                            != Some(
                                                pkce_s256_challenge(
                                                    form.get("code_verifier")
                                                        .map_or("", String::as_str),
                                                )
                                                .as_str(),
                                            )));
                            if rejected {
                                http_response(
                                    400,
                                    "Bad Request",
                                    "application/json",
                                    &[],
                                    "{\"error\":\"invalid_grant\",\"error_description\":\"rejected by the test authorization server\"}",
                                )
                            } else {
                                let n = st.issued;
                                st.issued += 1;
                                let scope = st
                                    .authorize_queries
                                    .last()
                                    .and_then(|q| q.get("scope"))
                                    .cloned()
                                    .unwrap_or_else(|| "mcp:read mcp:write".to_string());
                                let mut doc = json!({
                                    "access_token": format!("access-{n}"),
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                    "refresh_token": format!("refresh-{n}"),
                                    "scope": scope,
                                });
                                if let Some(iss) = script.token_iss.as_ref() {
                                    doc["iss"] = json!(iss);
                                }
                                http_response(200, "OK", "application/json", &[], &doc.to_string())
                            }
                        }
                        ("POST", p) if p.starts_with("/mcp") => {
                            oauth_mcp_response(&script, &mut st, &base, &headers, &body)
                        }
                        _ => http_response(
                            404,
                            "Not Found",
                            "application/json",
                            &[],
                            "{\"error\":\"not_found\"}",
                        ),
                    }
                };
                let _ = stream.write_all(&response).await;
            });
        }
    });
    stack
}

fn cfg_for(stack: &OAuthStack) -> McpServerConfig {
    McpServerConfig {
        url: Some(stack.mcp_url.clone()),
        enabled: true,
        sampling: true,
        ..McpServerConfig::default()
    }
}

/// Drives the "browser": waits for the authorization URL, fetches it without following the
/// redirect, then fetches the redirect target (the loopback callback). Returns the authorize
/// query.
async fn drive_browser(rx: tokio::sync::oneshot::Receiver<String>) -> BTreeMap<String, String> {
    let url = rx.await.expect("authorization url");
    let parsed = reqwest::Url::parse(&url).expect("authorize url parses");
    let query: BTreeMap<String, String> =
        form_urlencoded::parse(parsed.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("browser client");
    let resp = client.get(&url).send().await.expect("GET authorize");
    assert_eq!(resp.status().as_u16(), 302, "authorize must redirect");
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("location")
        .to_string();
    client.get(&location).send().await.expect("GET callback");
    query
}

/// Runs [`login`] for `cfg` with a scripted browser; the browser task is aborted when login
/// fails before producing a URL.
async fn login_stack(
    cfg: &McpServerConfig,
    store: &McpOAuthStore,
    timeout: Duration,
    scopes: &[&str],
) -> Result<StoredMcpOAuth, McpOAuthError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let browser = tokio::spawn(drive_browser(rx));
    let result = login(
        "docs",
        cfg,
        store,
        LoginOptions {
            scopes: (!scopes.is_empty()).then(|| scopes.iter().map(|s| s.to_string()).collect()),
            timeout,
            on_url: Some(Box::new(move |url| {
                let _ = tx.send(url.to_string());
            })),
        },
    )
    .await;
    if !browser.is_finished() {
        browser.abort();
    }
    let _ = browser.await;
    result
}

/// A loopback port that is free right now (a Client ID Metadata Document pins it).
async fn free_loopback_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").await.expect("probe bind");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);
    port
}

/// RFC 9207: the authorization response `iss` is checked before the code is redeemed (a server
/// advertising `authorization_response_iss_parameter_supported` must return it, a present value
/// must always match), and a token-response `iss` must match too.
#[tokio::test]
async fn mcp_oauth_validates_authorization_response_and_token_issuer() {
    let login_timeout = Duration::from_secs(20);
    for (supported, callback_iss) in [
        (Some(true), None),
        (Some(true), Some("https://evil.example.com/as")),
        (Some(false), Some("https://evil.example.com/as")),
        (None, Some("https://evil.example.com/as")),
    ] {
        let stack = spawn_mcp_oauth_stack(OAuthScript {
            iss_parameter_supported: supported,
            callback_iss: callback_iss.map(str::to_string),
            ..OAuthScript::default()
        })
        .await;
        let store = McpOAuthStore::in_memory();
        let err = login_stack(&cfg_for(&stack), &store, login_timeout, &[])
            .await
            .expect_err("an unacceptable `iss` refuses the login");
        assert!(matches!(err, McpOAuthError::Authorization { .. }), "{err}");
        assert!(err.to_string().contains("authorization"), "{err}");
        assert!(err.to_string().contains("`iss`"), "{err}");
        // Nothing was redeemed and nothing was stored.
        assert_eq!(stack.count("/as/token"), 0, "no token request: {err}");
        assert!(store.names().is_empty());
    }

    // Flag absent and no `iss`: the historical flow logs in unchanged.
    let stack = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let store = McpOAuthStore::in_memory();
    login_stack(&cfg_for(&stack), &store, login_timeout, &[])
        .await
        .expect("login without `iss`");
    assert_eq!(store.names(), vec!["docs".to_string()]);

    // Flag true with the matching `iss`: accepted.
    let matching = spawn_mcp_oauth_stack(OAuthScript {
        iss_parameter_supported: Some(true),
        callback_iss: None,
        ..OAuthScript::default()
    })
    .await;
    let issuer = format!("{}/as", matching.base);
    matching.script.lock().expect("lock").callback_iss = Some(issuer);
    let store = McpOAuthStore::in_memory();
    login_stack(&cfg_for(&matching), &store, login_timeout, &[])
        .await
        .expect("matching `iss` login");
    assert_eq!(store.names(), vec!["docs".to_string()]);

    // A token response `iss` naming another issuer is a `TokenExchange` failure.
    let token_mismatch = spawn_mcp_oauth_stack(OAuthScript {
        token_iss: Some("https://evil.example.com/as".to_string()),
        ..OAuthScript::default()
    })
    .await;
    let store = McpOAuthStore::in_memory();
    let err = login_stack(&cfg_for(&token_mismatch), &store, login_timeout, &[])
        .await
        .expect_err("a token `iss` mismatch is refused");
    assert!(matches!(err, McpOAuthError::TokenExchange { .. }), "{err}");
    assert!(err.to_string().contains("`iss`"), "{err}");
    assert_eq!(token_mismatch.count("/as/token"), 1);
    assert!(store.names().is_empty());
}

/// A URL-form `oauth.client_id` is a Client ID Metadata Document: configuration-time rules,
/// resolution at login (10 s / 16 KiB caps, exact `client_id`, public client), the pinned
/// loopback redirect port, `client_id_metadata_document_supported`, no registration, and no
/// caching between logins.
#[tokio::test]
async fn mcp_oauth_url_client_id_is_a_client_id_metadata_document() {
    let login_timeout = Duration::from_secs(20);

    // Configuration-time refusals happen before any network request.
    let config = |client_id: &str, secret: Option<&str>| McpServerConfig {
        url: Some("https://mcp.example.com/mcp".to_string()),
        enabled: true,
        oauth: Some(McpOAuthConfig {
            client_id: Some(client_id.to_string()),
            client_secret_env_var: secret.map(str::to_string),
        }),
        ..McpServerConfig::default()
    };
    for (cfg, needle) in [
        (config("http://example.com/client.json", None), "https"),
        (config("https://example.com/", None), "non-root path"),
        (
            config("https://example.com/client.json", Some("CLIENT_SECRET")),
            "client_secret_env_var",
        ),
    ] {
        let err = login(
            "docs",
            &cfg,
            &McpOAuthStore::in_memory(),
            LoginOptions::default(),
        )
        .await
        .expect_err("invalid URL-form client id");
        assert!(matches!(err, McpOAuthError::ClientIdConfig { .. }), "{err}");
        assert!(err.to_string().contains(needle), "{err}");
        if needle == "client_secret_env_var" {
            assert!(err.to_string().contains("client_id"), "{err}");
        }
    }

    // A document without a loopback pinned redirect URI is refused.
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        cimd: Some(CimdDoc {
            redirect_uris: Some(vec!["https://app.example.com/callback".to_string()]),
            ..CimdDoc::default()
        }),
        ..OAuthScript::default()
    })
    .await;
    let url = format!("{}/cimd/tekvra.json", stack.base);
    let cfg = McpServerConfig {
        url: Some(stack.mcp_url.clone()),
        enabled: true,
        oauth: Some(McpOAuthConfig {
            client_id: Some(url.clone()),
            client_secret_env_var: None,
        }),
        ..McpServerConfig::default()
    };
    let err = login_stack(&cfg, &McpOAuthStore::in_memory(), login_timeout, &[])
        .await
        .expect_err("no loopback redirect URI");
    assert!(matches!(err, McpOAuthError::ClientIdConfig { .. }), "{err}");
    assert!(err.to_string().contains("redirect_uris"), "{err}");
    assert_eq!(stack.count("/as/authorize"), 0);

    // A document naming another client id is refused.
    let wrong_client = spawn_mcp_oauth_stack(OAuthScript {
        cimd: Some(CimdDoc {
            client_id: Some("https://elsewhere.example.com/client.json".to_string()),
            redirect_port: Some(free_loopback_port().await),
            ..CimdDoc::default()
        }),
        ..OAuthScript::default()
    })
    .await;
    let cfg = McpServerConfig {
        url: Some(wrong_client.mcp_url.clone()),
        enabled: true,
        oauth: Some(McpOAuthConfig {
            client_id: Some(format!("{}/cimd/tekvra.json", wrong_client.base)),
            client_secret_env_var: None,
        }),
        ..McpServerConfig::default()
    };
    let err = login_stack(&cfg, &McpOAuthStore::in_memory(), login_timeout, &[])
        .await
        .expect_err("client_id must equal the document URL");
    assert!(matches!(err, McpOAuthError::ClientIdConfig { .. }), "{err}");
    assert!(err.to_string().contains("client_id"), "{err}");

    // The happy path: pinned port, no registration, the document URL as `client_id`.
    let port = free_loopback_port().await;
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        cimd: Some(CimdDoc {
            redirect_port: Some(port),
            ..CimdDoc::default()
        }),
        ..OAuthScript::default()
    })
    .await;
    let document_url = format!("{}/cimd/tekvra.json", stack.base);
    let cfg = McpServerConfig {
        url: Some(stack.mcp_url.clone()),
        enabled: true,
        oauth: Some(McpOAuthConfig {
            client_id: Some(document_url.clone()),
            client_secret_env_var: None,
        }),
        ..McpServerConfig::default()
    };
    let store = McpOAuthStore::in_memory();
    let entry = login_stack(&cfg, &store, login_timeout, &[])
        .await
        .expect("CIMD login");
    assert_eq!(entry.client.client_id, document_url);
    assert!(entry.client.client_secret.is_none());
    assert_eq!(entry.authorization_server, format!("{}/as", stack.base));
    assert!(stack.registrations().is_empty(), "no registration request");
    let cimd_headers = stack.cimd_headers();
    assert_eq!(cimd_headers.len(), 1, "exactly one document fetch");
    assert_eq!(
        cimd_headers[0].get("accept").map(String::as_str),
        Some("application/json"),
        "{:?}",
        cimd_headers[0]
    );
    let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
    let authorize = stack.authorize_queries().pop().expect("authorize");
    assert_eq!(authorize["client_id"], document_url);
    assert_eq!(authorize["redirect_uri"], redirect_uri);
    assert_eq!(
        authorize["client_id_metadata_document_supported"], "true",
        "the authorize URL advertises Client ID Metadata Document support"
    );
    let token = stack.token_requests().pop().expect("token request");
    assert_eq!(token["client_id"], document_url);
    assert_eq!(token["redirect_uri"], redirect_uri);
    assert!(!token.contains_key("client_secret"), "{token:?}");

    // A second login fetches the document again (never cached) and still registers nothing.
    login_stack(&cfg, &store, login_timeout, &[])
        .await
        .expect("second CIMD login");
    assert_eq!(stack.cimd_headers().len(), 2, "the document is not cached");
    assert!(stack.registrations().is_empty());
}

/// Stored credentials are bound to their issuer: a login whose server moved to another
/// authorization server refuses with the logout + login remedy.
#[tokio::test]
async fn mcp_oauth_login_refuses_credentials_from_another_issuer() {
    let login_timeout = Duration::from_secs(20);
    let first = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let store = McpOAuthStore::in_memory();
    let entry = login_stack(&cfg_for(&first), &store, login_timeout, &[])
        .await
        .expect("initial login");
    let moved = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let err = login_stack(&cfg_for(&moved), &store, login_timeout, &[])
        .await
        .expect_err("a different issuer must refuse");
    assert!(matches!(err, McpOAuthError::IssuerChanged { .. }), "{err}");
    let message = err.to_string();
    assert!(
        message.contains(&format!(
            "stored credentials for `docs` were issued by `{}`, but the server now directs to `{}/as`",
            entry.authorization_server, moved.base
        )),
        "{message}"
    );
    assert!(message.contains("tekvra mcp logout docs"), "{message}");
    assert!(message.contains("tekvra mcp login docs"), "{message}");
    assert_eq!(moved.count("/as/authorize"), 0, "no browser authorization");
    assert!(
        store.get("docs").as_ref() == Some(&entry),
        "the stored entry is untouched"
    );
}

/// Discovery follows the challenge's `resource_metadata`, else the path-aware well-known URL
/// before the root one; authorization-server metadata is tried RFC 8414 path-aware first; each
/// refusal names its step without ever reaching `/as/authorize`.
#[tokio::test]
async fn mcp_oauth_discovery_follows_challenge_then_well_known_fallback_and_refuses_unsafe_servers()
{
    // 1. The challenge names the metadata: one direct hit, and `/.well-known/oauth-authorization-server/as`
    //    is tried before the OIDC locations.
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        challenge_metadata: true,
        challenge_scope: Some("mcp:read mcp:write".to_string()),
        ..OAuthScript::default()
    })
    .await;
    let found = discover_authorization_server("docs", &stack.mcp_url)
        .await
        .expect("discover");
    assert_eq!(found.resource, stack.mcp_url);
    assert_eq!(found.issuer, format!("{}/as", stack.base));
    assert_eq!(found.challenge_scope.as_deref(), Some("mcp:read mcp:write"));
    assert_eq!(
        found.meta.authorization_endpoint.as_deref(),
        Some(format!("{}/as/authorize", stack.base).as_str())
    );
    assert_eq!(
        found.meta.registration_endpoint.as_deref(),
        Some(format!("{}/as/register", stack.base).as_str())
    );
    let log = stack.log();
    assert!(
        log[0].starts_with("POST /mcp"),
        "the unauthenticated probe comes first: {log:?}"
    );
    assert_eq!(stack.mcp_calls()[0].1, None, "the probe carries no token");
    // The unauthenticated probe is the modern `server/discover` request (D12): modern `_meta`
    // plus `MCP-Protocol-Version` / `Mcp-Method`, and no session id.
    let probe = &stack.probe_params()[0];
    assert_eq!(
        probe["_meta"]["io.modelcontextprotocol/protocolVersion"], "2026-07-28",
        "{probe}"
    );
    assert_eq!(
        probe["_meta"]["io.modelcontextprotocol/clientInfo"]["name"], "tekvra",
        "{probe}"
    );
    assert_eq!(
        probe["_meta"]["io.modelcontextprotocol/clientCapabilities"],
        json!({}),
        "{probe}"
    );
    let probe_headers = &stack.probe_headers()[0];
    assert_eq!(
        probe_headers
            .get("mcp-protocol-version")
            .map(String::as_str),
        Some("2026-07-28"),
        "{probe_headers:?}"
    );
    assert_eq!(
        probe_headers.get("mcp-method").map(String::as_str),
        Some("server/discover"),
        "{probe_headers:?}"
    );
    assert!(
        !probe_headers.contains_key("mcp-session-id"),
        "{probe_headers:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|l| l.starts_with("GET /.well-known/oauth-protected-resource"))
            .count(),
        1,
        "{log:?}"
    );
    assert!(
        log.contains(&"GET /.well-known/oauth-authorization-server/as".to_string()),
        "{log:?}"
    );
    assert!(
        !log.iter()
            .any(|l| l.starts_with("GET /.well-known/openid-configuration")),
        "{log:?}"
    );
    assert_eq!(stack.count("/as/authorize"), 0);

    // 2. No `resource_metadata` in the challenge: the path-aware well-known URL (404 here) is
    //    requested before the root one.
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        challenge_scope: Some("mcp:read".to_string()),
        ..OAuthScript::default()
    })
    .await;
    discover_authorization_server("docs", &stack.mcp_url)
        .await
        .expect("discover through well-known");
    let log = stack.log();
    let path_aware = log
        .iter()
        .position(|l| l == "GET /.well-known/oauth-protected-resource/mcp")
        .expect("path-aware request");
    let root = log
        .iter()
        .position(|l| l == "GET /.well-known/oauth-protected-resource")
        .expect("root request");
    assert!(path_aware < root, "{log:?}");

    // 2b. A path issuer whose RFC 8414 document is missing: the path-aware OIDC document
    //     answers, and the RFC 8414 candidate was requested first (2025-11-25 order).
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        rfc8414_path_404: true,
        ..OAuthScript::default()
    })
    .await;
    let found = discover_authorization_server("docs", &stack.mcp_url)
        .await
        .expect("discover through OIDC fallback");
    assert_eq!(found.issuer, format!("{}/as", stack.base));
    assert_eq!(
        found.meta.token_endpoint.as_deref(),
        Some(format!("{}/as/token", stack.base).as_str())
    );
    let log = stack.log();
    let well_known: Vec<&str> = log
        .iter()
        .map(String::as_str)
        .filter(|l| {
            l.starts_with("GET /.well-known/oauth-authorization-server")
                || l.starts_with("GET /.well-known/openid-configuration")
        })
        .collect();
    assert_eq!(
        well_known,
        [
            "GET /.well-known/oauth-authorization-server/as",
            "GET /.well-known/openid-configuration/as",
        ],
        "RFC 8414 candidate must be tried before the OIDC document: {log:?}"
    );

    // 3. One refusal per unsafe or mismatched server, each naming its step.
    let no_s256 = spawn_mcp_oauth_stack(OAuthScript {
        no_s256: true,
        ..OAuthScript::default()
    })
    .await;
    let err = discover_authorization_server("docs", &no_s256.mcp_url)
        .await
        .unwrap_err();
    assert!(
        matches!(err, McpOAuthError::PkceUnsupported { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("S256"), "{err}");

    let insecure = spawn_mcp_oauth_stack(OAuthScript {
        insecure_authorize: true,
        ..OAuthScript::default()
    })
    .await;
    let err = discover_authorization_server("docs", &insecure.mcp_url)
        .await
        .unwrap_err();
    assert!(
        matches!(err, McpOAuthError::InsecureEndpoint { .. }),
        "{err}"
    );

    let mismatch = spawn_mcp_oauth_stack(OAuthScript {
        issuer: Some("https://other.example.com/as".to_string()),
        ..OAuthScript::default()
    })
    .await;
    let err = discover_authorization_server("docs", &mismatch.mcp_url)
        .await
        .unwrap_err();
    assert!(matches!(err, McpOAuthError::IssuerMismatch { .. }), "{err}");

    let other_resource = spawn_mcp_oauth_stack(OAuthScript {
        resource: Some("https://elsewhere.example.com/mcp".to_string()),
        ..OAuthScript::default()
    })
    .await;
    let err = discover_authorization_server("docs", &other_resource.mcp_url)
        .await
        .unwrap_err();
    assert!(
        matches!(err, McpOAuthError::ResourceMismatch { .. }),
        "{err}"
    );

    // A server that does not ask for authorization is not an OAuth server.
    let anonymous = spawn_mcp_oauth_stack(OAuthScript {
        anonymous: true,
        ..OAuthScript::default()
    })
    .await;
    let err = discover_authorization_server("docs", &anonymous.mcp_url)
        .await
        .unwrap_err();
    assert!(
        matches!(err, McpOAuthError::NotAuthenticated { status: 200, .. }),
        "{err}"
    );

    // A `stdio` server and an unusable URL are refused before any request.
    let stdio = McpServerConfig {
        command: Some("python3".to_string()),
        ..McpServerConfig::default()
    };
    let err = login(
        "fs",
        &stdio,
        &McpOAuthStore::in_memory(),
        LoginOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, McpOAuthError::NotHttpServer { .. }), "{err}");
    for stack in [&no_s256, &insecure, &mismatch, &other_resource, &anonymous] {
        assert_eq!(stack.count("/as/authorize"), 0, "no authorization request");
        assert_eq!(stack.count("/as/token"), 0, "no token request");
    }
}

/// Registration precedence, the PKCE login round trip, scope selection, and the failures that
/// store nothing.
#[tokio::test]
async fn mcp_oauth_login_registers_reuses_registration_prefers_configured_client_and_selects_scopes()
 {
    let tmp = TempDir::new().expect("tempdir");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let store = McpOAuthStore::load(&state).expect("load store");
    let stack = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let cfg = cfg_for(&stack);
    let login_timeout = Duration::from_secs(20);

    // Dynamic registration, then the full PKCE login.
    let entry = login_stack(&cfg, &store, login_timeout, &[])
        .await
        .expect("login");
    let registration = stack.registrations().pop().expect("registration");
    let redirect_uri = registration["redirect_uris"][0]
        .as_str()
        .expect("redirect")
        .to_string();
    assert!(
        redirect_uri.starts_with("http://127.0.0.1:") && redirect_uri.ends_with("/auth/callback"),
        "{redirect_uri}"
    );
    assert_eq!(registration["client_name"], "tekvra");
    assert_eq!(
        registration["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(registration["response_types"], json!(["code"]));
    assert_eq!(registration["token_endpoint_auth_method"], "none");
    assert_eq!(
        registration["application_type"], "native",
        "a loopback redirect makes tekvra a native application (D11)"
    );
    let authorize = stack.authorize_queries().pop().expect("authorize");
    assert_eq!(authorize["resource"], stack.mcp_url);
    assert_eq!(authorize["client_id"], "dyn-client");
    assert_eq!(authorize["code_challenge_method"], "S256");
    assert_eq!(
        authorize["scope"], "mcp:read mcp:write",
        "challenge scope (D7)"
    );
    assert_eq!(authorize["redirect_uri"], redirect_uri);
    assert!(!authorize["state"].is_empty());
    assert!(!authorize["code_challenge"].is_empty());
    let token = stack.token_requests().pop().expect("token request");
    assert_eq!(token["grant_type"], "authorization_code");
    assert_eq!(token["code"], "code-1");
    assert_eq!(token["redirect_uri"], redirect_uri);
    assert_eq!(token["resource"], stack.mcp_url);
    assert_eq!(token["client_id"], "dyn-client");
    assert!(!token["code_verifier"].is_empty());
    assert!(
        !token.contains_key("client_secret"),
        "public client: {token:?}"
    );
    // The mock refused to issue a token unless `S256(code_verifier) == code_challenge`.
    assert_eq!(entry.resource, stack.mcp_url);
    assert_eq!(entry.authorization_server, format!("{}/as", stack.base));
    assert_eq!(entry.token_endpoint, format!("{}/as/token", stack.base));
    assert_eq!(entry.client.client_id, "dyn-client");
    assert_eq!(
        entry.access_token.as_ref().map(SecretToken::expose),
        Some("access-0")
    );
    assert_eq!(
        entry.refresh_token.as_ref().map(SecretToken::expose),
        Some("refresh-0")
    );
    assert!(entry.expires_at_epoch_secs.unwrap() > now_epoch_secs());
    assert_eq!(entry.scope.as_deref(), Some("mcp:read mcp:write"));
    assert_eq!(store.get("docs").as_ref(), Some(&entry));

    // A second login reuses the stored registration: no second `/as/register`, fresh tokens.
    let second = login_stack(&cfg, &store, login_timeout, &[])
        .await
        .expect("second login");
    assert_eq!(stack.count("/as/register"), 1, "registration reused");
    assert_eq!(
        second.access_token.as_ref().map(SecretToken::expose),
        Some("access-1")
    );

    // `--scopes` wins over the challenge.
    login_stack(&cfg, &store, login_timeout, &["custom:all"])
        .await
        .expect("scoped login");
    assert_eq!(
        stack.authorize_queries().pop().unwrap()["scope"],
        "custom:all"
    );

    // A pre-configured client skips registration and sends its secret on token requests.
    let pre = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let mut env = BTreeMap::new();
    env.insert("PRE_SECRET".to_string(), "pre-secret".to_string());
    let pre_cfg = McpServerConfig {
        url: Some(pre.mcp_url.clone()),
        enabled: true,
        env,
        oauth: Some(McpOAuthConfig {
            client_id: Some("pre-client".to_string()),
            client_secret_env_var: Some("PRE_SECRET".to_string()),
        }),
        ..McpServerConfig::default()
    };
    let pre_store = McpOAuthStore::in_memory();
    login_stack(&pre_cfg, &pre_store, login_timeout, &[])
        .await
        .expect("pre-configured login");
    assert!(pre.registrations().is_empty(), "no registration request");
    assert_eq!(
        pre.authorize_queries().pop().unwrap()["client_id"],
        "pre-client"
    );
    assert_eq!(
        pre.token_requests().pop().unwrap()["client_secret"],
        "pre-secret"
    );

    // No challenge scope: the protected resource's `scopes_supported`, space-joined; with no
    // scopes anywhere the authorize URL omits `scope`.
    let prm_scopes = spawn_mcp_oauth_stack(OAuthScript {
        challenge_metadata: true,
        scopes_supported: Some(vec!["a".to_string(), "b".to_string()]),
        ..OAuthScript::default()
    })
    .await;
    login_stack(
        &cfg_for(&prm_scopes),
        &McpOAuthStore::in_memory(),
        login_timeout,
        &[],
    )
    .await
    .expect("login with PRM scopes");
    assert_eq!(
        prm_scopes.authorize_queries().pop().unwrap()["scope"],
        "a b"
    );
    let no_scopes = spawn_mcp_oauth_stack(OAuthScript {
        challenge_metadata: true,
        scopes_supported: Some(Vec::new()),
        ..OAuthScript::default()
    })
    .await;
    login_stack(
        &cfg_for(&no_scopes),
        &McpOAuthStore::in_memory(),
        login_timeout,
        &[],
    )
    .await
    .expect("login without scopes");
    let query = no_scopes.authorize_queries().pop().unwrap();
    assert!(!query.contains_key("scope"), "{query:?}");

    // No registration endpoint and no configured client: the error names the config key.
    let dcr_less = spawn_mcp_oauth_stack(OAuthScript {
        no_registration: true,
        ..OAuthScript::default()
    })
    .await;
    let err = login_stack(
        &cfg_for(&dcr_less),
        &McpOAuthStore::in_memory(),
        login_timeout,
        &[],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, McpOAuthError::RegistrationUnavailable { .. }),
        "{err}"
    );
    assert!(
        err.to_string()
            .contains("[mcp_servers.docs.oauth] client_id"),
        "{err}"
    );

    // Wrong `state`, a denied authorization, and a callback that never arrives each fail with
    // nothing stored.
    for (authorize, needle) in [
        (Authorize::WrongState, "state"),
        (Authorize::AccessDenied, "access_denied"),
    ] {
        let stack = spawn_mcp_oauth_stack(OAuthScript {
            authorize,
            ..OAuthScript::default()
        })
        .await;
        let store = McpOAuthStore::in_memory();
        let err = login_stack(&cfg_for(&stack), &store, login_timeout, &[])
            .await
            .unwrap_err();
        assert!(matches!(err, McpOAuthError::Authorization { .. }), "{err}");
        assert!(err.to_string().contains(needle), "{err}");
        assert!(store.names().is_empty());
    }
    let hanging = spawn_mcp_oauth_stack(OAuthScript {
        authorize: Authorize::NoRedirect,
        ..OAuthScript::default()
    })
    .await;
    let store = McpOAuthStore::in_memory();
    let err = login_stack(&cfg_for(&hanging), &store, Duration::from_secs(1), &[])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("within 1 s"), "{err}");
    assert!(store.names().is_empty());
}

/// The token store persists atomically with mode `0600`, round-trips through a second load,
/// keeps tokens out of `Debug`, and fails loudly on a damaged file.
#[tokio::test]
async fn mcp_oauth_store_persists_atomically_with_private_mode_and_redacts_tokens() {
    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path().join("state");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let store = McpOAuthStore::load(&dir).expect("load empty");
    assert!(store.names().is_empty());
    let entry = StoredMcpOAuth {
        resource: "https://mcp.example.com/mcp".into(),
        authorization_server: "https://as.example.com".into(),
        token_endpoint: "https://as.example.com/token".into(),
        client: RegisteredClient {
            client_id: "c".into(),
            client_secret: Some(SecretToken::new("s3cret-value".to_string())),
            client_secret_expires_at: None,
        },
        access_token: Some(SecretToken::new("tok-secret-123".to_string())),
        refresh_token: Some(SecretToken::new("refresh-secret-456".to_string())),
        expires_at_epoch_secs: Some(1),
        scope: Some("mcp:read".into()),
    };
    store.put("docs", entry.clone()).expect("put");
    let path = dir.join("mcp-oauth.json");
    let on_disk = std::fs::read_to_string(&path).expect("read store");
    assert!(on_disk.contains("\"version\": 1"), "{on_disk}");
    let debug = format!("{store:?}");
    assert!(
        debug.contains("docs") && debug.contains("[REDACTED]"),
        "{debug}"
    );
    for secret in ["tok-secret-123", "refresh-secret-456", "s3cret-value"] {
        assert!(!debug.contains(secret), "{debug}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    // A second load of the same directory sees the entry; removal persists.
    let again = McpOAuthStore::load(&dir).expect("reload");
    assert_eq!(again.get("docs"), Some(entry.clone()));
    assert_eq!(again.names(), vec!["docs".to_string()]);
    assert!(again.remove("docs").expect("remove"));
    assert!(!again.remove("docs").expect("remove again"));
    assert!(
        McpOAuthStore::load(&dir)
            .expect("reload")
            .names()
            .is_empty()
    );
    // In-memory stores never touch the disk.
    let mem = McpOAuthStore::in_memory();
    mem.put("x", entry).expect("put in memory");
    assert_eq!(mem.names(), vec!["x".to_string()]);
    // A damaged or future-version file fails loudly instead of silently dropping tokens.
    std::fs::write(&path, "{not json").expect("corrupt");
    assert!(matches!(
        McpOAuthStore::load(&dir).unwrap_err(),
        McpOAuthError::Io { .. }
    ));
    std::fs::write(&path, "{\"version\": 2, \"servers\": {}}").expect("future version");
    assert!(matches!(
        McpOAuthStore::load(&dir).unwrap_err(),
        McpOAuthError::Io { .. }
    ));
}

struct FixedSampler;

#[async_trait]
impl tekvra_tools::McpSamplingHook for FixedSampler {
    async fn sample(
        &self,
        _server: &str,
        _request_id: &Value,
        _params: &Value,
    ) -> Result<Value, String> {
        Ok(json!({
            "role": "assistant",
            "content": { "type": "text", "text": "ok" },
            "model": "fixed"
        }))
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..100 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met within 2 s");
}

/// A logged-in server carries its token on every request path, refreshes once before expiry
/// and once after a `401` (single-flight, retry once), clears tokens on a rejected refresh,
/// and a server whose URL changed gets no token and is reported as requiring sign-in.
#[tokio::test]
async fn mcp_oauth_transport_sends_refreshes_retries_and_reports_auth_status() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let store = Arc::new(McpOAuthStore::load(&state).expect("store"));
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        sample_on_tools: true,
        ..OAuthScript::default()
    })
    .await;
    let cfg = cfg_for(&stack);
    let entry = login_stack(&cfg, &store, Duration::from_secs(20), &[])
        .await
        .expect("login");
    let token0 = entry
        .access_token
        .as_ref()
        .map(|t| t.expose().to_string())
        .expect("access token");
    let bearer0 = format!("Bearer {token0}");

    let mut servers = IndexMap::new();
    servers.insert("docs".to_string(), cfg.clone());
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        Some(Arc::clone(&store)),
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["docs"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert!(report.auth_required_servers.is_empty());
    assert_eq!(
        gw.auth_statuses(),
        vec![("docs".to_string(), McpAuthStatus::OAuth)]
    );

    // server/discover, initialize, notifications/initialized, tools/list: all carry the
    // stored token. (The first entry is `login`'s unauthenticated probe.)
    let calls = &stack.mcp_calls()[1..];
    assert_eq!(
        calls.iter().map(|(m, _)| m.as_str()).collect::<Vec<_>>(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list"
        ],
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .all(|(_, a)| a.as_deref() == Some(bearer0.as_str())),
        "{calls:?}"
    );

    // Tool calls and the server→client response carry it too.
    gw.set_server_hooks(Arc::new(tekvra_tools::McpServerHooks {
        sampling: Some(Arc::new(FixedSampler) as Arc<dyn tekvra_tools::McpSamplingHook>),
        elicitation: None,
        progress: None,
    }));
    let out = gw
        .call_tool("docs", "echo", json!({ "text": "hi" }))
        .await
        .expect("echo");
    assert_eq!(out["content"][0]["text"], "echo:hi");
    let out = gw
        .call_tool("docs", "sample", json!({}))
        .await
        .expect("sample");
    assert_eq!(out["content"][0]["text"], "sampled");
    wait_until(|| stack.mcp_calls().iter().any(|(m, _)| m == "(response)")).await;
    assert!(
        stack.mcp_calls()[1..]
            .iter()
            .all(|(_, a)| a.as_deref() == Some(bearer0.as_str())),
        "{:?}",
        stack.mcp_calls()
    );

    // `403` is a plain error: no token request, no retry.
    stack.script.lock().expect("lock").forbid_tool_calls = true;
    let err = gw
        .call_tool("docs", "echo", json!({ "text": "x" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("403"), "{err}");
    stack.script.lock().expect("lock").forbid_tool_calls = false;
    assert_eq!(
        stack.token_requests().len(),
        1,
        "only the login exchange so far"
    );

    // Mid-session `401` on two concurrent calls: one refresh, one retry each.
    stack
        .script
        .lock()
        .expect("lock")
        .reject_tokens
        .insert(token0.clone());
    let before_calls = stack.mcp_calls().len();
    let (a, b) = tokio::join!(
        gw.call_tool("docs", "echo", json!({ "text": "a" })),
        gw.call_tool("docs", "echo", json!({ "text": "b" })),
    );
    a.expect("a");
    b.expect("b");
    let refreshes = stack.token_requests();
    assert_eq!(refreshes.len(), 2, "exactly one refresh: {refreshes:?}");
    let refresh = &refreshes[1];
    assert_eq!(refresh["grant_type"], "refresh_token");
    assert_eq!(refresh["refresh_token"], "refresh-0");
    assert_eq!(refresh["resource"], stack.mcp_url);
    assert_eq!(refresh["client_id"], "dyn-client");
    let rotated = store.get("docs").expect("stored");
    assert_eq!(
        rotated.access_token.as_ref().map(SecretToken::expose),
        Some("access-1")
    );
    assert_eq!(
        rotated.refresh_token.as_ref().map(SecretToken::expose),
        Some("refresh-1")
    );
    let retried = &stack.mcp_calls()[before_calls..];
    assert_eq!(retried.len(), 4, "{retried:?}");
    assert_eq!(
        retried
            .iter()
            .filter(|(_, a)| a.as_deref() == Some(bearer0.as_str()))
            .count(),
        2,
        "{retried:?}"
    );
    assert_eq!(
        retried
            .iter()
            .filter(|(_, a)| a.as_deref() == Some("Bearer access-1"))
            .count(),
        2,
        "{retried:?}"
    );

    // A second `401` after the refresh fails with a message naming `tekvra mcp login docs`.
    stack.script.lock().expect("lock").reject_all = true;
    let err = gw
        .call_tool("docs", "echo", json!({ "text": "x" }))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("tekvra mcp login docs") && err.to_string().contains("401"),
        "{err}"
    );
    assert_eq!(stack.token_requests().len(), 3, "one refresh for that call");

    // A rejected refresh clears the stored tokens and keeps the registration.
    stack.script.lock().expect("lock").reject_refresh = true;
    let err = gw
        .call_tool("docs", "echo", json!({ "text": "x" }))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("invalid_grant")
            && err.to_string().contains("tekvra mcp login docs"),
        "{err}"
    );
    let cleared = store.get("docs").expect("entry kept");
    assert!(cleared.access_token.is_none() && cleared.refresh_token.is_none());
    assert_eq!(cleared.client.client_id, "dyn-client");
    assert_eq!(cleared.authorization_server, format!("{}/as", stack.base));

    // A re-login on a server that no longer offers registration reuses the kept client.
    {
        let mut script = stack.script.lock().expect("lock script");
        script.reject_refresh = false;
        script.reject_all = false;
        script.no_registration = true;
    }
    let relogged = login_stack(&cfg_for(&stack), &store, Duration::from_secs(20), &[])
        .await
        .expect("re-login");
    assert_eq!(relogged.client.client_id, "dyn-client");
    let relogged_token = relogged
        .access_token
        .as_ref()
        .map(SecretToken::expose)
        .expect("fresh access token");
    assert!(relogged_token.starts_with("access-") && relogged_token != "access-1");
    assert_eq!(stack.registrations().len(), 1, "no second registration");

    // Expired token at connect: exactly one refresh carrying `resource`, before the handshake.
    let exp = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let exp_store = McpOAuthStore::load(&tmp.path().join("state-exp")).expect("store");
    exp_store
        .put(
            "docs",
            StoredMcpOAuth {
                resource: exp.mcp_url.clone(),
                authorization_server: format!("{}/as", exp.base),
                token_endpoint: format!("{}/as/token", exp.base),
                client: RegisteredClient {
                    client_id: "seed".into(),
                    ..RegisteredClient::default()
                },
                access_token: Some(SecretToken::new("access-expired".to_string())),
                refresh_token: Some(SecretToken::new("refresh-seed".to_string())),
                expires_at_epoch_secs: Some(now_epoch_secs() - 10),
                scope: None,
            },
        )
        .expect("seed");
    let mut servers = IndexMap::new();
    servers.insert("docs".to_string(), cfg_for(&exp));
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        Some(Arc::new(exp_store)),
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["docs"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let log = exp.log();
    let token_idx = log
        .iter()
        .position(|l| l == "POST /as/token")
        .expect("token request");
    let mcp_idx = log
        .iter()
        .position(|l| l.starts_with("POST /mcp"))
        .expect("mcp request");
    assert!(token_idx < mcp_idx, "{log:?}");
    let refreshes = exp.token_requests();
    assert_eq!(refreshes.len(), 1, "{refreshes:?}");
    assert_eq!(refreshes[0]["grant_type"], "refresh_token");
    assert_eq!(refreshes[0]["refresh_token"], "refresh-seed");
    assert_eq!(refreshes[0]["resource"], exp.mcp_url);
    assert!(
        exp.mcp_calls()
            .iter()
            .all(|(_, a)| a.as_deref() == Some("Bearer access-0")),
        "{:?}",
        exp.mcp_calls()
    );
    drop(gw);

    // A stored token is bound to its resource: a server whose URL changed gets no
    // `Authorization` header at all and is reported as requiring sign-in.
    let moved = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let moved_store = McpOAuthStore::in_memory();
    moved_store
        .put(
            "docs",
            StoredMcpOAuth {
                resource: moved.mcp_url.clone(),
                authorization_server: format!("{}/as", moved.base),
                token_endpoint: format!("{}/as/token", moved.base),
                client: RegisteredClient::default(),
                access_token: Some(SecretToken::new("access-0".to_string())),
                refresh_token: None,
                expires_at_epoch_secs: Some(now_epoch_secs() + 3600),
                scope: None,
            },
        )
        .expect("seed");
    let moved_cfg = McpServerConfig {
        url: Some(format!("{}/mcp2", moved.base)),
        enabled: true,
        ..McpServerConfig::default()
    };
    let mut servers = IndexMap::new();
    servers.insert("docs".to_string(), moved_cfg);
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        Some(Arc::new(moved_store)),
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert!(report.connected_servers.is_empty());
    assert_eq!(report.auth_required_servers, vec!["docs"]);
    assert_eq!(
        report.warnings,
        vec!["MCP `docs` requires sign-in — run `tekvra mcp login docs`".to_string()]
    );
    assert_eq!(
        gw.auth_statuses(),
        vec![("docs".to_string(), McpAuthStatus::NotLoggedIn)]
    );
    assert!(
        moved.mcp_calls().iter().all(|(_, a)| a.is_none()),
        "{:?}",
        moved.mcp_calls()
    );
    assert!(gw.list_tools().is_empty());
    drop(gw);

    // Four servers, four statuses, one hint line, and no token in the status text.
    let stdio_script = tmp.path().join("mock_mcp_stdio_oauth.py");
    std::fs::write(
        &stdio_script,
        r#"import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "stdio-demo", "version": "1.0"}}
    elif method == "tools/list":
        res = {"tools": [{"name": "upper", "description": "Uppercase text", "inputSchema": {"type": "object"}}]}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}) + "\n")
    sys.stdout.flush()
"#,
    )
    .expect("write stdio mcp script");
    let bearer = spawn_mcp_oauth_stack(OAuthScript {
        static_tokens: vec!["static-bearer".to_string()],
        ..OAuthScript::default()
    })
    .await;
    let oauth = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let oauth_store = McpOAuthStore::in_memory();
    let oauth_entry = login_stack(&cfg_for(&oauth), &oauth_store, Duration::from_secs(20), &[])
        .await
        .expect("login");
    let oauth_token = oauth_entry
        .access_token
        .as_ref()
        .map(|t| t.expose().to_string())
        .unwrap();
    let locked = spawn_mcp_oauth_stack(OAuthScript::default()).await;
    let mut bearer_env = BTreeMap::new();
    bearer_env.insert("BEARER_TOKEN".to_string(), "static-bearer".to_string());
    let mut servers = IndexMap::new();
    servers.insert(
        "stdio_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![stdio_script.to_string_lossy().into_owned()],
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    servers.insert(
        "bearer_srv".to_string(),
        McpServerConfig {
            url: Some(bearer.mcp_url.clone()),
            bearer_token_env_var: Some("BEARER_TOKEN".to_string()),
            env: bearer_env,
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    servers.insert("oauth_srv".to_string(), cfg_for(&oauth));
    // The entry was stored under `docs`; re-key it for `oauth_srv`.
    oauth_store.put("oauth_srv", oauth_entry).expect("re-key");
    servers.insert(
        "locked_srv".to_string(),
        McpServerConfig {
            url: Some(locked.mcp_url.clone()),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        Some(Arc::new(oauth_store)),
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(
        report.connected_servers,
        vec!["stdio_srv", "bearer_srv", "oauth_srv"]
    );
    assert_eq!(report.auth_required_servers, vec!["locked_srv"]);
    assert_eq!(
        gw.auth_statuses(),
        vec![
            ("bearer_srv".to_string(), McpAuthStatus::BearerToken),
            ("locked_srv".to_string(), McpAuthStatus::NotLoggedIn),
            ("oauth_srv".to_string(), McpAuthStatus::OAuth),
            ("stdio_srv".to_string(), McpAuthStatus::Unsupported),
        ]
    );
    assert!(
        bearer
            .mcp_calls()
            .iter()
            .all(|(_, a)| a.as_deref() == Some("Bearer static-bearer")),
        "{:?}",
        bearer.mcp_calls()
    );
    let text = format_mcp_status(gw.as_ref());
    assert!(
        text.ends_with(
            "locked_srv: sign-in required — run `/mcp login locked_srv` here or `tekvra mcp login locked_srv`"
        ),
        "{text}"
    );
    assert!(!text.contains(&oauth_token), "{text}");
    assert!(!text.contains("static-bearer"), "{text}");
}

/// Runs [`ConfiguredMcpGateway::login_server`] for `name` with a scripted browser; the browser
/// task is aborted when the login fails before producing a URL.
async fn login_gateway(
    gw: &ConfiguredMcpGateway,
    name: &str,
    timeout: Duration,
) -> Result<tekvra_tools::McpReconnect, tekvra_tools::ToolsError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let browser = tokio::spawn(drive_browser(rx));
    let result = gw
        .login_server(
            name,
            None,
            timeout,
            Some(Box::new(move |url| {
                let _ = tx.send(url.to_string());
            })),
        )
        .await;
    if !browser.is_finished() {
        browser.abort();
    }
    let _ = browser.await;
    result
}

/// In-session sign-in: a gateway that started against a `401` server signs in through
/// `login_server`, swaps in a connected transport carrying the new token, reports `oAuth`, and
/// serves tool calls without a restart; a denied login changes nothing; logout drops the
/// credentials and the transport while a bearer-token server keeps its transport; an unknown
/// server fails without a request.
#[tokio::test]
async fn mcp_oauth_in_session_login_reconnects_live_and_logout_disconnects() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let store = Arc::new(McpOAuthStore::load(&state).expect("store"));
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        challenge_metadata: true,
        ..OAuthScript::default()
    })
    .await;
    let mut servers = IndexMap::new();
    servers.insert("docs".to_string(), cfg_for(&stack));
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        Some(Arc::clone(&store)),
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.auth_required_servers, vec!["docs"]);
    assert!(gw.is_empty());
    assert_eq!(
        gw.auth_statuses(),
        vec![("docs".to_string(), McpAuthStatus::NotLoggedIn)]
    );
    let before = stack.mcp_calls().len();

    // Unknown server: named error, no network request.
    let err = gw
        .login_server("nope", None, Duration::from_secs(20), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("`nope`"), "{err}");
    assert_eq!(stack.mcp_calls().len(), before);

    // Denied authorization: nothing stored, nothing swapped in.
    stack.script.lock().expect("lock").authorize = Authorize::AccessDenied;
    let err = login_gateway(&gw, "docs", Duration::from_secs(20))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("access_denied"), "{err}");
    assert!(gw.is_empty());
    assert!(store.get("docs").is_none());
    assert_eq!(
        gw.auth_statuses(),
        vec![("docs".to_string(), McpAuthStatus::NotLoggedIn)]
    );

    // Successful sign-in through the gateway: stored token, fresh handshake carrying it, live tools.
    stack.script.lock().expect("lock").authorize = Authorize::RedirectWithCode;
    let reconnect = login_gateway(&gw, "docs", Duration::from_secs(20))
        .await
        .expect("login");
    assert_eq!(reconnect.auth_status, McpAuthStatus::OAuth);
    let names: Vec<String> = reconnect
        .tools
        .iter()
        .map(|t| format!("{}/{}", t.server, t.tool))
        .collect();
    assert_eq!(names, ["docs/echo", "docs/sample"]);
    let token = store
        .get("docs")
        .and_then(|entry| entry.access_token.map(|t| t.expose().to_string()))
        .expect("stored access token");
    let bearer = format!("Bearer {token}");
    let calls = stack.mcp_calls();
    let handshake = &calls[calls.len() - 4..];
    assert_eq!(
        handshake
            .iter()
            .map(|(m, _)| m.as_str())
            .collect::<Vec<_>>(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list"
        ],
        "{handshake:?}"
    );
    assert!(
        handshake
            .iter()
            .all(|(_, a)| a.as_deref() == Some(bearer.as_str())),
        "{handshake:?}"
    );
    assert_eq!(gw.len(), 1);
    assert_eq!(
        gw.auth_statuses(),
        vec![("docs".to_string(), McpAuthStatus::OAuth)]
    );
    assert_eq!(
        format_mcp_status(gw.as_ref()).lines().next(),
        Some("Connected MCP tools (2): docs/echo, docs/sample")
    );
    let out = gw
        .call_tool("docs", "echo", json!({ "text": "live" }))
        .await
        .expect("echo");
    assert_eq!(out["content"][0]["text"], "echo:live");

    // The fresh handshake after the mock OAuth login advertises exactly the same honest
    // client `capabilities` every connect sends for this host (`INTERACTIVE` + sampling
    // gate on, never `roots` / `elicitation.url` / `sampling.tools` — the unauthenticated
    // probe before it declares none, which is fine: it expects a `401`).
    let expected_caps = json!({ "elicitation": {}, "sampling": {} });
    let handshake_params = stack.initialize_params();
    let handshake_caps = handshake_params
        .last()
        .and_then(|p| p.get("capabilities"))
        .cloned()
        .expect("authenticated handshake initialize recorded");
    assert_eq!(
        handshake_caps,
        expected_caps,
        "{:?}",
        handshake_params.last()
    );

    // Logout: credentials gone, transport dropped, status back to sign-in required.
    assert_eq!(
        gw.logout_server("docs").await.expect("logout"),
        McpLogout {
            removed: true,
            disconnected: true
        }
    );
    assert!(gw.is_empty());
    assert!(store.get("docs").is_none());
    assert_eq!(
        gw.auth_statuses(),
        vec![("docs".to_string(), McpAuthStatus::NotLoggedIn)]
    );
    let err = gw
        .call_tool("docs", "echo", json!({ "text": "x" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not connected"), "{err}");
    assert_eq!(
        gw.logout_server("docs").await.expect("logout"),
        McpLogout {
            removed: false,
            disconnected: false
        }
    );
    let status = format_mcp_status(gw.as_ref());
    assert!(status.contains("`/mcp login docs`"), "{status}");
    assert!(status.contains("`tekvra mcp login docs`"), "{status}");

    // A server connected through `bearer_token_env_var` keeps its transport on logout.
    let bearer_stack = spawn_mcp_oauth_stack(OAuthScript {
        static_tokens: vec!["static-1".to_string()],
        ..OAuthScript::default()
    })
    .await;
    let mut bearer_cfg = cfg_for(&bearer_stack);
    bearer_cfg.bearer_token_env_var = Some("DOCS_BEARER".to_string());
    bearer_cfg
        .env
        .insert("DOCS_BEARER".to_string(), "static-1".to_string());
    let mut servers = IndexMap::new();
    servers.insert("bearer".to_string(), bearer_cfg);
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        true,
        Some(Arc::clone(&store)),
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["bearer"]);
    assert_eq!(
        gw.logout_server("bearer").await.expect("logout"),
        McpLogout {
            removed: false,
            disconnected: false
        }
    );
    assert_eq!(gw.len(), 1);
    let out = gw
        .call_tool("bearer", "echo", json!({ "text": "kept" }))
        .await
        .expect("echo");
    assert_eq!(out["content"][0]["text"], "echo:kept");
}

// ─── Phase 9 (`phase9-mcp-2025-era-alignment`): negotiation, advertisement, hygiene,
// ─── elicitation gateway, result budgets, permission regressions, and OAuth discovery.

/// Every supported protocol version negotiates on HTTP and stdio, `server_infos()` reports the
/// answered version plus bounded `serverInfo` / `instructions`, and the negotiated version is
/// reported for both transports.
#[tokio::test]
async fn mcp_negotiation_supported_versions_connect_and_report_infos() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let (addr, _log) = spawn_mcp_mock(move |req| {
        let version = match req.path.as_str() {
            "/v2024" => "2024-11-05",
            "/v2025_03" => "2025-03-26",
            "/v2025_06" => "2025-06-18",
            "/v2025_11" => "2025-11-25",
            _ => return Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {} }))),
        };
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": format!("srv-{version}"), "version": "1" },
                "instructions": format!("Instructions for {version}"),
            }),
            "tools/list" => json!({ "tools": [
                { "name": format!("tool_{version}"), "description": "d", "inputSchema": { "type": "object" } }
            ]}),
            _ => json!({}),
        };
        Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": result })))
    })
    .await;

    let stdio_script = tmp.path().join("negotiation_stdio_mcp.py");
    std::fs::write(
        &stdio_script,
        r#"import json, sys
version = sys.argv[1]
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "srv-stdio", "version": "1"}, "instructions": "Stdio instructions"}
    elif method == "tools/list":
        res = {"tools": [{"name": "tool_stdio", "description": "d", "inputSchema": {"type": "object"}}]}
    else:
        res = {}
    send({"jsonrpc": "2.0", "id": mid, "result": res})
"#,
    )
    .expect("write negotiation stdio script");

    let mut servers = IndexMap::new();
    for (name, path) in [
        ("v2024", "/v2024"),
        ("v2025_03", "/v2025_03"),
        ("v2025_06", "/v2025_06"),
        ("v2025_11", "/v2025_11"),
    ] {
        servers.insert(
            name.to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}{path}")),
                enabled: true,
                ..McpServerConfig::default()
            },
        );
    }
    servers.insert(
        "stdio_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![
                stdio_script.to_string_lossy().into_owned(),
                "2025-11-25".to_string(),
            ],
            enabled: true,
            ..McpServerConfig::default()
        },
    );

    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    let mut connected = report.connected_servers.clone();
    connected.sort();
    assert_eq!(
        connected,
        ["stdio_srv", "v2024", "v2025_03", "v2025_06", "v2025_11"]
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);

    let infos = gw.server_infos();
    assert_eq!(infos.len(), 5);
    let find = |server: &str| -> tekvra_tools::McpServerInfo {
        infos
            .iter()
            .find(|info| info.server == server)
            .unwrap_or_else(|| panic!("no info for {server}"))
            .clone()
    };
    for (server, version) in [
        ("v2024", "2024-11-05"),
        ("v2025_03", "2025-03-26"),
        ("v2025_06", "2025-06-18"),
        ("v2025_11", "2025-11-25"),
    ] {
        let info = find(server);
        assert_eq!(info.protocol_version, version, "{server}");
        assert_eq!(info.server_name, format!("srv-{version}"), "{server}");
        assert_eq!(info.server_version, "1", "{server}");
        assert_eq!(
            info.instructions.as_deref(),
            Some(format!("Instructions for {version}").as_str()),
            "{server}"
        );
    }
    let stdio_info = find("stdio_srv");
    assert_eq!(stdio_info.protocol_version, "2025-11-25");
    assert_eq!(stdio_info.server_name, "srv-stdio");
    assert_eq!(
        stdio_info.instructions.as_deref(),
        Some("Stdio instructions")
    );

    let tools: Vec<String> = gw
        .list_tools()
        .iter()
        .map(|t| format!("{}/{}", t.server, t.tool))
        .collect();
    assert_eq!(
        tools,
        [
            "stdio_srv/tool_stdio",
            "v2024/tool_2024-11-05",
            "v2025_03/tool_2025-03-26",
            "v2025_06/tool_2025-06-18",
            "v2025_11/tool_2025-11-25",
        ]
    );
}

/// A server answering an unsupported `protocolVersion` (`"2026-07-28"`, `"1.0.0"`, `42`, or
/// none at all) fails its connect with a warning naming what tekvra offers and what the server
/// answered: no `notifications/initialized`, no `tools/list`, no tools, while a sibling
/// server connects normally. The logged `initialize` offers `2025-11-25` without the
/// `MCP-Protocol-Version` header.
#[tokio::test]
async fn mcp_negotiation_unsupported_versions_warn_skip_and_leave_siblings_connected() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    for (label, answered, needle) in [
        ("future", json!("2026-07-28"), "2026-07-28".to_string()),
        ("junk", json!("1.0.0"), "1.0.0".to_string()),
        ("non_string", json!(42), "42".to_string()),
        ("missing", Value::Null, "null".to_string()),
    ] {
        let (bad_addr, bad_log) = spawn_mcp_mock_with(
            MockOptions {
                initialize_protocol_version: Some(answered.clone()),
                ..MockOptions::default()
            },
            move |req| {
                let result = match req.method.as_str() {
                    "initialize" => json!({
                        "protocolVersion": "placeholder",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "bad", "version": "1" }
                    }),
                    "tools/list" => json!({ "tools": [
                        { "name": "bad_tool", "description": "d", "inputSchema": { "type": "object" } }
                    ]}),
                    _ => json!({}),
                };
                Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": result })))
            },
        )
        .await;
        let (ok_addr, _ok_log) = spawn_mcp_mock(move |req| {
            let result = match req.method.as_str() {
                "initialize" => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "ok", "version": "1" }
                }),
                "tools/list" => json!({ "tools": [
                    { "name": "ok_tool", "description": "d", "inputSchema": { "type": "object" } }
                ]}),
                _ => json!({}),
            };
            Some(sse_frame(
                json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
            ))
        })
        .await;

        let mut servers = IndexMap::new();
        servers.insert(
            "bad_srv".to_string(),
            McpServerConfig {
                url: Some(format!("http://{bad_addr}/mcp")),
                enabled: true,
                ..McpServerConfig::default()
            },
        );
        servers.insert(
            "ok_srv".to_string(),
            McpServerConfig {
                url: Some(format!("http://{ok_addr}/mcp")),
                enabled: true,
                ..McpServerConfig::default()
            },
        );
        let (gw, report) = ConfiguredMcpGateway::connect_all(
            &servers,
            &ws,
            &AgentSettings::default(),
            false,
            None,
            tekvra_tools::McpClientCapabilities::INTERACTIVE,
        )
        .await;
        assert_eq!(report.connected_servers, ["ok_srv"], "case {label}");
        assert_eq!(
            report.warnings.len(),
            1,
            "case {label}: {:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("2025-11-25") && report.warnings[0].contains(&needle),
            "case {label}: {}",
            report.warnings[0]
        );
        let tools: Vec<String> = gw
            .list_tools()
            .iter()
            .map(|t| format!("{}/{}", t.server, t.tool))
            .collect();
        assert_eq!(tools, ["ok_srv/ok_tool"], "case {label}");

        let requests = bad_log.lock().expect("lock").clone();
        let initialize = requests
            .iter()
            .find(|r| r.method == "initialize")
            .expect("initialize logged");
        assert_eq!(
            initialize.params["protocolVersion"], "2025-11-25",
            "case {label}"
        );
        assert!(
            initialize.header("mcp-protocol-version").is_none(),
            "case {label}: initialize must not carry the header"
        );
        let methods: Vec<&str> = requests.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(
            methods,
            ["server/discover", "initialize"],
            "case {label}: {methods:?}"
        );
    }
}

/// `MCP-Protocol-Version: <negotiated>` rides on every frame after `initialize` —
/// `notifications/initialized`, `tools/list`, `tools/call`, the POSTed response to a
/// server-initiated `ping`, and the session `DELETE` — with the version each server negotiated,
/// and `initialize` itself carries no header.
#[tokio::test]
async fn mcp_negotiation_header_follows_negotiated_version_everywhere() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let (addr, log) = spawn_mcp_mock_with(
        MockOptions {
            issue_session_id: true,
            ..MockOptions::default()
        },
        move |req| {
        let version = match req.path.as_str() {
            "/a" => "2025-11-25",
            "/b" => "2025-03-26",
            _ => "",
        };
        match req.method.as_str() {
            "initialize" => Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": format!("srv-{version}"), "version": "1" }
            }}))),
            "tools/list" => {
                let mut frames = String::new();
                if req.path == "/a" {
                    frames.push_str(&sse_frame(json!({
                        "jsonrpc": "2.0", "id": "srv_ping_1", "method": "ping", "params": {}
                    })));
                }
                frames.push_str(&sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {
                    "tools": [ { "name": format!("tool_{version}"), "description": "d", "inputSchema": { "type": "object" } } ]
                }})));
                Some(frames)
            }
            "tools/call" => Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {
                "content": [ { "type": "text", "text": "ok" } ]
            }}))),
            _ => Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {} }))),
        }
        },
    )
    .await;

    let mut servers = IndexMap::new();
    for (name, path) in [("a_srv", "/a"), ("b_srv", "/b")] {
        servers.insert(
            name.to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}{path}")),
                enabled: true,
                ..McpServerConfig::default()
            },
        );
    }
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["a_srv", "b_srv"]);
    assert_eq!(
        gw.call_tool("a_srv", "tool_2025-11-25", json!({}))
            .await
            .expect("a call")["content"][0]["text"],
        "ok"
    );
    assert_eq!(
        gw.call_tool("b_srv", "tool_2025-03-26", json!({}))
            .await
            .expect("b call")["content"][0]["text"],
        "ok"
    );
    drop(gw);
    wait_until(|| {
        log.lock()
            .expect("lock")
            .iter()
            .any(|r| r.http_method == "DELETE")
    })
    .await;
    let requests = log.lock().expect("lock").clone();

    let version_for = |path: &str| match path {
        "/a" => "2025-11-25",
        "/b" => "2025-03-26",
        _ => "",
    };
    for req in &requests {
        match req.http_method.as_str() {
            "DELETE" => assert_eq!(
                req.header("mcp-protocol-version"),
                Some(version_for(&req.path)),
                "DELETE for {} must carry the negotiated version",
                req.path
            ),
            _ => {
                if req.method == "initialize" {
                    assert!(
                        req.header("mcp-protocol-version").is_none(),
                        "initialize must not carry the header"
                    );
                } else if ["notifications/initialized", "tools/list", "tools/call"]
                    .contains(&req.method.as_str())
                {
                    assert_eq!(
                        req.header("mcp-protocol-version"),
                        Some(version_for(&req.path)),
                        "{} on {} must carry the negotiated version",
                        req.method,
                        req.path
                    );
                }
            }
        }
    }
    let ping_response = requests
        .iter()
        .find(|r| r.method.is_empty() && r.path == "/a" && r.raw_body.contains("srv_ping_1"));
    let ping_response = ping_response.expect("the server-initiated ping must be answered");
    // A compliant client answers `ping` with `{}` — never an error.
    let ping_body: Value =
        serde_json::from_str(&ping_response.raw_body).expect("ping response parses");
    assert_eq!(ping_body["result"], json!({}), "{}", ping_response.raw_body);
    assert_eq!(
        ping_response.header("mcp-protocol-version"),
        Some("2025-11-25"),
        "the POSTed ping response must carry the negotiated version"
    );
}

/// `reconnect_server` against a server that flipped to an unsupported version fails naming
/// both versions and leaves the previously connected transport (with its tools) untouched.
#[tokio::test]
async fn mcp_negotiation_reconnect_refuses_version_flip_and_keeps_previous_transport() {
    use indexmap::IndexMap;
    use std::sync::atomic::AtomicBool;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let flipped = Arc::new(AtomicBool::new(false));
    let flipped_srv = Arc::clone(&flipped);
    let (addr, _log) = spawn_mcp_mock(move |req| {
        let version = if flipped_srv.load(Ordering::Acquire) {
            "2026-07-28"
        } else {
            "2025-06-18"
        };
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "flip", "version": "1" }
            }),
            "tools/list" => json!({ "tools": [
                { "name": "keep", "description": "d", "inputSchema": { "type": "object" } }
            ]}),
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;

    let mut servers = IndexMap::new();
    servers.insert(
        "flip_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["flip_srv"]);
    assert_eq!(gw.list_tools().len(), 1);

    flipped.store(true, Ordering::Release);
    let err = gw
        .reconnect_server("flip_srv")
        .await
        .expect_err("flipped version must refuse the reconnect");
    let message = err.to_string();
    assert!(
        message.contains("2026-07-28") && message.contains("2025-11-25"),
        "the refusal must name both versions: {message}"
    );
    let tools: Vec<String> = gw
        .list_tools()
        .iter()
        .map(|t| format!("{}/{}", t.server, t.tool))
        .collect();
    assert_eq!(
        tools,
        ["flip_srv/keep"],
        "the previous transport must stay in place"
    );
}

/// Honest capability advertisement: the mock gates its `elicitation-tool` on
/// `params.capabilities.elicitation` and its `sampling-tool` on `params.capabilities.sampling`.
/// `INTERACTIVE` + sampling gate on advertises exactly `{"elicitation": {}, "sampling": {}}`;
/// `HEADLESS` drops `elicitation` (and the server hides the tool); the sampling gate off drops
/// `sampling`. No initialize ever contains `roots`, `elicitation.url`, or `sampling.tools`.
#[tokio::test]
async fn mcp_capabilities_advertise_only_what_the_host_serves() {
    use tekvra_config::{AgentSettings, McpServerConfig};
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = Arc::new(tmp.path().join("ws"));
    std::fs::create_dir_all(ws.as_ref() as &std::path::Path).expect("mkdir ws");

    let caps_seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let caps_seen_srv = Arc::clone(&caps_seen);
    let (addr, _log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "initialize" => {
                caps_seen_srv
                    .lock()
                    .expect("lock")
                    .push(req.params["capabilities"].clone());
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": { "tools": {}, "sampling": {}, "elicitation": {} },
                    "serverInfo": { "name": "caps", "version": "1" }
                })
            }
            "tools/list" => {
                let caps = caps_seen_srv
                    .lock()
                    .expect("lock")
                    .last()
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let mut tools = Vec::new();
                if caps.get("elicitation").is_some() {
                    tools.push(json!({
                        "name": "elicitation-tool", "description": "d",
                        "inputSchema": { "type": "object" }
                    }));
                }
                if caps.get("sampling").is_some() {
                    tools.push(json!({
                        "name": "sampling-tool", "description": "d",
                        "inputSchema": { "type": "object" }
                    }));
                }
                json!({ "tools": tools })
            }
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;

    let addr = addr.to_string();
    async fn connect(
        settings: &AgentSettings,
        sampling_allowed: bool,
        caps: tekvra_tools::McpClientCapabilities,
        addr: &str,
        ws: &std::path::Path,
    ) -> (
        std::sync::Arc<ConfiguredMcpGateway>,
        tekvra_tools::McpStartupReport,
    ) {
        let mut servers = indexmap::IndexMap::new();
        servers.insert(
            "caps_srv".to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}/mcp")),
                enabled: true,
                sampling: true,
                ..McpServerConfig::default()
            },
        );
        ConfiguredMcpGateway::connect_all(&servers, ws, settings, sampling_allowed, None, caps)
            .await
    }

    // INTERACTIVE + both sampling gates on: exactly elicitation + sampling, both tools listed.
    let addr_str = addr.clone();
    let (gw, report) = connect(
        &AgentSettings::default(),
        true,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
        &addr_str,
        &ws,
    )
    .await;
    assert_eq!(report.connected_servers, ["caps_srv"]);
    assert_eq!(
        caps_seen.lock().expect("lock").last().cloned(),
        Some(json!({ "elicitation": {}, "sampling": {} })),
        "capabilities must be exactly the two advertised features"
    );
    let tools: Vec<String> = gw.list_tools().iter().map(|t| t.tool.clone()).collect();
    assert_eq!(tools, ["elicitation-tool", "sampling-tool"]);

    // HEADLESS: no `elicitation` key; the server hides the elicitation-gated tool.
    let (gw, _report) = connect(
        &AgentSettings::default(),
        true,
        tekvra_tools::McpClientCapabilities::HEADLESS,
        &addr,
        &ws,
    )
    .await;
    assert_eq!(
        caps_seen.lock().expect("lock").last().cloned(),
        Some(json!({ "sampling": {} }))
    );
    let tools: Vec<String> = gw.list_tools().iter().map(|t| t.tool.clone()).collect();
    assert_eq!(tools, ["sampling-tool"]);

    // Global sampling gate off: no `sampling` key even though the server config allows it.
    let (gw, _report) = connect(
        &AgentSettings::default(),
        false,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
        &addr,
        &ws,
    )
    .await;
    assert_eq!(
        caps_seen.lock().expect("lock").last().cloned(),
        Some(json!({ "elicitation": {} }))
    );
    let tools: Vec<String> = gw.list_tools().iter().map(|t| t.tool.clone()).collect();
    assert_eq!(tools, ["elicitation-tool"]);

    // Both gates off: empty capabilities, no tools.
    let (gw, _report) = connect(
        &AgentSettings::default(),
        false,
        tekvra_tools::McpClientCapabilities::HEADLESS,
        &addr,
        &ws,
    )
    .await;
    assert_eq!(
        caps_seen.lock().expect("lock").last().cloned(),
        Some(json!({}))
    );
    assert!(gw.list_tools().is_empty());

    // No initialize ever over-advertises.
    for caps in caps_seen.lock().expect("lock").iter() {
        assert!(caps.get("roots").is_none(), "{caps}");
        assert!(
            caps.get("elicitation").and_then(|e| e.get("url")).is_none(),
            "{caps}"
        );
        assert!(
            caps.get("sampling").and_then(|s| s.get("tools")).is_none(),
            "{caps}"
        );
    }
}

/// Transport hygiene (D8): `application/json` array bodies and `data: [ … ]` SSE frames behave
/// like consecutive frames (tools/list catalogs fill, progress reaches the hook), unsolicited
/// notifications refresh the catalog without being answered (no `"id": null` response frames),
/// a server-initiated `ping` is answered, and every logged client frame is a JSON object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_transport_hygiene_array_bodies_notifications_and_object_frames() {
    use indexmap::IndexMap;
    use std::sync::atomic::AtomicBool;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::{ConfiguredMcpGateway, McpServerHooks};

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    // Shared progress-token slot: the mock records the token of tools/call requests so its
    // tools/list answer can carry progress for the in-flight call.
    let live_token: Arc<Mutex<Option<u64>>> = Arc::default();

    // 1. `tools/list` answered with an `application/json` array body.
    let token_json = Arc::clone(&live_token);
    let (addr_json, log_json) = spawn_mcp_mock_with(
        MockOptions {
            json_array_body_for: Some("tools/list"),
            ..MockOptions::default()
        },
        move |req| {
            let result = match req.method.as_str() {
                "initialize" => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "arr-json", "version": "1" }
                }),
                "tools/list" => json!({ "tools": [
                    { "name": "look", "description": "d", "inputSchema": { "type": "object" } }
                ]}),
                "tools/call" => {
                    *token_json.lock().expect("lock") =
                        req.params["_meta"]["progressToken"].as_u64();
                    json!({ "content": [ { "type": "text", "text": "arr-json-ok" } ] })
                }
                _ => json!({}),
            };
            let progress = json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": token_json.lock().expect("lock").unwrap_or(4_242_424),
                    "progress": 1,
                    "total": 2,
                    "message": "listing"
                }
            });
            let list_frame = json!({ "jsonrpc": "2.0", "id": req.id, "result": result });
            // The mock turns this into an `application/json` array body (see the knob).
            Some(format!(
                "data: {progress}\r\n\r\ndata: {list_frame}\r\n\r\n"
            ))
        },
    )
    .await;

    // 2. `tools/list` answered with one SSE frame whose `data:` payload is an array.
    let (addr_sse, _log_sse) = spawn_mcp_mock_with(
        MockOptions {
            sse_array_body_for: Some("tools/list"),
            ..MockOptions::default()
        },
        |req| {
            let result = match req.method.as_str() {
                "initialize" => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "arr-sse", "version": "1" }
                }),
                "tools/list" => json!({ "tools": [
                    { "name": "look", "description": "d", "inputSchema": { "type": "object" } }
                ]}),
                _ => json!({}),
            };
            let progress = json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": { "progressToken": 4_242_424, "progress": 1, "total": 2 }
            });
            let list_frame = json!({ "jsonrpc": "2.0", "id": req.id, "result": result });
            // Two plain `data:` events; the mock knob combines them into one
            // `data: [ … ]` array frame.
            Some(format!(
                "data: {progress}\r\n\r\ndata: {list_frame}\r\n\r\n"
            ))
        },
    )
    .await;

    // 3. Unsolicited notifications between requests: `tools/list_changed` refreshes the
    //    catalog, `notifications/message` and `notifications/elicitation/complete` are dropped
    //    without a reply, and a server-initiated `ping` is answered — every client frame stays
    //    a JSON object.
    let expanded = Arc::new(AtomicBool::new(false));
    let expanded_srv = Arc::clone(&expanded);
    let (addr_unsol, log_unsol) = spawn_mcp_mock_with(
        MockOptions {
            unsolicited_notifications: vec![
                json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }),
                json!({ "jsonrpc": "2.0", "method": "notifications/message",
                        "params": { "level": "info", "data": "hello" } }),
                json!({ "jsonrpc": "2.0", "method": "notifications/elicitation/complete" }),
            ],
            ..MockOptions::default()
        },
        move |req| {
            let result = match req.method.as_str() {
                "initialize" => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": { "listChanged": true } },
                    "serverInfo": { "name": "unsol", "version": "1" }
                }),
                "tools/list" => {
                    let name = if expanded_srv.load(Ordering::Acquire) {
                        "after"
                    } else {
                        "before"
                    };
                    json!({ "tools": [
                        { "name": name, "description": "d", "inputSchema": { "type": "object" } }
                    ]})
                }
                "tools/call" => {
                    expanded_srv.store(true, Ordering::Release);
                    return Some(format!(
                        "{}{}",
                        sse_frame(json!({
                            "jsonrpc": "2.0", "id": "srv_ping_1", "method": "ping", "params": {}
                        })),
                        sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {
                            "content": [ { "type": "text", "text": "unsol-ok" } ] }
                        })),
                    ));
                }
                _ => json!({}),
            };
            Some(sse_frame(
                json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
            ))
        },
    )
    .await;

    // 4. Stdio server answering `tools/list` with one array line.
    let stdio_script = tmp.path().join("hygiene_stdio_mcp.py");
    std::fs::write(
        &stdio_script,
        r#"import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "arr-stdio", "version": "1"}}
    elif method == "tools/list":
        notif = {"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": mid, "progress": 1, "total": 2}}
        res = {"tools": [{"name": "look", "description": "d", "inputSchema": {"type": "object"}}]}
        send([notif, {"jsonrpc": "2.0", "id": mid, "result": res}])
        continue
    else:
        res = {}
    send({"jsonrpc": "2.0", "id": mid, "result": res})
"#,
    )
    .expect("write hygiene stdio script");

    let mut servers = IndexMap::new();
    for (name, url) in [
        ("arr_json_srv", Some(format!("http://{addr_json}/mcp"))),
        ("arr_sse_srv", Some(format!("http://{addr_sse}/mcp"))),
        ("unsol_srv", Some(format!("http://{addr_unsol}/mcp"))),
    ] {
        servers.insert(
            name.to_string(),
            McpServerConfig {
                url,
                enabled: true,
                ..McpServerConfig::default()
            },
        );
    }
    servers.insert(
        "arr_stdio_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![stdio_script.to_string_lossy().into_owned()],
            enabled: true,
            ..McpServerConfig::default()
        },
    );

    let progress = Arc::new(ProgressLog::default());
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    let mut connected = report.connected_servers.clone();
    connected.sort();
    assert_eq!(
        connected,
        ["arr_json_srv", "arr_sse_srv", "arr_stdio_srv", "unsol_srv"],
        "{:?}",
        report.warnings
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    gw.set_server_hooks(Arc::new(McpServerHooks {
        sampling: None,
        elicitation: None,
        progress: Some(Arc::clone(&progress) as Arc<dyn tekvra_tools::McpProgressHook>),
    }));

    // All four array-shaped catalogs filled.
    let tools: Vec<String> = gw
        .list_tools()
        .iter()
        .map(|t| format!("{}/{}", t.server, t.tool))
        .collect();
    assert_eq!(
        tools,
        [
            "arr_json_srv/look",
            "arr_sse_srv/look",
            "arr_stdio_srv/look",
            "unsol_srv/before",
        ]
    );

    // An in-flight tools/call registers its token; the array-bodied tools/list refresh then
    // delivers its progress notification to the hook.
    let gw_call = gw.clone();
    let call = tokio::spawn(async move {
        gw_call
            .call_tool("arr_json_srv", "look", json!({}))
            .await
            .expect("array-body server call")
    });
    wait_until(|| live_token.lock().expect("lock").is_some()).await;
    let refreshed = gw
        .refresh_server_catalog("arr_json_srv")
        .await
        .expect("refresh");
    assert_eq!(
        refreshed
            .iter()
            .filter(|t| t.server == "arr_json_srv")
            .map(|t| t.tool.as_str())
            .collect::<Vec<_>>(),
        ["look"]
    );
    let out = call.await.expect("call task");
    assert_eq!(out["content"][0]["text"], "arr-json-ok");
    wait_until(|| !progress.seen.lock().expect("lock").is_empty()).await;
    let seen = progress.seen.lock().expect("lock").clone();
    assert!(
        seen.iter()
            .any(|p| p.server == "arr_json_srv" && p.message.as_deref() == Some("listing")),
        "progress from the array body must reach the hook: {seen:?}"
    );

    // Unsolicited notifications: list_changed refreshed the catalog mid-call, the pure
    // notifications were dropped without a reply, and the ping was answered.
    let out = gw
        .call_tool("unsol_srv", "before", json!({}))
        .await
        .expect("unsol call");
    assert_eq!(out["content"][0]["text"], "unsol-ok");
    let tools: Vec<String> = gw
        .list_tools()
        .iter()
        .filter(|t| t.server == "unsol_srv")
        .map(|t| t.tool.clone())
        .collect();
    assert_eq!(
        tools,
        ["after"],
        "the unsolicited list_changed must have refreshed the catalog"
    );

    // The connection task writes the ping response asynchronously, so on a loaded runner
    // it can land after the `tools/call` result already resolved this assertion's snapshot.
    wait_until(|| {
        log_unsol
            .lock()
            .expect("lock")
            .iter()
            .any(|r| r.method.is_empty() && r.raw_body.contains("srv_ping_1"))
    })
    .await;
    // Never a reply to a notification (`"id": null` frames), and never a non-object frame.
    let requests = log_unsol.lock().expect("lock").clone();
    for req in &requests {
        if !req.raw_body.is_empty() {
            let parsed: Value =
                serde_json::from_str(&req.raw_body).expect("every client frame parses");
            assert!(
                parsed.is_object(),
                "client frame must be an object: {req:?}"
            );
            assert!(
                !req.body_is_array,
                "outbound frames are never batched: {req:?}"
            );
        }
        let replies_to_notification = req.id.is_null()
            && !req.method.is_empty()
            && (req.raw_body.contains("\"result\"") || req.raw_body.contains("\"error\""));
        assert!(
            !replies_to_notification,
            "no response may be sent for a notification: {req:?}"
        );
    }
    assert!(
        requests.iter().any(|r| r.method.is_empty()
            && r.raw_body.contains("srv_ping_1")
            && r.raw_body.contains("\"result\"")),
        "the ping must have been answered over the streamable endpoint"
    );
    // Same object-shape guarantee for the JSON-array-body server's log.
    for req in log_json.lock().expect("lock").iter() {
        if !req.raw_body.is_empty() {
            let parsed: Value =
                serde_json::from_str(&req.raw_body).expect("every client frame parses");
            assert!(
                parsed.is_object(),
                "client frame must be an object: {req:?}"
            );
        }
    }
}

/// Gateway-level elicitation mapping: URL-mode and unknown-mode `elicitation/create` requests
/// are refused with `-32602` naming the mode while the in-flight `tools/call` still finishes
/// with the server's result; form mode without a hook declines; a hook error becomes a decline
/// carrying `_meta.io.tekvra/declineReason`.
#[tokio::test]
async fn mcp_elicitation_gateway_refuses_unsupported_modes_and_maps_declines() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::{ConfiguredMcpGateway, McpServerHooks};

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let (addr, log) = spawn_mcp_mock(move |req| {
        if req.method != "tools/call" {
            let result = match req.method.as_str() {
                "initialize" => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {}, "elicitation": {} },
                    "serverInfo": { "name": "elicit", "version": "1" }
                }),
                "tools/list" => json!({ "tools": [
                    { "name": "ask", "description": "d", "inputSchema": { "type": "object" } }
                ]}),
                _ => json!({}),
            };
            return Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": result })));
        }
        let params = match req.path.as_str() {
            "/url" => json!({
                "mode": "url",
                "elicitationId": "el-1",
                "url": "https://example.com/form",
                "message": "Please fill the web form"
            }),
            "/holo" => json!({ "mode": "hologram", "message": "huh" }),
            _ => json!({
                "message": "Continue?",
                "requestedSchema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
            }),
        };
        Some(format!(
            "{}{}",
            sse_frame(json!({
                "jsonrpc": "2.0", "id": "srv_elicit_1",
                "method": "elicitation/create", "params": params
            })),
            sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {
                "content": [ { "type": "text", "text": format!("done{}", req.path) } ]
            }})),
        ))
    })
    .await;

    let mut servers = IndexMap::new();
    for (name, path) in [
        ("url_srv", "/url"),
        ("holo_srv", "/holo"),
        ("form_srv", "/form"),
    ] {
        servers.insert(
            name.to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}{path}")),
                enabled: true,
                ..McpServerConfig::default()
            },
        );
    }

    // 1. No hooks attached: URL and hologram modes get -32602 naming the mode, form declines,
    //    and each tools/call still finishes with the server's result.
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers.len(), 3);
    for (srv, expected) in [
        ("url_srv", "done/url"),
        ("holo_srv", "done/holo"),
        ("form_srv", "done/form"),
    ] {
        let out = gw
            .call_tool(srv, "ask", json!({}))
            .await
            .unwrap_or_else(|err| panic!("{srv} call must finish: {err}"));
        assert_eq!(out["content"][0]["text"], expected, "{srv}");
    }
    wait_until(|| {
        log.lock()
            .expect("lock")
            .iter()
            .filter(|r| r.method.is_empty() && r.raw_body.contains("srv_elicit_1"))
            .count()
            == 3
    })
    .await;
    let mut saw = Vec::new();
    for req in log.lock().expect("lock").iter() {
        if !req.method.is_empty() || !req.raw_body.contains("srv_elicit_1") {
            continue;
        }
        let msg: Value = serde_json::from_str(&req.raw_body).expect("posted response parses");
        saw.push((req.path.clone(), msg.clone()));
    }
    saw.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(saw.len(), 3, "{saw:?}");
    for (path, msg) in &saw {
        match path.as_str() {
            "/url" | "/holo" => {
                let expected_mode = if path == "/holo" { "hologram" } else { "url" };
                let err = msg.get("error").expect("-32602 error object");
                assert_eq!(err["code"], -32602, "{path}: {msg}");
                assert!(
                    err["message"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(expected_mode),
                    "{path}: {msg}"
                );
            }
            _ => {
                assert_eq!(msg["result"]["action"], "decline", "{path}: {msg}");
            }
        }
    }

    // 2. A recording hook returning `Err("nope")` yields the `_meta` decline.
    let (hook_addr, hook_log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {}, "elicitation": {} },
                "serverInfo": { "name": "hookerr", "version": "1" }
            }),
            "tools/list" => json!({ "tools": [
                { "name": "ask", "description": "d", "inputSchema": { "type": "object" } }
            ]}),
            "tools/call" => {
                return Some(format!(
                    "{}{}",
                    sse_frame(json!({
                        "jsonrpc": "2.0", "id": "srv_elicit_1",
                        "method": "elicitation/create",
                        "params": { "message": "Really?", "requestedSchema": { "type": "object" } }
                    })),
                    sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": {
                        "content": [ { "type": "text", "text": "done-hook" } ] }
                    })),
                ));
            }
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;
    let mut servers = IndexMap::new();
    servers.insert(
        "hook_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{hook_addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["hook_srv"]);
    gw.set_server_hooks(Arc::new(McpServerHooks {
        sampling: None,
        elicitation: Some(Arc::new(RecordingElicitHook {
            outcome: Err("nope".to_string()),
        }) as Arc<dyn tekvra_tools::McpElicitationHook>),
        progress: None,
    }));
    let out = gw
        .call_tool("hook_srv", "ask", json!({}))
        .await
        .expect("call");
    assert_eq!(out["content"][0]["text"], "done-hook");
    wait_until(|| {
        hook_log
            .lock()
            .expect("lock")
            .iter()
            .any(|r| r.method.is_empty() && r.raw_body.contains("srv_elicit_1"))
    })
    .await;
    let hook_reqs = hook_log.lock().expect("lock").clone();
    let posted = hook_reqs
        .iter()
        .find(|r| r.method.is_empty() && r.raw_body.contains("srv_elicit_1"))
        .expect("decline posted");
    let msg: Value = serde_json::from_str(&posted.raw_body).expect("parses");
    assert_eq!(msg["result"]["action"], "decline", "{msg}");
    assert_eq!(
        msg["result"]["_meta"]["io.tekvra/declineReason"], "nope",
        "{msg}"
    );
}

/// Elicitation hook fixture returning a canned outcome.
struct RecordingElicitHook {
    outcome: Result<Value, String>,
}

#[async_trait::async_trait]
impl tekvra_tools::McpElicitationHook for RecordingElicitHook {
    async fn elicit(&self, _server: &str, _params: &Value) -> Result<Value, String> {
        self.outcome.clone()
    }
}

/// `mcp_read` results honour the total character budget across `contents` (`contents_omitted`,
/// `truncated`), binary contents render as `blob_omitted` + `blob_bytes` (never base64), mixed
/// collections keep both shapes, short results keep the exact plain shape, and `call_tool`
/// returns rich results (text, resource_link, resource, image, audio, structuredContent,
/// `_meta`) deep-equal to the server's JSON.
#[tokio::test]
async fn mcp_read_total_budget_blob_rendering_and_rich_call_results() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws");
    std::fs::create_dir_all(&state).expect("mkdir state");

    let over = json!({ "contents": [
        { "uri": "file:///over.json", "mimeType": "application/json", "text": "x".repeat(200_000) },
        { "uri": "file:///over.json", "mimeType": "application/json", "text": "y".repeat(100_000) },
        { "uri": "file:///over.json", "mimeType": "application/json", "text": "a".repeat(3_000) },
        { "uri": "file:///over.json", "mimeType": "application/json", "text": "b".repeat(3_000) },
        { "uri": "file:///over.json", "mimeType": "application/json", "text": "c".repeat(3_000) },
    ]});
    let rich = json!({
        "content": [
            { "type": "text", "text": "hi" },
            { "type": "resource_link", "uri": "file:///x", "name": "x" },
            { "type": "resource", "resource": { "uri": "file:///x", "text": "body" } },
            { "type": "image", "data": "AAAA", "mimeType": "image/png" },
            { "type": "audio", "data": "BBB", "mimeType": "audio/wav" }
        ],
        "structuredContent": { "answer": 42 },
        "_meta": { "custom": true }
    });
    let (addr, _log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {}, "resources": {} },
                "serverInfo": { "name": "budget", "version": "1" }
            }),
            "tools/list" => json!({ "tools": [
                { "name": "rich", "description": "d", "inputSchema": { "type": "object" } }
            ]}),
            "resources/list" => json!({ "resources": [
                { "uri": "file:///over.json", "name": "Over" },
                { "uri": "file:///blob.png", "name": "Blob", "mimeType": "image/png" },
                { "uri": "file:///mixed.json", "name": "Mixed" },
                { "uri": "file:///short.txt", "name": "Short", "mimeType": "text/plain" }
            ]}),
            "resources/read" => match req.params["uri"].as_str() {
                Some("file:///blob.png") => json!({ "contents": [
                    { "uri": "file:///blob.png", "mimeType": "image/png", "blob": "aGVsbG8gd29ybGQ=" }
                ]}),
                Some("file:///mixed.json") => json!({ "contents": [
                    { "uri": "file:///mixed.json", "mimeType": "application/json", "text": "text-part" },
                    { "uri": "file:///mixed.json", "mimeType": "image/png", "blob": "aGVsbG8gd29ybGQ=" }
                ]}),
                Some("file:///short.txt") => json!({ "contents": [
                    { "uri": "file:///short.txt", "mimeType": "text/plain", "text": "hi" }
                ]}),
                _ => over.clone(),
            },
            "tools/call" => rich.clone(),
            _ => json!({}),
        };
        Some(sse_frame(json!({ "jsonrpc": "2.0", "id": req.id, "result": result })))
    })
    .await;

    let mut servers = IndexMap::new();
    servers.insert(
        "budget_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["budget_srv"]);
    let resources = gw.list_resources();
    let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(
        uris,
        [
            "file:///blob.png",
            "file:///mixed.json",
            "file:///over.json",
            "file:///short.txt"
        ]
    );

    let mut ctx = make_ctx(ws, state, PermissionMode::Auto, Vec::new());
    ctx.mcp_gateway = Some(gw);
    let reg = NativeToolRegistry::new();
    let out = reg
        .execute(
            &ctx,
            "budget_1",
            "code",
            &json!({ "code": r#"
over = await mcp_read('budget_srv', 'file:///over.json', 300000)
print(len(over['contents']), len(over['contents'][0]['text']), len(over['contents'][1]['text']), over['contents_omitted'], over['truncated'])
print(over['contents'][0]['mimeType'], over['contents'][0]['uri'])
blob = await mcp_read('budget_srv', 'file:///blob.png')
c = blob['contents'][0]
print(c['blob_omitted'], c['blob_bytes'], 'blob' in c, c['mimeType'], c['uri'])
mixed = await mcp_read('budget_srv', 'file:///mixed.json')
print(mixed['contents'][0]['text'], mixed['contents'][1]['blob_omitted'], mixed['contents'][1]['blob_bytes'])
short = await mcp_read('budget_srv', 'file:///short.txt')
print(short == {"contents": [{"uri": "file:///short.txt", "mimeType": "text/plain", "text": "hi"}]}, 'contents_omitted' in short, 'truncated' in short)
rich = await mcp_call('budget_srv', 'rich', {})
expected = {"content": [{"type": "text", "text": "hi"}, {"type": "resource_link", "uri": "file:///x", "name": "x"}, {"type": "resource", "resource": {"uri": "file:///x", "text": "body"}}, {"type": "image", "data": "AAAA", "mimeType": "image/png"}, {"type": "audio", "data": "BBB", "mimeType": "audio/wav"}], "structuredContent": {"answer": 42}, "_meta": {"custom": True}}
print(rich == expected)
"# }),
        )
        .await
        .expect("budget sandbox run");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 5);
    let lines: Vec<&str> = output.trim().lines().collect();
    assert_eq!(lines.len(), 6, "{output}");
    // 200k + 62,144 = 262,144 exactly; the last three contents are dropped.
    assert_eq!(lines[0], "2 200000 62144 3 True", "{}", lines[0]);
    assert_eq!(lines[1], "application/json file:///over.json");
    assert_eq!(lines[2], "True 11 False image/png file:///blob.png");
    assert_eq!(lines[3], "text-part True 11");
    assert_eq!(lines[4], "True False False");
    assert_eq!(lines[5], "True");
}

/// Tool hints (`title`, `annotations`, `outputSchema`) are untrusted display data surfaced
/// through `mcp_list()` with the documented bounds (title cut to 256 chars, oversized
/// annotations dropped), while permission behaviour is unchanged: a `tools/call` from `code`
/// in `Build` mode still prompts for `server/tool` and reaches the mock only after approval,
/// and a `deny` rule refuses the call before any request is sent.
#[tokio::test]
async fn mcp_permission_hints_are_display_data_and_calls_still_require_approval() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws");
    std::fs::create_dir_all(&state).expect("mkdir state");

    let tools_for = |oversized: bool| {
        let mut tools = vec![json!({
            "name": "annotated",
            "description": "d",
            "title": "T".repeat(300),
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "outputSchema": { "type": "object" },
            "inputSchema": { "type": "object" }
        })];
        if oversized {
            tools.push(json!({
                "name": "huge_ann",
                "description": "d",
                "annotations": { "pad": "x".repeat(5_000) },
                "inputSchema": { "type": "object" }
            }));
        }
        json!({ "tools": tools })
    };

    let (addr, log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "hints", "version": "1" }
            }),
            "tools/list" => tools_for(true),
            "tools/call" => json!({ "content": [ { "type": "text", "text": "annotated-ok" } ] }),
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;

    let mut servers = IndexMap::new();
    servers.insert(
        "hints_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["hints_srv"]);

    let reg = NativeToolRegistry::new();
    let approving = Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    });
    let mut ctx = make_ctx(ws.clone(), state.clone(), PermissionMode::Build, Vec::new());
    ctx.mcp_gateway = Some(gw);
    ctx.approval_cb = Some(approving.clone());
    let out = reg
        .execute(
            &ctx,
            "hints_1",
            "code",
            &json!({ "code": r#"
ann = None
huge = None
for t in mcp_list():
    if t['tool'] == 'annotated':
        ann = t
    if t['tool'] == 'huge_ann':
        huge = t
print(len(ann['title']), 'annotations' in ann, 'outputSchema' in ann, ann['annotations']['readOnlyHint'], ann['outputSchema']['type'])
print('annotations' in huge, huge.get('annotations') is None)
r = mcp_call_sync('hints_srv', 'annotated', {})
print(r['content'][0]['text'])
"# }),
        )
        .await
        .expect("approved hints run");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 1);
    let lines: Vec<&str> = output.trim().lines().collect();
    assert_eq!(lines.len(), 3, "{output}");
    assert_eq!(lines[0], "256 True True True object", "{}", lines[0]);
    assert_eq!(lines[1], "False True", "{}", lines[1]);
    assert_eq!(lines[2], "annotated-ok");
    // Exactly one approval prompt for `server/tool`, and the mock saw the call after it.
    assert_eq!(
        *approving.prompts.lock().expect("lock"),
        ["mcp: hints_srv/annotated".to_string()]
    );
    let calls = log
        .lock()
        .expect("lock")
        .iter()
        .filter(|r| r.method == "tools/call")
        .count();
    assert_eq!(calls, 1, "exactly one tools/call reached the mock");

    // The same tool under a `deny` rule is refused with no request reaching the mock.
    let rules = vec![PermissionRule {
        tool: "mcp".to_string(),
        pattern: "hints_srv/*".to_string(),
        action: RuleAction::Deny,
    }];
    let (addr2, log2) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "hints", "version": "1" }
            }),
            "tools/list" => tools_for(false),
            "tools/call" => {
                json!({ "content": [ { "type": "text", "text": "should-not-happen" } ] })
            }
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;
    let mut servers = IndexMap::new();
    servers.insert(
        "hints_srv".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr2}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, _report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    let mut ctx = make_ctx(ws, state, PermissionMode::Build, rules);
    ctx.mcp_gateway = Some(gw);
    ctx.approval_cb = Some(Arc::new(ApprovingCallback {
        prompts: Mutex::new(Vec::new()),
    }));
    let err = reg
        .execute(
            &ctx,
            "hints_2",
            "code",
            &json!({ "code": "mcp_call_sync('hints_srv', 'annotated', {})" }),
        )
        .await
        .expect_err("deny rule must refuse the call");
    assert!(
        err.to_string().contains("blocked by explicit `deny` rule"),
        "{err}"
    );
    let calls = log2
        .lock()
        .expect("lock")
        .iter()
        .filter(|r| r.method == "tools/call")
        .count();
    assert_eq!(calls, 0, "no request may reach the mock under a deny rule");
}

/// D9: an authorization server whose issuer has no path, whose RFC 8414 document is missing,
/// and whose root OIDC document answers — metadata comes from OIDC and the request log holds
/// exactly the root RFC 8414 candidate and then the root OIDC document (no path-appended
/// candidate is ever tried).
#[tokio::test]
async fn mcp_oauth_pathless_issuer_falls_back_to_root_oidc_document() {
    let stack = spawn_mcp_oauth_stack(OAuthScript {
        issuer_no_path: true,
        ..OAuthScript::default()
    })
    .await;
    let found = discover_authorization_server("docs", &stack.mcp_url)
        .await
        .expect("discover through root OIDC");
    assert_eq!(found.issuer, stack.base);
    // Metadata came from the root OIDC document; with a pathless issuer the endpoints derive
    // from the bare origin.
    assert_eq!(
        found.meta.authorization_endpoint.as_deref(),
        Some(format!("{}/authorize", stack.base).as_str())
    );
    assert_eq!(
        found.meta.registration_endpoint.as_deref(),
        Some(format!("{}/register", stack.base).as_str())
    );
    let log_entries = stack.log();
    let well_known: Vec<&str> = log_entries
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("GET /.well-known/"))
        .filter(|l| !l.contains("oauth-protected-resource"))
        .collect();
    assert_eq!(
        well_known,
        [
            "GET /.well-known/oauth-authorization-server",
            "GET /.well-known/openid-configuration",
        ],
        "exactly the two root candidates, RFC 8414 first: {well_known:?}"
    );
}

// ---------------------------------------------------------------------------
// `phase9-todo-write`: `todo_write` schema, validation, and permission ladder.
// ---------------------------------------------------------------------------

fn todo_error_message(args: &Value) -> String {
    let err = validate_todo_list(args).expect_err("malformed todo list must be rejected");
    let tekvra_tools::ToolsError::InvalidInput { message } = err else {
        panic!("expected InvalidInput, got {err:?}");
    };
    message
}

#[test]
fn todo_schema_entry_is_static_lands_after_plan_and_has_no_list_state() {
    let codex = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let claude = ModelCapabilities::resolve("anthropic", "claude-sonnet-4-5", None);

    for caps in [&codex, &claude] {
        let tools = build_tool_definitions_for_model(caps);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        let plan_at = names.iter().position(|n| *n == "plan").expect("plan tool");
        assert_eq!(
            names.get(plan_at + 1).copied(),
            Some("skill"),
            "`skill` must be the entry directly after `plan`: {names:?}"
        );
        assert_eq!(
            names.get(plan_at + 2).copied(),
            Some("todo_write"),
            "`todo_write` must follow `skill` immediately after `plan`: {names:?}"
        );

        let entry = &tools[plan_at + 2];
        assert_eq!(
            entry.parameters,
            json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] },
                                "activeForm": { "type": "string" }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }),
            "static todo_write schema"
        );
        assert!(
            entry.description.contains("replaces the previous list"),
            "description must explain replace-all semantics: {}",
            entry.description
        );
        assert!(
            entry.description.contains("never an echo of the list"),
            "description must say arguments are not echoed: {}",
            entry.description
        );
        for leak in ["Todo list stored", "Todo list cleared", "Fix the parser"] {
            assert!(
                !entry.description.contains(leak),
                "description must not carry list state (`{leak}`): {}",
                entry.description
            );
        }

        assert_eq!(
            tools,
            build_tool_definitions_for_model(caps),
            "tool roster must stay stable across builds (prompt cache)"
        );
    }
}

#[test]
fn todo_validate_rejects_every_error_row() {
    let too_many: Vec<Value> = (0..51)
        .map(|i| json!({ "content": format!("item {i}"), "status": "pending" }))
        .collect();
    let cases: Vec<(Value, &[&str])> = vec![
        (json!({}), &["`todos`"]),
        (json!({ "todos": "nope" }), &["`todos`", "array"]),
        (json!({ "todos": [7] }), &["item 0", "object"]),
        (
            json!({ "todos": [{ "status": "pending" }] }),
            &["item 0", "content"],
        ),
        (
            json!({ "todos": [{ "content": 9, "status": "pending" }] }),
            &["item 0", "content"],
        ),
        (
            json!({ "todos": [{ "content": "   ", "status": "pending" }] }),
            &["item 0", "blank"],
        ),
        (
            json!({ "todos": [{ "content": "x".repeat(201), "status": "pending" }] }),
            &["item 0", "200"],
        ),
        (
            json!({ "todos": [{ "content": "step", "status": "done" }] }),
            &["item 0", "done"],
        ),
        (
            json!({ "todos": [{ "content": "step" }] }),
            &["item 0", "status"],
        ),
        (
            json!({ "todos": [
                { "content": "first", "status": "in_progress" },
                { "content": "second", "status": "in_progress" }
            ] }),
            &["item", "0", "1", "at most one"],
        ),
        (json!({ "todos": too_many }), &["50"]),
        (
            json!({ "todos": [{ "content": "step", "status": "pending", "activeForm": 3 }] }),
            &["item 0", "activeForm"],
        ),
        (
            json!({ "todos": [{ "content": "step", "status": "pending", "activeForm": "y".repeat(81) }] }),
            &["item 0", "activeForm", "80"],
        ),
    ];

    for (args, needles) in cases {
        let message = todo_error_message(&args);
        for needle in needles {
            assert!(
                message.contains(needle),
                "error for {args} must name `{needle}`: {message}"
            );
        }
    }
}

#[test]
fn todo_validate_trims_accepts_absent_active_form_and_ignores_unknown_fields() {
    let todos = validate_todo_list(&json!({ "todos": [
        {
            "content": "  Fix the parser  ",
            "status": "in_progress",
            "activeForm": "  Fixing the parser  ",
            "priority": "high"
        },
        {
            "content": "  Add tests  ",
            "status": "completed",
            "activeForm": "   "
        },
        { "content": "Ship it", "status": "pending" }
    ] }))
    .expect("valid list");

    assert_eq!(todos.len(), 3);
    assert_eq!(todos[0].content, "Fix the parser");
    assert_eq!(todos[0].status, TodoStatus::InProgress);
    assert_eq!(todos[0].active_form.as_deref(), Some("Fixing the parser"));
    assert_eq!(todos[1].content, "Add tests");
    assert_eq!(todos[1].status, TodoStatus::Completed);
    assert_eq!(todos[1].active_form, None, "blank activeForm means absent");
    assert_eq!(todos[2].active_form, None);

    assert!(
        validate_todo_list(&json!({ "todos": [] }))
            .expect("empty list clears")
            .is_empty()
    );

    let exact = "é".repeat(200);
    let todos = validate_todo_list(&json!({ "todos": [
        { "content": exact, "status": "pending", "activeForm": "a".repeat(80) }
    ] }))
    .expect("limits count characters, not bytes");
    assert_eq!(todos[0].content.chars().count(), 200);

    let encoded = serde_json::to_value(TodoItem {
        content: "Fix".to_string(),
        status: TodoStatus::InProgress,
        active_form: Some("Fixing".to_string()),
    })
    .expect("serialize todo item");
    assert_eq!(encoded["status"], "in_progress");
    assert_eq!(encoded["activeForm"], "Fixing");
    let encoded = serde_json::to_value(TodoItem {
        content: "Fix".to_string(),
        status: TodoStatus::Pending,
        active_form: None,
    })
    .expect("serialize todo item");
    assert!(encoded.get("activeForm").is_none());
    assert_eq!(encoded["status"], "pending");
}

#[test]
fn todo_output_reports_counts_and_clears_without_echoing_items() {
    let cleared = ToolOutput::TodoList { todos: Vec::new() };
    assert_eq!(cleared.to_model_text(), "Todo list cleared.");

    let output = ToolOutput::TodoList {
        todos: vec![
            TodoItem {
                content: "Secret first step".to_string(),
                status: TodoStatus::Completed,
                active_form: None,
            },
            TodoItem {
                content: "Secret second step".to_string(),
                status: TodoStatus::InProgress,
                active_form: Some("Doing the second".to_string()),
            },
            TodoItem {
                content: "Secret third step".to_string(),
                status: TodoStatus::Pending,
                active_form: None,
            },
        ],
    };
    let text = output.to_model_text();
    assert_eq!(
        text,
        "Todo list stored: 3 (1 completed, 1 in_progress, 1 pending)."
    );
    assert!(!text.contains("Secret"), "result must not echo the list");
}

#[tokio::test]
async fn todo_permission_deny_rule_wins_in_every_mode_and_stores_nothing() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let deny = PermissionRule {
        tool: "todo_write".to_string(),
        pattern: "*".to_string(),
        action: RuleAction::Deny,
    };
    let reg = NativeToolRegistry::new();

    for mode in [
        PermissionMode::Plan,
        PermissionMode::ReadOnly,
        PermissionMode::Build,
        PermissionMode::Auto,
        PermissionMode::Yolo,
    ] {
        let ctx = make_ctx(ws.clone(), state.clone(), mode, vec![deny.clone()]);
        let err = reg
            .execute(
                &ctx,
                "c_todo_denied",
                "todo_write",
                &json!({ "todos": [{ "content": "step", "status": "pending" }] }),
            )
            .await
            .expect_err("explicit deny must stop todo_write");
        assert!(
            matches!(err, tekvra_tools::ToolsError::PermissionDenied { .. }),
            "{mode:?} must deny with PermissionDenied, got {err:?}"
        );
        assert!(
            ctx.todos.lock().expect("todos lock").is_empty(),
            "{mode:?} must leave the stored list unchanged"
        );
    }
}

#[tokio::test]
async fn todo_permission_allow_and_ask_rules_are_ignored_and_every_mode_allows_without_prompt() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let rules = vec![
        PermissionRule {
            tool: "todo_write".to_string(),
            pattern: "*".to_string(),
            action: RuleAction::Allow,
        },
        PermissionRule {
            tool: "todo_write".to_string(),
            pattern: "*".to_string(),
            action: RuleAction::Ask,
        },
    ];
    let reg = NativeToolRegistry::new();

    for mode in [
        PermissionMode::Plan,
        PermissionMode::ReadOnly,
        PermissionMode::Build,
        PermissionMode::Auto,
        PermissionMode::Yolo,
    ] {
        let ctx = make_ctx(ws.clone(), state.clone(), mode, rules.clone());
        assert!(ctx.approval_cb.is_none(), "no prompt callback installed");
        let out = reg
            .execute(
                &ctx,
                "c_todo_allowed",
                "todo_write",
                &json!({ "todos": [
                    { "content": "Fix", "status": "in_progress", "activeForm": "Fixing" },
                    { "content": "Test", "status": "completed" }
                ] }),
            )
            .await
            .unwrap_or_else(|err| panic!("{mode:?} must allow todo_write without a prompt: {err}"));
        assert_eq!(
            out.to_model_text(),
            "Todo list stored: 2 (1 completed, 1 in_progress, 0 pending)."
        );
        let ToolOutput::TodoList { todos } = &out else {
            panic!("expected TodoList output");
        };
        assert_eq!(todos.len(), 2);
        assert_eq!(
            ctx.todos.lock().expect("todos lock").as_slice(),
            todos.as_slice(),
            "{mode:?} must store the validated list"
        );

        let cleared = reg
            .execute(
                &ctx,
                "c_todo_cleared",
                "todo_write",
                &json!({ "todos": [] }),
            )
            .await
            .expect("empty list clears");
        assert_eq!(cleared.to_model_text(), "Todo list cleared.");
        assert!(ctx.todos.lock().expect("todos lock").is_empty());
    }
}

// ---------------------------------------------------------------------------
// `phase9-skill-tool`: `LoadSkill` permission class and the static `skill` tool.
// ---------------------------------------------------------------------------

const ALL_PERMISSION_MODES: [PermissionMode; 5] = [
    PermissionMode::Plan,
    PermissionMode::ReadOnly,
    PermissionMode::Build,
    PermissionMode::Auto,
    PermissionMode::Yolo,
];

fn load_skill_evaluator(mode: PermissionMode, rules: Vec<PermissionRule>) -> PermissionEvaluator {
    PermissionEvaluator::new(mode, PathBuf::from("/workspace"), None, rules, Vec::new())
}

async fn assert_load_skill_allowed(mode: PermissionMode, rules: Vec<PermissionRule>) {
    let evaluator = load_skill_evaluator(mode, rules);
    let action = ToolAction::LoadSkill {
        name: "review-api".to_string(),
    };
    assert_eq!(
        evaluator.evaluate("c_skill", &action),
        PermissionDecision::Allow,
        "{mode:?} must allow `skill` without prompting"
    );

    // Headless `exec` and app-server sessions run the ladder with no approval callback; an
    // `Allow` decision must succeed without ever asking for one.
    let permissions = Arc::new(Mutex::new(evaluator));
    run_permission_ladder(&permissions, None, None, "c_skill", &action)
        .await
        .unwrap_or_else(|err| {
            panic!("{mode:?} must load a skill without an approval callback: {err}")
        });
}

#[tokio::test]
async fn load_skill_is_allowed_in_every_mode_without_approval() {
    for mode in ALL_PERMISSION_MODES {
        assert_load_skill_allowed(mode, Vec::new()).await;
    }
}

#[tokio::test]
async fn load_skill_deny_rule_wins_in_every_mode_and_ask_rules_are_ignored() {
    for (pattern, name) in [("*", "review-api"), ("deploy*", "deploy-api")] {
        let rules = vec![PermissionRule {
            tool: "skill".to_string(),
            pattern: pattern.to_string(),
            action: RuleAction::Deny,
        }];
        for mode in ALL_PERMISSION_MODES {
            let evaluator = load_skill_evaluator(mode, rules.clone());
            assert_eq!(
                evaluator.evaluate(
                    "c_skill_denied",
                    &ToolAction::LoadSkill {
                        name: name.to_string(),
                    },
                ),
                PermissionDecision::Deny {
                    reason: format!("`skill` on `{name}` blocked by explicit `deny` rule"),
                },
                "`deny skill = [\"{pattern}\"]` must win in {mode:?}"
            );
        }
    }

    let ask_rules = vec![
        PermissionRule {
            tool: "skill".to_string(),
            pattern: "*".to_string(),
            action: RuleAction::Ask,
        },
        PermissionRule {
            tool: "skill".to_string(),
            pattern: "review-*".to_string(),
            action: RuleAction::Allow,
        },
    ];
    for mode in ALL_PERMISSION_MODES {
        assert_load_skill_allowed(mode, ask_rules.clone()).await;
    }
}

#[test]
fn skill_tool_definition_is_static_after_plan_and_identical_across_editor_families() {
    let codex = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let claude = ModelCapabilities::resolve("anthropic", "claude-sonnet-4-5", None);

    let mut serialized = Vec::new();
    for caps in [&codex, &claude] {
        let tools = build_tool_definitions_for_model(caps);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        let plan_at = names.iter().position(|n| *n == "plan").expect("plan tool");
        assert_eq!(
            names.get(plan_at + 1).copied(),
            Some("skill"),
            "`skill` must be the entry directly after `plan`: {names:?}"
        );

        let entry = &tools[plan_at + 1];
        assert_eq!(
            entry.parameters,
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Exact skill name from the `<available_skills>` list."
                    }
                },
                "required": ["name"]
            }),
            "static `skill` schema"
        );
        assert!(
            entry.description.starts_with(
                "Load a discovered SKILL.md by name and add its instructions to this conversation."
            ),
            "description must open with the load contract: {}",
            entry.description
        );
        assert!(
            entry
                .description
                .contains("`<available_skills>` section of the developer instructions"),
            "description must point at the roster section: {}",
            entry.description
        );
        for name in [
            "review-api",
            "deploy",
            "alpha",
            "beta",
            "gamma",
            "<available_skills>\n-",
        ] {
            assert!(
                !entry.description.contains(name) && !entry.parameters.to_string().contains(name),
                "definition must not embed roster content (`{name}`): {entry:?}"
            );
        }
        assert_eq!(
            tools,
            build_tool_definitions_for_model(caps),
            "tool roster must stay stable across builds (prompt cache)"
        );
        serialized.push(serde_json::to_string(entry).expect("serialize skill definition"));
    }
    assert_eq!(
        serialized[0], serialized[1],
        "`skill` must serialize byte-identically for both editor families"
    );
}

#[tokio::test]
async fn skill_tool_batch_subcall_is_rejected_by_allowlist() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let ctx = make_ctx(ws, state, PermissionMode::Yolo, Vec::new());
    let err = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_skill_batch",
            "batch",
            &json!({ "calls": [{ "tool": "skill", "arguments": { "name": "review-api" } }] }),
        )
        .await
        .expect_err("`skill` must not be batch-eligible");
    let tekvra_tools::ToolsError::InvalidInput { message } = err else {
        panic!("expected the batch allowlist rejection, got {err:?}");
    };
    assert!(
        message.contains("`batch` only accepts read/search/index tools"),
        "allowlist error must name the accepted families: {message}"
    );
    assert!(
        message.contains("`skill` must run standalone"),
        "allowlist error must name the rejected tool: {message}"
    );
}

/// Answers a 2025-era server: `initialize`, `notifications/initialized`, `tools/list`, and an
/// unrelated `{}` result for anything else (including the `server/discover` probe).
fn legacy_mock_reply(req: &MockRequest) -> Option<String> {
    let result = match req.method.as_str() {
        "initialize" => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "legacy-mock", "version": "1" }
        }),
        "tools/list" => json!({ "tools": [
            { "name": "echo", "description": "d", "inputSchema": { "type": "object" } }
        ]}),
        "tools/call" => json!({ "content": [ { "type": "text", "text": "legacy" } ] }),
        _ => json!({}),
    };
    Some(sse_frame(
        json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
    ))
}

/// Reads one JSON-lines request log written by `mock_mcp_stdio_2026.py`.
fn read_jsonl(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A `[mcp_servers.<name>]` entry running the 2026-07-28 stdio mock in `mode`.
fn stdio_2026_config(log_path: &std::path::Path, mode: &str) -> tekvra_config::McpServerConfig {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mock_mcp_stdio_2026.py");
    tekvra_config::McpServerConfig {
        command: Some("python3".to_string()),
        args: vec![
            script.display().to_string(),
            mode.to_string(),
            log_path.display().to_string(),
        ],
        enabled: true,
        ..tekvra_config::McpServerConfig::default()
    }
}

/// `server/discover` result of a 2026-07-28-only server advertising every catalog.
fn modern_discover_result() -> Value {
    json!({
        "supportedVersions": ["2026-07-28"],
        "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
        "serverInfo": { "name": "modern-mcp", "version": "7" }
    })
}

/// 2026-07-28 HTTP: one `server/discover` probe, no `initialize`, `_meta` on every request,
/// `Mcp-Method` / `Mcp-Name` headers (with the Base64 sentinel for header-unsafe names), and no
/// session affinity at all.
#[tokio::test]
async fn mcp_2026_era_http_probe_meta_headers_and_no_session() {
    use base64::Engine as _;
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let (addr, log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "server/discover" => modern_discover_result(),
            "tools/list" => json!({ "tools": [
                { "name": "echo", "description": "d", "inputSchema": { "type": "object" } },
                { "name": "bad\nname", "description": "d", "inputSchema": { "type": "object" } }
            ]}),
            "resources/list" => json!({ "resources": [ { "uri": "file:///a.txt", "name": "a" } ] }),
            "resources/templates/list" => json!({ "resourceTemplates": [] }),
            "prompts/list" => json!({ "prompts": [ { "name": "p" } ] }),
            "tools/call" => json!({ "content": [ { "type": "text", "text": "ok" } ] }),
            "resources/read" => json!({ "contents": [ { "uri": "file:///a.txt", "text": "a" } ] }),
            "prompts/get" => json!({ "messages": [] }),
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;

    let mut servers = IndexMap::new();
    servers.insert(
        "modern".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["modern"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let infos = gw.server_infos();
    assert_eq!(infos[0].protocol_version, "2026-07-28");
    assert_eq!(infos[0].server_name, "modern-mcp");

    let snapshot = || log.lock().expect("lock").clone();
    let requests = snapshot();
    let methods: Vec<&str> = requests.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(
        methods,
        [
            "server/discover",
            "tools/list",
            "resources/list",
            "resources/templates/list",
            "prompts/list"
        ],
        "{methods:?}"
    );

    // The probe carries the modern shape and declares no capabilities (hooks attach later).
    let discover = &requests[0];
    assert_eq!(discover.header("mcp-protocol-version"), Some("2026-07-28"));
    assert_eq!(discover.header("mcp-method"), Some("server/discover"));
    assert!(discover.header("mcp-name").is_none());
    assert!(discover.header("mcp-session-id").is_none());
    let meta = &discover.params["_meta"];
    assert_eq!(
        meta["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "tekvra");
    assert_eq!(
        meta["io.modelcontextprotocol/clientCapabilities"],
        json!({})
    );
    assert!(
        requests
            .iter()
            .all(|r| r.header("mcp-session-id").is_none()),
        "the 2026-07-28 era never sends Mcp-Session-Id"
    );
    let list = requests
        .iter()
        .find(|r| r.method == "tools/list")
        .expect("tools/list");
    assert_eq!(
        list.params["_meta"]["io.modelcontextprotocol/clientCapabilities"],
        json!({}),
        "no hook attached yet"
    );
    assert!(list.header("mcp-name").is_none());

    // Attaching a question host changes the next request's `clientCapabilities`, no reconnect.
    gw.set_server_hooks(Arc::new(tekvra_tools::McpServerHooks {
        sampling: Some(Arc::new(FixedSampler) as Arc<dyn tekvra_tools::McpSamplingHook>),
        elicitation: Some(Arc::new(RecordingElicitHook {
            outcome: Ok(json!({ "action": "accept" })),
        }) as Arc<dyn tekvra_tools::McpElicitationHook>),
        progress: None,
    }));
    let before = snapshot().len();
    gw.refresh_server_catalog("modern").await.expect("refresh");
    let refreshed = snapshot();
    let list = refreshed[before..]
        .iter()
        .find(|r| r.method == "tools/list")
        .expect("refreshed tools/list");
    assert_eq!(
        list.params["_meta"]["io.modelcontextprotocol/clientCapabilities"],
        json!({ "elicitation": { "form": {} } }),
        "sampling stays out while the per-server gate is off"
    );

    // `Mcp-Name` for the three methods whose params identify a target; `progressToken` survives.
    gw.call_tool("modern", "echo", json!({ "text": "x" }))
        .await
        .expect("call");
    gw.read_resource("modern", "file:///a.txt")
        .await
        .expect("read");
    gw.get_prompt("modern", "p", json!({}))
        .await
        .expect("prompt");
    gw.call_tool("modern", "bad\nname", json!({}))
        .await
        .expect("unsafe name call");
    let requests = snapshot();
    let call = requests
        .iter()
        .find(|r| r.method == "tools/call")
        .expect("tools/call");
    assert_eq!(call.header("mcp-method"), Some("tools/call"));
    assert_eq!(call.header("mcp-name"), Some("echo"));
    let meta = &call.params["_meta"];
    assert!(meta["progressToken"].is_u64(), "{meta}");
    assert_eq!(
        meta["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert_eq!(
        meta["io.modelcontextprotocol/clientCapabilities"],
        json!({ "elicitation": { "form": {} } })
    );
    let read = requests
        .iter()
        .find(|r| r.method == "resources/read")
        .expect("resources/read");
    assert_eq!(read.header("mcp-name"), Some("file:///a.txt"));
    let prompt = requests
        .iter()
        .find(|r| r.method == "prompts/get")
        .expect("prompts/get");
    assert_eq!(prompt.header("mcp-name"), Some("p"));
    let unsafe_call = requests
        .iter()
        .rev()
        .find(|r| r.method == "tools/call")
        .expect("second tools/call");
    let sentinel = format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode("bad\nname")
    );
    assert_eq!(unsafe_call.header("mcp-name"), Some(sentinel.as_str()));

    // No DELETE on drop in the 2026-07-28 era.
    drop(gw);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let after = snapshot();
    assert!(
        after.iter().all(|r| r.http_method != "DELETE"),
        "no session to release: {after:?}"
    );
}

/// `clientCapabilities` gains `sampling` only while the experimental flag, the per-server opt-in,
/// and a sampling hook all hold.
#[tokio::test]
async fn mcp_2026_era_client_capabilities_gate_sampling() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let (addr, log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "server/discover" => modern_discover_result(),
            "tools/list" => json!({ "tools": [] }),
            "resources/list" => json!({ "resources": [] }),
            "resources/templates/list" => json!({ "resourceTemplates": [] }),
            "prompts/list" => json!({ "prompts": [] }),
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;

    let mut servers = IndexMap::new();
    servers.insert(
        "modern".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            sampling: true,
            ..McpServerConfig::default()
        },
    );
    let hooks = || {
        Arc::new(tekvra_tools::McpServerHooks {
            sampling: Some(Arc::new(FixedSampler) as Arc<dyn tekvra_tools::McpSamplingHook>),
            elicitation: Some(Arc::new(RecordingElicitHook {
                outcome: Ok(json!({ "action": "accept" })),
            }) as Arc<dyn tekvra_tools::McpElicitationHook>),
            progress: None,
        })
    };

    for (experimental, expected) in [
        (
            true,
            json!({ "elicitation": { "form": {} }, "sampling": {} }),
        ),
        (false, json!({ "elicitation": { "form": {} } })),
    ] {
        let (gw, report) = ConfiguredMcpGateway::connect_all(
            &servers,
            &ws,
            &AgentSettings::default(),
            experimental,
            None,
            tekvra_tools::McpClientCapabilities::INTERACTIVE,
        )
        .await;
        assert_eq!(report.connected_servers, ["modern"]);
        gw.set_server_hooks(hooks());
        let before = log.lock().expect("lock").len();
        gw.refresh_server_catalog("modern").await.expect("refresh");
        let requests = log.lock().expect("lock").clone();
        let list = requests[before..]
            .iter()
            .find(|r| r.method == "tools/list")
            .expect("refreshed tools/list");
        assert_eq!(
            list.params["_meta"]["io.modelcontextprotocol/clientCapabilities"], expected,
            "experimental={experimental}"
        );
        drop(gw);
    }
}

/// One stdout line for a failed `connect_all` verdict: the server's warning naming `probe`.
fn probe_warning(report: &tekvra_tools::McpStartupReport) -> String {
    assert!(
        report.connected_servers.is_empty(),
        "{:?}",
        report.connected_servers
    );
    report.warnings.join("\n")
}

/// Every verdict of the HTTP `server/discover` probe: modern result, legacy fallbacks, modern
/// error codes surfaced, and hard failures preserved.
#[tokio::test]
async fn mcp_2026_era_http_probe_verdicts() {
    use indexmap::IndexMap;
    use tekvra_config::McpServerConfig;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let connect = |addr: std::net::SocketAddr| {
        let servers_for = {
            let mut servers = IndexMap::new();
            servers.insert(
                "probe".to_string(),
                McpServerConfig {
                    url: Some(format!("http://{addr}/mcp")),
                    enabled: true,
                    ..McpServerConfig::default()
                },
            );
            servers
        };
        let ws = ws.clone();
        async move {
            ConfiguredMcpGateway::connect_all(
                &servers_for,
                &ws,
                &AgentSettings::default(),
                false,
                None,
                tekvra_tools::McpClientCapabilities::INTERACTIVE,
            )
            .await
        }
    };

    // Fallback statuses: a plain (non-JSON-RPC-error) body and 400/404/405/415/422.
    for status in [400_u16, 404, 405, 415, 422] {
        let (addr, log) = spawn_mcp_mock_with(
            MockOptions {
                status_override: Some((
                    "server/discover",
                    status,
                    "{\"error\":\"older server\"}".to_string(),
                )),
                ..MockOptions::default()
            },
            legacy_mock_reply,
        )
        .await;
        let (gw, report) = connect(addr).await;
        assert_eq!(report.connected_servers, ["probe"], "status {status}");
        let methods: Vec<String> = log
            .lock()
            .expect("lock")
            .iter()
            .map(|r| r.method.clone())
            .collect();
        assert_eq!(
            methods,
            [
                "server/discover",
                "initialize",
                "notifications/initialized",
                "tools/list"
            ],
            "status {status}"
        );
        assert_eq!(gw.list_tools().len(), 1, "status {status}");
        drop(gw);
    }

    // A legacy JSON-RPC error on the probe.
    let (addr, log) = spawn_mcp_mock(move |req| {
        if req.method == "server/discover" {
            return Some(sse_frame(json!({
                "jsonrpc": "2.0",
                "id": req.id,
                "error": { "code": -32601, "message": "method not found" }
            })));
        }
        legacy_mock_reply(req)
    })
    .await;
    let (gw, report) = connect(addr).await;
    assert_eq!(report.connected_servers, ["probe"]);
    assert_eq!(
        log.lock()
            .expect("lock")
            .iter()
            .filter(|r| r.method == "server/discover")
            .count(),
        1,
        "exactly one probe"
    );
    drop(gw);

    // An unrelated `{}` result on a 200.
    let (addr, _log) = spawn_mcp_mock(legacy_mock_reply).await;
    let (gw, report) = connect(addr).await;
    assert_eq!(report.connected_servers, ["probe"]);
    drop(gw);

    // A 2xx whose body is not a usable JSON-RPC answer.
    let (addr, _log) = spawn_mcp_mock(move |req| {
        if req.method == "server/discover" {
            return Some("not a json-rpc frame".to_string());
        }
        legacy_mock_reply(req)
    })
    .await;
    let (gw, report) = connect(addr).await;
    assert_eq!(report.connected_servers, ["probe"]);
    drop(gw);

    // `-32022` that lists a legacy version falls back to the 2025-era path.
    let (addr, log) = spawn_mcp_mock_with(
        MockOptions {
            status_override: Some((
                "server/discover",
                400,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": {
                        "code": -32022,
                        "message": "unsupported protocol version",
                        "data": { "supported": ["2025-11-25"], "requested": "2026-07-28" }
                    }
                })
                .to_string(),
            )),
            ..MockOptions::default()
        },
        legacy_mock_reply,
    )
    .await;
    let (gw, report) = connect(addr).await;
    assert_eq!(report.connected_servers, ["probe"]);
    assert_eq!(
        log.lock()
            .expect("lock")
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list"
        ]
    );
    drop(gw);

    // Modern error codes are surfaced, never silently turned into a legacy connect.
    for (code, data, needle) in [
        (
            -32020_i64,
            json!({}),
            vec!["this is a tekvra bug", "[code -32020]"],
        ),
        (
            -32021,
            json!({ "requiredClientCapabilities": { "elicitation": {} } }),
            vec!["question host", "[code -32021]"],
        ),
        (
            -32021,
            json!({ "requiredClientCapabilities": { "sampling": {} } }),
            vec!["mcp_sampling", "[code -32021]"],
        ),
        (
            -32022,
            json!({ "supported": ["2027-01-01"], "requested": "2026-07-28" }),
            vec!["[2027-01-01]", "2026-07-28", "[code -32022]"],
        ),
    ] {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": code,
                "message": "rejected",
                "data": data
            }
        })
        .to_string();
        let (addr, log) = spawn_mcp_mock_with(
            MockOptions {
                status_override: Some(("server/discover", 400, body)),
                ..MockOptions::default()
            },
            legacy_mock_reply,
        )
        .await;
        let (gw, report) = connect(addr).await;
        let warning = probe_warning(&report);
        for needle in needle {
            assert!(
                warning.contains(needle),
                "code {code}: {warning} (missing {needle})"
            );
        }
        let methods: Vec<String> = log
            .lock()
            .expect("lock")
            .iter()
            .map(|r| r.method.clone())
            .collect();
        assert_eq!(methods, ["server/discover"], "code {code}: {methods:?}");
        drop(gw);
    }

    // 403 and 5xx stay hard failures, as before this change.
    for status in [403_u16, 500] {
        let (addr, _log) = spawn_mcp_mock_with(
            MockOptions {
                status_override: Some((
                    "server/discover",
                    status,
                    "{\"error\":\"nope\"}".to_string(),
                )),
                ..MockOptions::default()
            },
            legacy_mock_reply,
        )
        .await;
        let (gw, report) = connect(addr).await;
        let warning = probe_warning(&report);
        assert!(
            warning.contains(&format!("HTTP {status}")),
            "status {status}: {warning}"
        );
        drop(gw);
    }
}

/// The stdio probe: a 2026-07-28-only server connects without `initialize` and reports the
/// modern version.
#[tokio::test]
async fn mcp_2026_era_stdio_probe_connects_modern_without_initialize() {
    use indexmap::IndexMap;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let log_path = tmp.path().join("modern.jsonl");

    let mut servers = IndexMap::new();
    servers.insert(
        "modern_srv".to_string(),
        stdio_2026_config(&log_path, "modern"),
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["modern_srv"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let info = &gw.server_infos()[0];
    assert_eq!(info.protocol_version, "2026-07-28");
    assert_eq!(info.server_name, "modern-mock");
    assert_eq!(
        gw.list_tools()
            .iter()
            .map(|t| format!("{}/{}", t.server, t.tool))
            .collect::<Vec<_>>(),
        ["modern_srv/upper"]
    );

    let requests = read_jsonl(&log_path);
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|r| r["method"].as_str())
        .collect();
    assert_eq!(methods, ["server/discover", "tools/list"], "{methods:?}");
    let meta = &requests[0]["params"]["_meta"];
    assert_eq!(
        meta["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "tekvra");
    assert_eq!(
        meta["io.modelcontextprotocol/clientCapabilities"],
        json!({})
    );

    let out = gw
        .call_tool("modern_srv", "upper", json!({ "text": "hi" }))
        .await
        .expect("call");
    assert_eq!(out["content"][0]["text"], "HI");
    let requests = read_jsonl(&log_path);
    let call = requests
        .iter()
        .find(|r| r["method"] == "tools/call")
        .expect("tools/call logged");
    assert!(call["params"]["_meta"]["progressToken"].is_u64(), "{call}");
    assert_eq!(
        call["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert!(
        requests.iter().all(|r| r["method"] != "initialize"),
        "a modern connect never sends initialize"
    );
}

/// A stdio server rejecting the probe with `-32601` falls back to the 2025-era handshake.
#[tokio::test]
async fn mcp_2026_era_stdio_probe_falls_back_to_legacy_handshake() {
    use indexmap::IndexMap;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let log_path = tmp.path().join("legacy.jsonl");

    let mut servers = IndexMap::new();
    servers.insert(
        "legacy_srv".to_string(),
        stdio_2026_config(&log_path, "legacy"),
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["legacy_srv"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(gw.server_infos()[0].protocol_version, "2025-11-25");

    let requests = read_jsonl(&log_path);
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|r| r["method"].as_str())
        .collect();
    assert_eq!(
        methods,
        ["server/discover", "initialize", "tools/list"],
        "{methods:?}"
    );
    let initialize = requests
        .iter()
        .find(|r| r["method"] == "initialize")
        .expect("initialize logged");
    assert_eq!(initialize["params"]["protocolVersion"], "2025-11-25");

    let out = gw
        .call_tool("legacy_srv", "upper", json!({ "text": "yo" }))
        .await
        .expect("call");
    assert_eq!(out["content"][0]["text"], "YO");
}

/// A stdio server that never answers the probe id still connects: the bounded probe times out
/// and the 2025-era handshake runs.
#[tokio::test]
async fn mcp_2026_era_stdio_probe_silent_server_falls_back() {
    use indexmap::IndexMap;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let log_path = tmp.path().join("silent.jsonl");

    let mut servers = IndexMap::new();
    servers.insert(
        "silent_srv".to_string(),
        stdio_2026_config(&log_path, "silent-probe"),
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["silent_srv"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(gw.server_infos()[0].protocol_version, "2025-11-25");

    let methods: Vec<String> = read_jsonl(&log_path)
        .into_iter()
        .filter_map(|r| r["method"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        methods,
        ["server/discover", "initialize", "tools/list"],
        "{methods:?}"
    );
}

/// A 2026-07-28-only server declaring a `listChanged` capability.
fn modern_discover_with_list_changed(tools: bool) -> Value {
    json!({
        "supportedVersions": ["2026-07-28"],
        "capabilities": {
            "tools": { "listChanged": tools },
            "resources": { "listChanged": false },
            "prompts": { "listChanged": false }
        },
        "serverInfo": { "name": "modern-mock", "version": "8" }
    })
}

/// Connects one HTTP server and returns the gateway + startup report.
async fn connect_http_only(
    addr: std::net::SocketAddr,
    ws: &std::path::Path,
    experimental: bool,
) -> (
    Arc<tekvra_tools::ConfiguredMcpGateway>,
    tekvra_tools::McpStartupReport,
) {
    use indexmap::IndexMap;
    let mut servers = IndexMap::new();
    servers.insert(
        "modern".to_string(),
        tekvra_config::McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            sampling: true,
            ..tekvra_config::McpServerConfig::default()
        },
    );
    tekvra_tools::ConfiguredMcpGateway::connect_all(
        &servers,
        ws,
        &AgentSettings::default(),
        experimental,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await
}

/// 2026-07-28 inbound dispatch: an unknown notification from a legacy server is dropped
/// without a reply (no `-32601` frame with `id: null`), and a modern server's inline
/// server→client request is dropped without a reply while its in-flight call completes.
#[tokio::test]
async fn mcp_2026_era_inbound_dispatch_never_answers_notifications_or_inline_requests() {
    use indexmap::IndexMap;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    // Legacy: an unknown notification must not be answered.
    let (addr, log) = spawn_mcp_mock_with(
        MockOptions {
            unsolicited_notifications: vec![json!({
                "jsonrpc": "2.0",
                "method": "notifications/unknown/thing",
                "params": {}
            })],
            ..MockOptions::default()
        },
        legacy_mock_reply,
    )
    .await;
    let mut servers = IndexMap::new();
    servers.insert(
        "legacy".to_string(),
        tekvra_config::McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            enabled: true,
            ..tekvra_config::McpServerConfig::default()
        },
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["legacy"]);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let requests = log.lock().expect("lock").clone();
    assert!(
        requests
            .iter()
            .all(|r| !(r.method.is_empty() && r.id == Value::Null)),
        "a notification must never be answered: {requests:?}"
    );
    assert!(
        requests.iter().all(|r| !r.raw_body.contains("-32601")),
        "no -32601 reply to an unknown notification: {requests:?}"
    );
    drop(gw);

    // Modern: the stdio mock traps every `tools/call` with an inline sampling request.
    let log_path = tmp.path().join("trap.jsonl");
    let mut servers = IndexMap::new();
    servers.insert(
        "modern_srv".to_string(),
        stdio_2026_config(&log_path, "modern"),
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["modern_srv"]);
    let out = gw
        .call_tool("modern_srv", "upper", json!({ "text": "hi" }))
        .await
        .expect("the in-flight call survives the dropped inline request");
    assert_eq!(out["content"][0]["text"], "HI");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let requests = read_jsonl(&log_path);
    assert!(
        requests.iter().all(|r| r["id"] != "trap-1"),
        "the modern era must not answer inline server requests: {requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "tools/call")
            .count(),
        1,
        "{requests:?}"
    );
}

/// 2026-07-28 `subscriptions/listen`: one stream opens after a modern connect that declared a
/// `listChanged` capability, its filter names only the declared flag, and a list-changed frame
/// marks the catalog dirty only for the active subscription id.
#[tokio::test]
async fn mcp_2026_era_listen_stream_filters_list_changes() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    let run_case = |dirty_id: &'static str, expect_after: bool| {
        let ws = ws.clone();
        async move {
            let list_calls = Arc::new(AtomicUsize::new(0));
            let lc = Arc::clone(&list_calls);
            let listen_calls = Arc::new(AtomicUsize::new(0));
            let ln = Arc::clone(&listen_calls);
            let (addr, log) = spawn_mcp_mock(move |req| {
                let result = match req.method.as_str() {
                    "server/discover" => modern_discover_with_list_changed(true),
                    "tools/list" => {
                        let call = lc.fetch_add(1, Ordering::Relaxed);
                        let name = if call == 0 { "before" } else { "after" };
                        json!({ "tools": [
                            { "name": name, "description": "d", "inputSchema": { "type": "object" } }
                        ]})
                    }
                    "subscriptions/listen" => {
                        if ln.fetch_add(1, Ordering::Relaxed) == 0 {
                            let end = json!({ "jsonrpc": "2.0", "id": req.id, "result": {} });
                            let ack = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/subscriptions/acknowledged",
                                "params": { "subscriptionId": "sub-1" }
                            });
                            let changed = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/tools/list_changed",
                                "params": { "_meta": {
                                    "io.modelcontextprotocol/subscriptionId": dirty_id
                                }}
                            });
                            return Some(format!(
                                "{}{}{}",
                                sse_frame(ack),
                                sse_frame(changed),
                                sse_frame(end)
                            ));
                        }
                        json!({})
                    }
                    "tools/call" => json!({ "content": [ { "type": "text", "text": "ok" } ] }),
                    _ => json!({}),
                };
                Some(sse_frame(
                    json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
                ))
            })
            .await;

            let (gw, report) = connect_http_only(addr, &ws, false).await;
            assert_eq!(
                report.connected_servers,
                ["modern"],
                "{:?}",
                report.warnings
            );
            let names: Vec<String> = gw.list_tools().into_iter().map(|t| t.tool).collect();
            assert_eq!(names, ["before"]);

            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            gw.call_tool("modern", "before", json!({}))
                .await
                .expect("call completes whether or not a refresh runs");
            let names: Vec<String> = gw.list_tools().into_iter().map(|t| t.tool).collect();
            if expect_after {
                assert_eq!(names, ["after"], "matching subscription id must refresh");
            } else {
                assert_eq!(names, ["before"], "another subscription id must be ignored");
            }

            let listen = log
                .lock()
                .expect("lock")
                .iter()
                .find(|r| r.method == "subscriptions/listen")
                .expect("listen request")
                .clone();
            assert_eq!(
                listen.params["notifications"],
                json!({ "toolsListChanged": true }),
                "only the declared flags"
            );
            assert!(listen.params.get("resourceSubscriptions").is_none());
            assert_eq!(
                listen.params["_meta"]["io.modelcontextprotocol/protocolVersion"],
                "2026-07-28"
            );
            drop(gw);
        }
    };

    run_case("sub-1", true).await;
    run_case("other", false).await;
}

/// 2026-07-28 broken response streams: an idempotent list is re-issued once with a new id, a
/// call fails immediately, and a second break ends the re-issue.
#[tokio::test]
async fn mcp_2026_era_broken_streams_reissue_idempotent_requests_once() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    // Broken `tools/list` then a good one: one re-issue, two distinct ids, connect succeeds.
    let list_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&list_calls);
    let (addr, log) = spawn_mcp_mock(move |req| {
        if req.method == "tools/list" {
            let call = lc.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                return Some(sse_frame(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {}
                })));
            }
            return Some(sse_frame(json!({
                "jsonrpc": "2.0",
                "id": req.id,
                "result": { "tools": [
                    { "name": "echo", "description": "d", "inputSchema": { "type": "object" } }
                ]}
            })));
        }
        let result = match req.method.as_str() {
            "server/discover" => modern_discover_result(),
            "resources/list" => json!({ "resources": [] }),
            "resources/templates/list" => json!({ "resourceTemplates": [] }),
            "prompts/list" => json!({ "prompts": [] }),
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;
    let (gw, report) = connect_http_only(addr, &ws, false).await;
    assert_eq!(
        report.connected_servers,
        ["modern"],
        "{:?}",
        report.warnings
    );
    let lists: Vec<Value> = log
        .lock()
        .expect("lock")
        .iter()
        .filter(|r| r.method == "tools/list")
        .map(|r| r.id.clone())
        .collect();
    assert_eq!(lists.len(), 2, "one re-issue: {lists:?}");
    assert_ne!(lists[0], lists[1], "the re-issue uses a new id");
    drop(gw);

    // A broken `tools/call` fails at once and is never re-issued.
    let (addr, log) = spawn_mcp_mock(move |req| {
        let result = match req.method.as_str() {
            "server/discover" => modern_discover_result(),
            "tools/list" => json!({ "tools": [
                { "name": "echo", "description": "d", "inputSchema": { "type": "object" } }
            ]}),
            "resources/list" => json!({ "resources": [] }),
            "resources/templates/list" => json!({ "resourceTemplates": [] }),
            "prompts/list" => json!({ "prompts": [] }),
            "tools/call" => json!({ "content": [ { "type": "text", "text": "ok" } ] }),
            _ => json!({}),
        };
        if req.method == "tools/call" {
            return Some(sse_frame(json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {}
            })));
        }
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;
    let (gw, report) = connect_http_only(addr, &ws, false).await;
    assert_eq!(report.connected_servers, ["modern"]);
    let err = gw
        .call_tool("modern", "echo", json!({}))
        .await
        .expect_err("a call has side effects and is never re-issued");
    assert!(
        format!("{err:?}").contains("SSE stream ended without matching JSON-RPC response"),
        "{err:?}"
    );
    assert_eq!(
        log.lock()
            .expect("lock")
            .iter()
            .filter(|r| r.method == "tools/call")
            .count(),
        1
    );
    drop(gw);

    // Two breaks: no third attempt.
    let (addr, log) = spawn_mcp_mock(move |req| {
        if req.method == "tools/list" {
            return Some(sse_frame(json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {}
            })));
        }
        let result = match req.method.as_str() {
            "server/discover" => modern_discover_result(),
            _ => json!({}),
        };
        Some(sse_frame(
            json!({ "jsonrpc": "2.0", "id": req.id, "result": result }),
        ))
    })
    .await;
    let (gw, report) = connect_http_only(addr, &ws, false).await;
    assert!(report.connected_servers.is_empty(), "{report:?}");
    assert!(
        report
            .warnings
            .join("\n")
            .contains("without matching JSON-RPC response"),
        "{report:?}"
    );
    assert_eq!(
        log.lock()
            .expect("lock")
            .iter()
            .filter(|r| r.method == "tools/list")
            .count(),
        2,
        "exactly one re-issue"
    );
    drop(gw);
}

/// A stdio server that exits on `tools/call` fails the pending call without a re-issue and
/// without a process restart (stdio has no broken-stream retry).
#[tokio::test]
async fn mcp_2026_era_stdio_exit_on_call_is_not_retried() {
    use indexmap::IndexMap;
    use tekvra_tools::ConfiguredMcpGateway;

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let log_path = tmp.path().join("exit.jsonl");

    let mut servers = IndexMap::new();
    servers.insert(
        "dying_srv".to_string(),
        stdio_2026_config(&log_path, "exit-on-call"),
    );
    let (gw, report) = ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, ["dying_srv"]);
    let err = gw
        .call_tool("dying_srv", "upper", json!({ "text": "x" }))
        .await
        .expect_err("the server exited");
    assert!(format!("{err:?}").contains("stdout"), "{err:?}");
    let requests = read_jsonl(&log_path);
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "tools/call")
            .count(),
        1,
        "stdio calls are never re-issued: {requests:?}"
    );
}

/// A file changed outside the session after `file_read` is refused with both sizes and the
/// file is left untouched; re-reading it clears the refusal.
#[tokio::test]
async fn stale_read_refuses_file_edit_after_external_change_until_reread() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    std::fs::write(ws.join("notes.txt"), "alpha\nbeta\n").expect("write notes");

    let ctx = make_ctx(ws.clone(), state, PermissionMode::Build, Vec::new());
    let reg = NativeToolRegistry::new();

    reg.execute(
        &ctx,
        "read_notes",
        "file_read",
        &json!({ "path": "notes.txt" }),
    )
    .await
    .expect("initial read stamps the file");

    // The user (or another process) rewrites the file between read and edit.
    std::fs::write(ws.join("notes.txt"), "external!\n").expect("external write");

    let err = reg
        .execute(
            &ctx,
            "edit_stale",
            "file_edit",
            &json!({ "path": "notes.txt", "old_string": "alpha", "new_string": "omega" }),
        )
        .await
        .expect_err("stale edit must be refused");
    let message = err.to_string();
    assert!(
        message.contains("changed since it was last read"),
        "message must explain the staleness: {message}"
    );
    assert!(
        message.contains("11 bytes") && message.contains("10 bytes"),
        "message must name both versions: {message}"
    );
    assert!(
        message.contains("re-read it before editing"),
        "message must ask for a re-read: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).expect("read notes"),
        "external!\n",
        "a refused edit must not touch the file"
    );

    reg.execute(
        &ctx,
        "reread_notes",
        "file_read",
        &json!({ "path": "notes.txt" }),
    )
    .await
    .expect("re-read records the new stamp");
    reg.execute(
        &ctx,
        "edit_fresh",
        "file_edit",
        &json!({ "path": "notes.txt", "old_string": "external", "new_string": "changed" }),
    )
    .await
    .expect("edit after re-read succeeds");
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).expect("read notes"),
        "changed!\n"
    );
}

/// Paths never read this session and brand-new files are allowed, and two consecutive writes
/// are allowed because each success records the bytes it wrote.
#[tokio::test]
async fn stale_read_allows_never_read_paths_new_files_and_consecutive_writes() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    std::fs::write(ws.join("never_read.txt"), "hello\n").expect("write never_read");

    let ctx = make_ctx(ws.clone(), state, PermissionMode::Build, Vec::new());
    let reg = NativeToolRegistry::new();

    reg.execute(
        &ctx,
        "edit_never_read",
        "file_edit",
        &json!({ "path": "never_read.txt", "old_string": "hello", "new_string": "hi" }),
    )
    .await
    .expect("a never-read path needs no stamp");
    assert_eq!(
        std::fs::read_to_string(ws.join("never_read.txt")).expect("read never_read"),
        "hi\n"
    );

    reg.execute(
        &ctx,
        "write_new",
        "file_write",
        &json!({ "path": "created/new.txt", "content": "one" }),
    )
    .await
    .expect("a new file needs no stamp");
    reg.execute(
        &ctx,
        "write_again",
        "file_write",
        &json!({ "path": "created/new.txt", "content": "two" }),
    )
    .await
    .expect("a write records its own stamp");
    reg.execute(
        &ctx,
        "edit_after_write",
        "file_edit",
        &json!({ "path": "created/new.txt", "old_string": "two", "new_string": "three" }),
    )
    .await
    .expect("an edit straight after a write needs no re-read");
    assert_eq!(
        std::fs::read_to_string(ws.join("created/new.txt")).expect("read new"),
        "three"
    );
}

/// A multi-file `apply_patch` pre-checks every target and applies nothing when one is stale.
#[tokio::test]
async fn stale_read_patch_with_one_stale_target_applies_nothing() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    std::fs::write(ws.join("a.txt"), "alpha\n").expect("write a");
    std::fs::write(ws.join("b.txt"), "beta\n").expect("write b");

    let ctx = make_ctx(ws.clone(), state, PermissionMode::Build, Vec::new());
    let reg = NativeToolRegistry::new();

    for (call, path) in [("read_a", "a.txt"), ("read_b", "b.txt")] {
        reg.execute(&ctx, call, "file_read", &json!({ "path": path }))
            .await
            .expect("read stamps the target");
    }

    // Only the second target goes stale.
    std::fs::write(ws.join("b.txt"), "BETA\n").expect("external write");

    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: a.txt\n",
        "@@\n",
        "-alpha\n",
        "+ALPHA\n",
        "*** Update File: b.txt\n",
        "@@\n",
        "-beta\n",
        "+BETA_OK\n",
        "*** End Patch"
    );
    let err = reg
        .execute(
            &ctx,
            "patch_stale",
            "apply_patch",
            &json!({ "patch": patch }),
        )
        .await
        .expect_err("a stale target must refuse the whole patch");
    let message = err.to_string();
    assert!(
        message.contains("b.txt"),
        "must name the stale target: {message}"
    );
    assert!(
        message.contains("changed since it was last read"),
        "must explain the staleness: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("a.txt")).expect("read a"),
        "alpha\n",
        "no hunk may be applied when any target is stale"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("b.txt")).expect("read b"),
        "BETA\n"
    );
}

/// `[agent].stale_read_check = false` disables both the check and the stamp bookkeeping.
#[tokio::test]
async fn stale_read_switch_off_always_proceeds() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    std::fs::write(ws.join("notes.txt"), "alpha\n").expect("write notes");

    let mut ctx = make_ctx(ws.clone(), state, PermissionMode::Build, Vec::new());
    ctx.settings.stale_read_check = false;
    let reg = NativeToolRegistry::new();

    reg.execute(
        &ctx,
        "read_notes",
        "file_read",
        &json!({ "path": "notes.txt" }),
    )
    .await
    .expect("read succeeds");
    std::fs::write(ws.join("notes.txt"), "rewritten outside\n").expect("external write");

    reg.execute(
        &ctx,
        "edit_anyway",
        "file_edit",
        &json!({ "path": "notes.txt", "old_string": "rewritten", "new_string": "edited" }),
    )
    .await
    .expect("the switch off skips the stale check");
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).expect("read notes"),
        "edited outside\n"
    );
}
