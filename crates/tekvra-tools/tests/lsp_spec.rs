//! Specification tests for the `lsp_diagnostics` tool (`phase6-mcp-streaming-lsp-websearch`):
//! framed JSON-RPC round trip, per-session server reuse, bounded startup-crash errors,
//! missing-config errors, and read-ladder authorization.

use std::path::PathBuf;

use serde_json::json;
use tekvra_config::{LspServerConfig, PermissionRule};
use tekvra_protocol::{PermissionMode, RuleAction, ToolOutput};
use tekvra_tools::{LspManager, NativeToolRegistry};
use tempfile::TempDir;

fn make_ctx(
    ws: PathBuf,
    state_dir: PathBuf,
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
    lsp: Option<LspManager>,
) -> tekvra_tools::ToolExecutionContext {
    let index = tekvra_storage::StateIndex::open(&state_dir).expect("open state index");
    let snapshots = tekvra_storage::WorkspaceSnapshotStore::new(&state_dir);
    let evaluator = tekvra_tools::PermissionEvaluator::new(
        mode,
        std::fs::canonicalize(&ws).expect("canon ws"),
        Some(ws.clone()),
        rules,
        Vec::new(),
    );
    tekvra_tools::ToolExecutionContext {
        session_id: "thr_lsp".to_string(),
        turn_id: "turn_lsp".to_string(),
        workspace_root: std::fs::canonicalize(&ws).expect("canon ws"),
        settings: tekvra_config::AgentSettings::default(),
        path_locks: tekvra_tools::WorkspacePathLocks::new(),
        pty_manager: tekvra_tools::PtySessionManager::new(None),
        web_fetcher: tekvra_tools::SafeWebFetcher::new(&[]),
        code_sandbox: tekvra_tools::MontyCodeSandbox,
        permissions: std::sync::Arc::new(std::sync::Mutex::new(evaluator)),
        state_index: Some(std::sync::Arc::new(std::sync::Mutex::new(index))),
        snapshots: Some(snapshots),
        mcp_gateway: None,
        approval_cb: None,
        question_cb: None,
        lsp_manager: lsp.map(std::sync::Arc::new),
        memory_store: None,
        plan_markdown: std::sync::Arc::new(std::sync::Mutex::new(String::new())),
    }
}

/// Minimal LSP server: framed JSON-RPC over stdio, one publishDiagnostics per didOpen,
/// `initialize` count persisted to `state_path` for reuse assertions.
fn write_mock_server(tmp: &TempDir) -> PathBuf {
    let script = tmp.path().join("mock_lsp.py");
    std::fs::write(
        &script,
        r#"import json, sys

state_path = sys.argv[1]
init_count = 0
try:
    init_count = int(open(state_path).read().strip())
except Exception:
    init_count = 0

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.readline()
        if line in ("\n", "\r\n", ""):
            break
        k, _, v = line.partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", 0))
    return json.loads(sys.stdin.read(n))

def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    sys.stdout.buffer.flush()

while True:
    try:
        msg = read_msg()
    except Exception:
        break
    m = msg.get("method")
    if m == "initialize":
        init_count += 1
        open(state_path, "w").write(str(init_count))
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {"textDocumentSync": 1}}})
    elif m == "textDocument/didOpen":
        uri = msg["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": uri, "diagnostics": [
                  {"range": {"start": {"line": 2, "character": 4}},
                   "severity": 1, "message": "LSP_MOCK_PROBLEM"}]}})
"#,
    )
    .expect("write mock lsp");
    script
}

fn lsp_config(script: &std::path::Path, state: &std::path::Path) -> LspServerConfig {
    LspServerConfig {
        command: Some("python3".to_string()),
        args: vec![
            script.to_string_lossy().into_owned(),
            state.to_string_lossy().into_owned(),
        ],
        languages: Vec::new(),
    }
}

#[tokio::test]
async fn lsp_diagnostics_round_trip_reports_severity_and_reuses_server() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&state).expect("mkdir state");

    let script = write_mock_server(&tmp);
    let state_path = ws.join("lsp_mock_state");
    let config = lsp_config(&script, &state_path);
    let manager = LspManager::new(
        [("mock".to_string(), config)].into_iter().collect(),
        ws.clone(),
    );

    std::fs::write(ws.join("broken.rs"), "fn a() {\n  let x = ;\n}\n").expect("write file");

    // First call: initialize + didOpen + publishDiagnostics.
    let diags = manager
        .diagnostics("mock", &ws.join("broken.rs"))
        .await
        .expect("first diagnostics call");
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].line, 3);
    assert_eq!(diags[0].column, 5);
    assert_eq!(diags[0].severity, "error");
    assert_eq!(diags[0].message, "LSP_MOCK_PROBLEM");

    // Server-side initialize count is exactly 1.
    let count1: u32 = std::fs::read_to_string(&state_path)
        .expect("state file")
        .trim()
        .parse()
        .expect("count");
    assert_eq!(count1, 1);

    // Second call reuses the same server process (no re-initialize).
    let diags2 = manager
        .diagnostics("mock", &ws.join("broken.rs"))
        .await
        .expect("second diagnostics call");
    assert_eq!(diags2.len(), 1);
    let count2: u32 = std::fs::read_to_string(&state_path)
        .expect("state file")
        .trim()
        .parse()
        .expect("count");
    assert_eq!(count2, 1, "server must be reused across calls");

    manager.shutdown_all().await;
}

#[tokio::test]
async fn lsp_tool_registry_arm_authorizes_reads_and_reports_bounded_errors() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws/.git");
    std::fs::create_dir_all(&state).expect("mkdir state");

    let script = write_mock_server(&tmp);
    let config = lsp_config(&script, &ws.join("lsp_mock_state"));
    let manager = LspManager::new(
        [("mock".to_string(), config)].into_iter().collect(),
        ws.clone(),
    );

    std::fs::write(ws.join("broken.rs"), "fn a() {}\n").expect("write file");

    // Happy path through the registry (ReadWorkspace ladder is read-only → allowed).
    let ctx = make_ctx(
        ws.clone(),
        state.clone(),
        PermissionMode::Build,
        Vec::new(),
        Some(manager),
    );
    let reg = NativeToolRegistry::new();
    let out = reg
        .execute(
            &ctx,
            "lsp_ok_1",
            "lsp_diagnostics",
            &json!({ "path": "broken.rs" }),
        )
        .await
        .expect("diagnostics through registry");
    let ToolOutput::Text { text } = out else {
        panic!("expected Text");
    };
    assert!(
        text.contains("broken.rs:3:5 [error] LSP_MOCK_PROBLEM"),
        "got: {text}"
    );

    // Startup crash → bounded error.
    let crashing = LspManager::new(
        [(
            "crash".to_string(),
            LspServerConfig {
                command: Some("false".to_string()),
                args: Vec::new(),
                languages: Vec::new(),
            },
        )]
        .into_iter()
        .collect(),
        ws.clone(),
    );
    let ctx_crash = make_ctx(
        ws.clone(),
        state.clone(),
        PermissionMode::Build,
        Vec::new(),
        Some(crashing),
    );
    let err = reg
        .execute(
            &ctx_crash,
            "lsp_crash_1",
            "lsp_diagnostics",
            &json!({ "path": "broken.rs", "server": "crash" }),
        )
        .await
        .expect_err("crashing server must yield a bounded error");
    assert!(
        err.to_string().contains("failed to start server")
            || err.to_string().contains("initialize failed or timed out"),
        "got: {err}"
    );

    // Missing configuration → bounded error.
    let ctx_none = make_ctx(
        ws.clone(),
        state.clone(),
        PermissionMode::Build,
        Vec::new(),
        None,
    );
    let err = reg
        .execute(
            &ctx_none,
            "lsp_none_1",
            "lsp_diagnostics",
            &json!({ "path": "broken.rs" }),
        )
        .await
        .expect_err("missing config must yield a bounded error");
    assert!(
        err.to_string().contains("requires configured"),
        "got: {err}"
    );

    // Extension mismatch (languages filter) → bounded error.
    let filtered = LspManager::new(
        [(
            "py_only".to_string(),
            LspServerConfig {
                command: Some("python3".to_string()),
                args: vec![
                    script.to_string_lossy().into_owned(),
                    ws.join("s2").to_string_lossy().into_owned(),
                ],
                languages: vec!["py".to_string()],
            },
        )]
        .into_iter()
        .collect(),
        ws.clone(),
    );
    let ctx_filtered = make_ctx(ws, state, PermissionMode::Build, Vec::new(), Some(filtered));
    let err = reg
        .execute(
            &ctx_filtered,
            "lsp_mismatch_1",
            "lsp_diagnostics",
            &json!({ "path": "broken.rs", "server": "py_only" }),
        )
        .await
        .expect_err("language mismatch must yield a bounded error");
    assert!(err.to_string().contains("no language server"), "got: {err}");

    // Deny rule on reads → refused by the ladder (before any server interaction).
    let deny_ws = tmp.path().join("deny_ws");
    let deny_state = tmp.path().join("deny_state");
    std::fs::create_dir_all(deny_ws.join(".git")).expect("mkdir deny ws");
    std::fs::create_dir_all(&deny_state).expect("mkdir deny state");
    std::fs::write(deny_ws.join("broken.rs"), "fn a() {}\n").expect("write deny file");
    // The evaluator compares canonical paths; mirror `make_ctx`'s canonicalization so the
    // rule matches identically on Linux, macOS (/private prefix), and Windows (\\?\ prefix).
    let deny_ws_canon = std::fs::canonicalize(&deny_ws).expect("canonicalize deny ws");
    let deny_target = deny_ws_canon
        .join("broken.rs")
        .to_string_lossy()
        .into_owned();
    let deny = vec![PermissionRule {
        tool: "lsp_diagnostics".to_string(),
        pattern: deny_target,
        action: RuleAction::Deny,
    }];
    let manager_deny = LspManager::new(std::collections::BTreeMap::default(), deny_ws.clone());
    let ctx_deny = make_ctx(
        deny_ws,
        deny_state,
        PermissionMode::Build,
        deny,
        Some(manager_deny),
    );
    let err = reg
        .execute(
            &ctx_deny,
            "lsp_deny_1",
            "lsp_diagnostics",
            &json!({ "path": "broken.rs" }),
        )
        .await
        .expect_err("deny rule must refuse the call");
    assert!(
        err.to_string().contains("denied") || err.to_string().contains("Denied"),
        "got: {err}"
    );
}

/// Feature-aware mock server: asks `workspace/configuration` right after `initialized`, logs
/// what it receives to `state_path` (one JSON fragment per line), and answers the feature
/// methods with fixed results — an LSP `error` for `typeDefinition`, silence for
/// `implementation`. `ws` is the workspace directory used to build `file://` URIs.
fn write_feature_server(tmp: &TempDir) -> PathBuf {
    let script = tmp.path().join("mock_lsp_features.py");
    std::fs::write(
        &script,
        r#"import json, os, sys

state_path, ws = sys.argv[1], os.path.abspath(sys.argv[2])
ws_uri = "file://" + ws

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.readline()
        if line in ("\n", "\r\n", ""):
            break
        k, _, v = line.partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", 0))
    return json.loads(sys.stdin.read(n))

def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    sys.stdout.buffer.flush()

def log(text):
    with open(state_path, "a") as f:
        f.write(text + "\n")

while True:
    try:
        msg = read_msg()
    except Exception:
        break
    m, mid = msg.get("method"), msg.get("id")
    if m == "initialize":
        log("initialize")
        send({"jsonrpc": "2.0", "id": mid, "result": {"capabilities": {"hoverProvider": True}}})
    elif m == "initialized":
        send({"jsonrpc": "2.0", "id": "cfg-1", "method": "workspace/configuration",
              "params": {"items": [{"scopeUri": ws_uri, "section": "rust"}]}})
    elif mid == "cfg-1":
        log("cfg_reply=" + json.dumps(msg.get("result")))
    elif m in ("textDocument/didOpen", "textDocument/didChange"):
        log(m)
    elif m == "textDocument/hover":
        log("hover pos=" + json.dumps(msg["params"]["position"], sort_keys=False))
        send({"jsonrpc": "2.0", "id": mid,
              "result": {"contents": {"kind": "markdown", "value": "```rust\nfn sample() -> u8\n```"}}})
    elif m == "textDocument/definition":
        log("definition pos=" + json.dumps(msg["params"]["position"], sort_keys=False))
        send({"jsonrpc": "2.0", "id": mid, "result": [
            {"uri": ws_uri + "/src/other.rs",
             "range": {"start": {"line": 9, "character": 0}, "end": {"line": 9, "character": 5}}},
            {"uri": "file:///usr/lib/rust/stdlib.rs",
             "range": {"start": {"line": 41, "character": 2}, "end": {"line": 41, "character": 9}}}]})
    elif m == "textDocument/references":
        log("references ctx=" + json.dumps(msg["params"]["context"], sort_keys=False))
        send({"jsonrpc": "2.0", "id": mid, "result": [
            {"uri": ws_uri + "/broken.rs", "range": {"start": {"line": 0, "character": 0}}}]})
    elif m == "textDocument/typeDefinition":
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32603, "message": "type boom"}})
    elif m == "textDocument/documentSymbol":
        send({"jsonrpc": "2.0", "id": mid, "result": [
            {"name": "outer", "kind": 12, "range": {"start": {"line": 0, "character": 3}},
             "selectionRange": {"start": {"line": 0, "character": 3}},
             "children": [{"name": "inner", "kind": 13, "range": {"start": {"line": 1, "character": 7}},
                           "selectionRange": {"start": {"line": 1, "character": 7}}}]}]})
    elif m == "textDocument/completion":
        send({"jsonrpc": "2.0", "id": mid, "result": {"isIncomplete": False, "items": [
            {"label": "item%d" % i, "kind": 3, "detail": ("d%d" % i) if i % 2 else ""} for i in range(60)]}})
    elif m == "textDocument/codeAction":
        log("codeAction range=" + json.dumps(msg["params"]["range"], sort_keys=False)
            + " ctx=" + json.dumps(msg["params"]["context"], sort_keys=False))
        send({"jsonrpc": "2.0", "id": mid, "result": [
            {"title": "Import `sample`", "kind": "quickfix", "edit": {"changes": {}},
             "command": {"title": "Run tests", "command": "tests"}},
            {"title": "Reveal", "command": "reveal"}]})
"#,
    )
    .expect("write mock feature server");
    script
}

/// Mock server that never answers `hover` and exits on `implementation`.
fn write_stuck_server(tmp: &TempDir) -> PathBuf {
    let script = tmp.path().join("mock_lsp_stuck.py");
    std::fs::write(
        &script,
        r#"import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.readline()
        if line in ("\n", "\r\n", ""):
            break
        k, _, v = line.partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", 0))
    return json.loads(sys.stdin.read(n))

def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    sys.stdout.buffer.flush()

while True:
    try:
        msg = read_msg()
    except Exception:
        break
    if msg.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif msg.get("method") == "textDocument/implementation":
        sys.exit(0)
"#,
    )
    .expect("write mock stuck server");
    script
}

fn feature_config(
    script: &std::path::Path,
    state: &std::path::Path,
    ws: &std::path::Path,
) -> LspServerConfig {
    LspServerConfig {
        command: Some("python3".to_string()),
        args: vec![
            script.to_string_lossy().into_owned(),
            state.to_string_lossy().into_owned(),
            ws.to_string_lossy().into_owned(),
        ],
        languages: Vec::new(),
    }
}

async fn request_text(
    reg: &NativeToolRegistry,
    ctx: &tekvra_tools::ToolExecutionContext,
    call_id: &str,
    args: serde_json::Value,
) -> Result<String, tekvra_tools::ToolsError> {
    match reg.execute(ctx, call_id, "lsp_request", &args).await? {
        ToolOutput::Text { text } => Ok(text),
        other => panic!("expected text output, got {other:?}"),
    }
}

fn logged(state: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(state)
        .expect("log")
        .lines()
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn lsp_request_answers_features_with_one_based_positions_and_capped_lists() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws/.git");
    std::fs::create_dir_all(&state).expect("mkdir state");
    std::fs::write(ws.join("broken.rs"), "fn a() {\n    sample();\n}\n").expect("write file");
    // The registry's `workspace_root` is canonical; hand the mock the same root so the URIs it
    // echoes resolve back to workspace-relative paths on every platform.
    let ws_canon = std::fs::canonicalize(&ws).expect("canonicalize ws");
    let log = ws.join("lsp_feature_log");
    let config = feature_config(&write_feature_server(&tmp), &log, &ws_canon);
    let ctx = make_ctx(
        ws.clone(),
        state,
        PermissionMode::Build,
        Vec::new(),
        Some(LspManager::new(
            [("mock".to_string(), config)].into_iter().collect(),
            ws_canon.clone(),
        )),
    );
    let reg = NativeToolRegistry::new();

    // Hover: the server's configuration request was answered with `null` (the reply is written
    // from a side task, so only its presence is asserted), and the 1-based input reached the
    // server 0-based.
    let hover = request_text(
        &reg,
        &ctx,
        "lspf_1",
        json!({ "action": "hover", "path": "broken.rs", "line": 3, "column": 5 }),
    )
    .await
    .expect("hover");
    assert_eq!(hover, "```rust\nfn sample() -> u8\n```");
    let mut sequence = logged(&log);
    sequence.retain(|l| l.as_str() != "cfg_reply=[null]");
    assert_eq!(
        sequence,
        [
            "initialize",
            "textDocument/didOpen",
            "hover pos={\"character\": 4, \"line\": 2}",
        ]
    );
    assert!(
        logged(&log).iter().any(|l| l == "cfg_reply=[null]"),
        "configuration request answered: {:?}",
        logged(&log)
    );

    // Definitions: workspace-relative inside the workspace, absolute outside; one server process.
    let definitions = request_text(
        &reg,
        &ctx,
        "lspf_2",
        json!({ "action": "definition", "path": "broken.rs", "line": 2, "column": 5 }),
    )
    .await
    .expect("definition");
    let other = std::path::Path::new("src").join("other.rs");
    let stdlib = "/usr/lib/rust/stdlib.rs".replace('/', std::path::MAIN_SEPARATOR_STR);
    assert_eq!(
        definitions,
        format!("{other}:10:1\n{stdlib}:42:3", other = other.display())
    );
    let references = request_text(
        &reg,
        &ctx,
        "lspf_3",
        json!({ "action": "references", "path": "broken.rs", "line": 2, "column": 5 }),
    )
    .await
    .expect("references");
    assert_eq!(references, "broken.rs:1:1");
    assert!(
        logged(&log)
            .iter()
            .any(|l| l == "references ctx={\"includeDeclaration\": true}")
    );

    // Symbols, completions (capped with a trailer), code actions (listed, never applied).
    let symbols = request_text(
        &reg,
        &ctx,
        "lspf_4",
        json!({ "action": "documentSymbol", "path": "broken.rs" }),
    )
    .await
    .expect("documentSymbol");
    assert_eq!(
        symbols,
        "Function outer broken.rs:1:4\n  Variable inner broken.rs:2:8"
    );
    let completions = request_text(
        &reg,
        &ctx,
        "lspf_5",
        json!({ "action": "completion", "path": "broken.rs", "line": 2, "column": 5 }),
    )
    .await
    .expect("completion");
    let completion_lines = completions.lines().collect::<Vec<_>>();
    assert_eq!(completion_lines.len(), 51, "{completions}");
    assert_eq!(completion_lines[0], "item0 — Function");
    assert_eq!(completion_lines[1], "item1 — Function — d1");
    assert_eq!(completion_lines[50], "… 10 more");
    let actions = request_text(
        &reg,
        &ctx,
        "lspf_6",
        json!({ "action": "codeAction", "path": "broken.rs", "line": 3, "column": 5, "end_line": 3, "end_column": 9 }),
    )
    .await
    .expect("codeAction");
    assert_eq!(
        actions,
        "quickfix: Import `sample` [edit] [command: Run tests]\ncommand: Reveal (reveal)"
    );
    assert!(
        logged(&log).iter().any(|l| l == "codeAction range={\"end\": {\"character\": 8, \"line\": 2}, \"start\": {\"character\": 4, \"line\": 2}} ctx={\"diagnostics\": []}"),
        "{:?}",
        logged(&log)
    );
    assert_eq!(
        logged(&log).iter().filter(|l| *l == "initialize").count(),
        1,
        "one server process serves every action"
    );

    // LSP error replies and malformed arguments fail bounded and name the cause.
    let err = request_text(
        &reg,
        &ctx,
        "lspf_7",
        json!({ "action": "typeDefinition", "path": "broken.rs", "line": 2, "column": 5 }),
    )
    .await
    .expect_err("typeDefinition error");
    assert!(
        err.to_string().contains(
            "`textDocument/typeDefinition` failed on server `mock`: type boom (code -32603)"
        ),
        "{err}"
    );
    for (args, needle) in [
        (
            json!({ "action": "rename", "path": "broken.rs" }),
            "unknown action `rename`",
        ),
        (
            json!({ "action": "hover", "path": "broken.rs" }),
            "`line` must be an integer >= 1",
        ),
        (
            json!({ "action": "hover", "path": "broken.rs", "line": 0, "column": 1 }),
            "`line` must be an integer >= 1",
        ),
        (
            json!({ "action": "codeAction", "path": "broken.rs", "line": 1, "column": 1, "end_line": 2 }),
            "go together",
        ),
    ] {
        let err = request_text(&reg, &ctx, "lspf_bad", args)
            .await
            .expect_err("malformed request");
        assert!(err.to_string().contains(needle), "{err}");
    }
}

/// A server that never answers fails at the request budget and a server that exits fails at
/// once; both errors name the method and the turn continues.
#[tokio::test]
async fn lsp_request_hanging_and_exiting_servers_fail_bounded() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws/.git");
    std::fs::create_dir_all(&state).expect("mkdir state");
    std::fs::write(ws.join("broken.rs"), "fn a() {}\n").expect("write file");
    let log = ws.join("lsp_stuck_log");
    let config = feature_config(&write_stuck_server(&tmp), &log, &ws);
    let ctx = make_ctx(
        ws.clone(),
        state,
        PermissionMode::Build,
        Vec::new(),
        Some(LspManager::new(
            [("mock".to_string(), config)].into_iter().collect(),
            ws.clone(),
        )),
    );
    let reg = NativeToolRegistry::new();

    let started = std::time::Instant::now();
    let err = request_text(
        &reg,
        &ctx,
        "lspf_hang",
        json!({ "action": "hover", "path": "broken.rs", "line": 1, "column": 1 }),
    )
    .await
    .expect_err("hover must time out");
    assert!(
        err.to_string()
            .contains("`textDocument/hover` on server `mock` timed out after 10 s"),
        "{err}"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(9),
        "the budget itself elapsed"
    );

    let err = request_text(
        &reg,
        &ctx,
        "lspf_exit",
        json!({ "action": "implementation", "path": "broken.rs", "line": 1, "column": 1 }),
    )
    .await
    .expect_err("implementation must fail");
    assert!(
        err.to_string()
            .contains("server `mock` exited before answering `textDocument/implementation`"),
        "{err}"
    );
}

/// `lsp_request` refuses without configuration and under a deny rule before any request.
#[tokio::test]
async fn lsp_request_requires_configuration_and_the_read_ladder() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir ws/.git");
    std::fs::create_dir_all(&state).expect("mkdir state");
    std::fs::write(ws.join("broken.rs"), "fn a() {}\n").expect("write file");
    let target = std::fs::canonicalize(ws.join("broken.rs"))
        .expect("canonicalize")
        .to_string_lossy()
        .into_owned();
    let args = json!({ "action": "hover", "path": "broken.rs", "line": 1, "column": 1 });
    let reg = NativeToolRegistry::new();

    let no_lsp = make_ctx(
        ws.clone(),
        state.clone(),
        PermissionMode::Build,
        Vec::new(),
        None,
    );
    let err = request_text(&reg, &no_lsp, "lspf_none", args.clone())
        .await
        .expect_err("no lsp manager");
    assert!(
        err.to_string()
            .contains("`lsp_request` requires configured `[lsp.*]` servers"),
        "{err}"
    );

    let unconfigured = make_ctx(
        ws.clone(),
        state.clone(),
        PermissionMode::Build,
        Vec::new(),
        Some(LspManager::new(
            std::collections::BTreeMap::default(),
            ws.clone(),
        )),
    );
    let err = request_text(&reg, &unconfigured, "lspf_empty", args.clone())
        .await
        .expect_err("no server configured");
    assert!(
        err.to_string()
            .contains("`lsp_request`: no language server configured"),
        "{err}"
    );

    let deny = vec![PermissionRule {
        tool: "lsp_request".to_string(),
        pattern: target,
        action: RuleAction::Deny,
    }];
    let log = ws.join("lsp_deny_log");
    let config = feature_config(&write_feature_server(&tmp), &log, &ws);
    let denied = make_ctx(
        ws,
        state,
        PermissionMode::Build,
        deny,
        Some(LspManager::new(
            [("mock".to_string(), config)].into_iter().collect(),
            tmp.path().join("repo"),
        )),
    );
    let err = request_text(&reg, &denied, "lspf_deny", args)
        .await
        .expect_err("deny rule must refuse the call");
    assert!(
        err.to_string().contains("denied") || err.to_string().contains("Denied"),
        "got: {err}"
    );
    assert!(!log.exists(), "no server was started for a denied call");
}
