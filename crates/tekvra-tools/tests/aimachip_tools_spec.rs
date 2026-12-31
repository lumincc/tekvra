//! Registry tests for the read-only `aimachip_products` and
//! `aimachip_firmware` tools: cached reads, force refresh, structured
//! results, and the no-token / unavailable error states.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tekvra_config::{AgentSettings, PermissionRule};
use tekvra_protocol::{PermissionMode, ToolOutput};
use tekvra_providers::ModelCapabilities;
use tekvra_storage::{StateIndex, WorkspaceSnapshotStore};
use tekvra_tools::{
    AimachipError, AimachipProxy, FileCache, MontyCodeSandbox, NativeToolRegistry,
    PermissionEvaluator, PlatformClient, PtySessionManager, ReadStamps, SafeWebFetcher,
    StaticTokenSource, Token, TokenResolver, TokenSource, ToolExecutionContext, WorkspacePathLocks,
    build_tool_definitions_for_model,
};
use tempfile::TempDir;

struct FakeClient {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl PlatformClient for FakeClient {
    async fn products(&self, _token: &Token) -> Result<Value, AimachipError> {
        self.calls.lock().expect("lock").push("products".to_owned());
        Ok(json!([{ "id": 92, "name": "thermometer" }]))
    }

    async fn firmware_metadata(
        &self,
        _token: &Token,
        product_id: &str,
    ) -> Result<Value, AimachipError> {
        self.calls
            .lock()
            .expect("lock")
            .push(format!("firmware:{product_id}"));
        Ok(json!([{ "file": "firmware.bin", "size": 370240 }]))
    }
}

fn make_ctx(ws: PathBuf, state_dir: PathBuf, proxy: Option<AimachipProxy>) -> ToolExecutionContext {
    let index = StateIndex::open(&state_dir).expect("open state index");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let evaluator = PermissionEvaluator::new(
        PermissionMode::Build,
        std::fs::canonicalize(&ws).expect("canon ws"),
        Some(ws.clone()),
        Vec::new(),
        Vec::new(),
    );
    ToolExecutionContext {
        session_id: "thr_aimachip_01".to_string(),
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
        aimachip_proxy: proxy.map(Arc::new),
    }
}

fn proxy_with(client: Arc<FakeClient>, dir: &std::path::Path) -> AimachipProxy {
    AimachipProxy::new(
        client,
        FileCache::with_default_ttl(dir),
        TokenResolver::new(
            Some(Arc::new(StaticTokenSource(Some(
                "webview-token".to_owned(),
            )))),
            Some(Arc::new(StaticTokenSource(Some(
                "configured-token".to_owned(),
            )))),
        ),
    )
}

fn text_of(output: &ToolOutput) -> String {
    match output {
        ToolOutput::Text { text } => text.clone(),
        other => panic!("expected Text output, got {other:?}"),
    }
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("tool output is not JSON ({e}): {text}"))
}

#[test]
fn aimachip_tools_are_in_the_tool_roster() {
    let caps = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let defs = build_tool_definitions_for_model(&caps);
    let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();
    assert!(names.contains(&"aimachip_products"), "roster: {names:?}");
    assert!(names.contains(&"aimachip_firmware"), "roster: {names:?}");
}

#[tokio::test]
async fn aimachip_products_reads_cache_after_first_fetch() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let client = Arc::new(FakeClient {
        calls: Mutex::new(Vec::new()),
    });
    let ctx = make_ctx(
        ws,
        tmp.path().join("state"),
        Some(proxy_with(Arc::clone(&client), tmp.path())),
    );
    let registry = NativeToolRegistry::new();
    let first = parse_json(&text_of(
        &registry
            .execute(&ctx, "c1", "aimachip_products", &json!({}))
            .await
            .expect("first fetch"),
    ));
    assert_eq!(first["tool"], "aimachip_products");
    assert_eq!(first["status"], "ok");
    assert_eq!(first["cached"], false);
    assert_eq!(first["data"], json!([{ "id": 92, "name": "thermometer" }]));
    let second = parse_json(&text_of(
        &registry
            .execute(&ctx, "c2", "aimachip_products", &json!({}))
            .await
            .expect("cache hit"),
    ));
    assert_eq!(second["cached"], true);
    assert_eq!(second["fetched_at"], first["fetched_at"]);
    assert_eq!(client.calls.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn aimachip_firmware_returns_cached_metadata_and_force_refresh_refetches() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let client = Arc::new(FakeClient {
        calls: Mutex::new(Vec::new()),
    });
    let ctx = make_ctx(
        ws,
        tmp.path().join("state"),
        Some(proxy_with(Arc::clone(&client), tmp.path())),
    );
    let registry = NativeToolRegistry::new();
    let first = parse_json(&text_of(
        &registry
            .execute(
                &ctx,
                "c1",
                "aimachip_firmware",
                &json!({ "product_id": "92" }),
            )
            .await
            .expect("firmware fetch"),
    ));
    assert_eq!(first["tool"], "aimachip_firmware");
    assert_eq!(first["product_id"], "92");
    assert_eq!(first["cached"], false);
    assert_eq!(
        first["data"],
        json!([{ "file": "firmware.bin", "size": 370240 }])
    );
    let refreshed = parse_json(&text_of(
        &registry
            .execute(
                &ctx,
                "c2",
                "aimachip_firmware",
                &json!({ "product_id": "92", "force_refresh": true }),
            )
            .await
            .expect("forced refresh"),
    ));
    assert_eq!(refreshed["cached"], false);
    assert_eq!(client.calls.lock().expect("lock").len(), 2);
}

#[tokio::test]
async fn aimachip_tools_report_no_token_as_structured_error() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let client = Arc::new(FakeClient {
        calls: Mutex::new(Vec::new()),
    });
    let proxy = AimachipProxy::new(
        client,
        FileCache::with_default_ttl(tmp.path()),
        TokenResolver::new(None, None),
    );
    let ctx = make_ctx(ws, tmp.path().join("state"), Some(proxy));
    let out = NativeToolRegistry::new()
        .execute(&ctx, "c1", "aimachip_products", &json!({}))
        .await
        .expect("structured error document");
    let body = parse_json(&text_of(&out));
    assert_eq!(body["status"], "error");
    assert_eq!(body["error"]["kind"], "no_token");
}

#[tokio::test]
async fn aimachip_tools_report_missing_proxy_as_structured_error() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let ctx = make_ctx(ws, tmp.path().join("state"), None);
    let out = NativeToolRegistry::new()
        .execute(&ctx, "c1", "aimachip_products", &json!({}))
        .await
        .expect("structured error document");
    let body = parse_json(&text_of(&out));
    assert_eq!(body["status"], "error");
    assert_eq!(body["error"]["kind"], "proxy_unavailable");
}

#[tokio::test]
async fn aimachip_firmware_requires_product_id() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let client = Arc::new(FakeClient {
        calls: Mutex::new(Vec::new()),
    });
    let ctx = make_ctx(
        ws,
        tmp.path().join("state"),
        Some(proxy_with(client, tmp.path())),
    );
    let err = NativeToolRegistry::new()
        .execute(&ctx, "c1", "aimachip_firmware", &json!({}))
        .await
        .expect_err("missing product_id");
    assert!(err.to_string().contains("product_id"), "{err}");
}
