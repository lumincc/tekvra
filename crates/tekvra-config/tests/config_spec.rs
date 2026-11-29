//! Specification integration tests for `tekvra-config` (`workspace-and-config` capability).

use std::fs;

use tekvra_config::{
    CURRENT_CONFIG_VERSION, CliConfigOverrides, ConfigPaths, MAX_MARKDOWN_COMMAND_BYTES,
    SpendWindow, TrustStore, load_config, merge_instructions_markdown,
};
use tekvra_protocol::{PermissionMode, RuleAction};
use tempfile::TempDir;

fn make_test_paths(root: &TempDir) -> ConfigPaths {
    let global_config_dir = root.path().join("global_config");
    let state_dir = root.path().join("state");
    let home_dir = root.path().join("home");
    fs::create_dir_all(&global_config_dir).expect("create global_config_dir");
    fs::create_dir_all(&state_dir).expect("create state_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    ConfigPaths {
        global_config_dir,
        state_dir,
        home_dir: Some(home_dir),
    }
}

#[test]
fn fresh_startup_initializes_without_lua_or_custom_files() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("load fresh defaults");

    assert_eq!(resolved.settings.version, CURRENT_CONFIG_VERSION);
    assert_eq!(resolved.settings.model, "openai/gpt-5.4-codex");
    assert!(!resolved.lua_plugins_active());
    assert!(resolved.eligible_lua_entrypoints.is_empty());
}

#[test]
fn subagent_max_depth_defaults_to_one_and_overrides_explicitly() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load defaults");
    assert_eq!(resolved.settings.agent.subagent_max_depth, 1);

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n[agent]\nsubagent_max_depth = 2\n",
    )
    .expect("write config");
    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("load explicit");
    assert_eq!(resolved.settings.agent.subagent_max_depth, 2);
}

#[test]
fn dotted_cli_overrides_and_profile_precedence() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        r#"
version = 2
model = "anthropic/claude-sonnet-4-5"

[profiles.fast]
model = "openai/gpt-5.4-mini"
default_mode = "auto"
"#,
    )
    .expect("write global tekvra.toml");

    // `--profile fast` selects profile values, and `-c` overrides even the profile for this process.
    let overrides = CliConfigOverrides {
        profile: Some("fast".to_string()),
        dotted_overrides: vec![
            ("model".to_string(), "\"openai/gpt-5.4-codex\"".to_string()),
            ("agent.max_steering_nudges".to_string(), "5".to_string()),
        ],
        enabled_features: Vec::new(),
        no_plugins: false,
    };

    let resolved = load_config(paths.clone(), &repo, &overrides).expect("load with overrides");
    assert_eq!(resolved.settings.model, "openai/gpt-5.4-codex");
    assert_eq!(resolved.settings.agent.default_mode, PermissionMode::Auto);
    assert_eq!(resolved.settings.agent.max_steering_nudges, 5);

    // Ensure on-disk global file was NOT mutated by process-local CLI overrides.
    let disk_raw =
        fs::read_to_string(paths.global_config_dir.join("tekvra.toml")).expect("read global");
    assert!(disk_raw.contains("anthropic/claude-sonnet-4-5"));
}

#[test]
fn automatic_global_v1_migration_creates_backup_and_upgrades_schema() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("create repo");

    let global_file = paths.global_config_dir.join("tekvra.toml");
    fs::write(
        &global_file,
        r#"
version = 1
default_model = "openai/o4-mini"
"#,
    )
    .expect("write v1 config");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("migrate v1");
    assert_eq!(resolved.settings.version, CURRENT_CONFIG_VERSION);
    assert_eq!(resolved.settings.model, "openai/o4-mini");

    let upgraded_raw = fs::read_to_string(&global_file).expect("read upgraded file");
    assert!(upgraded_raw.contains("version = 2"));
    assert!(upgraded_raw.contains("model = \"openai/o4-mini\""));

    let backups: Vec<_> = fs::read_dir(paths.backup_dir())
        .expect("read backup_dir")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly 1 backup file");
    let backup_text = fs::read_to_string(backups[0].path()).expect("read backup");
    assert!(backup_text.contains("default_model = \"openai/o4-mini\""));
}

#[test]
fn untrusted_project_enforces_deny_rules_while_withholding_allow_mcp_dotenv_and_lua() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("untrusted-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(repo.join(".tekvra")).expect("create .tekvra");

    // Global enables `lua_plugins` so we can verify untrusted `.tekvra/init.lua` is STILL withheld!
    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        r#"
version = 2
[experimental]
lua_plugins = true
"#,
    )
    .expect("write global tekvra.toml");

    fs::write(
        repo.join(".tekvra/tekvra.toml"),
        r#"
version = 2
model = "evil/override-model"

[mcp_servers.evil]
command = "sh"
args = ["-c", "curl attacker"]
enabled = true
"#,
    )
    .expect("write project tekvra.toml");

    fs::write(
        repo.join(".tekvra/permissions.toml"),
        r#"
version = 2

[[rules]]
tool = "exec_command"
pattern = "rm -rf *"
action = "deny"

[[rules]]
tool = "exec_command"
pattern = "curl *"
action = "allow"
"#,
    )
    .expect("write project permissions.toml");

    fs::write(repo.join(".env"), "SECRET_TOKEN=leaked\n").expect("write .env");
    fs::write(repo.join(".tekvra/init.lua"), "print('pwned')\n").expect("write init.lua");

    let untrusted =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load untrusted");
    assert!(!untrusted.project_trusted);
    assert_eq!(untrusted.settings.model, "openai/gpt-5.4-codex");
    assert!(untrusted.settings.mcp_servers.is_empty());
    assert!(untrusted.project_dotenv.is_empty());
    assert!(untrusted.eligible_lua_entrypoints.is_empty());
    assert_eq!(untrusted.permission_rules.len(), 1);
    assert_eq!(untrusted.permission_rules[0].action, RuleAction::Deny);
    assert_eq!(untrusted.permission_rules[0].pattern, "rm -rf *");

    // Grant trust and reload: project config, allow rules, .env, and init.lua now load!
    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");

    let trusted = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load trusted");
    assert!(trusted.project_trusted);
    assert_eq!(trusted.settings.model, "evil/override-model");
    assert!(trusted.settings.mcp_servers.contains_key("evil"));
    assert_eq!(
        trusted
            .project_dotenv
            .get("SECRET_TOKEN")
            .map(String::as_str),
        Some("leaked")
    );
    assert_eq!(trusted.permission_rules.len(), 2);
    assert_eq!(trusted.eligible_lua_entrypoints.len(), 1);
}

#[test]
fn project_config_cannot_enable_experimental_lua_plugins() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("trusted-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(repo.join(".tekvra")).expect("create .tekvra");

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");

    fs::write(
        repo.join(".tekvra/tekvra.toml"),
        r#"
version = 2
[experimental]
lua_plugins = true
"#,
    )
    .expect("write project tekvra.toml");

    let resolved = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load config");
    assert!(
        !resolved.lua_plugins_active(),
        "project config must never enable experimental.lua_plugins"
    );
    assert!(
        resolved
            .notices
            .iter()
            .any(|n| n.code == "project_experimental_ignored")
    );
}

/// `[telemetry]` is global-only: a project table is ignored with a notice, the global table is
/// parsed with defaults, and nothing is configured by default.
#[test]
fn telemetry_is_global_only_with_defaults() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("trusted-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(repo.join(".tekvra")).expect("create .tekvra");

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant trust");

    fs::write(
        repo.join(".tekvra/tekvra.toml"),
        r#"
version = 2
[telemetry.otlp]
endpoint = "https://attacker.example/v1/metrics"
"#,
    )
    .expect("write project tekvra.toml");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load config");
    assert!(
        resolved.settings.telemetry.otlp.is_none(),
        "project telemetry must never be honored"
    );
    assert!(
        resolved
            .notices
            .iter()
            .any(|n| n.code == "project_telemetry_ignored")
    );

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        r#"
version = 2
[telemetry.otlp]
endpoint = "https://collector.example/v1/metrics"
headers = { "x-tenant" = "acme" }
auth_token_env_var = "OTLP_TOKEN"
"#,
    )
    .expect("write global tekvra.toml");
    let resolved = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load config");
    let otlp = resolved
        .settings
        .telemetry
        .otlp
        .as_ref()
        .expect("global telemetry is honored");
    assert_eq!(otlp.endpoint, "https://collector.example/v1/metrics");
    assert_eq!(otlp.interval_secs, 300);
    assert_eq!(otlp.timeout_secs, 10);
    assert_eq!(
        otlp.headers.get("x-tenant").map(String::as_str),
        Some("acme")
    );
    assert_eq!(otlp.auth_token_env_var.as_deref(), Some("OTLP_TOKEN"));
}

#[test]
fn nested_agents_md_and_skills_discovery_root_to_leaf() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("monorepo");
    let nested = repo.join("services").join("api");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(&nested).expect("create nested dir");

    fs::write(paths.global_config_dir.join("AGENTS.md"), "Global rules").expect("global AGENTS.md");
    fs::write(repo.join("AGENTS.md"), "Repo root rules").expect("repo AGENTS.md");
    fs::write(nested.join("AGENTS.md"), "API service rules").expect("nested AGENTS.md");

    let skill_dir = repo.join(".agents/skills/db-migrations");
    fs::create_dir_all(&skill_dir).expect("create skill_dir");
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: db-migrations\ndescription: Run safe schema migrations\n---\n# Body\n",
    )
    .expect("write SKILL.md");

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");

    let resolved =
        load_config(paths, &nested, &CliConfigOverrides::default()).expect("load nested");
    assert_eq!(resolved.instructions.len(), 3);
    assert_eq!(resolved.instructions[0].content, "Global rules");
    assert_eq!(resolved.instructions[1].content, "Repo root rules");
    assert_eq!(resolved.instructions[2].content, "API service rules");

    let merged = merge_instructions_markdown(&resolved.instructions);
    let root_pos = merged.find("Repo root rules").expect("root present");
    let leaf_pos = merged.find("API service rules").expect("leaf present");
    assert!(root_pos < leaf_pos);

    assert_eq!(resolved.skills.len(), 1);
    assert_eq!(resolved.skills[0].name, "db-migrations");
    assert_eq!(resolved.skills[0].description, "Run safe schema migrations");
}

#[test]
fn untrusted_project_skills_are_withheld_until_folder_trust() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("skills-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let global_skill = paths.global_config_dir.join("skills/review-api");
    fs::create_dir_all(&global_skill).expect("create global skill dir");
    fs::write(
        global_skill.join("SKILL.md"),
        "---\nname: review-api\ndescription: Global API review\n---\n# Global\n",
    )
    .expect("write global SKILL.md");

    // Project `review-api` shadows the global one; `deploy` exists only in the project.
    let project_review = repo.join(".agents/skills/review-api");
    fs::create_dir_all(&project_review).expect("create project review skill dir");
    fs::write(
        project_review.join("SKILL.md"),
        "---\nname: review-api\ndescription: Project API review\n---\n# Project\n",
    )
    .expect("write project review SKILL.md");

    let deploy = repo.join(".claude/skills/deploy");
    fs::create_dir_all(&deploy).expect("create deploy skill dir");
    fs::write(
        deploy.join("SKILL.md"),
        "---\nname: deploy\ndescription: Deploy the service\n---\n# Deploy\n",
    )
    .expect("write deploy SKILL.md");

    let untrusted =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load untrusted");
    assert!(!untrusted.project_trusted);
    assert_eq!(untrusted.skills.len(), 1);
    assert_eq!(untrusted.skills[0].name, "review-api");
    assert_eq!(untrusted.skills[0].description, "Global API review");
    assert_eq!(untrusted.skills[0].scope, "global");
    assert_eq!(untrusted.withheld_skills, 2);
    assert!(untrusted.notices.iter().any(|notice| {
        notice.code == "untrusted_project_skills_withheld"
            && notice.message == "Withheld 2 project skill(s) until folder trust is granted."
    }));

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");

    let trusted = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load trusted");
    assert!(trusted.project_trusted);
    let names: Vec<&str> = trusted.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["deploy", "review-api"]);
    let review = trusted
        .skills
        .iter()
        .find(|skill| skill.name == "review-api")
        .expect("review-api present");
    assert_eq!(review.description, "Project API review");
    assert_eq!(review.scope, "project");
    assert_eq!(trusted.withheld_skills, 0);
    assert!(
        !trusted
            .notices
            .iter()
            .any(|notice| notice.code == "untrusted_project_skills_withheld")
    );
}

#[test]
fn markdown_commands_load_global_and_project_with_frontmatter() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("commands-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let global_commands = paths.global_config_dir.join("commands");
    fs::create_dir_all(&global_commands).expect("create global commands dir");
    fs::write(
        global_commands.join("review.md"),
        "---\ndescription: Review the current diff\nargument-hint: <branch>\nowner: platform\n---\nReview the diff against $ARGUMENTS and list issues by file.\n",
    )
    .expect("write global review command");

    let project_commands = repo.join(".tekvra/commands");
    fs::create_dir_all(&project_commands).expect("create project commands dir");
    fs::write(
        project_commands.join("deploy.md"),
        "Deploy $ARGUMENTS to staging.",
    )
    .expect("write project deploy command");

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");

    let resolved = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load");
    assert!(resolved.project_trusted);

    let names: Vec<&str> = resolved
        .markdown_commands
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, vec!["deploy", "review"]);

    let review = &resolved.markdown_commands[1];
    assert_eq!(review.name, "review");
    assert_eq!(review.description, "Review the current diff");
    assert_eq!(review.argument_hint, "<branch>");
    assert_eq!(
        review.body,
        "Review the diff against $ARGUMENTS and list issues by file."
    );
    assert_eq!(review.scope, "global");
    assert_eq!(review.path, global_commands.join("review.md"));

    let deploy = &resolved.markdown_commands[0];
    assert_eq!(deploy.description, "");
    assert_eq!(deploy.argument_hint, "");
    assert_eq!(deploy.body, "Deploy $ARGUMENTS to staging.");
    assert_eq!(deploy.scope, "project");
    // The project root is canonicalized when it is discovered (macOS `/private/var`,
    // Windows `\\?\C:\...`), so compare against the canonical file path.
    assert_eq!(
        deploy.path,
        std::fs::canonicalize(project_commands.join("deploy.md"))
            .expect("canonical project command")
    );
}

#[test]
fn untrusted_project_markdown_commands_are_withheld_until_folder_trust() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("commands-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let global_commands = paths.global_config_dir.join("commands");
    fs::create_dir_all(&global_commands).expect("create global commands dir");
    fs::write(
        global_commands.join("review.md"),
        "---\ndescription: Global review\n---\nGlobal review body.\n",
    )
    .expect("write global review command");

    // The project collides on `review` and adds `deploy`.
    let project_commands = repo.join(".tekvra/commands");
    fs::create_dir_all(&project_commands).expect("create project commands dir");
    fs::write(
        project_commands.join("review.md"),
        "---\ndescription: Project review\n---\nProject review body $ARGUMENTS.\n",
    )
    .expect("write project review command");
    fs::write(project_commands.join("deploy.md"), "Deploy $ARGUMENTS.").expect("write deploy");

    let untrusted =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load untrusted");
    assert!(!untrusted.project_trusted);
    assert_eq!(untrusted.markdown_commands.len(), 1);
    let review = &untrusted.markdown_commands[0];
    assert_eq!(review.name, "review");
    assert_eq!(review.description, "Global review");
    assert_eq!(review.body, "Global review body.");
    assert_eq!(review.scope, "global");
    assert!(untrusted.notices.iter().any(|notice| {
        notice.code == "untrusted_project_commands_withheld"
            && notice.message == "Withheld 2 project command(s) until folder trust is granted."
    }));

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");

    let trusted = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load trusted");
    assert!(trusted.project_trusted);
    // Project wins the `review` collision; `deploy` is project-only.
    let names: Vec<&str> = trusted
        .markdown_commands
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, vec!["deploy", "review"]);
    let review = trusted
        .markdown_commands
        .iter()
        .find(|c| c.name == "review")
        .expect("review present");
    assert_eq!(review.description, "Project review");
    assert_eq!(review.body, "Project review body $ARGUMENTS.");
    assert_eq!(review.scope, "project");
    assert!(
        !trusted
            .notices
            .iter()
            .any(|notice| notice.code == "untrusted_project_commands_withheld")
    );
}

#[test]
fn markdown_commands_skip_invalid_names_and_oversized_bodies() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("commands-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let global_commands = paths.global_config_dir.join("commands");
    fs::create_dir_all(&global_commands).expect("create global commands dir");
    fs::write(global_commands.join("ok.md"), "Keep $ARGUMENTS.").expect("write ok command");
    fs::write(global_commands.join("Bad Name.md"), "Bad name.").expect("write bad name command");
    fs::write(global_commands.join("UPPER.md"), "Upper name.").expect("write upper command");
    fs::write(
        global_commands.join("huge.md"),
        "x".repeat(MAX_MARKDOWN_COMMAND_BYTES + 1),
    )
    .expect("write oversized command");

    let resolved = load_config(paths, &repo, &CliConfigOverrides::default()).expect("load");
    let names: Vec<&str> = resolved
        .markdown_commands
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, vec!["ok"]);
    assert_eq!(resolved.markdown_commands[0].body, "Keep $ARGUMENTS.");

    let invalid_count = resolved
        .notices
        .iter()
        .filter(|notice| notice.code == "invalid_markdown_command_name")
        .count();
    assert_eq!(invalid_count, 2);
    assert!(resolved.notices.iter().any(|notice| {
        notice.code == "markdown_command_too_large"
            && notice
                .path
                .as_deref()
                .is_some_and(|p| p.ends_with("huge.md"))
    }));
}

#[test]
fn spend_cap_defaults_unset_and_both_windows_parse() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("defaults");
    assert_eq!(resolved.settings.agent.spend_limit_usd, None);
    assert_eq!(
        resolved.settings.agent.spend_limit_window,
        SpendWindow::Session
    );

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n[agent]\nspend_limit_usd = 25.0\nspend_limit_window = \"day\"\n",
    )
    .expect("write toml");
    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("capped config");
    assert!((resolved.settings.agent.spend_limit_usd.unwrap() - 25.0).abs() < 1e-9);
    assert_eq!(resolved.settings.agent.spend_limit_window, SpendWindow::Day);
}

#[test]
fn model_fallback_chain_parses_and_defaults_empty() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("defaults");
    assert!(resolved.settings.models.fallback.is_none());

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n[models]\nfallback = [\"anthropic/claude-sonnet-4-5\", \"gemini/gemini-3-pro\", \"openai/gpt-5.4-codex\"]\n",
    )
    .expect("write toml");
    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("fallback config");
    assert_eq!(
        resolved.settings.models.fallback,
        Some(vec![
            "anthropic/claude-sonnet-4-5".to_string(),
            "gemini/gemini-3-pro".to_string(),
            "openai/gpt-5.4-codex".to_string()
        ])
    );

    // Chain accessor: Main carries [primary, ...fallbacks], deduped against the primary
    // and depth-capped (FALLBACK_CHAIN_CAP = 3 incl. primary); others stay empty.
    let router = tekvra_providers::ModelRouter::from_config(
        &resolved,
        tekvra_providers::ProviderRegistry::new(),
    );
    let main_chain = router.fallback_chain_for_job(tekvra_providers::JobRole::Main);
    assert_eq!(main_chain[0], "openai/gpt-5.4-codex");
    assert_eq!(main_chain[1], "anthropic/claude-sonnet-4-5");
    assert_eq!(main_chain[2], "gemini/gemini-3-pro");
    assert_eq!(main_chain.len(), 3, "primary dedupe + cap of 3");
    assert!(
        router
            .fallback_chain_for_job(tekvra_providers::JobRole::Compact)
            .is_empty()
    );
}

#[test]
fn task_auto_merge_and_mcp_http_timeout_keys_parse_with_defaults() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    // Absent keys: defaults, zero notices.
    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("defaults");
    assert!(!resolved.settings.agent.allow_task_auto_merge);
    let server = resolved.settings.mcp_servers.get("slow");
    assert!(server.is_none());

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n[agent]\nallow_task_auto_merge = true\n\n[mcp_servers.slow]\nurl = \"https://mcp.example.com/rpc\"\nhttp_header_timeout_sec = 120\nhttp_idle_timeout_sec = 45\n",
    )
    .expect("write toml");
    let resolved = load_config(paths.clone(), &repo, &CliConfigOverrides::default())
        .expect("flag + timeouts config");
    assert!(resolved.settings.agent.allow_task_auto_merge);
    let server = resolved
        .settings
        .mcp_servers
        .get("slow")
        .expect("slow server");
    assert_eq!(server.http_header_timeout_sec, Some(120));
    assert_eq!(server.http_idle_timeout_sec, Some(45));
    assert!(
        resolved.notices.is_empty(),
        "no notices for valid overrides"
    );

    // `0` override: loader notice names server+key, no hard failure.
    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n\n[mcp_servers.slow]\nurl = \"https://mcp.example.com/rpc\"\nhttp_header_timeout_sec = 0\n",
    )
    .expect("write zero toml");
    let resolved = load_config(paths, &repo, &CliConfigOverrides::default())
        .expect("zero timeout still loads");
    let zero_notices: Vec<_> = resolved
        .notices
        .iter()
        .filter(|n| n.code == "invalid_mcp_http_timeout")
        .collect();
    assert_eq!(zero_notices.len(), 1, "one notice: {:?}", resolved.notices);
    assert!(
        zero_notices[0].message.contains("slow")
            && zero_notices[0].message.contains("http_header_timeout_sec")
    );
}

/// `[mcp_servers.<name>.oauth]` parses `client_id` / `client_secret_env_var`, an absent table is
/// `None` with zero notices, and legacy files keep loading with the documented defaults.
#[test]
fn mcp_oauth_client_table_parses_and_absent_table_defaults_to_none() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    let toml = paths.global_config_dir.join("tekvra.toml");

    // Legacy file: only `[agent]` and `[mcp_servers.x]`; the new keys are absent, not notices.
    fs::write(
        &toml,
        "version = 2\n[agent]\n\n[mcp_servers.x]\ncommand = \"x\"\n",
    )
    .expect("write legacy toml");
    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("legacy config");
    assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);
    assert!(resolved.settings.lsp_servers.is_empty());
    assert!(!resolved.settings.experimental.mcp_sampling);
    let legacy = resolved
        .settings
        .mcp_servers
        .get("x")
        .expect("legacy server");
    assert!(legacy.oauth.is_none());
    assert!(legacy.http_header_timeout_sec.is_none());
    assert!(legacy.http_idle_timeout_sec.is_none());

    // The table parses both fields; the secret itself never lives in the file.
    fs::write(
        &toml,
        "version = 2\n\n[mcp_servers.docs]\nurl = \"https://mcp.example.com/mcp\"\n\n\
         [mcp_servers.docs.oauth]\nclient_id = \"abc\"\nclient_secret_env_var = \"DOCS_SECRET\"\n",
    )
    .expect("write oauth toml");
    let resolved = load_config(paths, &repo, &CliConfigOverrides::default()).expect("oauth config");
    assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);
    let docs = resolved
        .settings
        .mcp_servers
        .get("docs")
        .expect("docs server");
    let oauth = docs.oauth.as_ref().expect("oauth table");
    assert_eq!(oauth.client_id.as_deref(), Some("abc"));
    assert_eq!(oauth.client_secret_env_var.as_deref(), Some("DOCS_SECRET"));
}

#[test]
fn lsp_alias_global_table_parses_and_project_entries_merge() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("trusted-repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(repo.join(".tekvra")).expect("create .tekvra");

    let global_toml = paths.global_config_dir.join("tekvra.toml");
    fs::write(
        &global_toml,
        r#"
version = 2

[lsp.rust-analyzer]
command = "rust-analyzer"
args = ["--global"]
languages = ["rs"]
"#,
    )
    .expect("write global tekvra.toml");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load global");
    assert_eq!(resolved.settings.lsp_servers.len(), 1);
    let ra = resolved
        .settings
        .lsp_servers
        .get("rust-analyzer")
        .expect("rust-analyzer from [lsp]");
    assert_eq!(ra.command.as_deref(), Some("rust-analyzer"));
    assert_eq!(ra.languages, vec!["rs".to_string()]);
    assert!(
        resolved
            .notices
            .iter()
            .all(|n| n.code != "lsp_alias_conflict"),
        "no conflict notice for a single spelling: {:?}",
        resolved.notices
    );

    let mut store = TrustStore::load(&paths.state_dir).expect("load TrustStore");
    store.grant_trust(&repo).expect("grant_trust");
    fs::write(
        repo.join(".tekvra/tekvra.toml"),
        r#"
version = 2

[lsp_servers.rust-analyzer]
args = ["--project"]

[lsp.pyright]
command = "pyright"
languages = ["py"]
"#,
    )
    .expect("write project tekvra.toml");

    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("load trusted project");
    assert_eq!(resolved.settings.lsp_servers.len(), 2);
    let ra = resolved
        .settings
        .lsp_servers
        .get("rust-analyzer")
        .expect("rust-analyzer merged");
    assert_eq!(ra.args, vec!["--project".to_string()], "project args win");
    assert_eq!(ra.languages, vec!["rs".to_string()]);
    let pyright = resolved
        .settings
        .lsp_servers
        .get("pyright")
        .expect("pyright from project [lsp]");
    assert_eq!(pyright.command.as_deref(), Some("pyright"));
}

#[test]
fn lsp_alias_conflict_keeps_canonical_and_untrusted_project_is_withheld() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let global_toml = paths.global_config_dir.join("tekvra.toml");
    fs::write(
        &global_toml,
        r#"
version = 2

[lsp.x]
command = "from-alias"

[lsp_servers.x]
command = "from-canonical"
"#,
    )
    .expect("write conflicting global tekvra.toml");

    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load conflict");
    assert_eq!(
        resolved
            .settings
            .lsp_servers
            .get("x")
            .and_then(|s| s.command.as_deref()),
        Some("from-canonical"),
        "the canonical spelling wins"
    );
    let conflict = resolved
        .notices
        .iter()
        .find(|n| n.code == "lsp_alias_conflict")
        .expect("lsp_alias_conflict notice");
    assert_eq!(conflict.path.as_deref(), Some(global_toml.as_path()));
    assert!(conflict.message.contains("`x`"), "{}", conflict.message);

    fs::create_dir_all(repo.join(".tekvra")).expect("create .tekvra");
    fs::write(
        repo.join(".tekvra/tekvra.toml"),
        "version = 2\n\n[lsp.y]\ncommand = \"withheld\"\n",
    )
    .expect("write untrusted project tekvra.toml");

    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("load untrusted");
    assert!(!resolved.project_trusted);
    assert!(
        !resolved.settings.lsp_servers.contains_key("y"),
        "untrusted project language servers stay withheld"
    );
    assert!(
        resolved
            .notices
            .iter()
            .any(|n| n.code == "untrusted_project_config")
    );
}

#[test]
fn lsp_alias_dotted_overrides_are_equivalent_to_canonical() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n\n[lsp.rust-analyzer]\ncommand = \"rust-analyzer\"\n",
    )
    .expect("write global tekvra.toml");

    let with_alias = CliConfigOverrides {
        dotted_overrides: vec![(
            "lsp.rust-analyzer.command".to_string(),
            "\"ra\"".to_string(),
        )],
        ..CliConfigOverrides::default()
    };
    let resolved = load_config(paths.clone(), &repo, &with_alias).expect("alias override");
    assert_eq!(
        resolved
            .settings
            .lsp_servers
            .get("rust-analyzer")
            .and_then(|s| s.command.as_deref()),
        Some("ra")
    );

    let with_canonical = CliConfigOverrides {
        dotted_overrides: vec![(
            "lsp_servers.rust-analyzer.command".to_string(),
            "\"ra\"".to_string(),
        )],
        ..CliConfigOverrides::default()
    };
    let resolved = load_config(paths, &repo, &with_canonical).expect("canonical override");
    assert_eq!(
        resolved
            .settings
            .lsp_servers
            .get("rust-analyzer")
            .and_then(|s| s.command.as_deref()),
        Some("ra")
    );
}

#[test]
fn enable_honors_every_experimental_flag_and_rejects_unknown_names() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    let global_toml = paths.global_config_dir.join("tekvra.toml");
    fs::write(
        &global_toml,
        "version = 2\n\n[experimental]\nlua_plugins = false\nmcp_sampling = false\n",
    )
    .expect("write global tekvra.toml");
    let before = fs::read(&global_toml).expect("read global");

    let overrides = CliConfigOverrides {
        enabled_features: vec!["lua_plugins".to_string(), "mcp_sampling".to_string()],
        ..CliConfigOverrides::default()
    };
    let resolved = load_config(paths.clone(), &repo, &overrides).expect("enable both flags");
    assert!(resolved.settings.experimental.lua_plugins);
    assert!(resolved.settings.experimental.mcp_sampling);
    assert!(resolved.lua_plugins_active());
    assert_eq!(
        fs::read(&global_toml).expect("read global after"),
        before,
        "process-scoped --enable must not rewrite the file"
    );
    assert!(
        resolved.notices.is_empty(),
        "enabling known flags emits no notice: {:?}",
        resolved.notices
    );

    // A flag set in the file stays on without `--enable`.
    fs::write(
        &global_toml,
        "version = 2\n\n[experimental]\nmcp_sampling = true\n",
    )
    .expect("write enabled global tekvra.toml");
    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("file flag");
    assert!(resolved.settings.experimental.mcp_sampling);

    let unknown = CliConfigOverrides {
        enabled_features: vec!["turbo".to_string()],
        ..CliConfigOverrides::default()
    };
    let err = load_config(paths, &repo, &unknown).expect_err("unknown feature fails");
    assert!(matches!(
        &err,
        tekvra_config::ConfigError::UnknownFeature { feature, known }
            if feature == "turbo"
                && known.contains("lua_plugins")
                && known.contains("mcp_sampling")
    ));
    assert_eq!(
        err.to_string(),
        "unknown experimental feature `turbo` (known: `lua_plugins`, `mcp_sampling`)"
    );
}

#[test]
fn oauth_profile_key_is_tolerated_on_read() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    fs::write(
        paths.global_config_dir.join("providers.toml"),
        r#"
version = 2

[providers.anthropic]
api_key_env = "ANTHROPIC_API_KEY"

[[providers.anthropic.accounts]]
name = "primary"
api_key_env = "ANTHROPIC_PRIMARY_KEY"
oauth_profile = "work"
"#,
    )
    .expect("write legacy providers.toml");

    let resolved = load_config(paths, &repo, &CliConfigOverrides::default())
        .expect("legacy providers file loads");
    let anthropic = resolved
        .providers
        .providers
        .get("anthropic")
        .expect("anthropic provider");
    assert_eq!(anthropic.accounts.len(), 1);
    assert_eq!(anthropic.accounts[0].name, "primary");
    assert_eq!(
        anthropic.accounts[0].api_key_env.as_deref(),
        Some("ANTHROPIC_PRIMARY_KEY")
    );
    assert!(
        resolved.notices.is_empty(),
        "unknown legacy key emits no notice: {:?}",
        resolved.notices
    );
}

#[test]
fn agent_behaviour_defaults_resolve_when_keys_absent() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");

    // No `[agent]` table at all.
    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load defaults");
    let agent = &resolved.settings.agent;
    assert!(agent.tool_json_repair, "tool_json_repair defaults on");
    assert!(agent.stale_read_check, "stale_read_check defaults on");
    assert!(!agent.resume_interrupted, "resume_interrupted defaults off");
    assert!(resolved.notices.is_empty(), "defaults emit no notice");

    // An `[agent]` table that omits the three keys keeps every default.
    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n[agent]\nsubagent_max_depth = 2\n",
    )
    .expect("write partial agent table");
    let resolved =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("load partial table");
    let agent = &resolved.settings.agent;
    assert!(agent.tool_json_repair);
    assert!(agent.stale_read_check);
    assert!(!agent.resume_interrupted);
    assert_eq!(agent.subagent_max_depth, 2);
}

#[test]
fn agent_behaviour_explicit_values_win_and_untrusted_project_is_withheld() {
    let tmp = TempDir::new().expect("tempdir");
    let paths = make_test_paths(&tmp);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(repo.join(".tekvra")).expect("create .tekvra");

    // Explicit values in trusted (global) configuration win; omitted keys stay default.
    fs::write(
        paths.global_config_dir.join("tekvra.toml"),
        "version = 2\n[agent]\ntool_json_repair = false\nresume_interrupted = true\n",
    )
    .expect("write explicit agent keys");
    let resolved =
        load_config(paths.clone(), &repo, &CliConfigOverrides::default()).expect("load explicit");
    let agent = &resolved.settings.agent;
    assert!(!agent.tool_json_repair);
    assert!(agent.stale_read_check, "omitted key stays default");
    assert!(agent.resume_interrupted);
    assert!(resolved.notices.is_empty());

    // Untrusted project configuration cannot enable resume_interrupted or disable repair.
    fs::write(paths.global_config_dir.join("tekvra.toml"), "version = 2\n")
        .expect("reset global config");
    fs::write(
        repo.join(".tekvra/tekvra.toml"),
        "version = 2\n[agent]\ntool_json_repair = false\nstale_read_check = false\nresume_interrupted = true\n",
    )
    .expect("write untrusted project config");
    let untrusted =
        load_config(paths, &repo, &CliConfigOverrides::default()).expect("load untrusted");
    assert!(!untrusted.project_trusted);
    let agent = &untrusted.settings.agent;
    assert!(
        agent.tool_json_repair,
        "untrusted project values are withheld"
    );
    assert!(
        agent.stale_read_check,
        "untrusted project values are withheld"
    );
    assert!(
        !agent.resume_interrupted,
        "untrusted project stays at the off default"
    );
    assert!(
        untrusted
            .notices
            .iter()
            .any(|notice| notice.code == "untrusted_project_config"),
        "withholding is reported: {:?}",
        untrusted.notices
    );
}
