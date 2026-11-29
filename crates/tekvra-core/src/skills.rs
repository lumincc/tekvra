//! Pure skill helpers shared by the developer-instruction roster, the `/skill` user-turn
//! expansion, the native `skill { name }` tool, and the `/reload` roster refresh.
//!
//! Nothing here touches the frame: [`render_roster`] is cached-prefix content,
//! [`render_skill_instructions`] is the one block renderer both loading paths emit, and
//! [`loaded_skills_in_frame`] answers "what is already in context" from the live frame alone.

use std::collections::BTreeSet;

use tekvra_config::{SkillMetadata, load_skill_body};
use tekvra_providers::{MessagePart, MessageRole};

use crate::context::MAX_TEXT_FILE_BYTES;
use crate::frame::Frame;

/// Hard byte cap for a skill body injected by the `skill` tool (the `@file` attachment cap).
pub const MAX_SKILL_BODY_BYTES: usize = MAX_TEXT_FILE_BYTES;
/// Maximum number of roster names listed in an unknown-skill error.
pub const MAX_SKILL_ERROR_NAMES: usize = 50;
/// Maximum characters of a skill description that enter the roster line.
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 256;

/// Prefix of a rendered skill block (`/skill` and the `skill` tool share it).
pub const SKILL_BLOCK_PREFIX: &str = "<skill_instructions name=\"";
/// Prefix of the `skill` tool's "loaded" result line.
pub const SKILL_TOOL_RESULT_PREFIX: &str = "Loaded skill `";

/// Renders the `<available_skills>` catalog section, or `None` when no skills exist.
///
/// Name-sorted and deduped by name (first entry wins, matching discovery order), each
/// description limited to its first line and [`MAX_SKILL_DESCRIPTION_CHARS`] characters so the
/// cached developer prefix stays byte-stable and bounded.
#[must_use]
pub fn render_roster(skills: &[SkillMetadata]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut sorted: Vec<&SkillMetadata> = skills.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut out = String::from("<available_skills>\n");
    let mut wrote_any = false;
    for skill in sorted {
        if !seen.insert(skill.name.as_str()) {
            continue;
        }
        out.push_str("- ");
        out.push_str(&skill.name);
        out.push_str(": ");
        out.push_str(&roster_description(&skill.description));
        out.push('\n');
        wrote_any = true;
    }
    if !wrote_any {
        return None;
    }
    out.push_str("</available_skills>");
    Some(out)
}

/// First line of `description`, cut to [`MAX_SKILL_DESCRIPTION_CHARS`] characters.
fn roster_description(description: &str) -> String {
    description
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(MAX_SKILL_DESCRIPTION_CHARS)
        .collect()
}

/// Renders the exact `<skill_instructions name path>` block both loading paths inject.
///
/// Byte-identical to the long-standing `/skill` expansion: the trimmed body between the tags.
#[must_use]
pub fn render_skill_instructions(skill: &SkillMetadata, body: &str) -> String {
    format!(
        "<skill_instructions name=\"{}\" path=\"{}\">\n{}\n</skill_instructions>",
        skill.name,
        skill.path.display(),
        body.trim()
    )
}

/// Names of skills already present in the live frame, derived by one prefix-anchored pass.
///
/// Recognizes the `/skill` / `--skill` user block (`<skill_instructions name="…"` at the start of
/// a `User` text part) and the `skill` tool result header (``Loaded skill `…` `` at the start of
/// a `Tool` result part). Anchoring to part start means a body that merely mentions the tags
/// never registers, and compaction/revert drop the entries with the messages they belong to.
#[must_use]
pub fn loaded_skills_in_frame(frame: &Frame) -> BTreeSet<String> {
    let mut loaded = BTreeSet::new();
    for message in frame.messages() {
        for part in &message.parts {
            match (message.role, part) {
                (MessageRole::User, MessagePart::Text { text, .. }) => {
                    if let Some(rest) = text.strip_prefix(SKILL_BLOCK_PREFIX)
                        && let Some(end) = rest.find('"')
                    {
                        loaded.insert(rest[..end].to_string());
                    }
                }
                (MessageRole::Tool, MessagePart::ToolResult { output, .. }) => {
                    if let Some(rest) = output.strip_prefix(SKILL_TOOL_RESULT_PREFIX)
                        && let Some(end) = rest.find('`')
                    {
                        loaded.insert(rest[..end].to_string());
                    }
                }
                _ => {}
            }
        }
    }
    loaded
}

/// Resolves a model-issued `skill { name }` call against the active roster.
///
/// `name` is a catalog key compared byte-for-byte; it is never trimmed or joined to a path.
/// `Ok` carries the tool result text (the rendered block, or the "already loaded" notice);
/// `Err` carries the model-facing error text (unknown, oversized, unreadable).
pub fn resolve_skill_call(
    skills: &[SkillMetadata],
    name: &str,
    loaded: &BTreeSet<String>,
    withheld: usize,
) -> Result<String, String> {
    let Some(skill) = skills.iter().find(|s| s.name == name) else {
        return Err(unknown_skill_error(skills, name, withheld));
    };
    if loaded.contains(name) {
        return Ok(format!(
            "Skill `{name}` is already loaded; its instructions are already in this conversation. Do not load it again."
        ));
    }
    let body = load_skill_body(skill).map_err(|err| {
        format!("Skill `{name}` could not be read: {err}. Ask the user to run `/reload`.")
    })?;
    let trimmed = body.trim();
    let bytes = trimmed.len();
    if bytes > MAX_SKILL_BODY_BYTES {
        return Err(format!(
            "Skill `{name}` is {bytes} bytes; the `skill` tool injects at most {MAX_SKILL_BODY_BYTES} bytes. Ask the user to split SKILL.md."
        ));
    }
    Ok(format!(
        "{SKILL_TOOL_RESULT_PREFIX}{name}` ({bytes} bytes). Apply its instructions to the current task; do not load it again in this conversation.\n\n{}",
        render_skill_instructions(skill, trimmed)
    ))
}

/// Builds the bounded unknown-name error: up to [`MAX_SKILL_ERROR_NAMES`] sorted names, a
/// `… K more` tail, and the withheld-project-skills hint when the trust gate hid any.
fn unknown_skill_error(skills: &[SkillMetadata], name: &str, withheld: usize) -> String {
    let mut message = format!("Unknown skill `{name}`. ");
    if skills.is_empty() {
        message.push_str("No skills are available in this session.");
    } else {
        let mut names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let shown = names.len().min(MAX_SKILL_ERROR_NAMES);
        message.push_str("Available skills: ");
        message.push_str(&names[..shown].join(", "));
        if names.len() > shown {
            message.push_str(&format!(", … {} more", names.len() - shown));
        }
        message.push('.');
    }
    if withheld > 0 {
        message.push_str(&format!(
            " {withheld} project skill(s) are withheld until the folder is trusted (`/trust allow`, then `/reload`)."
        ));
    }
    message
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tekvra_providers::ProviderMessage;

    use super::*;

    fn msg(role: MessageRole, part: MessagePart) -> ProviderMessage {
        ProviderMessage {
            role,
            parts: vec![part],
        }
    }

    fn skill(name: &str, description: &str) -> SkillMetadata {
        SkillMetadata {
            name: name.to_string(),
            description: description.to_string(),
            path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
            scope: "global".to_string(),
        }
    }

    fn skill_on_disk(dir: &std::path::Path, name: &str, body: &str) -> SkillMetadata {
        let path = dir.join(name).join("SKILL.md");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write skill");
        SkillMetadata {
            name: name.to_string(),
            description: format!("{name} description"),
            path,
            scope: "global".to_string(),
        }
    }

    #[test]
    fn roster_sorts_dedupes_and_caps_descriptions() {
        let long = "d".repeat(300);
        let roster = render_roster(&[
            skill("zeta", "last"),
            skill("alpha", "first"),
            skill("beta", "second line\nignored second line"),
            skill("alpha", "duplicate wins first"),
            skill("long", &long),
        ])
        .expect("roster");
        assert_eq!(
            roster,
            format!(
                "<available_skills>\n- alpha: first\n- beta: second line\n- long: {}\n- zeta: last\n</available_skills>",
                "d".repeat(MAX_SKILL_DESCRIPTION_CHARS)
            )
        );
    }

    #[test]
    fn roster_is_none_when_empty() {
        assert_eq!(render_roster(&[]), None);
    }

    #[test]
    fn roster_matches_legacy_bytes_for_simple_descriptions() {
        let legacy = "<available_skills>\n- a: A\n- b: B\n</available_skills>".to_string();
        assert_eq!(
            render_roster(&[skill("b", "B"), skill("a", "A")]),
            Some(legacy)
        );
    }

    #[test]
    fn skill_block_renderer_matches_legacy_expansion() {
        let s = skill("review-api", "review");
        let expected = format!(
            "<skill_instructions name=\"review-api\" path=\"{}\">\nBODY\n</skill_instructions>",
            s.path.display()
        );
        assert_eq!(render_skill_instructions(&s, "\n  BODY  \n"), expected);
    }

    #[test]
    fn loaded_skills_are_detected_from_frame_anchors() {
        let mut frame = Frame::new("dev", Vec::new(), true);
        frame.push_message(msg(
            MessageRole::User,
            MessagePart::Text {
                text:
                    "<skill_instructions name=\"alpha\" path=\"/a\">\nbody\n</skill_instructions>"
                        .to_string(),
                cache_breakpoint: false,
            },
        ));
        frame.push_message(msg(
            MessageRole::Tool,
            MessagePart::ToolResult {
                call_id: "c1".to_string(),
                output: "Loaded skill `beta` (12 bytes). tail".to_string(),
                is_error: false,
            },
        ));
        // Bodies/assistant text that merely mention the tags must not register.
        frame.push_message(msg(
            MessageRole::User,
            MessagePart::Text {
                text: "Please see <skill_instructions name=\"gamma\"> in the docs".to_string(),
                cache_breakpoint: false,
            },
        ));
        frame.push_message(msg(
            MessageRole::Assistant,
            MessagePart::Text {
                text: "<skill_instructions name=\"delta\">".to_string(),
                cache_breakpoint: false,
            },
        ));
        let loaded = loaded_skills_in_frame(&frame);
        assert!(loaded.contains("alpha"), "user /skill block detected");
        assert!(loaded.contains("beta"), "tool result header detected");
        assert!(!loaded.contains("gamma"), "mid-text tag must not match");
        assert!(!loaded.contains("delta"), "assistant text must not match");
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn resolve_rejects_path_like_and_case_mismatched_names() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let s = skill_on_disk(tmp.path(), "review-api", "body");
        let skills = vec![s];
        for name in [
            "../../etc/passwd",
            "/etc/passwd",
            "REVIEW-API",
            "review-api/SKILL.md",
        ] {
            let err = resolve_skill_call(&skills, name, &BTreeSet::new(), 0)
                .expect_err("must be unknown");
            assert!(
                err.starts_with(&format!("Unknown skill `{name}`.")),
                "{err}"
            );
        }
    }

    #[test]
    fn resolve_unknown_lists_fifty_names_then_remainder_and_withheld_hint() {
        let skills: Vec<SkillMetadata> = (0..53).map(|i| skill(&format!("s{i:02}"), "d")).collect();
        let err = resolve_skill_call(&skills, "nope", &BTreeSet::new(), 2).expect_err("unknown");
        assert!(err.starts_with("Unknown skill `nope`. Available skills: s00"));
        assert!(err.ends_with(", … 3 more. 2 project skill(s) are withheld until the folder is trusted (`/trust allow`, then `/reload`)."), "{err}");
        assert!(!err.contains("s50"), "only the first 50 names are listed");
    }

    #[test]
    fn resolve_unknown_with_empty_roster() {
        let err = resolve_skill_call(&[], "nope", &BTreeSet::new(), 0).expect_err("unknown");
        assert_eq!(
            err,
            "Unknown skill `nope`. No skills are available in this session."
        );
    }

    #[test]
    fn resolve_reports_oversized_bodies_with_sizes() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let s = skill_on_disk(tmp.path(), "big", &"x".repeat(70_000));
        let err = resolve_skill_call(&[s], "big", &BTreeSet::new(), 0).expect_err("oversized");
        assert!(err.contains("70000"), "{err}");
        assert!(err.contains("65536"), "{err}");
    }

    #[test]
    fn resolve_reports_already_loaded_without_body() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let s = skill_on_disk(tmp.path(), "alpha", "SECRET_BODY");
        let loaded: BTreeSet<String> = ["alpha".to_string()].into();
        let text = resolve_skill_call(&[s], "alpha", &loaded, 0).expect("already loaded");
        assert!(text.starts_with("Skill `alpha` is already loaded;"));
        assert!(!text.contains("SECRET_BODY"));
    }

    #[test]
    fn resolve_reports_unreadable_skill_io_error() {
        let missing = SkillMetadata {
            name: "ghost".to_string(),
            description: "gone".to_string(),
            path: PathBuf::from("/definitely/not/here/SKILL.md"),
            scope: "global".to_string(),
        };
        let err =
            resolve_skill_call(&[missing], "ghost", &BTreeSet::new(), 0).expect_err("unreadable");
        assert!(err.starts_with("Skill `ghost` could not be read:"), "{err}");
        assert!(err.contains("Ask the user to run `/reload`."), "{err}");
    }

    #[test]
    fn resolve_loads_body_with_byte_count_and_block() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let s = skill_on_disk(tmp.path(), "alpha", "---\nname: alpha\n---\nBODY TEXT\n");
        let text = resolve_skill_call(std::slice::from_ref(&s), "alpha", &BTreeSet::new(), 0)
            .expect("loaded");
        assert!(
            text.starts_with(&format!(
                "Loaded skill `alpha` ({} bytes). Apply its instructions",
                "BODY TEXT".len()
            )),
            "{text}"
        );
        assert!(text.contains("BODY TEXT"));
        assert!(!text.contains("name: alpha"), "frontmatter stripped");
        assert!(text.contains(&render_skill_instructions(&s, "BODY TEXT")));
    }
}
