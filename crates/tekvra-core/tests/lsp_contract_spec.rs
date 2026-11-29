//! Real-implementation contract suite for the LSP client (design D3).
//!
//! Starts a real `rust-analyzer` on a temp fixture crate and drives it through the production
//! [`LspManager`] exactly as `lsp_diagnostics`, `lsp_request`, and `lsp_apply` do. Runs only with
//! `TEKVRA_CONTRACT_TESTS=1` and a probed `rust-analyzer`; otherwise it prints one skip line and
//! returns.

mod contract_support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tekvra_config::{CliConfigOverrides, ConfigPaths, TrustStore, load_config};
use tekvra_tools::LspManager;
use tekvra_tools::lsp_client::{ApplyPlan, ApplyRequest, LspPosition};
use tempfile::TempDir;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const SERVER_ID: &str = "rust-analyzer";

const LIB_RS: &str = r#"//! Contract fixture crate.

/// Adds one to `value`.
pub fn add_one(value: i32) -> i32 {
    value + 1
}

/// Calls [`add_one`] with an unused local binding.
pub fn caller() -> i32 {
    let unused: i32 = 0;
    add_one(41)
}
"#;

/// Fixture positions (0-based, UTF-16 code units) matching [`LIB_RS`].
const DEFINITION_POSITION: LspPosition = LspPosition {
    line: 3,
    character: 8,
};
const CALL_POSITION: LspPosition = LspPosition {
    line: 10,
    character: 6,
};

#[tokio::test]
#[ignore = "requires a real implementation"]
async fn rust_analyzer_contract() {
    let Some(ctx) = contract_support::require(contract_support::Tool::RustAnalyzer) else {
        return;
    };
    println!("contract: rust-analyzer {}", ctx.version);

    let tmp = TempDir::new().expect("tempdir");
    let fixture = setup_fixture(&tmp, &ctx.path);
    let lib = fixture.join("src/lib.rs");
    let manager = build_manager(&tmp, &fixture);

    // initialize: the first request forces spawn + `initialize`; document symbols prove the
    // fixture parsed.
    let symbols = request_matching(
        &manager,
        &lib,
        "textDocument/documentSymbol",
        json!({}),
        "documentSymbol (initialize)",
        |value| value.as_array().is_some_and(|items| !items.is_empty()),
    )
    .await;
    let rendered = symbols.to_string();
    assert!(
        rendered.contains("add_one"),
        "document symbols must expose the fixture function: {symbols}"
    );
    assert!(
        rendered.contains("caller"),
        "document symbols must expose the caller: {symbols}"
    );

    // diagnostics: real analysis (not the embedded mock) reports the unused binding. Warming the
    // workspace first lets the re-analysis triggered by the next `didChange` finish inside the
    // client's 500 ms quiet window.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut warning = None;
    let mut seen = Vec::new();
    for _ in 0..8 {
        let diagnostics = tokio::time::timeout(CALL_TIMEOUT, manager.diagnostics(SERVER_ID, &lib))
            .await
            .expect("lsp_diagnostics exceeded 30 s")
            .expect("lsp_diagnostics failed");
        if let Some(found) = diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.severity == "warning" && diagnostic.message.contains("unused")
            })
            .cloned()
        {
            warning = Some(found);
            break;
        }
        seen.extend(diagnostics);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let warning = warning.unwrap_or_else(|| {
        panic!("rust-analyzer reported no unused-variable warning; saw {seen:?}")
    });
    assert!(
        warning.uri.contains("lib.rs"),
        "warning must point at the fixture file: {warning:?}"
    );

    // definition: the call site resolves to the fixture definition.
    let definition = request_matching(
        &manager,
        &lib,
        "textDocument/definition",
        json!({ "position": CALL_POSITION }),
        "definition",
        |value| !value.is_null() && value.to_string().contains("lib.rs"),
    )
    .await;
    assert!(
        definition.to_string().contains("lib.rs"),
        "definition must point at the fixture: {definition}"
    );

    // references: the declaration and its single call site.
    let references = request_matching(
        &manager,
        &lib,
        "textDocument/references",
        json!({
            "position": DEFINITION_POSITION,
            "context": { "includeDeclaration": true },
        }),
        "references",
        |value| value.as_array().is_some_and(|items| !items.is_empty()),
    )
    .await;
    assert!(
        references.to_string().contains("lib.rs"),
        "references must point at the fixture: {references}"
    );

    // hover: real signature information for the call.
    let hover = request_matching(
        &manager,
        &lib,
        "textDocument/hover",
        json!({ "position": CALL_POSITION }),
        "hover",
        |value| {
            value
                .get("contents")
                .is_some_and(|contents| !contents.is_null())
        },
    )
    .await;
    assert!(
        hover.to_string().contains("add_one"),
        "hover must describe the fixture function: {hover}"
    );

    // workspace symbols: the fixture function is indexed under its name.
    let indexed = request_matching(
        &manager,
        &lib,
        "workspace/symbol",
        json!({ "query": "add_one" }),
        "workspaceSymbol",
        |value| {
            value
                .as_array()
                .is_some_and(|items| !items.is_empty() && value.to_string().contains("add_one"))
        },
    )
    .await;
    assert!(
        indexed.to_string().contains("lib.rs"),
        "workspace symbols must point at the fixture: {indexed}"
    );

    // rename: a real WorkspaceEdit carrying the new name.
    let rename = request_matching(
        &manager,
        &lib,
        "textDocument/rename",
        json!({ "position": DEFINITION_POSITION, "newName": "plus_one" }),
        "rename",
        |value| value.get("changes").is_some() || value.get("documentChanges").is_some(),
    )
    .await;
    let renamed = rename.to_string();
    assert!(
        renamed.contains("plus_one"),
        "rename must produce the new name: {rename}"
    );
    assert!(
        renamed.contains("lib.rs"),
        "rename must target the fixture file: {rename}"
    );

    // lsp_apply format: an already-formatted file is a no-op plan and never written. Formatting
    // needs `rustfmt` on `PATH` (rust-analyzer shells out to it); without it the step prints a
    // case-skip line rather than failing for a missing external tool.
    if contract_support::has_tool("rustfmt") {
        let before = std::fs::read(&lib).expect("read fixture");
        let plan = tokio::time::timeout(
            CALL_TIMEOUT,
            manager.plan_apply(
                SERVER_ID,
                &lib,
                &ApplyRequest::Format {
                    tab_size: None,
                    insert_spaces: None,
                },
            ),
        )
        .await
        .expect("lsp_apply format plan exceeded 30 s")
        .expect("lsp_apply format plan failed");
        match plan {
            ApplyPlan::NoChanges(reason) => {
                assert!(
                    reason.contains("already formatted"),
                    "a no-op format plan must say the file is already formatted: {reason}"
                );
            }
            ApplyPlan::Files(files) => {
                panic!("already-formatted fixture must not produce edits: {files:?}");
            }
        }
        assert_eq!(
            std::fs::read(&lib).expect("re-read fixture"),
            before,
            "the dry format plan must not write the fixture"
        );
    } else {
        contract_support::skip_case("lsp format", "rustfmt not found on PATH");
    }

    manager.shutdown_all().await;
}

fn setup_fixture(tmp: &TempDir, rust_analyzer: &Path) -> PathBuf {
    let fixture = tmp.path().join("fixture");
    std::fs::create_dir_all(fixture.join("src")).expect("mkdir src");
    std::fs::create_dir_all(fixture.join(".tekvra")).expect("mkdir .tekvra");
    // A local `.git` keeps `find_git_root` anchored on the fixture.
    std::fs::create_dir_all(fixture.join(".git")).expect("mkdir .git");

    std::fs::write(
        fixture.join("Cargo.toml"),
        "[package]\nname = \"contract_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n\n[workspace]\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(fixture.join("src/lib.rs"), LIB_RS).expect("write lib.rs");

    let command = rust_analyzer.display().to_string().replace('\\', "\\\\");
    std::fs::write(
        fixture.join(".tekvra/tekvra.toml"),
        format!(
            "[lsp_servers.rust-analyzer]\ncommand = \"{command}\"\nargs = []\n\
             languages = [\"rs\"]\n"
        ),
    )
    .expect("write tekvra.toml");
    fixture
}

fn build_manager(tmp: &TempDir, fixture: &Path) -> LspManager {
    let config_dir = tmp.path().join("config");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let mut trust = TrustStore::load(&state_dir).expect("load trust store");
    trust.grant_trust(fixture).expect("trust fixture");

    let resolved = load_config(
        ConfigPaths {
            global_config_dir: config_dir,
            state_dir,
            home_dir: None,
        },
        fixture,
        &CliConfigOverrides::default(),
    )
    .expect("load settings");
    let configs: BTreeMap<_, _> = resolved
        .settings
        .lsp_servers
        .iter()
        .map(|(id, config)| (id.clone(), config.clone()))
        .collect();
    assert!(
        configs.contains_key(SERVER_ID),
        "fixture settings must define `[lsp_servers.{SERVER_ID}]`; notices: {:?}",
        resolved.notices
    );
    LspManager::new(configs, fixture.to_path_buf())
}

/// Sends `method` until the server is warm enough to answer with a value `accepts`.
async fn request_matching<F>(
    manager: &LspManager,
    file: &Path,
    method: &str,
    params: Value,
    note: &str,
    mut accepts: F,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + CALL_TIMEOUT;
    loop {
        let result = tokio::time::timeout(
            CALL_TIMEOUT,
            manager.request(SERVER_ID, file, method, params.clone()),
        )
        .await
        .unwrap_or_else(|_| panic!("{note} exceeded {} s", CALL_TIMEOUT.as_secs()));
        if let Ok(value) = result
            && accepts(&value)
        {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{note} produced no usable answer within {} s",
            CALL_TIMEOUT.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
