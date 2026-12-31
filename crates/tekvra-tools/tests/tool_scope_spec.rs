//! `--allowed-tools` / `--disallowed-tools` scope semantics (`phase9-headless-parity` D2):
//! enforcement before the permission ladder and before any prompt, deny over remembered
//! grants and `allow` rules, `batch` sub-call inheritance, `code` as one tool whose MCP calls
//! keep their ladder, and the empty-scope no-op.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tekvra_config::{AgentSettings, PermissionRule};
use tekvra_protocol::{
    ApprovalPrompt, ApprovalResolution, ApprovalScope, PermissionMode, RuleAction, ToolOutput,
};
use tekvra_storage::{StateIndex, WorkspaceSnapshotStore};
use tekvra_tools::{
    ApprovalCallback, McpGateway, McpToolDescriptor, MontyCodeSandbox, NativeToolRegistry,
    PermissionEvaluator, PtySessionManager, SafeWebFetcher, ToolExecutionContext, ToolScope,
    WorkspacePathLocks,
};
use tempfile::TempDir;

/// Approval callback that records every prompt; a scope rejection must never reach it.
#[derive(Default)]
struct CountingApproval {
    calls: AtomicUsize,
}

#[async_trait]
impl ApprovalCallback for CountingApproval {
    async fn request_approval(&self, _prompt: ApprovalPrompt) -> ApprovalResolution {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ApprovalResolution::Deny {
            reason: Some("tool scope must decide before any prompt".to_string()),
        }
    }
}

impl CountingApproval {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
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

fn allow(names: &[&str]) -> Option<BTreeSet<String>> {
    Some(names.iter().map(|n| (*n).to_string()).collect())
}

fn deny(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

fn make_ctx(
    tmp: &TempDir,
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
    grants: Vec<ApprovalScope>,
    scope: ToolScope,
) -> (ToolExecutionContext, Arc<CountingApproval>) {
    let ws = tmp.path().join("repo");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let canonical_ws = std::fs::canonicalize(&ws).expect("canon ws");
    std::fs::write(canonical_ws.join("notes.txt"), "hello scope\n").expect("write fixture");

    let index = StateIndex::open(&state_dir).expect("open state index");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let evaluator = PermissionEvaluator::new(
        mode,
        canonical_ws.clone(),
        Some(canonical_ws.clone()),
        rules,
        grants,
    );
    let approval = Arc::new(CountingApproval::default());
    let ctx = ToolExecutionContext {
        session_id: "thr_scope_01".to_string(),
        turn_id: "turn_scope_01".to_string(),
        workspace_root: canonical_ws,
        settings: AgentSettings::default(),
        path_locks: WorkspacePathLocks::new(),
        pty_manager: PtySessionManager::new(None),
        web_fetcher: SafeWebFetcher::new(&[]),
        code_sandbox: MontyCodeSandbox,
        permissions: Arc::new(Mutex::new(evaluator)),
        state_index: Some(Arc::new(Mutex::new(index))),
        snapshots: Some(snapshots),
        mcp_gateway: None,
        approval_cb: Some(Arc::clone(&approval) as Arc<dyn ApprovalCallback>),
        question_cb: None,
        lsp_manager: None,
        memory_store: None,
        plan_markdown: Arc::new(Mutex::new(String::new())),
        todos: Arc::new(Mutex::new(Vec::new())),
        tool_scope: scope,
        read_stamps: tekvra_tools::ReadStamps::default(),
        aimachip_proxy: None,
    };
    (ctx, approval)
}

fn error_text(err: &tekvra_tools::ToolsError) -> String {
    err.to_string()
}

/// An allowlist rejects `exec_command` in every mode before the permission ladder runs, so no
/// approval prompt is ever issued (not even in `Auto`, where the command would otherwise be
/// auto-approved, or in `Plan`, where the mode itself would deny it).
#[tokio::test]
async fn tool_scope_allowlist_excludes_exec_command_without_any_prompt_in_auto_and_plan() {
    let registry = NativeToolRegistry::new();
    for mode in [PermissionMode::Auto, PermissionMode::Plan] {
        let tmp = TempDir::new().expect("tempdir");
        let (ctx, approval) = make_ctx(
            &tmp,
            mode,
            Vec::new(),
            Vec::new(),
            ToolScope::new(allow(&["file_read"]), BTreeSet::new()),
        );

        let err = registry
            .execute(
                &ctx,
                "scope_exec",
                "exec_command",
                &json!({ "cmd": "echo scope", "yield_time_ms": 1000 }),
            )
            .await
            .expect_err("allowlist must reject exec_command");
        let message = error_text(&err);
        assert!(
            message.contains("tool `exec_command` is not enabled by --allowed-tools"),
            "unexpected message in {mode:?} mode: {message}"
        );
        assert!(
            message.contains("allowed: file_read"),
            "error must name the allowed set: {message}"
        );
        assert!(
            !message.contains("blocked in"),
            "scope must reject before the mode ladder: {message}"
        );
        assert_eq!(approval.calls(), 0, "no approval prompt may be issued");

        // A tool inside the allowlist still runs.
        let out = registry
            .execute(
                &ctx,
                "scope_read",
                "file_read",
                &json!({ "path": "notes.txt" }),
            )
            .await
            .expect("file_read is allowed");
        assert!(out.to_model_text().contains("hello scope"));
    }
}

/// A denylist denies like an explicit `deny` rule, winning over a remembered `Project` grant
/// and an `allow` rule for the same command.
#[tokio::test]
async fn tool_scope_disallowlist_overrides_remembered_project_grant_and_allow_rules() {
    let registry = NativeToolRegistry::new();
    let rules = vec![PermissionRule {
        tool: "exec_command".to_string(),
        pattern: "echo*".to_string(),
        action: RuleAction::Allow,
    }];
    let grants = vec![ApprovalScope::ExactCommand {
        command: "echo granted".to_string(),
    }];

    // Baseline: without a scope the remembered grant lets the command run in `Auto` mode.
    let tmp = TempDir::new().expect("tempdir");
    let (ctx, approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        rules.clone(),
        grants.clone(),
        ToolScope::default(),
    );
    registry
        .execute(
            &ctx,
            "granted",
            "exec_command",
            &json!({ "cmd": "echo granted", "yield_time_ms": 2000 }),
        )
        .await
        .expect("remembered grant authorizes the command");
    assert_eq!(approval.calls(), 0, "a granted command never prompts");

    // Same grant + `allow` rule, now denied by `--disallowed-tools`.
    let tmp = TempDir::new().expect("tempdir");
    let (ctx, approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        rules,
        grants,
        ToolScope::new(None, deny(&["exec_command"])),
    );
    let err = registry
        .execute(
            &ctx,
            "denied",
            "exec_command",
            &json!({ "cmd": "echo granted", "yield_time_ms": 2000 }),
        )
        .await
        .expect_err("denylist wins over the grant");
    let message = error_text(&err);
    assert!(
        message.contains("`exec_command` blocked by --disallowed-tools"),
        "unexpected message: {message}"
    );
    assert_eq!(approval.calls(), 0, "the scope denies without prompting");

    // An allowlist never widens past a `permissions.toml` deny rule.
    let tmp = TempDir::new().expect("tempdir");
    let (ctx, _approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        vec![PermissionRule {
            tool: "exec_command".to_string(),
            pattern: "rm*".to_string(),
            action: RuleAction::Deny,
        }],
        Vec::new(),
        ToolScope::new(allow(&["exec_command"]), BTreeSet::new()),
    );
    let err = registry
        .execute(
            &ctx,
            "deny_rule",
            "exec_command",
            &json!({ "cmd": "rm -rf build", "yield_time_ms": 2000 }),
        )
        .await
        .expect_err("explicit deny rule still wins inside an allowlist");
    assert!(
        error_text(&err).contains("blocked by explicit `deny` rule"),
        "unexpected message: {}",
        error_text(&err)
    );
}

/// `batch` is scoped as one tool and re-checks every sub-call under the same context.
#[tokio::test]
async fn tool_scope_applies_to_batch_and_its_sub_calls() {
    let registry = NativeToolRegistry::new();

    let tmp = TempDir::new().expect("tempdir");
    let (ctx, _approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        Vec::new(),
        Vec::new(),
        ToolScope::new(allow(&["batch"]), BTreeSet::new()),
    );
    let err = registry
        .execute(
            &ctx,
            "scope_batch",
            "batch",
            &json!({ "calls": [{ "tool": "file_read", "arguments": { "path": "notes.txt" } }] }),
        )
        .await
        .expect_err("a sub-call outside the allowlist rejects the batch");
    let message = error_text(&err);
    assert!(
        message.contains("tool `file_read` is not enabled by --allowed-tools"),
        "unexpected message: {message}"
    );

    let tmp = TempDir::new().expect("tempdir");
    let (ctx, _approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        Vec::new(),
        Vec::new(),
        ToolScope::new(allow(&["batch", "file_read"]), BTreeSet::new()),
    );
    let out = registry
        .execute(
            &ctx,
            "scope_batch_ok",
            "batch",
            &json!({ "calls": [{ "tool": "file_read", "arguments": { "path": "notes.txt" } }] }),
        )
        .await
        .expect("allowed sub-calls run");
    assert!(out.to_model_text().contains("hello scope"));
}

/// `code` is one tool: the scope names it, and MCP calls made inside it keep their existing
/// permission ladder (an explicit `deny` rule for `docs/forbidden` still applies).
#[tokio::test]
async fn tool_scope_names_code_as_one_tool_and_leaves_mcp_ladder_intact() {
    let registry = NativeToolRegistry::new();
    let tmp = TempDir::new().expect("tempdir");
    let rules = vec![PermissionRule {
        tool: "mcp".to_string(),
        pattern: "docs/forbidden".to_string(),
        action: RuleAction::Deny,
    }];
    let (mut ctx, _approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        rules,
        Vec::new(),
        ToolScope::new(allow(&["code"]), BTreeSet::new()),
    );
    let gateway = Arc::new(MockMcp::default());
    ctx.mcp_gateway = Some(gateway.clone());

    let out = registry
        .execute(
            &ctx,
            "scope_code",
            "code",
            &json!({ "code": "r = mcp_call_sync('docs', 'lookup', {'q': 'scope'})\nprint(r['echo']['q'])" }),
        )
        .await
        .expect("`code` is callable under an allowlist naming it");
    let ToolOutput::CodeExecution { output, mcp_calls } = out else {
        panic!("expected CodeExecution");
    };
    assert_eq!(mcp_calls, 1);
    assert_eq!(output.trim(), "scope");
    assert_eq!(gateway.calls.load(Ordering::SeqCst), 1);

    // An MCP tool denied by `permissions.toml` stays denied inside `code`.
    let err = registry
        .execute(
            &ctx,
            "scope_code_forbidden",
            "code",
            &json!({ "code": "mcp_call_sync('docs', 'forbidden', {})" }),
        )
        .await
        .expect_err("explicit MCP deny rule still wins inside code");
    assert!(
        error_text(&err).to_lowercase().contains("deny")
            || error_text(&err).to_lowercase().contains("blocked"),
        "unexpected message: {}",
        error_text(&err)
    );

    // A scope that does not name `code` rejects it wholesale.
    let tmp = TempDir::new().expect("tempdir");
    let (ctx, _approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        Vec::new(),
        Vec::new(),
        ToolScope::new(allow(&["file_read"]), BTreeSet::new()),
    );
    assert!(
        registry
            .execute(
                &ctx,
                "scope_code_off",
                "code",
                &json!({ "code": "print(1)" })
            )
            .await
            .is_err()
    );
}

/// No allowlist and no denylist is byte-for-byte today's behaviour.
#[tokio::test]
async fn tool_scope_empty_changes_nothing() {
    let registry = NativeToolRegistry::new();
    let tmp = TempDir::new().expect("tempdir");
    let (mut ctx, _approval) = make_ctx(
        &tmp,
        PermissionMode::Auto,
        Vec::new(),
        Vec::new(),
        ToolScope::default(),
    );
    assert!(ctx.tool_scope.is_empty());
    assert!(ctx.tool_scope.allows("exec_command"));

    let out = registry
        .execute(
            &ctx,
            "empty_read",
            "file_read",
            &json!({ "path": "notes.txt" }),
        )
        .await
        .expect("file_read unchanged");
    assert!(out.to_model_text().contains("hello scope"));

    let mcp = Arc::new(MockMcp::default());
    ctx.mcp_gateway = Some(mcp);
    let out = registry
        .execute(
            &ctx,
            "empty_code",
            "code",
            &json!({ "code": "r = mcp_call_sync('docs', 'lookup', {'q': 'ok'})\nprint(r['echo']['q'])" }),
        )
        .await
        .expect("code unchanged");
    assert!(matches!(out, ToolOutput::CodeExecution { .. }));
}

/// The rejection message lists the sorted allowed set and deny wins over allow.
#[tokio::test]
async fn tool_scope_error_lists_allowed_names_in_sorted_order() {
    let scope = ToolScope::new(
        allow(&["web_search", "file_read", "batch"]),
        BTreeSet::new(),
    );
    let err = scope.check("exec_command").expect_err("outside allowlist");
    let message = err.to_string();
    assert!(
        message.contains("allowed: batch, file_read, web_search"),
        "allowed names are sorted: {message}"
    );
    assert!(scope.check("file_read").is_ok());
    assert!(scope.check("exec_command").is_err());

    let deny_scope = ToolScope::new(
        allow(&["file_read", "exec_command"]),
        deny(&["exec_command"]),
    );
    assert!(
        deny_scope.check("exec_command").is_err(),
        "deny wins when it composes with allow"
    );
}
