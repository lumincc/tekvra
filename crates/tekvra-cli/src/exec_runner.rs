//! Headless non-interactive `tekvra exec` / `--print` runner supporting plain text, JSONL events,
//! `stream-json` bidirectional framing, and `--output-schema <PATH>` JSON Schema validation.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tekvra_core::SessionHandle;
use tekvra_protocol::{
    ApprovalResolution, GrantLifetime, InputDeliveryMode, InputImage, PermissionMode,
    SessionCommand, SessionEvent,
};

/// Options for headless `tekvra exec` / `--print`.
#[derive(Debug, Clone)]
pub struct ExecRunOptions {
    /// Optional prompt string from CLI arguments (reads stdin if `None`).
    pub prompt: Option<String>,
    /// Emit newline-delimited JSONL `SessionEvent` frames (`--json`).
    pub json_events: bool,
    /// Optional path to a JSON Schema file (`--output-schema <PATH>`) that the final output must satisfy.
    pub output_schema: Option<PathBuf>,
    /// Optional path to write the final assistant message (`-o` / `--output-last-message <PATH>`).
    pub output_file: Option<PathBuf>,
    /// Input stream format (`"text"` or `"stream-json"`).
    pub input_format: String,
    /// Output stream format (`"text"`, `"json"`, or `"stream-json"`).
    pub output_format: String,
    /// Active permission mode.
    pub mode: PermissionMode,
    /// Pre-validated `-i/--image` attachments sent with the first turn.
    pub images: Vec<InputImage>,
}

/// Exit code distinction for CLI callers (`2` = schema validation failure).
#[derive(Debug)]
pub struct SchemaValidationFailed(pub String);

impl std::fmt::Display for SchemaValidationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "output failed JSON Schema validation: {}", self.0)
    }
}

impl std::error::Error for SchemaValidationFailed {}

/// Why a headless run stopped, as reported in the trailing `{"type":"result"}` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Completed,
    Interrupted,
    MaxTurns,
    SchemaViolation,
    Error,
}

impl StopReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::MaxTurns => "max_turns",
            Self::SchemaViolation => "schema_violation",
            Self::Error => "error",
        }
    }
}

/// Maps a [`SessionEvent::TurnCompleted`] status to the run outcome it implies.
///
/// `completed` keeps the run going; every other status ends it. `max_turns` is the cap added
/// by `--max-turns`; an unknown status is treated as an error rather than a success.
fn classify_turn_status(status: &str, turn_error: Option<String>) -> Option<(StopReason, String)> {
    match status {
        "completed" => None,
        "interrupted" => Some((
            StopReason::Interrupted,
            turn_error.unwrap_or_else(|| "turn interrupted".to_string()),
        )),
        "max_turns" => Some((
            StopReason::MaxTurns,
            turn_error.unwrap_or_else(|| "turn stopped at the --max-turns cap".to_string()),
        )),
        "failed" => Some((
            StopReason::Error,
            format!(
                "turn failed: {}",
                turn_error.unwrap_or_else(|| "unknown error".to_string())
            ),
        )),
        other => Some((
            StopReason::Error,
            turn_error.unwrap_or_else(|| format!("turn ended with status `{other}`")),
        )),
    }
}

/// Runs headless execution on `handle` according to `opts`, writing to stdout.
///
/// # Errors
/// [`SchemaValidationFailed`] for a `--output-schema` violation (exit `2`); any other error
/// (refusal, interruption, cap, failure) for exit `1`. The trailing result record is written
/// before the error is returned in JSON-emitting modes.
pub async fn run_headless_exec(handle: SessionHandle, opts: ExecRunOptions) -> Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    run_headless_exec_to(handle, opts, &mut out).await
}

/// [`run_headless_exec`] with an explicit sink (used by integration tests).
///
/// # Errors
/// See [`run_headless_exec`].
pub async fn run_headless_exec_to<W: Write>(
    handle: SessionHandle,
    opts: ExecRunOptions,
    out: &mut W,
) -> Result<()> {
    let started = Instant::now();
    let schema_bundle = if let Some(schema_path) = &opts.output_schema {
        let raw_schema = std::fs::read_to_string(schema_path).with_context(|| {
            format!("failed reading --output-schema `{}`", schema_path.display())
        })?;
        let schema_json: Value = serde_json::from_str(&raw_schema)
            .with_context(|| format!("invalid JSON in `{}`", schema_path.display()))?;
        let validator = jsonschema::validator_for(&schema_json).map_err(|e| {
            anyhow::anyhow!("invalid JSON Schema in `{}`: {e}", schema_path.display())
        })?;
        Some((raw_schema, validator))
    } else {
        None
    };

    let prompts = collect_input_prompts(opts.prompt.as_deref(), &opts.input_format)?;
    if prompts.is_empty() {
        bail!("no prompt provided to `tekvra exec`");
    }

    let emit_jsonl = opts.json_events
        || opts.output_format.eq_ignore_ascii_case("json")
        || opts.output_format.eq_ignore_ascii_case("stream-json");

    let mut final_assistant_text = String::new();
    let mut stop_reason = StopReason::Completed;
    let mut error: Option<String> = None;
    let mut num_turns: u32 = 0;

    'prompts: for base_prompt in prompts {
        let effective_prompt = match &schema_bundle {
            Some((raw_schema, _)) => format!(
                "{base_prompt}\n\nIMPORTANT: Respond ONLY with raw valid JSON conforming strictly to this JSON Schema:\n{raw_schema}"
            ),
            None => base_prompt,
        };

        let mut rx = handle.subscribe();
        handle
            .send(SessionCommand::SubmitInput {
                prompt: effective_prompt,
                delivery: InputDeliveryMode::Next,
                images: opts.images.clone(),
            })
            .await?;

        let mut turn_text = String::new();
        let mut turn_completed = false;
        while let Ok(ev) = rx.recv().await {
            if emit_jsonl && let Ok(line) = serde_json::to_string(&ev) {
                writeln!(out, "{line}")?;
                out.flush()?;
            }

            match ev {
                SessionEvent::ItemDelta { channel, delta, .. } if channel == "text" => {
                    turn_text.push_str(&delta);
                }
                SessionEvent::ItemCompleted {
                    text,
                    tool_output: None,
                    ..
                } => {
                    if !text.is_empty() {
                        turn_text = text;
                    }
                }
                SessionEvent::UserInputRequested { item_id, .. } => {
                    // Headless exec has no interactive host: resolve immediately with
                    // no answers so the `question` turn completes instead of hanging.
                    let _ = handle
                        .send(SessionCommand::ResolveUserInput {
                            item_id,
                            answers: BTreeMap::new(),
                        })
                        .await;
                }
                SessionEvent::ApprovalRequested { prompt, .. } => {
                    let resolution = if matches!(
                        opts.mode,
                        PermissionMode::Auto | PermissionMode::Yolo
                    ) {
                        ApprovalResolution::Approve {
                            scope: None,
                            lifetime: GrantLifetime::Once,
                            confirmed_broad: false,
                        }
                    } else {
                        ApprovalResolution::Deny {
                            reason: Some(
                                "headless `tekvra exec` denied interactive approval prompt; pass `--mode auto` or configure allow rules"
                                    .to_string(),
                            ),
                        }
                    };
                    let _ = handle
                        .send(SessionCommand::ResolveApproval {
                            approval_id: prompt.approval_id,
                            resolution,
                        })
                        .await;
                }
                SessionEvent::TurnRefused { reason, .. } => {
                    // Spend cap and similar pre-turn refusals emit no `TurnCompleted`;
                    // stopping here is what keeps the runner from waiting forever.
                    stop_reason = StopReason::Error;
                    error = Some(reason);
                    break 'prompts;
                }
                SessionEvent::TurnCompleted {
                    status,
                    error: turn_error,
                    ..
                } => {
                    turn_completed = true;
                    num_turns = num_turns.saturating_add(1);
                    if let Some((reason, message)) = classify_turn_status(&status, turn_error) {
                        stop_reason = reason;
                        error = Some(message);
                    }
                    break;
                }
                _ => {}
            }
        }

        if !turn_completed {
            if stop_reason == StopReason::Completed {
                stop_reason = StopReason::Error;
                error = Some("turn ended without a completion event".to_string());
            }
            break;
        }
        final_assistant_text = turn_text;
        if stop_reason != StopReason::Completed {
            break;
        }
    }

    // `--output-schema` validation only applies to a completed turn; an earlier stop keeps
    // its own reason. A violation is reported after the result record is written.
    if stop_reason == StopReason::Completed {
        if let Some((_, validator)) = &schema_bundle {
            let candidate = strip_markdown_json_fence(final_assistant_text.trim());
            match serde_json::from_str::<Value>(candidate) {
                Ok(parsed) => {
                    if let Err(err) = validator.validate(&parsed) {
                        stop_reason = StopReason::SchemaViolation;
                        error = Some(format!("{err}"));
                    } else {
                        match serde_json::to_string_pretty(&parsed) {
                            Ok(pretty) => {
                                if let Err(err) =
                                    write_optional_output_file(opts.output_file.as_deref(), &pretty)
                                {
                                    stop_reason = StopReason::Error;
                                    error = Some(format!("{err:#}"));
                                } else {
                                    final_assistant_text = pretty;
                                }
                            }
                            Err(err) => {
                                stop_reason = StopReason::Error;
                                error = Some(format!("{err:#}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    stop_reason = StopReason::SchemaViolation;
                    error = Some(format!(
                        "assistant output is not valid JSON ({e}): {candidate}"
                    ));
                }
            }
        } else if let Err(err) =
            write_optional_output_file(opts.output_file.as_deref(), &final_assistant_text)
        {
            stop_reason = StopReason::Error;
            error = Some(format!("{err:#}"));
        }
    }

    if emit_jsonl {
        let usage = handle.state_snapshot().cumulative_usage;
        let record = json!({
            "type": "result",
            "text": final_assistant_text,
            "stop_reason": stop_reason.as_str(),
            "num_turns": num_turns,
            "duration_ms": started.elapsed().as_millis() as u64,
            "total_cost_usd": usage.cost_usd,
            "usage": {
                "input_tokens": usage.input_tokens,
                "cached_input_tokens": usage.cached_input_tokens,
                "output_tokens": usage.output_tokens,
                "reasoning_tokens": usage.reasoning_tokens,
                "cost_usd": usage.cost_usd,
            },
            "error": error,
        });
        writeln!(out, "{}", serde_json::to_string(&record)?)?;
        out.flush()?;
    } else if matches!(
        stop_reason,
        StopReason::Completed | StopReason::Interrupted | StopReason::MaxTurns
    ) {
        writeln!(out, "{final_assistant_text}")?;
    }

    match stop_reason {
        StopReason::Completed => Ok(()),
        StopReason::SchemaViolation => Err(SchemaValidationFailed(
            error.unwrap_or_else(|| "output failed JSON Schema validation".to_string()),
        )
        .into()),
        StopReason::Interrupted | StopReason::MaxTurns | StopReason::Error => Err(anyhow::anyhow!(
            "{}",
            error.unwrap_or_else(|| stop_reason.as_str().to_string())
        )),
    }
}

fn write_optional_output_file(path: Option<&std::path::Path>, content: &str) -> Result<()> {
    let Some(target) = path else {
        return Ok(());
    };
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed creating parent directory for `-o {}`",
                target.display()
            )
        })?;
    }
    std::fs::write(target, content)
        .with_context(|| format!("failed writing output file `{}`", target.display()))
}

fn collect_input_prompts(cli_prompt: Option<&str>, input_format: &str) -> Result<Vec<String>> {
    if let Some(p) = cli_prompt {
        return Ok(vec![p.to_string()]);
    }
    let stdin = io::stdin();
    if input_format.eq_ignore_ascii_case("stream-json") {
        let mut out = Vec::new();
        for line in stdin.lock().lines() {
            let l = line?;
            let trimmed = l.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .with_context(|| format!("invalid stream-json line: {trimmed}"))?;
            if let Some(txt) = val
                .get("prompt")
                .and_then(Value::as_str)
                .or_else(|| val.get("text").and_then(Value::as_str))
            {
                out.push(txt.to_string());
            }
        }
        Ok(out)
    } else {
        let mut buf = String::new();
        for line in stdin.lock().lines() {
            buf.push_str(&line?);
            buf.push('\n');
        }
        let trimmed = buf.trim().to_string();
        if trimmed.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![trimmed])
        }
    }
}

fn strip_markdown_json_fence(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("```json")
        && let Some(inner) = rest.strip_suffix("```")
    {
        return inner.trim();
    }
    if let Some(rest) = raw.strip_prefix("```")
        && let Some(inner) = rest.strip_suffix("```")
    {
        return inner.trim();
    }
    raw
}
