//! Hierarchical `AGENTS.md` / `AGENTS.override.md` instruction discovery, `SKILL.md` scanning,
//! and Markdown slash-command discovery.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ConfigError;
use crate::schema::ConfigNotice;
use crate::trust::canonicalize_or_clean;

/// Single discovered instruction file (`AGENTS.md` or `AGENTS.override.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionDoc {
    /// Canonical path to the instruction markdown file.
    pub path: PathBuf,
    /// Scope origin (`"global"` or `"project"`).
    pub scope: String,
    /// UTF-8 file contents.
    pub content: String,
}

/// Discovered `SKILL.md` package metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMetadata {
    /// Skill identifier from frontmatter `name` (or parent folder name).
    pub name: String,
    /// Skill trigger description from frontmatter `description`.
    pub description: String,
    /// Path to `SKILL.md`.
    pub path: PathBuf,
    /// Origin (`"global"` or `"project"`).
    pub scope: String,
}

/// Locates the enclosing Git repository root containing `.git` (directory or worktree file),
/// or returns `None` if `cwd` is not inside a Git repository.
#[must_use]
pub fn find_git_root(cwd: &Path) -> Option<PathBuf> {
    let mut cursor = Some(canonicalize_or_clean(cwd));
    while let Some(dir) = cursor {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        cursor = dir.parent().map(Path::to_path_buf);
    }
    None
}

/// Discovers `AGENTS.md` and `AGENTS.override.md` from `global_config_dir` first, then
/// in deterministic root-to-leaf order from the Git repository root down to `cwd`.
#[must_use]
pub fn discover_instructions(global_config_dir: &Path, cwd: &Path) -> Vec<InstructionDoc> {
    let mut docs = Vec::new();
    append_dir_instructions(global_config_dir, "global", &mut docs);

    let canonical_cwd = canonicalize_or_clean(cwd);
    let top = find_git_root(&canonical_cwd).unwrap_or_else(|| canonical_cwd.clone());

    let mut chain = Vec::new();
    let mut cur: Option<&Path> = Some(&canonical_cwd);
    while let Some(dir) = cur {
        chain.push(dir.to_path_buf());
        if dir == top {
            break;
        }
        cur = dir.parent();
    }
    chain.reverse();

    for dir in chain {
        append_dir_instructions(&dir, "project", &mut docs);
    }
    docs
}

fn append_dir_instructions(dir: &Path, scope: &str, out: &mut Vec<InstructionDoc>) {
    for filename in ["AGENTS.md", "AGENTS.override.md"] {
        let candidate = dir.join(filename);
        if candidate.is_file()
            && let Ok(raw) = fs::read_to_string(&candidate)
        {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                out.push(InstructionDoc {
                    path: candidate,
                    scope: scope.to_string(),
                    content: raw,
                });
            }
        }
    }
}

/// Renders merged `AGENTS.md` instructions in deterministic root-to-leaf order.
#[must_use]
pub fn merge_instructions_markdown(docs: &[InstructionDoc]) -> String {
    let mut sections = Vec::with_capacity(docs.len());
    for doc in docs {
        sections.push(format!(
            "<!-- source: {} ({}) -->\n{}",
            doc.path.display(),
            doc.scope,
            doc.content.trim()
        ));
    }
    sections.join("\n\n")
}

/// Result of `SKILL.md` discovery.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillDiscovery {
    /// Available skills, name-sorted (later roots override earlier ones).
    pub skills: Vec<SkillMetadata>,
    /// Number of project skill packages withheld because the project is untrusted.
    pub withheld: usize,
}

/// Discovers `SKILL.md` files from global (`<config>/skills`, `<home>/.agents/skills`,
/// `<home>/.claude/skills`) and project (`<project_root>/.agents/skills`, `<project_root>/.claude/skills`)
/// directories. Later entries with the same skill `name` override earlier ones cleanly.
///
/// When `project_trusted` is `false`, project roots are still scanned so their package count is
/// reported in [`SkillDiscovery::withheld`], but their entries never enter the name map; a global
/// skill shadowed by a withheld project skill therefore stays available.
#[must_use]
pub fn discover_skills(
    global_config_dir: &Path,
    home_dir: Option<&Path>,
    project_root: &Path,
    project_trusted: bool,
) -> SkillDiscovery {
    let mut by_name: BTreeMap<String, SkillMetadata> = BTreeMap::new();
    let mut withheld = 0usize;

    let mut roots: Vec<(PathBuf, &str)> = vec![(global_config_dir.join("skills"), "global")];
    if let Some(home) = home_dir {
        roots.push((home.join(".agents").join("skills"), "global"));
        roots.push((home.join(".claude").join("skills"), "global"));
    }
    roots.push((project_root.join(".agents").join("skills"), "project"));
    roots.push((project_root.join(".claude").join("skills"), "project"));

    for (skills_root, scope) in roots {
        if !skills_root.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&skills_root) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();

        for subdir in subdirs {
            let skill_md = subdir.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            if scope == "project" && !project_trusted {
                withheld += 1;
                continue;
            }
            let Ok(raw) = fs::read_to_string(&skill_md) else {
                continue;
            };
            let fallback_name = subdir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unnamed-skill")
                .to_string();
            let (name, description) = parse_skill_frontmatter(&raw, &fallback_name);
            by_name.insert(
                name.clone(),
                SkillMetadata {
                    name,
                    description,
                    path: skill_md,
                    scope: scope.to_string(),
                },
            );
        }
    }

    SkillDiscovery {
        skills: by_name.into_values().collect(),
        withheld,
    }
}

fn parse_skill_frontmatter(raw: &str, fallback_name: &str) -> (String, String) {
    let mut name = fallback_name.to_string();
    let mut description = String::new();

    if let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
        && let Some((yaml_block, _body)) = rest.split_once("\n---")
    {
        for line in yaml_block.lines() {
            let trimmed = line.trim();
            if let Some(v) = trimmed.strip_prefix("name:") {
                let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    name = cleaned.to_string();
                }
            } else if let Some(v) = trimmed.strip_prefix("description:") {
                let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    description = cleaned.to_string();
                }
            }
        }
    }
    (name, description)
}

/// Strips YAML frontmatter (`---\n...\n---`) from raw `SKILL.md` content, returning the body.
#[must_use]
pub fn strip_yaml_frontmatter(raw: &str) -> String {
    let rest = match raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    {
        Some(rest) => rest,
        None => return raw.to_string(),
    };
    match rest.split_once("\n---") {
        Some((_yaml, after)) => {
            // Skip the remainder of the closing `---` line.
            let body = after
                .split_once('\n')
                .map(|(_, body)| body)
                .unwrap_or(after);
            body.to_string()
        }
        None => raw.to_string(),
    }
}

/// Loads the full Markdown body of a discovered `SKILL.md`, stripping YAML frontmatter.
///
/// # Errors
/// Returns [`ConfigError`] when the skill file cannot be read.
pub fn load_skill_body(skill: &SkillMetadata) -> Result<String, ConfigError> {
    let raw = fs::read_to_string(&skill.path).map_err(|source| ConfigError::Io {
        path: skill.path.clone(),
        source,
    })?;
    Ok(strip_yaml_frontmatter(&raw))
}

/// Maximum accepted body size of a Markdown command file (64 KiB).
pub const MAX_MARKDOWN_COMMAND_BYTES: usize = 64 * 1024;

/// A discovered Markdown slash command backed by `<dir>/commands/<name>.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownCommand {
    /// Command name (file stem), restricted to `[a-z0-9_-]+`.
    pub name: String,
    /// Completion/`/help` description from optional frontmatter `description`.
    pub description: String,
    /// Optional frontmatter `argument-hint` shown next to `/<name>`.
    pub argument_hint: String,
    /// Markdown body with frontmatter removed; `$ARGUMENTS` is expanded at submit.
    pub body: String,
    /// Path to the discovered `.md` file.
    pub path: PathBuf,
    /// Origin (`"global"` or `"project"`).
    pub scope: String,
}

/// Result of Markdown command discovery.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MarkdownCommandDiscovery {
    /// Available commands, name-sorted (project commands override global ones).
    pub commands: Vec<MarkdownCommand>,
    /// Number of project command files withheld because the project is untrusted.
    pub withheld: usize,
    /// Non-fatal notices for skipped files (invalid names, oversized bodies).
    pub notices: Vec<ConfigNotice>,
}

/// Discovers `/<name>` Markdown commands from `<global_config_dir>/commands/*.md` (scope
/// `global`) and `<project_root>/.tekvra/commands/*.md` (scope `project`).
///
/// Only `<name>.md` stems matching `[a-z0-9_-]+` are accepted. Files larger than
/// [`MAX_MARKDOWN_COMMAND_BYTES`] are skipped. Optional frontmatter supplies `description` and
/// `argument-hint`; unknown keys are ignored and a missing block is allowed.
///
/// When `project_trusted` is `false`, project command files are never read: their count is
/// reported in [`MarkdownCommandDiscovery::withheld`] and no project command can shadow a global
/// command of the same name.
#[must_use]
pub fn discover_markdown_commands(
    global_config_dir: &Path,
    project_root: &Path,
    project_trusted: bool,
) -> MarkdownCommandDiscovery {
    let mut discovery = MarkdownCommandDiscovery::default();
    let mut by_name: BTreeMap<String, MarkdownCommand> = BTreeMap::new();

    scan_command_dir(
        &global_config_dir.join("commands"),
        "global",
        &mut by_name,
        &mut discovery.notices,
    );

    let project_commands = project_root.join(".tekvra").join("commands");
    if project_commands.is_dir() {
        if project_trusted {
            scan_command_dir(
                &project_commands,
                "project",
                &mut by_name,
                &mut discovery.notices,
            );
        } else {
            discovery.withheld = count_command_files(&project_commands);
        }
    }

    discovery.commands = by_name.into_values().collect();
    discovery
}

/// Returns whether a Markdown command file stem is an acceptable command name.
#[must_use]
pub fn is_valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn scan_command_dir(
    dir: &Path,
    scope: &str,
    by_name: &mut BTreeMap<String, MarkdownCommand>,
    notices: &mut Vec<ConfigNotice>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    files.sort();

    for path in files {
        let stem = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned);
        let Some(name) = stem else {
            notices.push(ConfigNotice {
                code: "invalid_markdown_command_name".to_string(),
                message: format!(
                    "Skipped `{}`: command file names must be valid UTF-8 matching `[a-z0-9_-]+`.",
                    path.display()
                ),
                path: Some(path),
            });
            continue;
        };
        if !is_valid_command_name(&name) {
            notices.push(ConfigNotice {
                code: "invalid_markdown_command_name".to_string(),
                message: format!(
                    "Skipped `{}`: command names must match `[a-z0-9_-]+`.",
                    path.display()
                ),
                path: Some(path),
            });
            continue;
        }
        if let Ok(meta) = fs::metadata(&path)
            && meta.len() > MAX_MARKDOWN_COMMAND_BYTES as u64
        {
            notices.push(ConfigNotice {
                code: "markdown_command_too_large".to_string(),
                message: format!(
                    "Skipped `{}`: command body exceeds the {MAX_MARKDOWN_COMMAND_BYTES} byte limit.",
                    path.display()
                ),
                path: Some(path),
            });
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let (description, argument_hint) = parse_command_frontmatter(&raw);
        by_name.insert(
            name.clone(),
            MarkdownCommand {
                name,
                description,
                argument_hint,
                body: strip_yaml_frontmatter(&raw).trim().to_string(),
                path,
                scope: scope.to_string(),
            },
        );
    }
}

fn count_command_files(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(is_valid_command_name)
        })
        .count()
}

fn parse_command_frontmatter(raw: &str) -> (String, String) {
    let mut description = String::new();
    let mut argument_hint = String::new();

    if let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
        && let Some((yaml_block, _body)) = rest.split_once("\n---")
    {
        for line in yaml_block.lines() {
            let trimmed = line.trim();
            if let Some(v) = trimmed.strip_prefix("description:") {
                let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    description = cleaned.to_string();
                }
            } else if let Some(v) = trimmed.strip_prefix("argument-hint:") {
                let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    argument_hint = cleaned.to_string();
                }
            }
        }
    }
    (description, argument_hint)
}
