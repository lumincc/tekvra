//! Configuration loading, automatic global schema migration, CLI overrides, and trust filtering.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use tekvra_protocol::RuleAction;
use uuid::Uuid;

use crate::ConfigError;
use crate::discovery::{
    InstructionDoc, MarkdownCommand, SkillMetadata, discover_instructions,
    discover_markdown_commands, discover_skills, find_git_root,
};
use crate::schema::{
    CURRENT_CONFIG_VERSION, ConfigNotice, FeatureFlags, PermissionRule, PermissionsToml,
    ProfileOverride, ProvidersToml, TekvraToml, TelemetrySettings,
};
use crate::trust::{TrustStore, atomic_write_str, canonicalize_or_clean};

/// Explicit filesystem roots for loading Tekvra configuration and state.
#[derive(Debug, Clone)]
pub struct ConfigPaths {
    /// Global config directory (e.g., `~/.config/tekvra` or `~/.config/tekvra-<namespace>`).
    pub global_config_dir: PathBuf,
    /// Global state directory (e.g., `~/.local/share/tekvra` or `~/.local/share/tekvra-<namespace>`).
    pub state_dir: PathBuf,
    /// User home directory, if known.
    pub home_dir: Option<PathBuf>,
}

impl ConfigPaths {
    /// Resolves default XDG/platform paths respecting `TEKVRA_CONFIG_DIR`, `TEKVRA_STATE_DIR`,
    /// and `TEKVRA_NAMESPACE`.
    #[must_use]
    pub fn from_env() -> Self {
        let home_dir = env::var_os("HOME").map(PathBuf::from);
        let namespace = env::var("TEKVRA_NAMESPACE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let folder_name = match &namespace {
            Some(ns) => format!("tekvra-{ns}"),
            None => "tekvra".to_string(),
        };

        let global_config_dir = env::var_os("TEKVRA_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| env::var_os("XDG_CONFIG_HOME").map(|p| PathBuf::from(p).join(&folder_name)))
            .or_else(|| {
                home_dir
                    .as_ref()
                    .map(|h| h.join(".config").join(&folder_name))
            })
            .unwrap_or_else(|| PathBuf::from(".tekvra-config"));

        let state_dir = env::var_os("TEKVRA_STATE_DIR")
            .map(PathBuf::from)
            .or_else(|| env::var_os("XDG_DATA_HOME").map(|p| PathBuf::from(p).join(&folder_name)))
            .or_else(|| {
                home_dir
                    .as_ref()
                    .map(|h| h.join(".local").join("share").join(&folder_name))
            })
            .unwrap_or_else(|| PathBuf::from(".tekvra-state"));

        Self {
            global_config_dir,
            state_dir,
            home_dir,
        }
    }

    /// Directory holding versioned backups created during automatic global TOML upgrades.
    #[must_use]
    pub fn backup_dir(&self) -> PathBuf {
        self.state_dir.join("backups")
    }
}

/// Command-line overrides applied on top of global and project TOML files.
#[derive(Debug, Clone, Default)]
pub struct CliConfigOverrides {
    /// Selected `--profile <name>`.
    pub profile: Option<String>,
    /// Dotted `-c key=value` overrides (parsed as TOML values, falling back to string).
    pub dotted_overrides: Vec<(String, String)>,
    /// Explicit `--enable <feature>` flags (e.g., `"lua_plugins"`).
    pub enabled_features: Vec<String>,
    /// Whether `--no-plugins` was passed on the command line.
    pub no_plugins: bool,
}

/// Fully resolved, validated configuration for a Tekvra process/session.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    /// Resolved paths.
    pub paths: ConfigPaths,
    /// Canonical working directory.
    pub cwd: PathBuf,
    /// Canonical project root (Git root or `cwd`).
    pub project_root: PathBuf,
    /// Whether `project_root` is currently trusted.
    pub project_trusted: bool,
    /// Effective `tekvra.toml` settings.
    pub settings: TekvraToml,
    /// Effective permission rules (project `deny` rules included even when untrusted!).
    pub permission_rules: Vec<PermissionRule>,
    /// Effective provider configurations.
    pub providers: ProvidersToml,
    /// Environment variables loaded from trusted project `.env` (empty when untrusted).
    pub project_dotenv: BTreeMap<String, String>,
    /// Discovered `AGENTS.md` / `AGENTS.override.md` documents in root-to-leaf order.
    pub instructions: Vec<InstructionDoc>,
    /// Discovered `SKILL.md` metadata entries.
    pub skills: Vec<SkillMetadata>,
    /// Number of project skill packages withheld because `project_root` is untrusted.
    pub withheld_skills: usize,
    /// Discovered Markdown slash commands (`<name>.md`), project commands last.
    pub markdown_commands: Vec<MarkdownCommand>,
    /// Candidate Lua entrypoints eligible to load ONLY when `lua_plugins_active()` is true.
    pub eligible_lua_entrypoints: Vec<PathBuf>,
    /// Diagnostic notices emitted during loading, migration, or trust filtering.
    pub notices: Vec<ConfigNotice>,
}

impl ResolvedConfig {
    /// Adopts the project-scoped state of `other` — a config resolved for this session's own
    /// workspace — and keeps this config's global paths and providers. Per-session overrides
    /// travel separately on `SessionBootstrap` (`initial_mode`, `model_override`) so they
    /// still outrank the folder's defaults.
    ///
    /// Hosts that bootstrap one process-wide config and then run sessions in other folders
    /// (the app-server loads a thread per `cwd`) call this at session spawn. A session whose
    /// workspace is the config's own project root never needs it, so the single-workspace
    /// CLI/TUI path is untouched.
    #[must_use]
    pub fn with_project_scope_of(&self, other: &ResolvedConfig) -> Self {
        Self {
            paths: self.paths.clone(),
            cwd: other.cwd.clone(),
            project_root: other.project_root.clone(),
            project_trusted: other.project_trusted,
            settings: other.settings.clone(),
            permission_rules: other.permission_rules.clone(),
            providers: self.providers.clone(),
            project_dotenv: other.project_dotenv.clone(),
            instructions: other.instructions.clone(),
            skills: other.skills.clone(),
            withheld_skills: other.withheld_skills,
            markdown_commands: other.markdown_commands.clone(),
            eligible_lua_entrypoints: other.eligible_lua_entrypoints.clone(),
            notices: other.notices.clone(),
        }
    }

    /// Returns `true` ONLY when `experimental.lua_plugins` is enabled in global config (or CLI `--enable`)
    /// AND `--no-plugins` was not passed.
    #[must_use]
    pub const fn lua_plugins_active(&self) -> bool {
        self.settings.experimental.lua_plugins
    }

    /// Resolves the `provider/model` string for a given job role (`"main"`, `"plan"`, `"subagent"`,
    /// `"compact"`, `"review"`, `"goal"`, `"title"`, `"fast"`).
    #[must_use]
    pub fn model_for_job(&self, job: &str) -> &str {
        let routing = &self.settings.models;
        let bound = match job {
            "main" => routing.main.as_deref(),
            "plan" => routing.plan.as_deref(),
            "subagent" => routing.subagent.as_deref(),
            "compact" => routing.compact.as_deref(),
            "review" => routing.review.as_deref(),
            "goal" => routing.goal.as_deref(),
            "title" => routing.title.as_deref(),
            "fast" => routing.fast.as_deref(),
            _ => None,
        };
        bound
            .or(routing.main.as_deref())
            .unwrap_or(self.settings.model.as_str())
    }
}

/// Loads, migrates, and merges global + project TOML configurations without instantiating any Lua VM.
///
/// # Errors
/// Returns [`ConfigError`] if TOML syntax is invalid, an unsupported future schema version is declared,
/// or a requested `--profile` / `-c key=value` override is malformed.
pub fn load_config(
    paths: ConfigPaths,
    cwd: &Path,
    overrides: &CliConfigOverrides,
) -> Result<ResolvedConfig, ConfigError> {
    let mut notices = Vec::new();
    let canonical_cwd = canonicalize_or_clean(cwd);
    let project_root = find_git_root(&canonical_cwd).unwrap_or_else(|| canonical_cwd.clone());

    let trust_store = TrustStore::load(&paths.state_dir)?;
    let project_trusted = trust_store.is_trusted(&project_root);

    // 1. Load & self-migrate global TOML files
    let global_tekvra_path = paths.global_config_dir.join("tekvra.toml");
    let mut global_val = if global_tekvra_path.is_file() {
        read_and_migrate_global_toml(&global_tekvra_path, &paths.backup_dir(), &mut notices)?
    } else {
        toml::Value::try_from(TekvraToml::default()).expect("default TekvraToml serializes")
    };
    normalize_lsp_alias(&mut global_val, Some(&global_tekvra_path), &mut notices);

    let global_experimental: FeatureFlags = global_val
        .get("experimental")
        .cloned()
        .map(toml::Value::try_into)
        .transpose()
        .map_err(|err| ConfigError::ParseToml {
            path: global_tekvra_path.clone(),
            message: err.to_string(),
        })?
        .unwrap_or_default();

    let global_telemetry: TelemetrySettings = global_val
        .get("telemetry")
        .cloned()
        .map(toml::Value::try_into)
        .transpose()
        .map_err(|err| ConfigError::ParseToml {
            path: global_tekvra_path.clone(),
            message: err.to_string(),
        })?
        .unwrap_or_default();

    let global_perms_path = paths.global_config_dir.join("permissions.toml");
    let global_perms: PermissionsToml = if global_perms_path.is_file() {
        let v =
            read_and_migrate_global_toml(&global_perms_path, &paths.backup_dir(), &mut notices)?;
        v.try_into()
            .map_err(|err: toml::de::Error| ConfigError::ParseToml {
                path: global_perms_path.clone(),
                message: err.to_string(),
            })?
    } else {
        PermissionsToml::default()
    };

    let global_providers_path = paths.global_config_dir.join("providers.toml");
    let mut providers: ProvidersToml = if global_providers_path.is_file() {
        let v = read_and_migrate_global_toml(
            &global_providers_path,
            &paths.backup_dir(),
            &mut notices,
        )?;
        v.try_into()
            .map_err(|err: toml::de::Error| ConfigError::ParseToml {
                path: global_providers_path.clone(),
                message: err.to_string(),
            })?
    } else {
        ProvidersToml::default()
    };

    // 2. Inspect project `.tekvra/` with strict trust gating
    let project_cfg_dir = project_root.join(".tekvra");
    let mut permission_rules = global_perms.rules;
    let mut project_dotenv = BTreeMap::new();

    let project_perms_path = project_cfg_dir.join("permissions.toml");
    if project_perms_path.is_file() {
        let raw = fs::read_to_string(&project_perms_path).map_err(|source| ConfigError::Io {
            path: project_perms_path.clone(),
            source,
        })?;
        let proj_perms: PermissionsToml =
            toml::from_str(&raw).map_err(|err| ConfigError::ParseToml {
                path: project_perms_path.clone(),
                message: err.to_string(),
            })?;
        if project_trusted {
            permission_rules.extend(proj_perms.rules);
        } else {
            let mut withheld = 0usize;
            for rule in proj_perms.rules {
                if rule.action == RuleAction::Deny {
                    permission_rules.push(rule);
                } else {
                    withheld += 1;
                }
            }
            if withheld > 0 {
                notices.push(ConfigNotice {
                    code: "untrusted_project_permissions".to_string(),
                    message: format!(
                        "Withheld {withheld} non-deny permission rule(s) from untrusted project; project deny rules remain enforced."
                    ),
                    path: Some(project_perms_path),
                });
            }
        }
    }

    let project_tekvra_path = project_cfg_dir.join("tekvra.toml");
    if project_tekvra_path.is_file() {
        let raw = fs::read_to_string(&project_tekvra_path).map_err(|source| ConfigError::Io {
            path: project_tekvra_path.clone(),
            source,
        })?;
        let mut proj_val: toml::Value =
            toml::from_str(&raw).map_err(|err| ConfigError::ParseToml {
                path: project_tekvra_path.clone(),
                message: err.to_string(),
            })?;

        // Global-only `[experimental]` enforcement: NEVER honor project-level `[experimental]`.
        if let Some(tbl) = proj_val.as_table_mut()
            && tbl.remove("experimental").is_some()
        {
            notices.push(ConfigNotice {
                code: "project_experimental_ignored".to_string(),
                message: "Project `.tekvra/tekvra.toml` cannot enable `[experimental]` flags; configure `[experimental]` in global `tekvra.toml` only.".to_string(),
                path: Some(project_tekvra_path.clone()),
            });
        }

        // Global-only `[telemetry]` enforcement: a project must never redirect usage data.
        if let Some(tbl) = proj_val.as_table_mut()
            && tbl.remove("telemetry").is_some()
        {
            notices.push(ConfigNotice {
                code: "project_telemetry_ignored".to_string(),
                message: "Project `.tekvra/tekvra.toml` cannot configure `[telemetry]`; configure `[telemetry]` in global `tekvra.toml` only.".to_string(),
                path: Some(project_tekvra_path.clone()),
            });
        }

        if project_trusted {
            normalize_lsp_alias(&mut proj_val, Some(&project_tekvra_path), &mut notices);
            merge_toml_tables(&mut global_val, proj_val);
        } else {
            notices.push(ConfigNotice {
                code: "untrusted_project_config".to_string(),
                message: "Withheld `.tekvra/tekvra.toml` (including project MCP servers) until folder trust is granted.".to_string(),
                path: Some(project_tekvra_path),
            });
        }
    }

    let project_providers_path = project_cfg_dir.join("providers.toml");
    if project_providers_path.is_file() {
        if project_trusted {
            let raw =
                fs::read_to_string(&project_providers_path).map_err(|source| ConfigError::Io {
                    path: project_providers_path.clone(),
                    source,
                })?;
            let proj_prov: ProvidersToml =
                toml::from_str(&raw).map_err(|err| ConfigError::ParseToml {
                    path: project_providers_path.clone(),
                    message: err.to_string(),
                })?;
            for (k, v) in proj_prov.providers {
                providers.providers.insert(k, v);
            }
        } else {
            notices.push(ConfigNotice {
                code: "untrusted_project_providers".to_string(),
                message: "Withheld `.tekvra/providers.toml` until folder trust is granted."
                    .to_string(),
                path: Some(project_providers_path),
            });
        }
    }

    let dotenv_path = project_root.join(".env");
    if dotenv_path.is_file() {
        if project_trusted {
            if let Ok(iter) = dotenvy::from_path_iter(&dotenv_path) {
                for item in iter.flatten() {
                    project_dotenv.insert(item.0, item.1);
                }
            }
        } else {
            notices.push(ConfigNotice {
                code: "untrusted_dotenv_withheld".to_string(),
                message: "Withheld project `.env` variables until folder trust is granted."
                    .to_string(),
                path: Some(dotenv_path),
            });
        }
    }

    // 3. Apply `-c key=value` dotted CLI overrides onto the merged TOML value before deserializing
    apply_cli_overrides(&mut global_val, &overrides.dotted_overrides)?;

    let mut settings: TekvraToml =
        global_val
            .try_into()
            .map_err(|err: toml::de::Error| ConfigError::InvalidOverride {
                message: err.to_string(),
            })?;

    // 4. Apply `--profile <name>` (and then re-apply explicit `-c` overrides so `-c` wins over `--profile`!)
    if let Some(profile_name) = &overrides.profile {
        let profile = settings
            .profiles
            .get(profile_name)
            .cloned()
            .ok_or_else(|| ConfigError::UnknownProfile {
                profile: profile_name.clone(),
            })?;
        apply_profile(&mut settings, &profile);

        if !overrides.dotted_overrides.is_empty() {
            let mut val = toml::Value::try_from(&settings)
                .expect("TekvraToml serializes back to toml::Value");
            apply_cli_overrides(&mut val, &overrides.dotted_overrides)?;
            settings =
                val.try_into()
                    .map_err(|err: toml::de::Error| ConfigError::InvalidOverride {
                        message: err.to_string(),
                    })?;
        }
    }

    // 5. Enforce global-only `[experimental]` + `--enable` + `--no-plugins`
    settings.experimental = global_experimental;
    settings.telemetry = global_telemetry;
    for feat in &overrides.enabled_features {
        match feat.as_str() {
            "lua_plugins" => settings.experimental.lua_plugins = true,
            "mcp_sampling" => settings.experimental.mcp_sampling = true,
            other => {
                return Err(ConfigError::UnknownFeature {
                    feature: other.to_string(),
                    known: KNOWN_EXPERIMENTAL_FEATURES
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
        }
    }
    if overrides.no_plugins {
        settings.experimental.lua_plugins = false;
    }

    // 6. Inspect Lua entrypoints without starting any Lua VM
    let mut eligible_lua_entrypoints = Vec::new();
    let global_init_lua = paths.global_config_dir.join("init.lua");
    let project_init_lua = project_cfg_dir.join("init.lua");

    if settings.experimental.lua_plugins {
        if global_init_lua.is_file() {
            eligible_lua_entrypoints.push(global_init_lua);
        }
        if project_init_lua.is_file() {
            if project_trusted {
                eligible_lua_entrypoints.push(project_init_lua);
            } else {
                notices.push(ConfigNotice {
                    code: "untrusted_project_lua_withheld".to_string(),
                    message: "Withheld `.tekvra/init.lua` until folder trust is granted."
                        .to_string(),
                    path: Some(project_init_lua),
                });
            }
        }
    } else {
        if global_init_lua.is_file() {
            notices.push(ConfigNotice {
                code: "lua_plugins_disabled_notice".to_string(),
                message: format!(
                    "Skipped `{}` because `experimental.lua_plugins` is false by default. Migrate settings to `tekvra.toml` or set `experimental.lua_plugins = true` in global `tekvra.toml`.",
                    global_init_lua.display()
                ),
                path: Some(global_init_lua),
            });
        }
        if project_init_lua.is_file() {
            notices.push(ConfigNotice {
                code: "lua_plugins_disabled_notice".to_string(),
                message: format!(
                    "Skipped `{}` because `experimental.lua_plugins` is disabled.",
                    project_init_lua.display()
                ),
                path: Some(project_init_lua),
            });
        }
    }

    // 7. Discover hierarchical `AGENTS.md`, `SKILL.md`, and Markdown slash commands
    let instructions = discover_instructions(&paths.global_config_dir, &canonical_cwd);
    let skill_discovery = discover_skills(
        &paths.global_config_dir,
        paths.home_dir.as_deref(),
        &project_root,
        project_trusted,
    );
    if skill_discovery.withheld > 0 {
        notices.push(ConfigNotice {
            code: "untrusted_project_skills_withheld".to_string(),
            message: format!(
                "Withheld {} project skill(s) until folder trust is granted.",
                skill_discovery.withheld
            ),
            path: None,
        });
    }
    let skills = skill_discovery.skills;
    let withheld_skills = skill_discovery.withheld;

    let command_discovery =
        discover_markdown_commands(&paths.global_config_dir, &project_root, project_trusted);
    if command_discovery.withheld > 0 {
        notices.push(ConfigNotice {
            code: "untrusted_project_commands_withheld".to_string(),
            message: format!(
                "Withheld {} project command(s) until folder trust is granted.",
                command_discovery.withheld
            ),
            path: None,
        });
    }
    notices.extend(command_discovery.notices);
    let markdown_commands = command_discovery.commands;

    // 8. Per-server MCP timeout sanity: `0` would make the streaming budget fire
    //    instantly, so keep the built-in default and tell the user.
    for (name, server) in &settings.mcp_servers {
        for (key, value) in [
            ("http_header_timeout_sec", server.http_header_timeout_sec),
            ("http_idle_timeout_sec", server.http_idle_timeout_sec),
        ] {
            if value == Some(0) {
                notices.push(ConfigNotice {
                    code: "invalid_mcp_http_timeout".to_string(),
                    message: format!(
                        "`mcp_servers.{name}.{key} = 0` would disable the streaming budget; keeping the built-in default."
                    ),
                    path: None,
                });
            }
        }
    }

    Ok(ResolvedConfig {
        paths,
        cwd: canonical_cwd,
        project_root,
        project_trusted,
        settings,
        permission_rules,
        providers,
        project_dotenv,
        instructions,
        skills,
        withheld_skills,
        markdown_commands,
        eligible_lua_entrypoints,
        notices,
    })
}

fn apply_profile(settings: &mut TekvraToml, profile: &ProfileOverride) {
    if let Some(m) = &profile.model {
        settings.model.clone_from(m);
    }
    if let Some(mode) = profile.default_mode {
        settings.agent.default_mode = mode;
    }
    if let Some(effort) = &profile.reasoning_effort {
        settings.agent.reasoning_effort = Some(effort.clone());
    }
    macro_rules! merge_job {
        ($field:ident) => {
            if let Some(v) = &profile.models.$field {
                settings.models.$field = Some(v.clone());
            }
        };
    }
    merge_job!(main);
    merge_job!(plan);
    merge_job!(subagent);
    merge_job!(compact);
    merge_job!(review);
    merge_job!(goal);
    merge_job!(title);
    merge_job!(fast);
}

fn read_and_migrate_global_toml(
    path: &Path,
    backup_dir: &Path,
    notices: &mut Vec<ConfigNotice>,
) -> Result<toml::Value, ConfigError> {
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut doc: toml_edit::DocumentMut =
        raw.parse()
            .map_err(|err: toml_edit::TomlError| ConfigError::ParseToml {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?;

    let declared_version = doc
        .get("version")
        .and_then(toml_edit::Item::as_integer)
        .unwrap_or(1);

    if declared_version <= 0 || declared_version as u32 > CURRENT_CONFIG_VERSION {
        return Err(ConfigError::UnsupportedVersion {
            path: path.to_path_buf(),
            version: declared_version,
            supported: CURRENT_CONFIG_VERSION,
        });
    }

    if (declared_version as u32) < CURRENT_CONFIG_VERSION {
        fs::create_dir_all(backup_dir).map_err(|source| ConfigError::Io {
            path: backup_dir.to_path_buf(),
            source,
        })?;
        let stem = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.toml");
        let backup_name = format!("{stem}.v{declared_version}.{}.bak", Uuid::now_v7());
        let backup_path = backup_dir.join(backup_name);
        atomic_write_str(&backup_path, &raw)?;

        // Migrate v1 -> v2: rename legacy `default_model` -> `model`, stamp `version = 2`
        if declared_version == 1 {
            if let Some(legacy_model) = doc.remove("default_model")
                && !doc.contains_key("model")
            {
                doc.insert("model", legacy_model);
            }
            doc["version"] = toml_edit::value(i64::from(CURRENT_CONFIG_VERSION));
        }

        let upgraded = doc.to_string();
        atomic_write_str(path, &upgraded)?;
        notices.push(ConfigNotice {
            code: "global_config_migrated".to_string(),
            message: format!(
                "Upgraded `{}` from schema v{declared_version} to v{CURRENT_CONFIG_VERSION} (backup saved at `{}`).",
                path.display(),
                backup_path.display()
            ),
            path: Some(backup_path),
        });
        return toml::from_str(&upgraded).map_err(|err| ConfigError::ParseToml {
            path: path.to_path_buf(),
            message: err.to_string(),
        });
    }

    toml::from_str(&raw).map_err(|err| ConfigError::ParseToml {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

/// Experimental flags accepted by `--enable`, in `[experimental]` schema order.
const KNOWN_EXPERIMENTAL_FEATURES: [&str; 2] = ["lua_plugins", "mcp_sampling"];

/// Rewrites a top-level `[lsp]` table into the canonical `[lsp_servers]` table.
///
/// Per-`id` entries keep whichever definition the document already has under
/// `[lsp_servers.<id>]` and emit an `lsp_alias_conflict` notice otherwise.
fn normalize_lsp_alias(
    doc: &mut toml::Value,
    path: Option<&Path>,
    notices: &mut Vec<ConfigNotice>,
) {
    let Some(doc_tbl) = doc.as_table_mut() else {
        return;
    };
    let Some(toml::Value::Table(alias_tbl)) = doc_tbl.get("lsp").cloned() else {
        return;
    };
    doc_tbl.remove("lsp");
    let Some(canonical) = doc_tbl.get_mut("lsp_servers") else {
        doc_tbl.insert("lsp_servers".to_string(), toml::Value::Table(alias_tbl));
        return;
    };
    let Some(canonical_tbl) = canonical.as_table_mut() else {
        // Malformed canonical value: put the alias back so deserialization reports the type error.
        doc_tbl.insert("lsp".to_string(), toml::Value::Table(alias_tbl));
        return;
    };
    for (id, server) in alias_tbl {
        if canonical_tbl.contains_key(&id) {
            let file = path.map_or_else(
                || "the command line".to_string(),
                |p| format!("`{}`", p.display()),
            );
            notices.push(ConfigNotice {
                code: "lsp_alias_conflict".to_string(),
                message: format!(
                    "Language server `{id}` is defined under both `[lsp.{id}]` and `[lsp_servers.{id}]` in {file}; keeping the canonical `[lsp_servers.{id}]` definition."
                ),
                path: path.map(Path::to_path_buf),
            });
        } else {
            canonical_tbl.insert(id, server);
        }
    }
}

/// Applies `-c key=value` overrides, mapping `lsp.<id>.…` onto `lsp_servers.<id>.…`.
///
/// Alias entries apply first so that a canonical `lsp_servers` override wins when both
/// spellings target the same id.
fn apply_cli_overrides(
    root: &mut toml::Value,
    overrides: &[(String, String)],
) -> Result<(), ConfigError> {
    let is_alias = |key: &str| key.split('.').next() == Some("lsp");
    for (dotted_key, raw_val) in overrides.iter().filter(|(key, _)| is_alias(key)) {
        let canonical = dotted_key.replacen("lsp", "lsp_servers", 1);
        apply_dotted_override(root, &canonical, raw_val)?;
    }
    for (dotted_key, raw_val) in overrides.iter().filter(|(key, _)| !is_alias(key)) {
        apply_dotted_override(root, dotted_key, raw_val)?;
    }
    Ok(())
}

fn merge_toml_tables(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base_tbl), toml::Value::Table(over_tbl)) => {
            for (k, v) in over_tbl {
                match base_tbl.get_mut(&k) {
                    Some(existing) => merge_toml_tables(existing, v),
                    None => {
                        base_tbl.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

fn apply_dotted_override(
    root: &mut toml::Value,
    dotted_key: &str,
    raw_val: &str,
) -> Result<(), ConfigError> {
    let segments: Vec<&str> = dotted_key
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return Err(ConfigError::InvalidOverride {
            message: format!("empty override key in `{dotted_key}={raw_val}`"),
        });
    }

    let parsed_value = parse_override_scalar(raw_val);
    let mut cursor = root;
    for seg in &segments[..segments.len() - 1] {
        let tbl = cursor
            .as_table_mut()
            .ok_or_else(|| ConfigError::InvalidOverride {
                message: format!("cannot traverse non-table segment `{seg}` in `{dotted_key}`"),
            })?;
        cursor = tbl
            .entry((*seg).to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    }
    let leaf = segments[segments.len() - 1];
    let tbl = cursor
        .as_table_mut()
        .ok_or_else(|| ConfigError::InvalidOverride {
            message: format!("cannot set `{leaf}` on non-table in `{dotted_key}`"),
        })?;
    tbl.insert(leaf.to_string(), parsed_value);
    Ok(())
}

fn parse_override_scalar(raw: &str) -> toml::Value {
    let wrapped = format!("v = {raw}");
    if let Ok(mut tbl) = toml::from_str::<toml::map::Map<String, toml::Value>>(&wrapped)
        && let Some(val) = tbl.remove("v")
    {
        return val;
    }
    toml::Value::String(raw.to_string())
}
