//! Event-driven `SessionHandle` actor loop (`Next`, `Guide`, `Replace`), interactive approval
//! and question bridges, rollout + SQLite persistence, and atomic turn revert.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tekvra_config::{LspServerConfig, ResolvedConfig};
use tekvra_protocol::{
    ApprovalPrompt, ApprovalResolution, FileDiffEntry, InputDeliveryMode, InputImage,
    PermissionMode, QueueChange, QueueEdit, QueuedPrompt, RevertOutcomeReport, RevertScope,
    SessionCommand, SessionEvent, TodoItem, TodoStatus, TokenUsage, ToolOutput,
};
use tekvra_providers::{
    CompletionRequest, JobRole, MessagePart, MessageRole, ModelRouter, ProviderDriver,
    ProviderMessage, StreamDelta, StreamDeltaSink, ToolDefinition,
};
use tekvra_storage::{
    RolloutHeader, RolloutLog, RolloutRecord, SessionSummary, StateIndex, WorkspaceSnapshotStore,
};
use tekvra_tools::elicit_form::{apply_answers, plan_elicitation};
use tekvra_tools::{
    ApprovalCallback, LspManager, McpElicitationHook, McpGateway, McpProgressHook, McpSamplingHook,
    McpServerHooks, MontyCodeSandbox, NativeToolRegistry, PermissionEvaluator, PtyCompletionNotice,
    PtySessionManager, QuestionCallback, ReadStamps, SafeWebFetcher, ToolAction,
    ToolExecutionContext, ToolScope, WorkspacePathLocks, build_sanitized_shell_env,
    build_tool_definitions_for_model,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::CoreError;
use crate::context::{SkillInvocation, expand_prompt_attachments, expand_skill_invocation};
use crate::frame::{CompactionConfig, Frame, extract_assistant_text};
use crate::goal_and_review::{accumulate_usage, evaluate_goal};
use crate::hooks::{HookEvent, HookEventPayload, HookOutcome};
use crate::queue::MessageQueue;
use crate::skills::{loaded_skills_in_frame, render_roster, resolve_skill_call};
use crate::steering::{SteeringDetector, ToolFailureTracker};
use crate::subagents::{
    BackgroundSubagentNotice, SubagentManager, SubagentManagerDeps, SubagentSpawnRequest,
};

type QuestionAnswers = BTreeMap<String, Vec<String>>;
type PendingApprovalsMap = Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalResolution>>>>;
/// Queued user input: prompt text plus pre-validated image attachments.
type PendingUserInput = (String, Vec<InputImage>);
type PendingQuestionsMap = Arc<Mutex<HashMap<String, oneshot::Sender<QuestionAnswers>>>>;
/// Callers awaiting a reported revert outcome, keyed by the `reply_token` they registered.
type PendingRevertReplies =
    Arc<Mutex<HashMap<String, oneshot::Sender<Result<RevertOutcomeReport, String>>>>>;

/// Callers awaiting a session's graceful shutdown acknowledgement.
type PendingShutdownReplies = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

/// Clones the current queue snapshot.
fn queue_items(queue: &Arc<Mutex<MessageQueue>>) -> Vec<QueuedPrompt> {
    queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .snapshot()
}

/// Hands a revert result to the caller registered under `token`, if it is still waiting.
fn pending_revert_reply(
    replies: &PendingRevertReplies,
    token: &str,
    outcome: Result<RevertOutcomeReport, String>,
) {
    if let Some(tx) = replies
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(token)
    {
        let _ = tx.send(outcome);
    }
}

/// Persists the queue snapshot, reporting a storage failure as a non-fatal `ConfigWarning`.
fn persist_queue(
    state_index: &Arc<Mutex<StateIndex>>,
    event_tx: &broadcast::Sender<SessionEvent>,
    session_id: &str,
    items: &[QueuedPrompt],
) {
    let result = state_index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .save_session_queue(session_id, items);
    if let Err(err) = result {
        let _ = event_tx.send(SessionEvent::ConfigWarning {
            summary: format!("queue not persisted: {err}"),
            details: None,
        });
    }
}

/// Persists a freshly captured snapshot while holding the queue lock, so a concurrent earlier
/// snapshot can never overwrite a later mutation in storage. Returns the published snapshot.
fn persist_queue_snapshot(
    queue: &Arc<Mutex<MessageQueue>>,
    state_index: &Arc<Mutex<StateIndex>>,
    event_tx: &broadcast::Sender<SessionEvent>,
    session_id: &str,
) -> Vec<QueuedPrompt> {
    let guard = queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let items = guard.snapshot();
    persist_queue(state_index, event_tx, session_id, &items);
    items
}

/// Publishes the full ordered queue snapshot with the reason it changed.
fn emit_queue_updated(
    event_tx: &broadcast::Sender<SessionEvent>,
    session_id: &str,
    items: Vec<QueuedPrompt>,
    change: QueueChange,
) {
    let _ = event_tx.send(SessionEvent::QueueUpdated {
        thread_id: session_id.to_string(),
        items,
        change,
    });
}

/// Applies one [`SessionCommand::EditQueue`] mutation, then persists and publishes it.
///
/// An unknown id is refused with a `ConfigWarning` and changes nothing. `SendNow` while idle
/// removes the prompt, publishes `Sent`, and hands it to the runner; while running it clears
/// `held` and moves the prompt to the front. Releasing/clearing held while idle nudges the
/// runner with `DrainQueue` so the prompt does not wait for a boundary that never comes.
fn apply_queue_edit(
    queue: &Arc<Mutex<MessageQueue>>,
    state_index: &Arc<Mutex<StateIndex>>,
    event_tx: &broadcast::Sender<SessionEvent>,
    session_id: &str,
    work_tx: &mpsc::UnboundedSender<RunnerWork>,
    running: bool,
    edit: QueueEdit,
) {
    let (result, sent, drain_when_idle) = {
        let mut queue = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match edit {
            QueueEdit::Edit { id, text } => (queue.edit(&id, text), None, false),
            QueueEdit::Move { id, position } => (queue.move_to(&id, position), None, false),
            QueueEdit::Remove { id } => (queue.remove(&id), None, false),
            QueueEdit::SetHeld { id, held } => (queue.set_held(&id, held), None, !held),
            QueueEdit::ReleaseHeld => {
                queue.release_held();
                (Ok(()), None, true)
            }
            QueueEdit::SendNow { id } => {
                if running {
                    match queue.send_now(&id, false) {
                        Ok(_) => (Ok(()), None, true),
                        Err(err) => (Err(err), None, false),
                    }
                } else {
                    match queue.send_now(&id, true) {
                        Ok(item) => (Ok(()), item, false),
                        Err(err) => (Err(err), None, false),
                    }
                }
            }
        }
    };

    if let Err(err) = result {
        let _ = event_tx.send(SessionEvent::ConfigWarning {
            summary: format!("queue: {err}"),
            details: None,
        });
        return;
    }

    let items = persist_queue_snapshot(queue, state_index, event_tx, session_id);
    if let Some(item) = sent {
        emit_queue_updated(
            event_tx,
            session_id,
            items,
            QueueChange::Sent {
                text: item.text.clone(),
            },
        );
        let _ = work_tx.send(RunnerWork::UserTurn {
            prompt: item.text,
            images: Vec::new(),
        });
    } else {
        emit_queue_updated(event_tx, session_id, items, QueueChange::Changed);
        if drain_when_idle && !running {
            let _ = work_tx.send(RunnerWork::DrainQueue);
        }
    }
}

/// Banner tag an interactive host renders before an interrupted-turn continuation.
pub const RESUME_INTERRUPTED_BANNER_TAG: &str = "resume";
/// Visible banner text an interactive host renders before the continuation turn starts.
pub const RESUME_INTERRUPTED_BANNER_TEXT: &str = "previous turn was interrupted — continuing";
/// Steering note appended (inside `<system-reminder>`) for the continuation turn.
pub const RESUME_INTERRUPTED_NOTE: &str = "the previous turn was interrupted by the user; continue the task from where it stopped; do not repeat completed work";
/// `SteeringInjected.reason` / rollout note kind for the continuation turn.
pub const RESUME_INTERRUPTED_REASON: &str = "resume_interrupted";

/// Status of the newest [`RolloutRecord::TurnCompleted`] in `records`, if any.
fn last_turn_status(records: &[RolloutRecord]) -> Option<&str> {
    records.iter().rev().find_map(|record| match record {
        RolloutRecord::TurnCompleted { status, .. } => Some(status.as_str()),
        _ => None,
    })
}

/// Whether an interactive resume host should ask the session to continue an interrupted turn.
///
/// Requires `agent.resume_interrupted = true` and a rollout whose most recent
/// `TurnCompleted.status` is `"interrupted"`. `fork` is always refused: a fork exists to
/// diverge. Headless `exec` / `resume --prompt`, app-server, and ACP never call this, so
/// they never auto-continue either.
#[must_use]
pub fn interrupted_continuation_requested(
    config: &ResolvedConfig,
    records: &[RolloutRecord],
    fork: bool,
) -> bool {
    !fork
        && config.settings.agent.resume_interrupted
        && last_turn_status(records) == Some("interrupted")
}

/// Optional external plugin tool executor (`tekvra-lua` registers here ONLY when `experimental.lua_plugins = true`).
#[async_trait]
pub trait PluginToolExecutor: Send + Sync {
    /// Executes a plugin-registered tool by name.
    async fn execute_plugin_tool(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<ToolOutput, String>;

    /// Dispatches a lifecycle hook to all handlers registered for `event`
    /// (`tekvra.api.register_hook`), in registration order. The default outcome
    /// is empty so hosts without hook support stay no-ops.
    fn dispatch_hook(&self, event: HookEvent, payload: HookEventPayload) -> HookOutcome {
        let _ = (event, payload);
        HookOutcome::default()
    }
}

/// Snapshot of live session metadata inspectable synchronously by TUI and `app-server`.
#[derive(Debug, Clone)]
pub struct SessionRuntimeState {
    /// Session/thread identifier.
    pub session_id: String,
    /// Canonical workspace directory.
    pub cwd: PathBuf,
    /// Active `provider/model` spec.
    pub active_model: String,
    /// Active permission mode (`Plan`, `ReadOnly`, `Build`, `Auto`, `Yolo`).
    pub mode: PermissionMode,
    /// Active `/goal` condition, if set.
    pub goal: Option<String>,
    /// Current session plan Markdown.
    pub plan_markdown: String,
    /// Latest session todo list stored via `todo_write` (replace-all).
    pub todos: Vec<TodoItem>,
    /// Cumulative token/cache/cost usage.
    pub cumulative_usage: TokenUsage,
    /// Context window of the active model (tokens) for utilization telemetry.
    pub context_window: u64,
    /// Latest `Frame` prefix snapshot for testing and diagnostics.
    pub last_frame_snapshot: Option<crate::frame::FrameSnapshot>,
}

/// Bootstrap parameters for spawning or resuming a [`SessionHandle`].
pub struct SessionBootstrap {
    /// Explicit session id to create or resume (`None` generates `thr_<uuidv7>`).
    pub session_id: Option<String>,
    /// Optional parent session id when spawned as a fork or subagent.
    pub parent_session_id: Option<String>,
    /// Workspace root directory.
    pub workspace_root: PathBuf,
    /// State directory (`<state_dir>/rollouts`, `<state_dir>/state.db`, `<state_dir>/snapshots`).
    pub state_dir: PathBuf,
    /// Resolved declarative configuration.
    pub config: ResolvedConfig,
    /// Role-based model router.
    pub router: ModelRouter,
    /// Per-session permission-mode override, applied after the workspace's own project
    /// configuration resolves (`None` = keep the folder's `default_mode`).
    ///
    /// Hosts that map a request onto a mode (the app-server maps the request's sandbox and
    /// approval policy) pass `Some`; single-workspace hosts pass `None`.
    pub initial_mode: Option<PermissionMode>,
    /// Per-session model-spec override, applied after the project configuration resolves
    /// (`None` = keep the folder's model).
    pub model_override: Option<String>,
    /// Async LLM provider driver (`HttpProviderDriver` or deterministic mock).
    pub driver: Arc<dyn ProviderDriver>,
    /// Shared SQLite state index (`None` opens `<state_dir>/state.db` automatically).
    pub state_index: Option<Arc<Mutex<StateIndex>>>,
    /// Automatic context compaction settings.
    pub compaction: CompactionConfig,
    /// Optional connected MCP gateway.
    pub mcp_gateway: Option<Arc<dyn McpGateway>>,
    /// Optional opt-in Luau plugin tool executor.
    pub plugin_executor: Option<Arc<dyn PluginToolExecutor>>,
    /// Extra tool declarations contributed by opt-in Luau plugins.
    pub extra_plugin_tools: Vec<ToolDefinition>,
    /// Whether this session exposes the `task` subagent tool.
    pub allow_subagents: bool,
    /// Nesting depth of this session (`0` = top-level); children spawn at `depth + 1`.
    pub subagent_depth: u32,
    /// Maximum agent turns (one main-model request plus the tool calls it issues) per user
    /// turn (`--max-turns`); `None` leaves the loop unbounded. The request in flight always
    /// finishes and the cap is checked before the next request, which ends the turn with
    /// `TurnCompleted.status = "max_turns"`. Subagents receive the same value as their own
    /// per-turn budget.
    pub max_agent_turns: Option<u32>,
    /// Run-scoped tool allowlist/denylist (`--allowed-tools` / `--disallowed-tools`)
    /// enforced at dispatch before the permission ladder; inherited by subagents.
    pub tool_scope: ToolScope,
    /// Session-owned read stamps for stale-read protection, shared with subagent sessions.
    /// `None` starts an empty map; stamps are never persisted.
    pub read_stamps: Option<ReadStamps>,
}

/// Cloneable client handle to a running session actor (`tekvra-tui`, `tekvra-app-server`, `tekvra-acp`, `tekvra exec`).
#[derive(Clone)]
pub struct SessionHandle {
    session_id: String,
    cmd_tx: mpsc::Sender<SessionCommand>,
    event_tx: broadcast::Sender<SessionEvent>,
    shared_state: Arc<Mutex<SessionRuntimeState>>,
    queue: Arc<Mutex<MessageQueue>>,
    revert_replies: PendingRevertReplies,
    subagents: Option<SubagentManager>,
    pty_manager: PtySessionManager,
    /// Set while a turn runs, shared with the session actor.
    turn_running: Arc<AtomicBool>,
    /// Callers awaiting the session's graceful shutdown.
    shutdown_replies: PendingShutdownReplies,
}

impl SessionHandle {
    /// Stable session/thread identifier.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Sends a [`SessionCommand`] to the actor.
    ///
    /// # Errors
    /// Returns [`CoreError::SessionClosed`] if the actor has shut down.
    pub async fn send(&self, cmd: SessionCommand) -> Result<(), CoreError> {
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| CoreError::SessionClosed {
                session_id: self.session_id.clone(),
            })
    }

    /// Reverts the session to `target_id` and awaits the executed outcome.
    ///
    /// Unlike the fire-and-forget [`SessionCommand::RevertTo`] the interactive hosts send, this
    /// reports restored paths, the archived branch session, and the remaining record count to the
    /// caller. The actor applies the revert at the next turn boundary, exactly as the interactive
    /// path does.
    ///
    /// # Errors
    /// Returns [`CoreError::SessionClosed`] when the actor is gone, or the actor's revert error
    /// (an unmatched turn id or a storage failure) when the revert did not apply.
    pub async fn revert(
        &self,
        target_id: &str,
        scope: RevertScope,
    ) -> Result<RevertOutcomeReport, CoreError> {
        let reply_token = format!("rv_{}", Uuid::now_v7().simple());
        let (tx, rx) = oneshot::channel();
        {
            let mut replies = self
                .revert_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            replies.insert(reply_token.clone(), tx);
        }
        let command = SessionCommand::RevertToWithReport {
            target_id: target_id.to_string(),
            scope,
            reply_token: reply_token.clone(),
        };
        if let Err(err) = self.send(command).await {
            let mut replies = self
                .revert_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            replies.remove(&reply_token);
            return Err(err);
        }
        rx.await
            .map_err(|_| CoreError::SessionClosed {
                session_id: self.session_id.clone(),
            })?
            .map_err(|message| CoreError::Revert { message })
    }

    /// Subscribes to broadcast [`SessionEvent`] notifications.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    /// Reads a synchronous snapshot of [`SessionRuntimeState`].
    #[must_use]
    pub fn state_snapshot(&self) -> SessionRuntimeState {
        self.shared_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether a turn is actively running in this session.
    ///
    /// Hosts that keep several sessions loaded (the desktop client's session list) read it to
    /// show per-session live status; the actor sets the flag at `TurnStarted` and clears it
    /// when the turn finishes, is interrupted, or fails.
    #[must_use]
    pub fn is_turn_running(&self) -> bool {
        self.turn_running.load(Ordering::SeqCst)
    }

    /// Synchronous snapshot of the session's message queue ("Up next"), in order.
    ///
    /// Hosts call this at startup and after a session switch to seed their local mirror; the
    /// live actor publishes every later change as [`SessionEvent::QueueUpdated`].
    #[must_use]
    pub fn queue(&self) -> Vec<QueuedPrompt> {
        queue_items(&self.queue)
    }

    /// Accesses the session's [`SubagentManager`] (`task` subagents), if enabled.
    #[must_use]
    pub const fn subagents(&self) -> Option<&SubagentManager> {
        self.subagents.as_ref()
    }

    /// Accesses the session's interactive [`PtySessionManager`].
    #[must_use]
    pub const fn pty_manager(&self) -> &PtySessionManager {
        &self.pty_manager
    }

    /// Gracefully stops the session: a running turn is interrupted, the actor releases its
    /// rollout lease and stops, and the stored history stays resumable.
    ///
    /// Hosts that unload a session (the desktop client's session list) call this so the
    /// session's writer lease clears immediately; dropping every [`SessionHandle`] alone
    /// leaves clones inside host tasks, which would keep the session's actor alive.
    ///
    /// # Errors
    /// Returns [`CoreError::SessionClosed`] when the actor is already gone.
    pub async fn shutdown(&self) -> Result<(), CoreError> {
        let reply_token = format!("sd_{}", Uuid::now_v7().simple());
        let (tx, rx) = oneshot::channel();
        {
            let mut replies = self
                .shutdown_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            replies.insert(reply_token.clone(), tx);
        }
        let command = SessionCommand::Shutdown {
            reply_token: reply_token.clone(),
        };
        if let Err(err) = self.send(command).await {
            let mut replies = self
                .shutdown_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            replies.remove(&reply_token);
            return Err(err);
        }
        rx.await.map_err(|_| CoreError::SessionClosed {
            session_id: self.session_id.clone(),
        })?;
        Ok(())
    }
}

enum RunnerWork {
    /// Stop the session after the actor releases its resources; carries the shutdown ack.
    Shutdown {
        /// Correlation token for the reply channel registered on the handle.
        reply_token: String,
    },
    UserTurn {
        prompt: String,
        images: Vec<InputImage>,
    },
    /// One bounded continuation turn after an interrupt (interactive resume hosts only).
    ContinueInterrupted,
    /// Drain the first non-held queued prompt now (sent when an idle release/`SendNow` happens).
    DrainQueue,
    RevertTo {
        target_id: String,
        scope: RevertScope,
        /// Pending reply channel when a caller awaits the executed outcome.
        reply_token: Option<String>,
    },
    UndoLastTurn {
        scope: RevertScope,
    },
    Compact,
    RefreshSkills,
    SetGoal(Option<String>),
    SetMode(PermissionMode),
    SwitchModel(String),
}

struct InteractiveBridge {
    session_id: String,
    turn_id: Mutex<String>,
    event_tx: broadcast::Sender<SessionEvent>,
    pending_approvals: PendingApprovalsMap,
    pending_questions: PendingQuestionsMap,
}

#[async_trait]
impl ApprovalCallback for InteractiveBridge {
    async fn request_approval(&self, prompt: ApprovalPrompt) -> ApprovalResolution {
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(prompt.approval_id.clone(), tx);
        }
        let turn_id = self
            .turn_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let _ = self.event_tx.send(SessionEvent::ApprovalRequested {
            thread_id: self.session_id.clone(),
            turn_id,
            prompt,
        });
        rx.await.unwrap_or(ApprovalResolution::Deny {
            reason: Some("approval channel closed".to_string()),
        })
    }
}

#[async_trait]
impl QuestionCallback for InteractiveBridge {
    async fn ask_questions(&self, questions: Vec<String>) -> Vec<(String, String)> {
        let item_id = format!("q_{}", Uuid::now_v7().simple());
        let pairs: Vec<(String, String)> = questions
            .iter()
            .enumerate()
            .map(|(i, q)| (format!("q{i}"), q.clone()))
            .collect();
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending_questions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(item_id.clone(), tx);
        }
        let turn_id = self
            .turn_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let _ = self.event_tx.send(SessionEvent::UserInputRequested {
            thread_id: self.session_id.clone(),
            turn_id,
            item_id,
            questions: pairs.clone(),
        });
        let ans_map = rx.await.unwrap_or_default();
        pairs
            .into_iter()
            .map(|(qid, prompt)| {
                let ans = ans_map.get(&qid).map(|v| v.join(", ")).unwrap_or_default();
                (prompt, ans)
            })
            .collect()
    }
}

/// Hard byte cap on the accumulated text streamed for one user-initiated `!` shell command.
pub const USER_SHELL_OUTPUT_CAP_BYTES: usize = 64 * 1024;
/// Line emitted exactly once after a `!` command exceeds [`USER_SHELL_OUTPUT_CAP_BYTES`].
pub const USER_SHELL_TRUNCATED_LINE: &str = "[output truncated]";
/// How long the tail of a finished `!` command is drained for keep-alive grandchildren.
const USER_SHELL_DRAIN: Duration = Duration::from_millis(250);

/// Resolves the platform shell invocation used for `!` commands — the same one
/// `exec_command` uses (`/bin/bash -c`, or `sh -c`; PowerShell `-Command` on Windows).
fn user_shell_invocation(command_line: &str) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        let shell = if std::path::Path::new("/bin/bash").is_file() {
            "/bin/bash"
        } else {
            "sh"
        };
        (
            shell.to_string(),
            vec!["-c".to_string(), command_line.to_string()],
        )
    }
    #[cfg(windows)]
    {
        let program = std::env::var_os("PATH")
            .and_then(|path_var| {
                std::env::split_paths(&path_var)
                    .map(|dir| dir.join("pwsh.exe"))
                    .find(|candidate| candidate.is_file())
            })
            .map_or_else(
                || "powershell.exe".to_string(),
                |p| p.to_string_lossy().into_owned(),
            );
        (
            program,
            vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                command_line.to_string(),
            ],
        )
    }
}

/// Applies the [`USER_SHELL_OUTPUT_CAP_BYTES`] cap to one chunk, returning the text to emit.
///
/// The first chunk that would cross the cap yields its final valid-UTF-8 prefix plus the
/// single [`USER_SHELL_TRUNCATED_LINE`]; every later chunk is dropped while the child keeps
/// running.
fn cap_user_shell_chunk(emitted: &mut usize, truncated: &mut bool, chunk: &str) -> Option<String> {
    if *truncated || chunk.is_empty() {
        return None;
    }
    let remaining = USER_SHELL_OUTPUT_CAP_BYTES.saturating_sub(*emitted);
    if chunk.len() <= remaining {
        *emitted = emitted.saturating_add(chunk.len());
        return Some(chunk.to_string());
    }
    let mut end = remaining.min(chunk.len());
    while end > 0 && !chunk.is_char_boundary(end) {
        end -= 1;
    }
    *emitted = emitted.saturating_add(end);
    *truncated = true;
    let mut text = String::from(chunk.get(..end).unwrap_or_default());
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(USER_SHELL_TRUNCATED_LINE);
    text.push('\n');
    Some(text)
}

/// Streams one pipe of a `!` command into `tx` as lossy UTF-8 chunks.
fn spawn_user_shell_reader<R>(mut reader: R, tx: mpsc::UnboundedSender<String>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk =
                        String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
                    if tx.send(chunk).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// A running `!` shell command registered so [`SessionCommand::CancelShell`] can reach it.
struct RunningUserShell {
    shell_id: String,
    cancel: CancellationToken,
}

/// Session-scoped executor for user-initiated `!` shell commands.
///
/// A command is authorized through the `exec_command` ladder (the evaluator decomposes it with
/// the platform shell syntax, so `deny` always wins and `once_only` commands need a single
/// grant), then runs in its own task: the actor loop stays responsive and nothing is written to
/// the frame, rollout, or transcript.
#[derive(Clone)]
struct UserShellController {
    workspace_root: PathBuf,
    settings: tekvra_config::AgentSettings,
    permissions: Arc<Mutex<PermissionEvaluator>>,
    state_index: Arc<Mutex<StateIndex>>,
    approval: Arc<dyn ApprovalCallback>,
    event_tx: broadcast::Sender<SessionEvent>,
    is_turn_running: Arc<AtomicBool>,
    running: Arc<Mutex<Option<RunningUserShell>>>,
}

impl UserShellController {
    /// Handles [`SessionCommand::RunShell`]: announces the shell id, refuses mid-turn or when a
    /// previous `!` command is still running, else spawns the detached run.
    fn start(&self, command_line: String) {
        let shell_id = format!("sh_{}", Uuid::now_v7().simple());
        // Announce before any output so hosts can bind the transcript block to the id even when
        // the command is silent, refused, or exits immediately.
        let _ = self.event_tx.send(SessionEvent::ShellOutput {
            shell_id: shell_id.clone(),
            chunk: String::new(),
        });
        if self.is_turn_running.load(Ordering::SeqCst) {
            self.fail(&shell_id, "a turn is running — interrupt the turn first");
            return;
        }
        let cancel = CancellationToken::new();
        {
            let mut slot = self
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_some() {
                drop(slot);
                self.fail(&shell_id, "another `!` command is already running");
                return;
            }
            *slot = Some(RunningUserShell {
                shell_id: shell_id.clone(),
                cancel: cancel.clone(),
            });
        }
        let controller = self.clone();
        tokio::spawn(async move {
            let outcome = run_user_shell(&controller, &shell_id, &command_line, &cancel).await;
            controller.release(&shell_id);
            let _ = controller.event_tx.send(SessionEvent::ShellCompleted {
                shell_id,
                exit_code: outcome.exit_code,
                status: outcome.status,
            });
        });
    }

    /// Handles [`SessionCommand::CancelShell`]: kills the matching child, if still running.
    fn cancel(&self, shell_id: &str) {
        let slot = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(running) = slot.as_ref()
            && running.shell_id == shell_id
        {
            running.cancel.cancel();
        }
    }

    fn release(&self, shell_id: &str) {
        let mut slot = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|running| running.shell_id == shell_id)
        {
            *slot = None;
        }
    }

    /// Refuses a `!` command the ladder never authorized, closing its transcript block.
    fn fail(&self, shell_id: &str, reason: &str) {
        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
            summary: format!("shell: {reason}"),
            details: None,
        });
        let _ = self.event_tx.send(SessionEvent::ShellCompleted {
            shell_id: shell_id.to_string(),
            exit_code: None,
            status: "failed".to_string(),
        });
    }
}

struct UserShellOutcome {
    exit_code: Option<i32>,
    status: String,
}

/// Authorizes and runs one `!` command, streaming its merged stdout/stderr into `ShellOutput`.
async fn run_user_shell(
    controller: &UserShellController,
    shell_id: &str,
    command_line: &str,
    cancel: &CancellationToken,
) -> UserShellOutcome {
    let action = ToolAction::Shell {
        command: command_line.to_string(),
        cwd: controller.workspace_root.clone(),
    };
    let approval = Arc::clone(&controller.approval);
    if let Err(err) = tekvra_tools::run_permission_ladder(
        &controller.permissions,
        Some(&approval),
        Some(&controller.state_index),
        shell_id,
        &action,
    )
    .await
    {
        let _ = controller.event_tx.send(SessionEvent::ConfigWarning {
            summary: format!("shell: {err}"),
            details: None,
        });
        return UserShellOutcome {
            exit_code: None,
            status: "failed".to_string(),
        };
    }
    if cancel.is_cancelled() {
        return UserShellOutcome {
            exit_code: None,
            status: "cancelled".to_string(),
        };
    }

    let (program, args) = user_shell_invocation(command_line);
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(&controller.workspace_root)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in build_sanitized_shell_env(&controller.settings) {
        cmd.env(key, value);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = controller.event_tx.send(SessionEvent::ConfigWarning {
                summary: format!("shell: failed to start `{command_line}`: {err}"),
                details: None,
            });
            return UserShellOutcome {
                exit_code: None,
                status: "failed".to_string(),
            };
        }
    };

    let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        spawn_user_shell_reader(stdout, chunk_tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_user_shell_reader(stderr, chunk_tx.clone());
    }
    drop(chunk_tx);

    let mut emitted = 0usize;
    let mut truncated = false;
    let mut readers_open = 2usize;
    let mut outcome = UserShellOutcome {
        exit_code: None,
        status: "completed".to_string(),
    };
    let emit = |text: String| {
        let _ = controller.event_tx.send(SessionEvent::ShellOutput {
            shell_id: shell_id.to_string(),
            chunk: text,
        });
    };

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                outcome.status = "cancelled".to_string();
                return outcome;
            }
            chunk = chunk_rx.recv(), if readers_open > 0 => {
                match chunk {
                    Some(chunk) => {
                        if let Some(text) =
                            cap_user_shell_chunk(&mut emitted, &mut truncated, &chunk)
                        {
                            emit(text);
                        }
                    }
                    None => readers_open = 0,
                }
            }
            status = child.wait() => {
                match status {
                    Ok(status) => outcome.exit_code = status.code(),
                    Err(err) => {
                        let _ = controller.event_tx.send(SessionEvent::ConfigWarning {
                            summary: format!("shell: `{command_line}` wait failed: {err}"),
                            details: None,
                        });
                        outcome.status = "failed".to_string();
                    }
                }
                break;
            }
        }
    }

    // The child is gone; drain whatever the readers buffered, but never hang on a grandchild
    // that inherited a pipe.
    let drain = async {
        while let Some(chunk) = chunk_rx.recv().await {
            if let Some(text) = cap_user_shell_chunk(&mut emitted, &mut truncated, &chunk) {
                emit(text);
            }
        }
    };
    let _ = tokio::time::timeout(USER_SHELL_DRAIN, drain).await;
    outcome
}

/// Builds the session-scoped language-server manager from trusted `[lsp.<id>]` config.
/// Entries without a `command` are skipped; an empty set yields `None`.
fn build_lsp_manager(
    config: &ResolvedConfig,
    workspace_root: &std::path::Path,
) -> Option<Arc<LspManager>> {
    let configs: BTreeMap<String, LspServerConfig> = config
        .settings
        .lsp_servers
        .iter()
        .filter(|(_, c)| c.command.as_deref().is_some_and(|s| !s.trim().is_empty()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if configs.is_empty() {
        None
    } else {
        Some(Arc::new(LspManager::new(
            configs,
            workspace_root.to_path_buf(),
        )))
    }
}

/// Session-side server→client MCP hooks: model sampling through the `fast` role binding and
/// user elicitation through the interactive question bridge.
struct SessionMcpServerHooks {
    driver: Arc<dyn ProviderDriver>,
    router: ModelRouter,
    state_index: Arc<Mutex<StateIndex>>,
    session_id: String,
    questions: Arc<dyn QuestionCallback>,
    /// Source of the current turn id for progress events.
    bridge: Arc<InteractiveBridge>,
    /// Fan-out for `McpProgress` events.
    event_tx: broadcast::Sender<SessionEvent>,
}

#[async_trait]
impl McpSamplingHook for SessionMcpServerHooks {
    async fn sample(
        &self,
        server: &str,
        request_id: &Value,
        params: &Value,
    ) -> Result<Value, String> {
        // Approval gate: interactive prompt; a closed channel (headless) resolves to empty
        // answers which decline below — sampling never runs without an explicit yes.
        let prompt =
            format!("MCP server `{server}` requests model sampling (createMessage). Allow?");
        let answers = self.questions.ask_questions(vec![prompt]).await;
        let approved = answers
            .first()
            .map(|(_, a)| {
                let a = a.trim().to_ascii_lowercase();
                a == "y" || a == "yes" || a == "1" || a == "true"
            })
            .unwrap_or(false);
        if !approved {
            return Err("sampling request denied by user".to_string());
        }

        let (provider, caps) = self
            .router
            .route(JobRole::Fast)
            .map_err(|e| format!("sampling routing failed: {e}"))?;

        let mut messages: Vec<ProviderMessage> = Vec::new();
        if let Some(system) = params.get("systemPrompt").and_then(Value::as_str) {
            messages.push(ProviderMessage::developer_cached(system));
        }
        for msg in params
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let role = match msg.get("role").and_then(Value::as_str) {
                Some("assistant") => MessageRole::Assistant,
                _ => MessageRole::User,
            };
            let text = match msg.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            if text.is_empty() {
                continue;
            }
            messages.push(ProviderMessage {
                role,
                parts: vec![MessagePart::Text {
                    text,
                    cache_breakpoint: false,
                }],
            });
        }
        if messages.is_empty() {
            return Err("sampling request contained no usable messages".to_string());
        }

        let request = CompletionRequest {
            conversation_id: format!("{}-mcp-sampling", self.session_id),
            messages,
            tools: Vec::new(),
            reasoning_effort: None,
            output_schema: None,
        };
        let resp = self
            .driver
            .complete(provider, &caps, &request)
            .await
            .map_err(|e| format!("sampling completion failed: {e}"))?;

        let text = resp
            .assistant_message
            .parts
            .iter()
            .filter_map(|p| match p {
                MessagePart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Usage attribution under a synthetic turn id derived from the JSON-RPC id.
        let turn_id = format!("{}_mcp_sampling", request_id);
        let recorded_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default();
        let _ = self
            .state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_usage(
                &self.session_id,
                &turn_id,
                &caps.model_id,
                &resp.usage,
                recorded_at,
            );

        Ok(json!({
            "role": "assistant",
            "content": { "type": "text", "text": text },
            "model": caps.model_id,
        }))
    }
}

impl SessionMcpServerHooks {
    /// Reports a declined or unsupported elicitation to the user without interrupting the turn.
    fn warn_elicitation_declined(&self, server: &str, reason: &str) {
        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
            summary: format!("MCP `{server}` elicitation declined"),
            details: Some(reason.to_string()),
        });
    }
}

#[async_trait]
impl McpElicitationHook for SessionMcpServerHooks {
    async fn elicit(&self, server: &str, params: &Value) -> Result<Value, String> {
        let plan = match plan_elicitation(params) {
            Ok(plan) => plan,
            Err(reason) => {
                self.warn_elicitation_declined(server, &reason);
                return Err(reason);
            }
        };

        // One question per declared property, in server order.
        let questions: Vec<String> = plan.fields.iter().map(|f| f.question.clone()).collect();
        let answers = self.questions.ask_questions(questions).await;
        // Align by index; a missing or dismissed answer is an empty string, which
        // `apply_answers` resolves to the default, omission, or a decline.
        let answers: Vec<String> = (0..plan.fields.len())
            .map(|i| answers.get(i).map(|(_, a)| a.clone()).unwrap_or_default())
            .collect();

        match apply_answers(&plan, &answers) {
            Ok(content) => Ok(json!({ "action": "accept", "content": content })),
            Err(reason) => {
                self.warn_elicitation_declined(server, &reason);
                Err(reason)
            }
        }
    }

    async fn notify(&self, server: &str, notice: &str) {
        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
            summary: format!("MCP `{server}` requests URL elicitation (unsupported)"),
            details: Some(notice.to_string()),
        });
    }
}

impl McpProgressHook for SessionMcpServerHooks {
    fn on_progress(
        &self,
        server: &str,
        tool: &str,
        progress: f64,
        total: Option<f64>,
        message: Option<&str>,
    ) {
        let turn_id = self
            .bridge
            .turn_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // No running turn: late (coalesced) deliveries for a finished turn are dropped.
        if turn_id.is_empty() {
            return;
        }
        let _ = self.event_tx.send(SessionEvent::McpProgress {
            thread_id: self.session_id.clone(),
            turn_id,
            server: server.to_string(),
            tool: tool.to_string(),
            progress,
            total,
            message: message.map(str::to_string),
        });
    }
}

/// Spawns (or resumes, if `<state_dir>/rollouts/<session_id>.jsonl` already exists) a live
/// [`SessionHandle`] backed by a single-writer lease, `RolloutLog`, `StateIndex`, and `WorkspaceSnapshotStore`.
///
/// # Errors
/// Returns [`CoreError`] if session lease acquisition, storage opening, or initial model resolution fails.
pub fn spawn_session(bootstrap: SessionBootstrap) -> Result<SessionHandle, CoreError> {
    let canonical_ws = std::fs::canonicalize(&bootstrap.workspace_root)
        .unwrap_or_else(|_| bootstrap.workspace_root.clone());
    std::fs::create_dir_all(&bootstrap.state_dir).map_err(|source| {
        tekvra_storage::StorageError::Io {
            path: bootstrap.state_dir.clone(),
            source,
        }
    })?;

    // A session in another workspace takes that folder's project configuration: the
    // trust-gated `.tekvra/` rules, instructions, skills, and commands. Hosts bootstrap one
    // process-wide config, so this re-resolves the project scope for `workspace_root` while
    // the global paths and providers stay. A session whose workspace is the config's own
    // project root skips it, so CLI/TUI behavior is unchanged.
    let config = {
        let session_project_root =
            tekvra_config::find_git_root(&canonical_ws).unwrap_or_else(|| canonical_ws.clone());
        let mut config = bootstrap.config;
        if session_project_root != config.project_root {
            let resolved = tekvra_config::load_config(
                config.paths.clone(),
                &canonical_ws,
                &tekvra_config::CliConfigOverrides::default(),
            )
            .map_err(|e| CoreError::Config {
                message: e.to_string(),
            })?;
            config = config.with_project_scope_of(&resolved);
        }
        // Per-session overrides outrank the workspace's own defaults.
        if let Some(mode) = bootstrap.initial_mode {
            config.settings.agent.default_mode = mode;
        }
        if let Some(model) = &bootstrap.model_override {
            config.settings.model = model.clone();
        }
        config
    };

    let state_index = match bootstrap.state_index {
        Some(idx) => idx,
        None => Arc::new(Mutex::new(StateIndex::open(&bootstrap.state_dir)?)),
    };

    let session_id = bootstrap
        .session_id
        .unwrap_or_else(|| format!("thr_{}", Uuid::now_v7().simple()));
    let now_epoch = jiff::Timestamp::now().as_second();

    let mode = config.settings.agent.default_mode;
    let (_, initial_caps) = bootstrap.router.route_for_mode(mode)?;

    let existing_rollout = tekvra_storage::rollout_path(&bootstrap.state_dir, &session_id);
    let (mut rollout_log, mut rollout_records) = if existing_rollout.is_file() {
        RolloutLog::open_and_recover(&bootstrap.state_dir, &session_id)?
    } else {
        let hdr = RolloutHeader {
            format_version: 1,
            session_id: session_id.clone(),
            parent_session_id: bootstrap.parent_session_id.clone(),
            forked_from_turn_id: None,
            cwd: canonical_ws.clone(),
            model: initial_caps.spec.clone(),
            created_at_epoch_secs: now_epoch,
        };
        let log = RolloutLog::create(&bootstrap.state_dir, &hdr)?;
        (log, vec![RolloutRecord::Header(hdr)])
    };

    {
        let idx = state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.upsert_session(&SessionSummary {
            id: session_id.clone(),
            parent_id: bootstrap.parent_session_id.clone(),
            forked_from_turn_id: None,
            cwd: canonical_ws.clone(),
            project_id: config.project_root.to_string_lossy().into_owned(),
            model: initial_caps.spec.clone(),
            title: None,
            preview: String::new(),
            archived: false,
            created_at: now_epoch,
            updated_at: now_epoch,
        })?;
    }

    // Restored prompts are always held: the turn they waited behind no longer exists, so they
    // must not run without the user releasing or sending them.
    let restored_queue = {
        let idx = state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.load_session_queue(&session_id)?
    };
    let queue = Arc::new(Mutex::new(MessageQueue::restore(
        restored_queue
            .into_iter()
            .map(|mut item| {
                item.held = true;
                item
            })
            .collect(),
    )));

    let persisted_grants: Vec<_> = {
        let idx = state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.load_permission_grants(&canonical_ws)?
            .into_iter()
            .map(|g| g.scope)
            .collect()
    };
    // Windows has no HOME; fall back to USERPROFILE so the broad-grant
    // safety confirmation tied to the home directory still applies there.
    let home_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let evaluator = Arc::new(Mutex::new(PermissionEvaluator::new(
        mode,
        canonical_ws.clone(),
        home_dir,
        config.permission_rules.clone(),
        persisted_grants,
    )));

    let mut base_tools = build_tool_definitions_for_model(&initial_caps);
    if !bootstrap.allow_subagents {
        base_tools.retain(|t| t.name != "task");
    }
    base_tools.extend(bootstrap.extra_plugin_tools.clone());

    // Cross-session project memory: read once at spawn (stable cache prefix); the same
    // store backs the `memory_save` tool and `/memory`.
    let memory_store = tekvra_tools::MemoryStore::open(&config.paths.state_dir, &canonical_ws);
    let developer_instructions =
        build_developer_instructions(&config, &canonical_ws, &memory_store.load());
    // Plugin `session_start` hook: rollout notes only — no live subscribers exist
    // before the actor loop starts, so transcript events would be lost.
    if let Some(exec) = &bootstrap.plugin_executor {
        let outcome = exec.dispatch_hook(HookEvent::SessionStart, HookEventPayload::default());
        let push_note = |kind: &str,
                         text: &str,
                         rollout_log: &mut tekvra_storage::RolloutLog,
                         rollout_records: &mut Vec<RolloutRecord>| {
            let record = RolloutRecord::SteeringNote {
                turn_id: "session_start".to_string(),
                kind: kind.to_string(),
                text: text.to_string(),
            };
            if rollout_log.append(&record).is_ok() {
                rollout_records.push(record);
            }
        };
        for note in &outcome.notes {
            push_note("plugin", note, &mut rollout_log, &mut rollout_records);
        }
        for failure in &outcome.failures {
            push_note(
                "plugin_error",
                failure,
                &mut rollout_log,
                &mut rollout_records,
            );
        }
    }
    // Resume fidelity: replay persisted turn usage and the latest `plan` tool
    // output so `cumulative_usage` and `plan_markdown` survive a restart.
    let mut restored_usage = TokenUsage::default();
    let mut restored_plan = String::new();
    for record in &rollout_records {
        match record {
            RolloutRecord::TurnCompleted { usage, .. } => {
                accumulate_usage(&mut restored_usage, usage);
            }
            RolloutRecord::ToolCard {
                output: ToolOutput::Plan { markdown },
                ..
            } => restored_plan = markdown.clone(),
            _ => {}
        }
    }
    let restored_todos = latest_stored_todos(&rollout_records);
    let restored_messages: Vec<ProviderMessage> = rollout_records
        .iter()
        .filter_map(|r| match r {
            RolloutRecord::Message { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect();
    let frame = Frame::from_messages(
        0,
        developer_instructions.clone(),
        restored_messages,
        base_tools,
        initial_caps.uses_apply_patch,
    );

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(128);
    let (event_tx, _) = broadcast::channel::<SessionEvent>(512);
    let (work_tx, mut work_rx) = mpsc::unbounded_channel::<RunnerWork>();
    let (pty_done_tx, mut pty_done_rx) = mpsc::unbounded_channel::<PtyCompletionNotice>();
    let (subagent_done_tx, mut subagent_done_rx) =
        mpsc::unbounded_channel::<BackgroundSubagentNotice>();

    let pty_manager = PtySessionManager::new(Some(pty_done_tx));
    // One stamp map per session lineage: the actor and every subagent share this `Arc`.
    let read_stamps: ReadStamps = bootstrap.read_stamps.clone().unwrap_or_default();
    let subagents = bootstrap.allow_subagents.then(|| {
        SubagentManager::new(SubagentManagerDeps {
            parent_session_id: session_id.clone(),
            workspace_root: canonical_ws.clone(),
            state_dir: bootstrap.state_dir.clone(),
            config: config.clone(),
            router: bootstrap.router.clone(),
            driver: Arc::clone(&bootstrap.driver),
            state_index: Some(Arc::clone(&state_index)),
            parent_wakeup_tx: subagent_done_tx,
            depth: bootstrap.subagent_depth,
            max_agent_turns: bootstrap.max_agent_turns,
            tool_scope: bootstrap.tool_scope.clone(),
            read_stamps: Arc::clone(&read_stamps),
        })
    });

    let shared_state = Arc::new(Mutex::new(SessionRuntimeState {
        session_id: session_id.clone(),
        cwd: canonical_ws.clone(),
        active_model: initial_caps.spec.clone(),
        mode,
        goal: None,
        plan_markdown: restored_plan.clone(),
        todos: restored_todos.clone(),
        cumulative_usage: restored_usage,
        context_window: initial_caps.context_window,
        last_frame_snapshot: Some(frame.snapshot()),
    }));

    let is_turn_running = Arc::new(AtomicBool::new(false));
    let handle_turn_running = Arc::clone(&is_turn_running);
    let current_cancel: Arc<Mutex<CancellationToken>> =
        Arc::new(Mutex::new(CancellationToken::new()));
    let guide_inbox: Arc<Mutex<VecDeque<PendingUserInput>>> = Arc::new(Mutex::new(VecDeque::new()));
    let replace_slot: Arc<Mutex<Option<PendingUserInput>>> = Arc::new(Mutex::new(None));
    let pending_approvals: PendingApprovalsMap = Arc::new(Mutex::new(HashMap::new()));
    let pending_questions: PendingQuestionsMap = Arc::new(Mutex::new(HashMap::new()));
    let revert_replies: PendingRevertReplies = Arc::new(Mutex::new(HashMap::new()));
    let shutdown_replies: PendingShutdownReplies = Arc::new(Mutex::new(HashMap::new()));

    // User-initiated `!` shell commands: authorized through the `exec_command` ladder and run in
    // their own task, so nothing enters the frame, the rollout, or the transcript.
    let user_shell = UserShellController {
        workspace_root: canonical_ws.clone(),
        settings: config.settings.agent.clone(),
        permissions: Arc::clone(&evaluator),
        state_index: Arc::clone(&state_index),
        approval: Arc::new(InteractiveBridge {
            session_id: session_id.clone(),
            turn_id: Mutex::new(String::new()),
            event_tx: event_tx.clone(),
            pending_approvals: Arc::clone(&pending_approvals),
            pending_questions: Arc::clone(&pending_questions),
        }) as Arc<dyn ApprovalCallback>,
        event_tx: event_tx.clone(),
        is_turn_running: Arc::clone(&is_turn_running),
        running: Arc::new(Mutex::new(None)),
    };

    // Spawn lightweight Command Router Task so `Guide`, `Replace`, `InterruptTurn`,
    // `ResolveApproval`, and `ResolveUserInput` take effect IMMEDIATELY during an active turn!
    {
        let router_running = Arc::clone(&is_turn_running);
        let router_cancel = Arc::clone(&current_cancel);
        let router_guide = Arc::clone(&guide_inbox);
        let router_replace = Arc::clone(&replace_slot);
        let router_approvals = Arc::clone(&pending_approvals);
        let router_questions = Arc::clone(&pending_questions);
        let router_queue = Arc::clone(&queue);
        let router_shared_state = Arc::clone(&shared_state);
        let router_state_index = Arc::clone(&state_index);
        let router_event_tx = event_tx.clone();
        let router_session_id = session_id.clone();
        let router_user_shell = user_shell;
        let router_work_tx = work_tx;

        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SessionCommand::ResolveApproval {
                        approval_id,
                        resolution,
                    } => {
                        let tx_opt = router_approvals
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&approval_id);
                        if let Some(tx) = tx_opt {
                            let _ = tx.send(resolution);
                        }
                    }
                    SessionCommand::ResolveUserInput { item_id, answers } => {
                        let tx_opt = router_questions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&item_id);
                        if let Some(tx) = tx_opt {
                            let _ = tx.send(answers);
                        }
                    }
                    SessionCommand::InterruptTurn => {
                        router_cancel
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .cancel();
                    }
                    SessionCommand::Shutdown { reply_token } => {
                        // Cancel the running turn first, then hand the ack to the actor: it
                        // acknowledges after its resources (the rollout lease among them) are
                        // released, and this router stops so the actor's work channel closes.
                        router_cancel
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .cancel();
                        let _ = router_work_tx.send(RunnerWork::Shutdown { reply_token });
                        break;
                    }
                    SessionCommand::RunShell { command_line } => {
                        router_user_shell.start(command_line);
                    }
                    SessionCommand::CancelShell { shell_id } => {
                        router_user_shell.cancel(&shell_id);
                    }
                    SessionCommand::ContinueInterrupted => {
                        let _ = router_work_tx.send(RunnerWork::ContinueInterrupted);
                    }
                    SessionCommand::SubmitInput {
                        prompt,
                        delivery,
                        images,
                    } => {
                        if router_running.load(Ordering::SeqCst) {
                            match delivery {
                                InputDeliveryMode::Next => {
                                    if !images.is_empty() {
                                        let _ = router_event_tx.send(
                                            SessionEvent::ConfigWarning {
                                                summary: "queue: image attachments cannot be queued; submit them while no turn is running".to_string(),
                                                details: None,
                                            },
                                        );
                                    } else {
                                        let mode = router_shared_state
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .mode;
                                        let added = router_queue
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .add(prompt, mode);
                                        match added {
                                            Ok(_) => {
                                                let items = persist_queue_snapshot(
                                                    &router_queue,
                                                    &router_state_index,
                                                    &router_event_tx,
                                                    &router_session_id,
                                                );
                                                emit_queue_updated(
                                                    &router_event_tx,
                                                    &router_session_id,
                                                    items,
                                                    QueueChange::Changed,
                                                );
                                            }
                                            Err(err) => {
                                                let _ = router_event_tx.send(
                                                    SessionEvent::ConfigWarning {
                                                        summary: format!("queue: {err}"),
                                                        details: None,
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                                InputDeliveryMode::Guide => {
                                    router_guide
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .push_back((prompt, images));
                                }
                                InputDeliveryMode::Replace => {
                                    *router_replace
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        Some((prompt, images));
                                    router_cancel
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .cancel();
                                }
                            }
                        } else {
                            let _ = router_work_tx.send(RunnerWork::UserTurn { prompt, images });
                        }
                    }
                    SessionCommand::EditQueue { edit } => {
                        apply_queue_edit(
                            &router_queue,
                            &router_state_index,
                            &router_event_tx,
                            &router_session_id,
                            &router_work_tx,
                            router_running.load(Ordering::SeqCst),
                            edit,
                        );
                    }
                    SessionCommand::RevertTo { target_id, scope } => {
                        let _ = router_work_tx.send(RunnerWork::RevertTo {
                            target_id,
                            scope,
                            reply_token: None,
                        });
                    }
                    SessionCommand::RevertToWithReport {
                        target_id,
                        scope,
                        reply_token,
                    } => {
                        let _ = router_work_tx.send(RunnerWork::RevertTo {
                            target_id,
                            scope,
                            reply_token: Some(reply_token),
                        });
                    }
                    SessionCommand::UndoLastTurn { scope } => {
                        let _ = router_work_tx.send(RunnerWork::UndoLastTurn { scope });
                    }
                    SessionCommand::Compact => {
                        let _ = router_work_tx.send(RunnerWork::Compact);
                    }
                    SessionCommand::RefreshSkills => {
                        let _ = router_work_tx.send(RunnerWork::RefreshSkills);
                    }
                    SessionCommand::SetGoal { condition } => {
                        let _ = router_work_tx.send(RunnerWork::SetGoal(condition));
                    }
                    SessionCommand::SetMode { mode } => {
                        let _ = router_work_tx.send(RunnerWork::SetMode(mode));
                    }
                    SessionCommand::SwitchModel { model } => {
                        let _ = router_work_tx.send(RunnerWork::SwitchModel(model));
                    }
                }
            }
        });
    }

    // Spawn single-owner Turn Runner Task owning `Frame` and `RolloutLog`
    let runner_session_id = session_id.clone();
    let runner_event_tx = event_tx.clone();
    let runner_shared_state = Arc::clone(&shared_state);
    let runner_subagents = subagents.clone();
    let runner_pty = pty_manager.clone();
    let runner_read_stamps = Arc::clone(&read_stamps);
    let runner_queue = Arc::clone(&queue);
    let actor_revert_replies = Arc::clone(&revert_replies);
    let loop_shutdown_replies = Arc::clone(&shutdown_replies);
    let handle_shutdown_replies = Arc::clone(&shutdown_replies);

    tokio::spawn(async move {
        // Build once so every per-turn `ToolExecutionContext` reuses the same servers.
        let lsp_manager = build_lsp_manager(&config, &bootstrap.workspace_root);
        let spawn_skills = config.skills.clone();
        let withheld_skills = config.withheld_skills;

        let mut actor = SessionActor {
            session_id: runner_session_id.clone(),
            workspace_root: canonical_ws,
            developer_instructions,
            config,
            router: bootstrap.router,
            driver: bootstrap.driver,
            compaction: bootstrap.compaction,
            rollout_log,
            rollout_records,
            state_index,
            snapshots: WorkspaceSnapshotStore::new(&bootstrap.state_dir),
            permissions: evaluator,
            path_locks: WorkspacePathLocks::new(),
            pty_manager: runner_pty,
            mcp_gateway: bootstrap.mcp_gateway,
            plugin_executor: bootstrap.plugin_executor,
            extra_plugin_tools: bootstrap.extra_plugin_tools,
            allow_subagents: bootstrap.allow_subagents,
            subagent_depth: bootstrap.subagent_depth,
            max_agent_turns: bootstrap.max_agent_turns,
            tool_scope: bootstrap.tool_scope.clone(),
            subagents: runner_subagents,
            lsp_manager,
            memory_store: Some(Arc::new(memory_store)),
            spawn_skills,
            withheld_skills,
            frame,
            mode,
            active_goal: None,
            plan_markdown: Arc::new(Mutex::new(restored_plan)),
            todos: Arc::new(Mutex::new(restored_todos)),
            cumulative_usage: restored_usage,
            bridge: Arc::new(InteractiveBridge {
                session_id: runner_session_id,
                turn_id: Mutex::new(String::new()),
                event_tx: runner_event_tx.clone(),
                pending_approvals,
                pending_questions,
            }),
            revert_replies: actor_revert_replies,
            event_tx: runner_event_tx,
            shared_state: runner_shared_state,
            queue: runner_queue,
            is_turn_running: Arc::clone(&is_turn_running),
            current_cancel,
            trace_parent: Mutex::new(None),
            guide_inbox,
            replace_slot,
            title_done: false,
            resume_continuation_done: false,
            read_stamps: runner_read_stamps,
        };

        // Late-bind server→client MCP hooks (sampling/elicitation) onto the live gateway.
        // Gate: global `[experimental] mcp_sampling = true`; per-server opt-in was resolved
        // at connect time. Mock gateways keep the trait default (no-op).
        if let Some(gateway) = actor.mcp_gateway.as_deref() {
            let hooks_impl = Arc::new(SessionMcpServerHooks {
                driver: Arc::clone(&actor.driver),
                router: actor.router.clone(),
                state_index: Arc::clone(&actor.state_index),
                session_id: actor.session_id.clone(),
                questions: Arc::clone(&actor.bridge) as Arc<dyn QuestionCallback>,
                bridge: Arc::clone(&actor.bridge),
                event_tx: actor.event_tx.clone(),
            });
            let hooks = McpServerHooks {
                // Sampling additionally requires the global experimental flag.
                sampling: actor
                    .config
                    .settings
                    .experimental
                    .mcp_sampling
                    .then(|| Arc::clone(&hooks_impl) as Arc<dyn McpSamplingHook>),
                elicitation: Some(Arc::clone(&hooks_impl) as Arc<dyn McpElicitationHook>),
                progress: Some(Arc::clone(&hooks_impl) as Arc<dyn McpProgressHook>),
            };
            gateway.set_server_hooks(Arc::new(hooks));
        }

        // Set when a graceful shutdown request arrives; the loop breaks and the ack fires
        // after the actor's resources (the rollout lease among them) are released.
        let mut shutdown_token: Option<String> = None;
        loop {
            // Priority 1: if a `Replace` prompt preempted the previous turn, run it immediately!
            let replaced = actor
                .replace_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some((prompt, images)) = replaced {
                let _ = actor.run_user_turn(prompt, images).await;
                continue;
            }

            // Priority 2: the next queued prompt drains at every turn boundary. `continue`
            // re-checks the `Replace` slot first, so a replacement still preempts the queue.
            if actor.drain_queue_prompt().await {
                continue;
            }

            tokio::select! {
                biased;
                maybe_work = work_rx.recv() => {
                    let Some(work) = maybe_work else { break; };
                    if let RunnerWork::Shutdown { reply_token } = work {
                        shutdown_token = Some(reply_token);
                        break;
                    }
                    actor.handle_work(work).await;
                }
                Some(bg_notice) = subagent_done_rx.recv() => {
                    // Idle parent session immediately wakes up on background subagent completion!
                    let mut reminder = format!(
                        "Background subagent `{}` (role `{}`) finished with status `{}`:\n{}",
                        bg_notice.task_id, bg_notice.role, bg_notice.status, bg_notice.summary
                    );
                    if let Some(branch) = &bg_notice.worktree_branch {
                        reminder.push_str(&format!(
                            "\n\nThe task ran isolated in worktree branch `{branch}`; merge its work into the parent tree with `task {{ task_id: \"{}\", merge: \"merge\" }}` or drop it with `merge: \"discard\"`.",
                            bg_notice.task_id
                        ));
                        if let Some(diff) = &bg_notice.diff_summary {
                            reminder.push_str(&format!("\n\nchanged files:\n{diff}"));
                        }
                    }
                    actor.run_wakeup_turn("background_subagent", reminder).await;
                }
                Some(pty_notice) = pty_done_rx.recv() => {
                    let reminder = format!(
                        "Background PTY session `{}` (`{}`) exited with status {:?}.",
                        pty_notice.session_id, pty_notice.command, pty_notice.exit_code
                    );
                    actor.run_wakeup_turn("background_pty", reminder).await;
                }
            }
        }
        // Release everything the actor owns (rollout lease, event channel, spawn tasks)
        // before acknowledging, so a host that resumes the session right away finds the
        // writer lease free.
        drop(actor);
        if let Some(token) = shutdown_token {
            let tx = loop_shutdown_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&token);
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
        }
    });

    Ok(SessionHandle {
        session_id,
        cmd_tx,
        event_tx,
        shared_state,
        queue,
        revert_replies,
        subagents,
        pty_manager,
        turn_running: handle_turn_running,
        shutdown_replies: handle_shutdown_replies,
    })
}

struct SessionActor {
    session_id: String,
    workspace_root: PathBuf,
    developer_instructions: String,
    config: ResolvedConfig,
    router: ModelRouter,
    driver: Arc<dyn ProviderDriver>,
    compaction: CompactionConfig,
    rollout_log: RolloutLog,
    rollout_records: Vec<RolloutRecord>,
    state_index: Arc<Mutex<StateIndex>>,
    snapshots: WorkspaceSnapshotStore,
    permissions: Arc<Mutex<PermissionEvaluator>>,
    path_locks: WorkspacePathLocks,
    pty_manager: PtySessionManager,
    mcp_gateway: Option<Arc<dyn McpGateway>>,
    plugin_executor: Option<Arc<dyn PluginToolExecutor>>,
    extra_plugin_tools: Vec<ToolDefinition>,
    allow_subagents: bool,
    /// Nesting depth of this session (`0` = top-level); subagents never get reminders.
    subagent_depth: u32,
    /// Per-user-turn agent-turn cap (`--max-turns`); `None` is unbounded.
    max_agent_turns: Option<u32>,
    /// Run-scoped tool allow/deny list checked before every dispatch.
    tool_scope: ToolScope,
    subagents: Option<SubagentManager>,
    lsp_manager: Option<Arc<LspManager>>,
    memory_store: Option<Arc<tekvra_tools::MemoryStore>>,
    /// Skill roster as rendered into the cached developer prefix at spawn (never refreshed).
    spawn_skills: Vec<tekvra_config::SkillMetadata>,
    /// Project skill packages withheld by the folder trust gate.
    withheld_skills: usize,
    frame: Frame,
    mode: PermissionMode,
    active_goal: Option<String>,
    plan_markdown: Arc<Mutex<String>>,
    /// Latest session todo list stored via `todo_write` (replace-all).
    todos: Arc<Mutex<Vec<TodoItem>>>,
    cumulative_usage: TokenUsage,
    bridge: Arc<InteractiveBridge>,
    event_tx: broadcast::Sender<SessionEvent>,
    shared_state: Arc<Mutex<SessionRuntimeState>>,
    queue: Arc<Mutex<MessageQueue>>,
    /// Callers awaiting a reported revert outcome.
    revert_replies: PendingRevertReplies,
    is_turn_running: Arc<AtomicBool>,
    current_cancel: Arc<Mutex<CancellationToken>>,
    /// Parent of the running turn's tool spans; `None` between turns or with telemetry off.
    trace_parent: Mutex<Option<tekvra_tools::telemetry::SpanContext>>,
    guide_inbox: Arc<Mutex<VecDeque<PendingUserInput>>>,
    replace_slot: Arc<Mutex<Option<PendingUserInput>>>,
    /// Set once the opt-in `JobRole::Title` background session title has run.
    title_done: bool,
    /// Set once the interrupted-turn continuation has fired (at most one per spawn).
    resume_continuation_done: bool,
    /// Session-owned read stamps shared with subagents (in memory only).
    read_stamps: ReadStamps,
}

impl SessionActor {
    async fn handle_work(&mut self, work: RunnerWork) {
        match work {
            RunnerWork::Shutdown { .. } => {
                // Handled by the loop itself: the ack fires after the actor releases its
                // resources, so `handle_work` never sees this variant.
            }
            RunnerWork::UserTurn { prompt, images } => {
                let _ = self.run_user_turn(prompt, images).await;
            }
            RunnerWork::ContinueInterrupted => self.run_resume_continuation().await,
            RunnerWork::DrainQueue => {
                self.drain_queue_prompt().await;
            }
            RunnerWork::SetGoal(condition) => {
                self.active_goal = condition;
                self.sync_shared_state();
            }
            RunnerWork::SetMode(new_mode) => {
                if self.mode != new_mode {
                    let before = self.frame.snapshot();
                    let old_mode = self.mode;
                    self.mode = new_mode;
                    self.permissions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_mode(new_mode);
                    let plan_md = self
                        .plan_markdown
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let msg = self
                        .frame
                        .append_mode_transition(old_mode, new_mode, &plan_md);
                    if let Ok((_, caps)) = self.router.route_for_mode(new_mode) {
                        let allow_sub = self.allow_subagents;
                        let extras = self.extra_plugin_tools.clone();
                        self.frame.sync_tools_for_model(caps.uses_apply_patch, || {
                            let mut defs = build_tool_definitions_for_model(&caps);
                            if !allow_sub {
                                defs.retain(|t| t.name != "task");
                            }
                            defs.extend(extras);
                            defs
                        });
                    }
                    // Strictly verify prior prefix bytes are untouched!
                    if let Err(err) = self.frame.assert_append_only(&before) {
                        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                            summary: err.to_string(),
                            details: None,
                        });
                    }
                    let _ = self.append_rollout(RolloutRecord::Message {
                        turn_id: "mode_transition".to_string(),
                        message: msg,
                    });
                    self.sync_shared_state();
                }
            }
            RunnerWork::SwitchModel(model_spec) => {
                if let Ok((_, caps)) = self.router.registry().resolve_model_spec(&model_spec) {
                    let before = self.frame.snapshot();
                    self.router.set_active_main_model(caps.spec.clone());
                    let allow_sub = self.allow_subagents;
                    let extras = self.extra_plugin_tools.clone();
                    self.frame.sync_tools_for_model(caps.uses_apply_patch, || {
                        let mut defs = build_tool_definitions_for_model(&caps);
                        if !allow_sub {
                            defs.retain(|t| t.name != "task");
                        }
                        defs.extend(extras);
                        defs
                    });
                    let _ = self.frame.assert_append_only(&before);
                    self.sync_shared_state();
                } else {
                    let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                        summary: format!("Unknown provider in model spec `{model_spec}`"),
                        details: None,
                    });
                }
            }
            RunnerWork::RevertTo {
                target_id,
                scope,
                reply_token,
            } => {
                self.revert_to_turn(&target_id, scope, reply_token);
            }
            RunnerWork::UndoLastTurn { scope } => {
                let latest_turn = self.rollout_records.iter().rev().find_map(|r| match r {
                    RolloutRecord::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
                    _ => None,
                });
                match latest_turn {
                    Some(turn_id) => self.revert_to_turn(&turn_id, scope, None),
                    None => {
                        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                            summary: "Nothing to undo: no recorded turns in this session yet."
                                .to_string(),
                            details: None,
                        });
                    }
                }
            }
            RunnerWork::Compact => {
                let before_tokens = self.frame.estimated_tokens();
                let compact_route = self
                    .router
                    .route(JobRole::Compact)
                    .map(|(p, m)| (p.clone(), m));
                match compact_route {
                    Ok((compact_provider, compact_model)) => {
                        match self
                            .frame
                            .force_compact(
                                &self.session_id,
                                &compact_provider,
                                &compact_model,
                                self.driver.as_ref(),
                                self.compaction.preserve_recent_messages,
                            )
                            .await
                        {
                            Ok(summary) => {
                                let after_tokens = self.frame.estimated_tokens();
                                self.ensure_roster_visible();
                                let _ = self.event_tx.send(SessionEvent::CompactionCompleted {
                                    thread_id: self.session_id.clone(),
                                    generation: self.frame.generation(),
                                    before_tokens,
                                    after_tokens,
                                });
                                let _ = self.append_rollout(RolloutRecord::SteeringNote {
                                    turn_id: "manual_compaction".to_string(),
                                    kind: "compaction".to_string(),
                                    text: format!(
                                        "Context compacted to generation {} ({before_tokens} -> {after_tokens} est. tokens):\n{summary}",
                                        self.frame.generation()
                                    ),
                                });
                            }
                            Err(err) => {
                                let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                                    summary: format!("Manual compaction failed: {err}"),
                                    details: None,
                                });
                            }
                        }
                    }
                    Err(err) => {
                        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                            summary: format!(
                                "Manual compaction failed to route compact model: {err}"
                            ),
                            details: None,
                        });
                    }
                }
                self.sync_shared_state();
            }
            RunnerWork::RefreshSkills => self.refresh_skill_roster(),
        }
    }

    /// Rediscover skills against the current folder trust, diff by name, and publish the roster.
    ///
    /// A trust-store read failure is non-fatal: the current roster is kept and a
    /// `ConfigWarning` is emitted. The frame only changes when the roster bytes actually did.
    fn refresh_skill_roster(&mut self) {
        let trust = match tekvra_config::TrustStore::load(&self.config.paths.state_dir) {
            Ok(store) => store,
            Err(err) => {
                let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                    summary: format!("Skill refresh skipped: trust store unreadable: {err}"),
                    details: None,
                });
                // The roster is kept; still publish it so `/reload` hosts get a banner.
                let _ = self.event_tx.send(SessionEvent::SkillRosterUpdated {
                    thread_id: self.session_id.clone(),
                    skills: self
                        .config
                        .skills
                        .iter()
                        .map(|s| (s.name.clone(), s.description.clone()))
                        .collect(),
                    added: Vec::new(),
                    removed: Vec::new(),
                    withheld: self.withheld_skills,
                });
                return;
            }
        };
        let discovery = tekvra_config::discover_skills(
            &self.config.paths.global_config_dir,
            self.config.paths.home_dir.as_deref(),
            &self.config.project_root,
            trust.is_trusted(&self.config.project_root),
        );
        let old_names: std::collections::BTreeSet<String> =
            self.config.skills.iter().map(|s| s.name.clone()).collect();
        let new_names: std::collections::BTreeSet<String> =
            discovery.skills.iter().map(|s| s.name.clone()).collect();
        let added: Vec<String> = new_names.difference(&old_names).cloned().collect();
        let removed: Vec<String> = old_names.difference(&new_names).cloned().collect();
        let changed =
            self.config.skills != discovery.skills || self.withheld_skills != discovery.withheld;
        self.config.skills = discovery.skills;
        self.withheld_skills = discovery.withheld;
        self.ensure_roster_visible();
        if changed {
            let mut note = format!(
                "Skills rediscovered: {} available",
                self.config.skills.len()
            );
            if !added.is_empty() {
                note.push_str(&format!(" (added: {})", added.join(", ")));
            }
            if !removed.is_empty() {
                note.push_str(&format!(" (removed: {})", removed.join(", ")));
            }
            if self.withheld_skills > 0 {
                note.push_str(&format!(
                    " ({} project skill(s) withheld until the folder is trusted)",
                    self.withheld_skills
                ));
            }
            let _ = self.append_rollout(RolloutRecord::SteeringNote {
                turn_id: "skill_reload".to_string(),
                kind: "skills".to_string(),
                text: note,
            });
        }
        let _ = self.event_tx.send(SessionEvent::SkillRosterUpdated {
            thread_id: self.session_id.clone(),
            skills: self
                .config
                .skills
                .iter()
                .map(|s| (s.name.clone(), s.description.clone()))
                .collect(),
            added,
            removed,
            withheld: self.withheld_skills,
        });
    }

    /// Ensures the superseding roster section is present after a generation rebuild.
    ///
    /// Writes nothing when the active roster matches the spawn prefix roster (already in the
    /// cached developer instructions) or when the exact section is already in the frame. The
    /// message is in-memory only and never becomes a rollout `Message` record.
    fn ensure_roster_visible(&mut self) {
        let active = render_roster(&self.config.skills);
        let spawn = render_roster(&self.spawn_skills);
        if active == spawn {
            return;
        }
        let roster = active
            .clone()
            .unwrap_or_else(|| "No skills are currently available.".to_string());
        let body = format!(
            "The available skills changed after `/reload`. The list below replaces the `<available_skills>` list in the developer instructions.\n{roster}"
        );
        let section = format!("<system-reminder>\n{body}\n</system-reminder>");
        let already_present = self.frame.messages().iter().any(|message| {
            message.parts.iter().any(|part| match part {
                MessagePart::Text { text, .. } => text.contains(&section),
                _ => false,
            })
        });
        if already_present {
            return;
        }
        self.frame.append_system_reminder(&body);
    }

    /// Shared revert pipeline used by `RevertTo` and `UndoLastTurn`.
    ///
    /// When `reply_token` is present the outcome is reported to the registered caller instead of
    /// the `ConfigWarning` fallback, so interactive hosts keep their existing warning overlay and
    /// protocol clients get a typed result.
    fn revert_to_turn(&mut self, target_id: &str, scope: RevertScope, reply_token: Option<String>) {
        let now_epoch = jiff::Timestamp::now().as_second();
        let res = {
            let idx = self
                .state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.snapshots.revert_from_turn(
                &idx,
                &mut self.rollout_log,
                &self.rollout_records,
                target_id,
                scope,
                now_epoch,
            )
        };
        match res {
            Ok(outcome) => {
                if let Some(token) = reply_token {
                    let report = RevertOutcomeReport {
                        restored_paths: outcome.restored_paths.clone(),
                        preserved_branch_session_id: outcome.preserved_branch_session_id.clone(),
                        remaining_records: outcome.remaining_records,
                    };
                    pending_revert_reply(&self.revert_replies, &token, Ok(report));
                }
                if matches!(
                    scope,
                    RevertScope::ConversationOnly | RevertScope::ConversationAndFiles
                ) {
                    self.rollout_records.truncate(outcome.remaining_records);
                    let restored_msgs: Vec<ProviderMessage> = self
                        .rollout_records
                        .iter()
                        .filter_map(|r| match r {
                            RolloutRecord::Message { message, .. } => Some(message.clone()),
                            _ => None,
                        })
                        .collect();
                    if let Ok((_, caps)) = self.router.route_for_mode(self.mode) {
                        let mut tools = build_tool_definitions_for_model(&caps);
                        if !self.allow_subagents {
                            tools.retain(|t| t.name != "task");
                        }
                        tools.extend(self.extra_plugin_tools.clone());
                        self.frame = Frame::from_messages(
                            self.frame.generation() + 1,
                            self.developer_instructions.clone(),
                            restored_msgs,
                            tools,
                            caps.uses_apply_patch,
                        );
                        self.ensure_roster_visible();
                    }
                    // Rewind the todo list to the last one stored before the reverted turns.
                    *self
                        .todos
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        latest_stored_todos(&self.rollout_records);
                }
                self.sync_shared_state();
            }
            Err(err) => {
                if let Some(token) = reply_token {
                    pending_revert_reply(&self.revert_replies, &token, Err(err.to_string()));
                } else {
                    let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                        summary: format!("Revert failed: {err}"),
                        details: None,
                    });
                }
            }
        }
    }

    /// Persists the current in-memory queue, warning instead of failing on a storage error.
    fn persist_queue(&self) -> Vec<QueuedPrompt> {
        persist_queue_snapshot(
            &self.queue,
            &self.state_index,
            &self.event_tx,
            &self.session_id,
        )
    }

    /// Holds every queued prompt after an interrupt or failure, publishing the snapshot only
    /// when at least one prompt became held.
    fn hold_queue_after_stop(&mut self) {
        let newly_held = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hold_all();
        if newly_held == 0 {
            return;
        }
        let items = self.persist_queue();
        emit_queue_updated(&self.event_tx, &self.session_id, items, QueueChange::Held);
    }

    /// Pops the first non-held queued prompt, announces it as `Sent`, and runs it as a normal
    /// user turn. A prompt refused by the spend cap returns to the front held, and everything
    /// still queued is held with it. Returns whether a prompt was attempted.
    async fn drain_queue_prompt(&mut self) -> bool {
        let item = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_due();
        let Some(item) = item else {
            return false;
        };
        let items = self.persist_queue();
        emit_queue_updated(
            &self.event_tx,
            &self.session_id,
            items,
            QueueChange::Sent {
                text: item.text.clone(),
            },
        );

        if self.run_user_turn(item.text.clone(), Vec::new()).await {
            return true;
        }

        {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.requeue_front_held(item);
            queue.hold_all();
        }
        let items = self.persist_queue();
        emit_queue_updated(&self.event_tx, &self.session_id, items, QueueChange::Held);
        true
    }

    /// Runs the single continuation turn announced by the interactive resume hosts.
    ///
    /// Fires only when the switch is on and the newest `TurnCompleted` in the loaded rollout
    /// ended `interrupted`; the guard keeps it at most once per spawn, so a continuation that
    /// itself ends `interrupted` cannot start another.
    async fn run_resume_continuation(&mut self) {
        if self.resume_continuation_done
            || !interrupted_continuation_requested(&self.config, &self.rollout_records, false)
        {
            return;
        }
        self.resume_continuation_done = true;
        self.run_wakeup_turn(
            RESUME_INTERRUPTED_REASON,
            RESUME_INTERRUPTED_NOTE.to_string(),
        )
        .await;
    }

    async fn run_wakeup_turn(&mut self, reason: &str, reminder_body: String) {
        let turn_id = format!("turn_{}", Uuid::now_v7().simple());
        let before = self.frame.snapshot();
        let msg = self.frame.append_system_reminder(&reminder_body);
        let _ = self.frame.assert_append_only(&before);

        let now = jiff::Timestamp::now().as_second();
        let _ = self.append_rollout(RolloutRecord::TurnStarted {
            turn_id: turn_id.clone(),
            started_at: now,
        });
        self.dispatch_turn_started_hook(&turn_id);
        let _ = self.append_rollout(RolloutRecord::SteeringNote {
            turn_id: turn_id.clone(),
            kind: reason.to_string(),
            text: reminder_body.clone(),
        });
        let _ = self.append_rollout(RolloutRecord::Message {
            turn_id: turn_id.clone(),
            message: msg,
        });
        let _ = self.event_tx.send(SessionEvent::SteeringInjected {
            thread_id: self.session_id.clone(),
            turn_id: turn_id.clone(),
            reason: reason.to_string(),
            message: reminder_body,
        });

        self.execute_turn_loop(turn_id).await;
    }

    /// Cumulative ledger spend for the configured cap window: session totals, or everything
    /// recorded since the UTC calendar-day boundary.
    fn window_spend_usd(&self) -> f64 {
        let Ok(index) = self.state_index.lock() else {
            return 0.0;
        };
        match self.config.settings.agent.spend_limit_window {
            tekvra_config::SpendWindow::Session => index
                .session_usage_totals(&self.session_id)
                .map(|t| t.cost_usd)
                .unwrap_or_default(),
            tekvra_config::SpendWindow::Day => {
                // UTC calendar-day boundary (no tz database in the dependency set; documented).
                let now = jiff::Timestamp::now().as_second();
                let day_start = now.div_euclid(86_400) * 86_400;
                index
                    .usage_totals_since(day_start)
                    .map(|t| t.cost_usd)
                    .unwrap_or_default()
            }
        }
    }

    /// Runs one user turn. Returns `false` when the turn was refused before it started
    /// (spend cap), so a queued prompt can be returned to the queue held.
    async fn run_user_turn(&mut self, prompt: String, images: Vec<InputImage>) -> bool {
        let turn_id = format!("turn_{}", Uuid::now_v7().simple());
        let now = jiff::Timestamp::now().as_second();

        // Spend-cap gate: refuse *before* the turn starts; in-flight turns always complete.
        // Reads only touch the usage ledger — no frame region, so append-only is untouched.
        if let Some(limit) = self.config.settings.agent.spend_limit_usd {
            let spent = self.window_spend_usd();
            if spent >= limit {
                let reason = format!(
                    "spend limit reached: ${spent:.4} of the ${limit:.2} {} cap; \
                     raise or clear `agent.spend_limit_usd` in tekvra.toml (or `-c \
                     agent.spend_limit_usd=<higher>`) to continue",
                    match self.config.settings.agent.spend_limit_window {
                        tekvra_config::SpendWindow::Session => "session",
                        tekvra_config::SpendWindow::Day => "day",
                    }
                );
                let _ = self.event_tx.send(SessionEvent::TurnRefused {
                    thread_id: self.session_id.clone(),
                    reason: reason.clone(),
                });
                eprintln!("turn refused: {reason}");
                return false;
            }
        }

        // Zero-roundtrip preprocessing: `@path` / `@path#L<n>-L<m>` attachments and `/skill` bodies.
        let expansion = expand_prompt_attachments(&prompt, &self.workspace_root);
        for warning in &expansion.warnings {
            let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                summary: warning.clone(),
                details: None,
            });
        }
        let effective_text = match expand_skill_invocation(&expansion.text, &self.config.skills) {
            SkillInvocation::None => expansion.text,
            SkillInvocation::Expanded { expanded } => expanded,
            SkillInvocation::Unknown { name } => {
                let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                    summary: format!(
                        "Unknown skill `{name}`; continuing without skill instructions."
                    ),
                    details: None,
                });
                expansion.text
            }
        };

        let mut parts: Vec<MessagePart> = Vec::new();
        let has_images = !expansion.images.is_empty() || !images.is_empty();
        if !effective_text.is_empty() || !has_images {
            parts.push(MessagePart::Text {
                text: effective_text,
                cache_breakpoint: false,
            });
        }
        parts.extend(expansion.images);
        for img in images {
            parts.push(MessagePart::Image {
                media_type: img.media_type,
                data_base64: img.data_base64,
                source_path: img.source_path,
            });
        }
        let original_indexed_text = prompt.clone();
        let user_msg = ProviderMessage {
            role: MessageRole::User,
            parts,
        };

        let before = self.frame.snapshot();
        self.frame.push_message(user_msg.clone());
        let _ = self.frame.assert_append_only(&before);

        let _ = self.append_rollout(RolloutRecord::TurnStarted {
            turn_id: turn_id.clone(),
            started_at: now,
        });
        self.dispatch_turn_started_hook(&turn_id);
        let _ = self.append_rollout(RolloutRecord::Message {
            turn_id: turn_id.clone(),
            message: user_msg,
        });

        {
            let idx = self
                .state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ =
                idx.index_message_text(&self.session_id, &turn_id, "user", &original_indexed_text);
            if let Ok(Some(mut summary)) = idx.get_session(&self.session_id) {
                if summary.preview.is_empty() {
                    summary.preview = original_indexed_text.chars().take(120).collect();
                }
                summary.updated_at = now;
                let _ = idx.upsert_session(&summary);
            }
        }

        self.execute_turn_loop(turn_id).await;
        true
    }

    async fn execute_turn_loop(&mut self, turn_id: String) {
        let cancel_token = CancellationToken::new();
        *self
            .current_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cancel_token.clone();
        *self
            .bridge
            .turn_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = turn_id.clone();
        self.is_turn_running.store(true, Ordering::SeqCst);

        let _ = self.event_tx.send(SessionEvent::TurnStarted {
            thread_id: self.session_id.clone(),
            turn_id: turn_id.clone(),
        });

        let mut steering = SteeringDetector::new(self.config.settings.agent.max_steering_nudges);
        let mut failure_tracker = ToolFailureTracker::new();
        let mut had_tool_execution = false;
        let mut todo_written_this_turn = false;
        let mut goal_iterations = 0u32;
        let mut turn_usage = TokenUsage::default();
        let mut turn_diffs: Vec<FileDiffEntry> = Vec::new();
        let mut final_status = "completed".to_string();
        let mut final_error: Option<String> = None;
        let mut step_count: u32 = 0;
        // Agent turns issued so far in this turn: one main-model request plus the tool calls
        // it issues. The cap is checked before the next request, so an in-flight request and
        // its tools always finish.
        let mut agent_turns: u32 = 0;
        let turn_span = tekvra_tools::telemetry::trace_span(
            None,
            "turn",
            &self.workspace_root,
            &self.session_id,
        );
        *self
            .trace_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = turn_span
            .as_ref()
            .map(tekvra_tools::telemetry::SpanHandle::context);

        let registry = NativeToolRegistry::new();

        'agent_loop: loop {
            step_count += 1;
            if cancel_token.is_cancelled() {
                final_status = "interrupted".to_string();
                break;
            }

            // `--max-turns`: the request that just finished (and its tools) is complete;
            // refuse to issue the next one and end the turn as capped.
            if let Some(cap) = self.max_agent_turns
                && agent_turns >= cap
            {
                final_status = "max_turns".to_string();
                break;
            }

            // Drain any pending `Guide` inputs at this safe turn boundary BEFORE calling the provider!
            self.drain_guides_into_frame(&turn_id);

            let (mut provider, mut model) = match self.router.route_for_mode(self.mode) {
                Ok((p, m)) => (p.clone(), m),
                Err(err) => {
                    final_status = "failed".to_string();
                    final_error = Some(err.to_string());
                    break;
                }
            };
            agent_turns += 1;

            // Fallback chain (Main role only): [primary, ...models.fallback], depth-capped,
            // deduped. `Plan` mode never degrades silently.
            let chain = if self.mode == PermissionMode::Plan {
                Vec::new()
            } else {
                self.router
                    .fallback_chain_for_job(tekvra_providers::JobRole::Main)
            };
            let mut tried_specs = vec![model.spec.clone()];

            // Context compaction check before assembling outbound request
            if let Ok((compact_prov, compact_model)) =
                self.router.route(tekvra_providers::JobRole::Compact)
            {
                let c_prov = compact_prov.clone();
                let compacted = self
                    .frame
                    .compact_if_needed(
                        &self.session_id,
                        &model,
                        &c_prov,
                        &compact_model,
                        self.driver.as_ref(),
                        self.compaction,
                    )
                    .await;
                if matches!(compacted, Ok(Some(_))) {
                    // Generation bumped: restore the superseding roster section once.
                    self.ensure_roster_visible();
                }
            }

            // Fallback dispatch loop: on a hard provider failure (exhausted accounts /
            // transport down / non-retryable HTTP), advance down the configured chain with a
            // steering-note announcement. Usage attributes to whichever model served.
            #[allow(unused_assignments)] // first iteration always assigns before use
            let mut pre_req_snapshot = None;
            #[allow(unused_assignments)]
            let mut served_item_id = String::new();
            let resp = loop {
                let snap = self.frame.snapshot();
                let req = self.frame.build_completion_request(
                    &self.session_id,
                    self.config.settings.agent.reasoning_effort.clone(),
                    None,
                );
                pre_req_snapshot = Some(snap);

                // Emit the assistant item start BEFORE dispatching so hosts can render
                // live deltas against a stable item id while the stream decodes.
                let msg_item_id = format!("msg_{}", Uuid::now_v7().simple());
                served_item_id = msg_item_id.clone();
                let _ = self.event_tx.send(SessionEvent::ItemStarted {
                    thread_id: self.session_id.clone(),
                    turn_id: turn_id.clone(),
                    item_id: msg_item_id.clone(),
                    kind: "agent_message".to_string(),
                });
                let delta_event_tx = self.event_tx.clone();
                let delta_thread_id = self.session_id.clone();
                let delta_turn_id = turn_id.clone();
                let delta_item_id = msg_item_id.clone();
                let on_delta: StreamDeltaSink = Arc::new(move |delta: StreamDelta| {
                    let (channel, text) = match delta {
                        StreamDelta::TextDelta(text) => ("text", text),
                        StreamDelta::ReasoningSummaryDelta(text) => ("reasoning_summary", text),
                    };
                    let _ = delta_event_tx.send(SessionEvent::ItemDelta {
                        thread_id: delta_thread_id.clone(),
                        turn_id: delta_turn_id.clone(),
                        item_id: delta_item_id.clone(),
                        channel: channel.to_string(),
                        delta: text,
                    });
                });

                let complete_res = tokio::select! {
                    biased;
                    () = cancel_token.cancelled() => {
                        final_status = "interrupted".to_string();
                        break 'agent_loop;
                    }
                    res = self.driver.complete_streaming(&provider, &model, &req, Some(on_delta)) => res,
                };

                match complete_res {
                    Ok(r) => break r,
                    Err(err) => {
                        if !err.is_hard_failure() || chain.is_empty() {
                            final_status = "failed".to_string();
                            final_error = Some(err.to_string());
                            break 'agent_loop;
                        }
                        let next_spec = chain.iter().find(|s| !tried_specs.contains(*s)).cloned();
                        let Some(next_spec) = next_spec else {
                            final_status = "failed".to_string();
                            final_error = Some(format!(
                                "all fallback models exhausted: {} (tried: {})",
                                err,
                                tried_specs.join(" → ")
                            ));
                            break 'agent_loop;
                        };
                        let (next_provider, next_model) = match self.router.route_spec(&next_spec) {
                            Ok(res) => (res.0.clone(), res.1),
                            Err(e) => {
                                final_status = "failed".to_string();
                                final_error = Some(format!(
                                    "fallback model `{next_spec}` is not resolvable: {e} (origin: {err})"
                                ));
                                break 'agent_loop;
                            }
                        };
                        let failed_spec = model.spec.clone();
                        tried_specs.push(next_model.spec.clone());
                        let note = format!(
                            "provider `{failed_spec}` failed hard ({err}); falling back to `{}`",
                            next_model.spec
                        );
                        let _ = self.append_rollout(RolloutRecord::SteeringNote {
                            turn_id: turn_id.clone(),
                            kind: "model_fallback".to_string(),
                            text: note.clone(),
                        });
                        let _ = self.event_tx.send(SessionEvent::SteeringInjected {
                            thread_id: self.session_id.clone(),
                            turn_id: turn_id.clone(),
                            reason: "model_fallback".to_string(),
                            message: note,
                        });
                        provider = next_provider.clone();
                        model = next_model;
                    }
                }
            };
            let pre_req_snapshot = pre_req_snapshot.unwrap_or_else(|| self.frame.snapshot());

            accumulate_usage(&mut turn_usage, &resp.usage);
            accumulate_usage(&mut self.cumulative_usage, &resp.usage);
            let _ = self.event_tx.send(SessionEvent::TokenUsageUpdated {
                thread_id: self.session_id.clone(),
                turn_id: turn_id.clone(),
                usage: self.cumulative_usage,
            });

            // Live deltas were already forwarded from `complete_streaming`; only the
            // completed item is announced here (no duplicate replay after the fact).
            let assistant_text = extract_assistant_text(&resp.assistant_message);
            let _ = self.event_tx.send(SessionEvent::ItemCompleted {
                thread_id: self.session_id.clone(),
                turn_id: turn_id.clone(),
                item_id: served_item_id,
                text: assistant_text.clone(),
                tool_output: None,
            });

            // Append assistant message verbatim (including `encrypted_content` reasoning items!)
            self.frame.push_message(resp.assistant_message.clone());
            if let Err(err) = self.frame.assert_append_only(&pre_req_snapshot) {
                final_status = "failed".to_string();
                final_error = Some(err.to_string());
                break;
            }
            let _ = self.append_rollout(RolloutRecord::Message {
                turn_id: turn_id.clone(),
                message: resp.assistant_message.clone(),
            });
            if !assistant_text.trim().is_empty() {
                let idx = self
                    .state_index
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = idx.index_message_text(
                    &self.session_id,
                    &turn_id,
                    "assistant",
                    &assistant_text,
                );
            }

            let tool_calls: Vec<(String, String, String)> = resp
                .assistant_message
                .parts
                .iter()
                .filter_map(|p| match p {
                    MessagePart::ToolCall {
                        call_id,
                        name,
                        arguments_json,
                    } => Some((call_id.clone(), name.clone(), arguments_json.clone())),
                    _ => None,
                })
                .collect();

            if !tool_calls.is_empty() {
                let mut tool_result_parts = Vec::with_capacity(tool_calls.len());
                let mut attached_images: Vec<MessagePart> = Vec::new();
                let mut interrupted_mid_tools = false;

                for (call_id, tool_name, args_json) in tool_calls {
                    if cancel_token.is_cancelled() {
                        interrupted_mid_tools = true;
                        tool_result_parts.push(MessagePart::ToolResult {
                            call_id,
                            output: "[turn interrupted before tool started]".to_string(),
                            is_error: true,
                        });
                        continue;
                    }

                    let _ = self.event_tx.send(SessionEvent::ItemStarted {
                        thread_id: self.session_id.clone(),
                        turn_id: turn_id.clone(),
                        item_id: call_id.clone(),
                        kind: "tool_call".to_string(),
                    });

                    // Check 3-strike identical failing tool call refusal BEFORE executing!
                    if let Some(strike_nudge) =
                        failure_tracker.check_third_strike(&tool_name, &args_json)
                    {
                        let _ = self.event_tx.send(SessionEvent::SteeringInjected {
                            thread_id: self.session_id.clone(),
                            turn_id: turn_id.clone(),
                            reason: strike_nudge.reason.clone(),
                            message: strike_nudge.message.clone(),
                        });
                        let _ = self.append_rollout(RolloutRecord::SteeringNote {
                            turn_id: turn_id.clone(),
                            kind: strike_nudge.reason,
                            text: strike_nudge.message.clone(),
                        });
                        let _ = self.event_tx.send(SessionEvent::ItemCompleted {
                            thread_id: self.session_id.clone(),
                            turn_id: turn_id.clone(),
                            item_id: call_id.clone(),
                            text: strike_nudge.message.clone(),
                            tool_output: None,
                        });
                        tool_result_parts.push(MessagePart::ToolResult {
                            call_id,
                            output: strike_nudge.message,
                            is_error: true,
                        });
                        continue;
                    }

                    // Plugin lifecycle hook: `pre_tool_use` may deny the call before
                    // any permission prompt or side effect (never burns a prompt).
                    let plugin_deny_reason = self
                        .dispatch_hook_with_notes(
                            &turn_id,
                            HookEvent::PreToolUse,
                            HookEventPayload {
                                tool: Some(tool_name.clone()),
                                arguments: Some(args_json.clone()),
                                call_id: Some(call_id.clone()),
                                ..HookEventPayload::default()
                            },
                        )
                        .denied;
                    if let Some(reason) = plugin_deny_reason {
                        let deny_text = format!("denied by plugin: {reason}");
                        self.record_hook_note(
                            &turn_id,
                            "plugin_deny",
                            &format!("{tool_name}: {reason}"),
                        );
                        let _ = self.event_tx.send(SessionEvent::ItemCompleted {
                            thread_id: self.session_id.clone(),
                            turn_id: turn_id.clone(),
                            item_id: call_id.clone(),
                            text: deny_text.clone(),
                            tool_output: None,
                        });
                        tool_result_parts.push(MessagePart::ToolResult {
                            call_id,
                            output: deny_text,
                            is_error: true,
                        });
                        continue;
                    }

                    let exec_res = tokio::select! {
                        biased;
                        () = cancel_token.cancelled() => {
                            interrupted_mid_tools = true;
                            Err("interrupted by user".to_string())
                        }
                        res = self.dispatch_single_tool(&registry, &turn_id, &call_id, &tool_name, &args_json) => res,
                    };

                    had_tool_execution = true;
                    match exec_res {
                        Ok(output) => {
                            let terminal_failed = matches!(
                                &output,
                                ToolOutput::Terminal {
                                    exit_code: Some(code),
                                    ..
                                } if *code != 0
                            );
                            failure_tracker.record_outcome(&tool_name, &args_json, terminal_failed);

                            if let ToolOutput::Diff { files, snapshot_id } = &output {
                                turn_diffs.extend(files.iter().cloned());
                                if let Some(sid) = snapshot_id {
                                    let _ = self.append_rollout(RolloutRecord::SnapshotRecorded {
                                        turn_id: turn_id.clone(),
                                        snapshot_id: sid.clone(),
                                    });
                                }
                                let _ = self.event_tx.send(SessionEvent::DiffUpdated {
                                    thread_id: self.session_id.clone(),
                                    turn_id: turn_id.clone(),
                                    files: turn_diffs.clone(),
                                });
                            } else if let ToolOutput::Plan { markdown } = &output {
                                let _ = self.event_tx.send(SessionEvent::PlanUpdated {
                                    thread_id: self.session_id.clone(),
                                    turn_id: turn_id.clone(),
                                    markdown: markdown.clone(),
                                });
                            } else if matches!(output, ToolOutput::TodoList { .. }) {
                                // A stored list counts as an update this turn, even if it repeats.
                                todo_written_this_turn = true;
                            }

                            let model_text = output.to_model_text();
                            // Multimodal delivery: remember inspected images so a
                            // vision-capable model receives real image blocks.
                            if let ToolOutput::Image {
                                path,
                                media_type,
                                data_base64,
                                ..
                            } = &output
                            {
                                attached_images.push(MessagePart::Image {
                                    media_type: media_type.clone(),
                                    data_base64: data_base64.clone(),
                                    source_path: Some(path.display().to_string()),
                                });
                            }
                            let _ = self.append_rollout(RolloutRecord::ToolCard {
                                turn_id: turn_id.clone(),
                                call_id: call_id.clone(),
                                tool_name: tool_name.clone(),
                                output: output.clone(),
                            });
                            // Plugin lifecycle hook: `post_tool_use` observes the
                            // completed call (result already recorded; notes only).
                            self.dispatch_hook_with_notes(
                                &turn_id,
                                HookEvent::PostToolUse,
                                HookEventPayload {
                                    tool: Some(tool_name.clone()),
                                    arguments: Some(args_json.clone()),
                                    call_id: Some(call_id.clone()),
                                    ..HookEventPayload::default()
                                },
                            );
                            let _ = self.event_tx.send(SessionEvent::ItemCompleted {
                                thread_id: self.session_id.clone(),
                                turn_id: turn_id.clone(),
                                item_id: call_id.clone(),
                                text: model_text.clone(),
                                tool_output: Some(output),
                            });
                            tool_result_parts.push(MessagePart::ToolResult {
                                call_id,
                                output: model_text,
                                is_error: terminal_failed,
                            });
                        }
                        Err(err_text) => {
                            if !interrupted_mid_tools {
                                failure_tracker.record_outcome(&tool_name, &args_json, true);
                            }
                            let _ = self.event_tx.send(SessionEvent::ItemCompleted {
                                thread_id: self.session_id.clone(),
                                turn_id: turn_id.clone(),
                                item_id: call_id.clone(),
                                text: err_text.clone(),
                                tool_output: None,
                            });
                            tool_result_parts.push(MessagePart::ToolResult {
                                call_id,
                                output: err_text,
                                is_error: true,
                            });
                        }
                    }
                }

                let before_tool_msg = self.frame.snapshot();
                let tool_msg = ProviderMessage {
                    role: MessageRole::Tool,
                    parts: tool_result_parts,
                };
                self.frame.push_message(tool_msg.clone());
                let _ = self.frame.assert_append_only(&before_tool_msg);
                let _ = self.append_rollout(RolloutRecord::Message {
                    turn_id: turn_id.clone(),
                    message: tool_msg,
                });

                // Vision-capable models receive inspected images as a trailing
                // multimodal user attachment (append-only, after the tool result).
                if model.supports_vision && !attached_images.is_empty() {
                    let before_attach = self.frame.snapshot();
                    let attach_msg = ProviderMessage {
                        role: MessageRole::User,
                        parts: attached_images,
                    };
                    self.frame.push_message(attach_msg.clone());
                    let _ = self.frame.assert_append_only(&before_attach);
                    let _ = self.append_rollout(RolloutRecord::Message {
                        turn_id: turn_id.clone(),
                        message: attach_msg,
                    });
                }

                if interrupted_mid_tools {
                    final_status = "interrupted".to_string();
                    break;
                }
                // Continue to next model step (where any `Guide` inputs queued during tool execution will be drained!)
                continue;
            }

            // No tool calls in this response!
            // 1. Check if a `Guide` prompt arrived while the model was generating; if so, inject and continue!
            if self.drain_guides_into_frame(&turn_id) {
                continue;
            }

            // 2. Check Caudra-style automatic steering (`empty_after_tools` / `abandoned_turn`)
            if let Some(nudge) =
                steering.evaluate_no_tool_response(&resp.assistant_message, had_tool_execution)
            {
                let before_nudge = self.frame.snapshot();
                let msg = self.frame.append_system_reminder(&nudge.message);
                let _ = self.frame.assert_append_only(&before_nudge);
                let _ = self.append_rollout(RolloutRecord::SteeringNote {
                    turn_id: turn_id.clone(),
                    kind: nudge.reason.clone(),
                    text: nudge.message.clone(),
                });
                let _ = self.append_rollout(RolloutRecord::Message {
                    turn_id: turn_id.clone(),
                    message: msg,
                });
                let _ = self.event_tx.send(SessionEvent::SteeringInjected {
                    thread_id: self.session_id.clone(),
                    turn_id: turn_id.clone(),
                    reason: nudge.reason,
                    message: nudge.message,
                });
                continue;
            }

            // 3. Check active tool-less `/goal <condition>` evaluator!
            if let Some(goal_cond) = self.active_goal.clone()
                && goal_iterations < self.config.settings.agent.max_goal_iterations
            {
                goal_iterations += 1;
                match evaluate_goal(
                    &self.session_id,
                    &goal_cond,
                    self.frame.messages(),
                    &self.router,
                    self.driver.as_ref(),
                )
                .await
                {
                    Ok(verdict) => {
                        accumulate_usage(&mut turn_usage, &verdict.usage);
                        accumulate_usage(&mut self.cumulative_usage, &verdict.usage);
                        if !verdict.met {
                            let reminder = format!(
                                "Active `/goal` condition is NOT YET MET (`{goal_cond}`):\n{}",
                                verdict.feedback
                            );
                            let before_goal = self.frame.snapshot();
                            let msg = self.frame.append_system_reminder(&reminder);
                            let _ = self.frame.assert_append_only(&before_goal);
                            let _ = self.append_rollout(RolloutRecord::SteeringNote {
                                turn_id: turn_id.clone(),
                                kind: "goal_unmet".to_string(),
                                text: reminder.clone(),
                            });
                            let _ = self.append_rollout(RolloutRecord::Message {
                                turn_id: turn_id.clone(),
                                message: msg,
                            });
                            let _ = self.event_tx.send(SessionEvent::SteeringInjected {
                                thread_id: self.session_id.clone(),
                                turn_id: turn_id.clone(),
                                reason: "goal_unmet".to_string(),
                                message: reminder,
                            });
                            continue;
                        }
                    }
                    Err(err) => {
                        let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                            summary: format!("Goal evaluation failed: {err}"),
                            details: None,
                        });
                    }
                }
            }

            break;
        }

        // Open-todo reminder: one bounded note at the turn boundary, never an extra request.
        // Rejected/denied calls do not count as an update, so a stale list still gets the note.
        if final_status == "completed" && self.subagent_depth == 0 && !todo_written_this_turn {
            let todos = self
                .todos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(reminder) = build_todo_reminder(&todos) {
                let before_reminder = self.frame.snapshot();
                let msg = self.frame.append_system_reminder(&reminder);
                let _ = self.frame.assert_append_only(&before_reminder);
                let _ = self.append_rollout(RolloutRecord::SteeringNote {
                    turn_id: turn_id.clone(),
                    kind: "todo_reminder".to_string(),
                    text: reminder.clone(),
                });
                let _ = self.append_rollout(RolloutRecord::Message {
                    turn_id: turn_id.clone(),
                    message: msg,
                });
                let _ = self.event_tx.send(SessionEvent::SteeringInjected {
                    thread_id: self.session_id.clone(),
                    turn_id: turn_id.clone(),
                    reason: "todo_reminder".to_string(),
                    message: reminder,
                });
            }
        }

        // Persist turn usage & completion
        let now = jiff::Timestamp::now().as_second();
        {
            let active_model = self
                .router
                .route_for_mode(self.mode)
                .map(|(_, c)| c.spec)
                .unwrap_or_else(|_| self.config.settings.model.clone());
            let idx = self
                .state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = idx.record_usage(&self.session_id, &turn_id, &active_model, &turn_usage, now);
        }
        let _ = self.append_rollout(RolloutRecord::TurnCompleted {
            turn_id: turn_id.clone(),
            status: final_status.clone(),
            usage: turn_usage,
        });
        let active_model_for_hook = self
            .router
            .route_for_mode(self.mode)
            .map(|(_, c)| c.spec)
            .unwrap_or_else(|_| self.config.settings.model.clone());
        self.dispatch_hook_with_notes(
            &turn_id,
            HookEvent::TurnCompleted,
            HookEventPayload {
                turn_id: Some(turn_id.clone()),
                status: Some(final_status.clone()),
                model: Some(active_model_for_hook.clone()),
                ..HookEventPayload::default()
            },
        );

        self.is_turn_running.store(false, Ordering::SeqCst);
        self.sync_shared_state();

        if final_status == "completed" {
            self.spawn_auto_title_once();
        }

        // Progress is only meaningful inside a turn; coalesced deliveries may flush up to
        // 100 ms after a call returns, so retire the turn before announcing its completion.
        *self
            .bridge
            .turn_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
        *self
            .trace_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if let Some(span) = turn_span {
            span.end(
                vec![
                    ("tekvra.turn.id", turn_id.clone()),
                    ("tekvra.turn.status", final_status.clone()),
                    ("tekvra.turn.model", active_model_for_hook),
                    ("tekvra.turn.steps", step_count.to_string()),
                    ("tekvra.turn.used_tools", had_tool_execution.to_string()),
                    (
                        "tekvra.turn.input_tokens",
                        turn_usage.input_tokens.to_string(),
                    ),
                    (
                        "tekvra.turn.cached_input_tokens",
                        turn_usage.cached_input_tokens.to_string(),
                    ),
                    (
                        "tekvra.turn.output_tokens",
                        turn_usage.output_tokens.to_string(),
                    ),
                    (
                        "tekvra.turn.reasoning_tokens",
                        turn_usage.reasoning_tokens.to_string(),
                    ),
                    ("tekvra.turn.cost_usd", turn_usage.cost_usd.to_string()),
                ],
                final_status != "completed" && final_status != "interrupted",
            );
        }
        // A user interrupt (not a `Replace`, which explicitly runs something else instead) or a
        // failure holds everything still queued; a replacement preempts the queue, not holds it.
        let interrupted_by_user = final_status == "interrupted"
            && self
                .replace_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none();
        if interrupted_by_user || final_status == "failed" {
            self.hold_queue_after_stop();
        }

        let _ = self.event_tx.send(SessionEvent::TurnCompleted {
            thread_id: self.session_id.clone(),
            turn_id,
            status: final_status,
            error: final_error,
        });
    }

    /// Opt-in `auto_title`: one background `JobRole::Title` call that names the
    /// session from the first user prompt + first assistant reply and persists
    /// the title via `StateIndex::set_session_title`. Failures are silent.
    fn spawn_auto_title_once(&mut self) {
        if self.title_done || !self.config.settings.agent.auto_title {
            return;
        }
        self.title_done = true;

        let first_user = self
            .frame
            .messages()
            .iter()
            .find_map(|m| (m.role == MessageRole::User).then(|| message_text(m)));
        let Some(user_text) = first_user.filter(|text| !text.is_empty()) else {
            return;
        };
        let assistant_text = self
            .frame
            .messages()
            .iter()
            .rev()
            .find_map(|m| (m.role == MessageRole::Assistant).then(|| message_text(m)))
            .unwrap_or_default();
        let (provider, model) = match self.router.route(JobRole::Title) {
            Ok(pair) => (pair.0.clone(), pair.1.clone()),
            Err(_) => return,
        };

        let driver = Arc::clone(&self.driver);
        let state_index = Arc::clone(&self.state_index);
        let session_id = self.session_id.clone();
        let summary = format!(
            "User: {}\n\nAssistant: {}",
            user_text.chars().take(600).collect::<String>(),
            assistant_text.chars().take(400).collect::<String>(),
        );
        tokio::spawn(async move {
            let request = CompletionRequest {
                conversation_id: format!("{session_id}:title"),
                messages: vec![ProviderMessage::user_text(format!(
                    "Generate a concise 3-6 word title for this coding session. \
                     Reply with ONLY the title text, no quotes:\n\n{summary}"
                ))],
                tools: Vec::new(),
                reasoning_effort: None,
                output_schema: None,
            };
            let Ok(resp) = driver.complete(&provider, &model, &request).await else {
                return;
            };
            let title: String = message_text(&resp.assistant_message)
                .trim()
                .trim_matches('"')
                .chars()
                .take(80)
                .collect();
            if title.is_empty() {
                return;
            }
            let _ = state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_session_title(&session_id, &title);
        });
    }

    fn drain_guides_into_frame(&mut self, turn_id: &str) -> bool {
        let drained: Vec<PendingUserInput> = {
            let mut q = self
                .guide_inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.drain(..).collect()
        };
        if drained.is_empty() {
            return false;
        }
        let before = self.frame.snapshot();
        for (guide_text, images) in drained {
            let mut parts: Vec<MessagePart> = Vec::new();
            if !guide_text.is_empty() || images.is_empty() {
                parts.push(MessagePart::Text {
                    text: guide_text.clone(),
                    cache_breakpoint: false,
                });
            }
            for img in images {
                parts.push(MessagePart::Image {
                    media_type: img.media_type,
                    data_base64: img.data_base64,
                    source_path: img.source_path,
                });
            }
            let msg = ProviderMessage {
                role: MessageRole::User,
                parts,
            };
            self.frame.push_message(msg.clone());
            let _ = self.append_rollout(RolloutRecord::Message {
                turn_id: turn_id.to_string(),
                message: msg,
            });
            let idx = self
                .state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = idx.index_message_text(&self.session_id, turn_id, "user", &guide_text);
        }
        let _ = self.frame.assert_append_only(&before);
        true
    }

    async fn dispatch_single_tool(
        &self,
        registry: &NativeToolRegistry,
        turn_id: &str,
        call_id: &str,
        tool_name: &str,
        args_json: &str,
    ) -> Result<ToolOutput, String> {
        let parsed = tekvra_providers::driver::parse_tool_arguments(
            args_json,
            self.config.settings.agent.tool_json_repair,
            tool_name,
        );
        if let Some(notice) = &parsed.notice {
            let _ = self.event_tx.send(SessionEvent::ConfigWarning {
                summary: notice.summary.to_string(),
                details: Some(notice.details.clone()),
            });
        }
        let args: Value = parsed.value;

        // Run-scoped allow/deny list before anything else, including `task`/`skill` and any
        // permission prompt. The registry repeats this for `batch` sub-calls.
        self.tool_scope
            .check(tool_name)
            .map_err(|e| e.to_string())?;

        if tool_name == "task" {
            let Some(mgr) = &self.subagents else {
                return Err("subagent `task` tool is disabled in this session".to_string());
            };
            if let Some(existing_id) = args.get("task_id").and_then(Value::as_str) {
                // Worktree merge-back verbs: `merge` mutates the parent tree, so the
                // changed paths go through the WriteWorkspace permission ladder first.
                if let Some(merge_mode) = args.get("merge").and_then(Value::as_str) {
                    let paths = self
                        .task_merge_paths(mgr, existing_id)
                        .await
                        .map_err(|e| e.to_string())?;
                    match merge_mode {
                        "merge" => {
                            let action = tekvra_tools::ToolAction::WriteWorkspace {
                                tool_name: "task".to_string(),
                                paths,
                            };
                            tekvra_tools::run_permission_ladder(
                                &self.permissions,
                                Some(&(Arc::clone(&self.bridge) as Arc<dyn ApprovalCallback>)),
                                Some(&self.state_index),
                                call_id,
                                &action,
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                            return mgr.merge_task(existing_id).await.map_err(|e| e.to_string());
                        }
                        "auto" => {
                            // Opt-in resolution: probe in-memory first (never touches the
                            // index/worktree), then authorize + merge only on the clean
                            // path. Conflicts report without prompting or mutating —
                            // "auto" can never resolve to "discard".
                            if !self.config.settings.agent.allow_task_auto_merge {
                                return Err(
                                    "task `merge: \"auto\"` requires `agent.allow_task_auto_merge = true` in global config; use explicit `merge` or `discard`"
                                        .to_string(),
                                );
                            }
                            let entry =
                                mgr.list()
                                    .into_iter()
                                    .find(|e| e.task_id == existing_id)
                                    .ok_or_else(|| format!("unknown subagent `{existing_id}`"))?;
                            let branch = entry.worktree_branch.clone().unwrap_or_default();
                            let role = entry.role.clone();
                            match crate::worktree::probe_task_merge(&self.workspace_root, &branch)
                                .await
                            {
                                Ok(()) => {
                                    let action = tekvra_tools::ToolAction::WriteWorkspace {
                                        tool_name: "task".to_string(),
                                        paths,
                                    };
                                    tekvra_tools::run_permission_ladder(
                                        &self.permissions,
                                        Some(
                                            &(Arc::clone(&self.bridge)
                                                as Arc<dyn ApprovalCallback>),
                                        ),
                                        Some(&self.state_index),
                                        call_id,
                                        &action,
                                    )
                                    .await
                                    .map_err(|e| e.to_string())?;
                                    return mgr
                                        .merge_task(existing_id)
                                        .await
                                        .map_err(|e| e.to_string());
                                }
                                Err(conflict_note) => {
                                    let summary = format!(
                                        "auto: {conflict_note}; use explicit `merge` or `discard`"
                                    );
                                    return Ok(tekvra_protocol::ToolOutput::SubagentCard {
                                        task_id: existing_id.to_string(),
                                        role,
                                        status: "merge_conflicted".to_string(),
                                        summary,
                                        worktree_branch: Some(branch),
                                        diff_summary: None,
                                    });
                                }
                            }
                        }
                        "discard" => {
                            return mgr
                                .discard_task(existing_id)
                                .await
                                .map_err(|e| e.to_string());
                        }
                        other => {
                            return Err(format!(
                                "invalid `merge` value `{other}`; expected `merge` or `discard`"
                            ));
                        }
                    }
                }
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let delivery = match args.get("delivery").and_then(Value::as_str) {
                    Some("replace") => InputDeliveryMode::Replace,
                    _ => InputDeliveryMode::Guide,
                };
                mgr.steer(existing_id, prompt, delivery)
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(ToolOutput::SubagentCard {
                    task_id: existing_id.to_string(),
                    role: "subagent".to_string(),
                    status: "steered".to_string(),
                    summary: format!("Delivered steering update to `{existing_id}`."),
                    worktree_branch: None,
                    diff_summary: None,
                });
            }
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or_else(|| "`task` requires `prompt`".to_string())?
                .to_string();
            let role = args.get("role").and_then(Value::as_str).map(str::to_string);
            let model_override = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
            let background = args
                .get("background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let worktree = args
                .get("worktree")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return mgr
                .spawn(SubagentSpawnRequest {
                    prompt,
                    role,
                    model_override,
                    background,
                    worktree,
                })
                .await
                .map_err(|e| e.to_string());
        }

        let ctx = ToolExecutionContext {
            session_id: self.session_id.clone(),
            turn_id: turn_id.to_string(),
            workspace_root: self.workspace_root.clone(),
            settings: self.config.settings.agent.clone(),
            path_locks: self.path_locks.clone(),
            pty_manager: self.pty_manager.clone(),
            web_fetcher: SafeWebFetcher::new(
                &self.config.settings.agent.webfetch_allow_private_hosts,
            ),
            code_sandbox: MontyCodeSandbox,
            permissions: Arc::clone(&self.permissions),
            state_index: Some(Arc::clone(&self.state_index)),
            snapshots: Some(self.snapshots.clone()),
            mcp_gateway: self.mcp_gateway.clone(),
            approval_cb: Some(Arc::clone(&self.bridge) as Arc<dyn ApprovalCallback>),
            question_cb: Some(Arc::clone(&self.bridge) as Arc<dyn QuestionCallback>),
            lsp_manager: self.lsp_manager.clone(),
            memory_store: self.memory_store.clone(),
            plan_markdown: Arc::clone(&self.plan_markdown),
            todos: Arc::clone(&self.todos),
            tool_scope: self.tool_scope.clone(),
            read_stamps: Arc::clone(&self.read_stamps),
            aimachip_proxy: Some(Arc::new(tekvra_tools::AimachipProxy::configured(
                tekvra_tools::AimachipProxy::resolve_cache_dir(
                    &self.config.paths.global_config_dir,
                ),
            ))),
        };

        let span = tekvra_tools::telemetry::trace_span(
            *self
                .trace_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            &format!("tool {tool_name}"),
            &self.workspace_root,
            &self.session_id,
        );
        let result = if tool_name == "skill" {
            self.execute_skill_tool(call_id, &args).await
        } else {
            match registry.execute(&ctx, call_id, tool_name, &args).await {
                Ok(out) => Ok(out),
                Err(tekvra_tools::ToolsError::UnknownTool { .. }) => {
                    if let Some(plugin_exec) = &self.plugin_executor {
                        plugin_exec.execute_plugin_tool(tool_name, &args).await
                    } else {
                        Err(format!("unknown tool `{tool_name}`"))
                    }
                }
                Err(err) => Err(err.to_string()),
            }
        };
        if let Some(span) = span {
            span.end(
                vec![
                    ("tekvra.tool.name", tool_name.to_string()),
                    ("tekvra.tool.call_id", call_id.to_string()),
                    (
                        "tekvra.tool.status",
                        if result.is_ok() { "ok" } else { "error" }.to_string(),
                    ),
                ],
                result.is_err(),
            );
        }
        result
    }

    /// Executes the native `skill { name }` tool: deny-only permission ladder, then resolution
    /// against the active roster and the live frame (never a path built from model input).
    async fn execute_skill_tool(&self, call_id: &str, args: &Value) -> Result<ToolOutput, String> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "`skill` requires `name`".to_string())?
            .to_string();
        tekvra_tools::run_permission_ladder(
            &self.permissions,
            Some(&(Arc::clone(&self.bridge) as Arc<dyn ApprovalCallback>)),
            Some(&self.state_index),
            call_id,
            &tekvra_tools::ToolAction::LoadSkill { name: name.clone() },
        )
        .await
        .map_err(|e| e.to_string())?;
        let loaded = loaded_skills_in_frame(&self.frame);
        resolve_skill_call(&self.config.skills, &name, &loaded, self.withheld_skills)
            .map(|text| ToolOutput::Text { text })
    }

    /// Dispatches the `turn_started` hook with the turn id and routed model spec.
    fn dispatch_turn_started_hook(&mut self, turn_id: &str) {
        let model = self
            .router
            .route_for_mode(self.mode)
            .map(|(_, c)| c.spec)
            .unwrap_or_else(|_| self.config.settings.model.clone());
        self.dispatch_hook_with_notes(
            turn_id,
            HookEvent::TurnStarted,
            HookEventPayload {
                turn_id: Some(turn_id.to_string()),
                model: Some(model),
                ..HookEventPayload::default()
            },
        );
    }

    /// Dispatches a hook event and records notes/failures as steering notes
    /// plus `SteeringInjected` transcript events (never model-frame messages).
    fn dispatch_hook_with_notes(
        &mut self,
        turn_id: &str,
        event: HookEvent,
        payload: HookEventPayload,
    ) -> HookOutcome {
        let Some(exec) = self.plugin_executor.clone() else {
            return HookOutcome::default();
        };
        let outcome = exec.dispatch_hook(event, payload);
        for note in &outcome.notes {
            self.record_hook_note(turn_id, "plugin", note);
        }
        for failure in &outcome.failures {
            self.record_hook_note(turn_id, "plugin_error", failure);
        }
        outcome
    }

    /// Records one hook-derived note in the rollout and the live transcript.
    fn record_hook_note(&mut self, turn_id: &str, kind: &str, text: &str) {
        let _ = self.append_rollout(RolloutRecord::SteeringNote {
            turn_id: turn_id.to_string(),
            kind: kind.to_string(),
            text: text.to_string(),
        });
        let _ = self.event_tx.send(SessionEvent::SteeringInjected {
            thread_id: self.session_id.clone(),
            turn_id: turn_id.to_string(),
            reason: kind.to_string(),
            message: text.to_string(),
        });
    }

    /// Absolute parent-side paths a worktree task would change on merge-back.
    async fn task_merge_paths(
        &self,
        mgr: &SubagentManager,
        task_id: &str,
    ) -> Result<Vec<PathBuf>, String> {
        let entry = mgr
            .list()
            .into_iter()
            .find(|e| e.task_id == task_id)
            .ok_or_else(|| format!("unknown subagent `{task_id}`"))?;
        let wt = crate::worktree::TaskWorktree {
            path: entry
                .worktree_path
                .ok_or_else(|| format!("task `{task_id}` did not run in a worktree"))?,
            branch: entry.worktree_branch.clone().unwrap_or_default(),
            base_commit: entry.base_commit.clone().unwrap_or_default(),
        };
        let rel = crate::worktree::worktree_changes(&wt)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rel
            .into_iter()
            .map(|p| self.workspace_root.join(p))
            .collect())
    }

    fn append_rollout(&mut self, record: RolloutRecord) -> Result<(), CoreError> {
        self.rollout_log.append(&record)?;
        self.rollout_records.push(record);
        Ok(())
    }

    fn sync_shared_state(&self) {
        let active_model = self
            .router
            .route_for_mode(self.mode)
            .map(|(_, c)| c.spec)
            .unwrap_or_else(|_| self.config.settings.model.clone());
        let context_window = self
            .router
            .route_for_mode(self.mode)
            .map(|(_, c)| c.context_window)
            .unwrap_or(0);
        let plan_md = self
            .plan_markdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let todos = self
            .todos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut st = self
            .shared_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.active_model = active_model;
        st.mode = self.mode;
        st.goal.clone_from(&self.active_goal);
        st.plan_markdown = plan_md;
        st.todos = todos;
        st.cumulative_usage = self.cumulative_usage;
        st.context_window = context_window;
        st.last_frame_snapshot = Some(self.frame.snapshot());
    }
}

/// Maximum number of open items listed in the turn-boundary todo reminder.
const TODO_REMINDER_MAX_ITEMS: usize = 20;

/// Maximum character count of one item `content` listed in the todo reminder.
const TODO_REMINDER_ITEM_CHARS: usize = 120;

/// Returns the items of the last successful `todo_write` card in `records`, or an empty list.
///
/// This is the resume/fork/revert source of truth: the newest `ToolOutput::TodoList` record is
/// the whole list, exactly like the latest `plan` card restores `plan_markdown`.
fn latest_stored_todos(records: &[RolloutRecord]) -> Vec<TodoItem> {
    records
        .iter()
        .rev()
        .find_map(|record| match record {
            RolloutRecord::ToolCard {
                output: ToolOutput::TodoList { todos },
                ..
            } => Some(todos.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Builds the bounded open-todo reminder appended at the end of a completed top-level turn.
///
/// Returns `None` when no item is `pending` or `in_progress`. At most
/// [`TODO_REMINDER_MAX_ITEMS`] open items are listed in stored order, each `content` cut to
/// [`TODO_REMINDER_ITEM_CHARS`] characters, followed by a not-listed trailer when more are open.
fn build_todo_reminder(todos: &[TodoItem]) -> Option<String> {
    let open: Vec<&TodoItem> = todos
        .iter()
        .filter(|item| matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress))
        .collect();
    if open.is_empty() {
        return None;
    }
    let mut out = format!(
        "The todo list still has {} open item(s), and `todo_write` did not update it during the last turn:",
        open.len()
    );
    for (index, item) in open.iter().take(TODO_REMINDER_MAX_ITEMS).enumerate() {
        let status = if item.status == TodoStatus::InProgress {
            "in_progress"
        } else {
            "pending"
        };
        let content: String = item
            .content
            .chars()
            .take(TODO_REMINDER_ITEM_CHARS)
            .collect();
        out.push_str(&format!("\n{}. [{status}] {content}", index + 1));
    }
    if let Some(more) = open.len().checked_sub(TODO_REMINDER_MAX_ITEMS) {
        out.push_str(&format!("\n(+ {more} more open item(s) not listed)"));
    }
    out.push_str(
        "\nCheck each open item against the work already done, correct the list with `todo_write` (send the complete list), and continue any work that can proceed now.",
    );
    Some(out)
}

/// Joins the plain `Text` parts of a provider message (used by auto-titling).
fn message_text(message: &ProviderMessage) -> String {
    message
        .parts
        .iter()
        .filter_map(|p| match p {
            MessagePart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_developer_instructions(
    config: &ResolvedConfig,
    workspace_root: &std::path::Path,
    memory: &str,
) -> String {
    let mut out = format!(
        "You are Tekvra, a native Rust coding agent operating in workspace `{}`.\nPrefer concise, verified changes backed by concrete tool outputs.",
        workspace_root.display()
    );
    if !config.instructions.is_empty() {
        out.push_str("\n\nRepository instructions (`AGENTS.md`):\n");
        for doc in &config.instructions {
            out.push_str(doc.content.trim());
            out.push('\n');
        }
    }
    // Cross-session project memory: fixed position after workspace instructions, content is
    // the exact file bytes read once at spawn — stable prefix for the prompt cache.
    if !memory.is_empty() {
        out.push_str("\n\n## Project memory\n");
        out.push_str(memory.trim_end());
        out.push('\n');
    }
    // Deterministic skill metadata: name-sorted and deduped with bounded descriptions so the
    // developer-instruction prefix stays byte-stable for prompt caching.
    if let Some(roster) = render_roster(&config.skills) {
        out.push_str("\n\n");
        out.push_str(&roster);
    }
    out
}
