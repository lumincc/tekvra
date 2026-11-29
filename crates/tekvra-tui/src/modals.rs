//! Modal overlays for scope-ladder approvals, `/tasks` (`Ctrl-X`) subagent navigation & live steering,
//! `/search` FTS5 history picker, and workspace file-revert preview.

use std::collections::BTreeMap;

use tekvra_core::{FrameSnapshot, SubagentEntry};
use tekvra_protocol::{
    ApprovalPrompt, ApprovalResolution, GrantLifetime, InputDeliveryMode, PermissionMode,
    QueueEdit, QueuedPrompt, RevertScope, TokenUsage,
};
use tekvra_storage::{FilePreImage, HistorySearchHit, SessionSummary, SnapshotManifest};

/// Maximum number of body lines the `/context` inspector renders.
pub const CONTEXT_OVERLAY_MAX_LINES: usize = 40;

/// Maximum number of combined permission rules and grants the `/permissions` inspector lists
/// before collapsing the remainder into `… N more`.
pub const PERMISSIONS_OVERLAY_MAX_ENTRIES: usize = 40;

/// Read-only `/context` inspector state assembled from the last `FrameSnapshot`.
#[derive(Debug, Clone)]
pub struct ContextOverlayState {
    /// Active session id (footer).
    pub session_id: String,
    /// Active `provider/model` spec.
    pub model: String,
    /// Context window of the active model in tokens.
    pub context_window: u64,
    /// Snapshot captured at the last request boundary, if any request ran yet.
    pub frame: Option<FrameSnapshot>,
    /// Compaction trigger fraction of the context window (`CompactionConfig.window_fraction`).
    pub window_fraction: f64,
    /// Explicit compaction token ceiling overriding the fraction, when configured.
    pub max_tokens_override: Option<u64>,
}

impl ContextOverlayState {
    /// Renders the bounded inspector body (`≤ 40` lines).
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("model: {}", self.model),
            format!("context window: {} tokens", self.context_window),
        ];
        match &self.frame {
            None => lines.push(
                "no request yet — the frame snapshot appears after the first model request."
                    .to_string(),
            ),
            Some(frame) => {
                lines.push(format!(
                    "developer prefix: {} B (hash {})",
                    frame.developer_prefix_bytes,
                    short_hash(&frame.developer_hash)
                ));
                lines.push(format!(
                    "tools: {} B · family {} (hash {})",
                    frame.tools_bytes,
                    if frame.uses_apply_patch {
                        "apply_patch"
                    } else {
                        "file_edit"
                    },
                    short_hash(&frame.tools_hash)
                ));
                lines.push(format!(
                    "messages: {} · {} B",
                    frame.message_count, frame.message_bytes
                ));
                let share = if self.context_window > 0 {
                    format!(
                        "{:.1}% of window",
                        frame.estimated_tokens as f64 / self.context_window as f64 * 100.0
                    )
                } else {
                    "window unknown".to_string()
                };
                lines.push(format!(
                    "estimated tokens: {} · {share}",
                    frame.estimated_tokens
                ));
                lines.push(self.compaction_line());
                lines.push(format!("generation: {}", frame.generation));
            }
        }
        lines.push(format!("session: {}", self.session_id));
        lines.truncate(CONTEXT_OVERLAY_MAX_LINES);
        lines
    }

    fn compaction_line(&self) -> String {
        if let Some(over) = self.max_tokens_override {
            return format!(
                "compaction trigger: {over} tokens (explicit ceiling, {:.0}% window fraction ignored)",
                self.window_fraction * 100.0
            );
        }
        if self.context_window == 0 {
            return "compaction trigger: unknown (no context window)".to_string();
        }
        let trigger = (self.context_window as f64 * self.window_fraction).round() as u64;
        format!(
            "compaction trigger: {trigger} tokens ({:.0}% of window)",
            self.window_fraction * 100.0
        )
    }
}

fn short_hash(hash: &str) -> String {
    if hash.is_empty() {
        "—".to_string()
    } else {
        hash.chars().take(8).collect()
    }
}

/// Read-only `/usage` inspector state: the live session ledger plus the host's global rollup.
#[derive(Debug, Clone)]
pub struct UsageOverlayState {
    /// Active session id.
    pub session_id: String,
    /// Active `provider/model` spec.
    pub model: String,
    /// Context window of the active model in tokens.
    pub context_window: u64,
    /// Session-cumulative token/cost ledger.
    pub usage: TokenUsage,
    /// Host-rendered global rollup (`tekvra usage` rows, already capped with a footer).
    pub global_report: String,
}

impl UsageOverlayState {
    /// Renders the session ledger followed by the global rollup.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let usage = &self.usage;
        let mut lines = vec![
            format!("session: {} · model {}", self.session_id, self.model),
            format!("input tokens: {}", usage.input_tokens),
            format!(
                "cached input: {} ({:.1}% cache hit)",
                usage.cached_input_tokens,
                usage.cache_hit_ratio() * 100.0
            ),
            format!("output tokens: {}", usage.output_tokens),
            format!("reasoning tokens: {}", usage.reasoning_tokens),
            format!("cost: ${:.4}", usage.cost_usd),
        ];
        if self.context_window > 0 {
            lines.push(format!(
                "context: {} / {} tokens ({:.1}%)",
                usage.input_tokens.min(self.context_window),
                self.context_window,
                usage.input_tokens.min(self.context_window) as f64 / self.context_window as f64
                    * 100.0
            ));
        } else {
            lines.push(format!("context: {} tokens", usage.input_tokens));
        }
        lines.push("global rollup (tekvra usage):".to_string());
        const MAX_REPORT_LINES: usize = 30;
        let report_lines: Vec<&str> = self.global_report.lines().collect();
        for line in report_lines.iter().take(MAX_REPORT_LINES) {
            lines.push((*line).to_string());
        }
        if report_lines.len() > MAX_REPORT_LINES {
            lines.push(format!(
                "… {} more rollup lines",
                report_lines.len() - MAX_REPORT_LINES
            ));
        }
        lines
    }
}

/// Host-composed `/permissions` report: pre-rendered rules, persisted grants, and trust state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionsReport {
    /// Effective `permissions.toml` rules as `"<action> <tool> `<pattern>` [<scope>]"`.
    pub rules: Vec<String>,
    /// Persisted grants for the canonical workspace as `"<lifetime> <scope>"`.
    pub grants: Vec<String>,
    /// `trusted <canonical root>` or `untrusted <canonical root>`.
    pub trust: String,
    /// Note shown when project rules/commands are withheld for an untrusted folder.
    pub untrusted_note: Option<String>,
}

/// Read-only `/permissions` inspector state: the host report plus the live permission mode.
#[derive(Debug, Clone)]
pub struct PermissionsOverlayState {
    /// Live permission mode mirrored from the session.
    pub mode: PermissionMode,
    /// Active `provider/model` spec.
    pub model: String,
    /// Host-composed rules/grants/trust report.
    pub report: PermissionsReport,
}

impl PermissionsOverlayState {
    /// Creates a [`PermissionsOverlayState`] from the live mode/model and a host report.
    #[must_use]
    pub fn new(mode: PermissionMode, model: String, report: PermissionsReport) -> Self {
        Self {
            mode,
            model,
            report,
        }
    }

    /// Renders the inspector body, listing at most
    /// [`PERMISSIONS_OVERLAY_MAX_ENTRIES`] rules and grants with an `… N more` tail.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("mode: {:?} · model {}", self.mode, self.model),
            if self.report.trust.is_empty() {
                "trust: unknown (no permissions hook attached by the host)".to_string()
            } else {
                format!("trust: {}", self.report.trust)
            },
        ];
        if let Some(note) = &self.report.untrusted_note {
            lines.push(format!("note: {note}"));
        }
        lines.push(format!("rules ({}):", self.report.rules.len()));
        let mut budget = PERMISSIONS_OVERLAY_MAX_ENTRIES;
        let mut listed = 0usize;
        for rule in &self.report.rules {
            if budget == 0 {
                break;
            }
            lines.push(format!("  {rule}"));
            budget -= 1;
            listed += 1;
        }
        lines.push(format!("grants ({}):", self.report.grants.len()));
        for grant in &self.report.grants {
            if budget == 0 {
                break;
            }
            lines.push(format!("  {grant}"));
            budget -= 1;
            listed += 1;
        }
        let total = self.report.rules.len() + self.report.grants.len();
        if total > listed {
            lines.push(format!("… {} more", total - listed));
        }
        lines
    }
}

/// Repository-discovered Markdown slash command (`/<name> [args]`) handed to the TUI host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownCommandSpec {
    /// Command name (`[a-z0-9_-]+` file stem).
    pub name: String,
    /// Optional frontmatter `description`.
    pub description: String,
    /// Optional frontmatter `argument-hint`.
    pub argument_hint: String,
    /// Markdown body with frontmatter stripped; `$ARGUMENTS` expands at submit.
    pub body: String,
    /// Origin (`"global"` or `"project"`).
    pub scope: String,
}

impl MarkdownCommandSpec {
    /// Completion/`/help` description with the argument hint appended when both exist.
    #[must_use]
    pub fn completion_description(&self) -> String {
        if self.description.trim().is_empty() {
            self.argument_hint.trim().to_string()
        } else if self.argument_hint.trim().is_empty() {
            self.description.trim().to_string()
        } else {
            format!(
                "{} ({})",
                self.description.trim(),
                self.argument_hint.trim()
            )
        }
    }
}

/// Replaces every `$ARGUMENTS` in `body` with the raw argument string (empty → empty string).
#[must_use]
pub fn expand_markdown_body(body: &str, args: &str) -> String {
    body.replace("$ARGUMENTS", args)
}

/// Interactive state for the narrow-to-broad scope-ladder permission approval dialog.
#[derive(Debug, Clone)]
pub struct ApprovalModalState {
    /// Pending approval prompt from `tekvra-core`.
    pub prompt: ApprovalPrompt,
    /// Selected rung index in `prompt.ladder`.
    pub selected_rung: usize,
    /// Selected persistence lifetime (`Once`, `Conversation`, `Project`, `Global`).
    pub lifetime: GrantLifetime,
    /// True when the user selected a persistent broad grant and must confirm a second time.
    pub awaiting_broad_confirmation: bool,
}

impl ApprovalModalState {
    /// Creates an [`ApprovalModalState`] defaulting to rung `0` (narrowest exact scope) and `GrantLifetime::Once`.
    #[must_use]
    pub fn new(prompt: ApprovalPrompt) -> Self {
        Self {
            prompt,
            selected_rung: 0,
            lifetime: GrantLifetime::Once,
            awaiting_broad_confirmation: false,
        }
    }

    /// Moves selection to the next broader scope rung (if allowed).
    pub fn next_rung(&mut self) {
        if !self.prompt.ladder.is_empty() {
            self.selected_rung = (self.selected_rung + 1) % self.prompt.ladder.len();
            self.awaiting_broad_confirmation = false;
        }
    }

    /// Moves selection to the previous narrower scope rung.
    pub fn prev_rung(&mut self) {
        if !self.prompt.ladder.is_empty() {
            self.selected_rung = if self.selected_rung == 0 {
                self.prompt.ladder.len() - 1
            } else {
                self.selected_rung - 1
            };
            self.awaiting_broad_confirmation = false;
        }
    }

    /// Cycles persistence lifetime (`Once` -> `Conversation` -> `Project` -> `Global`),
    /// staying locked to `Once` when `prompt.once_only == true`!
    pub fn cycle_lifetime(&mut self) {
        if self.prompt.once_only {
            self.lifetime = GrantLifetime::Once;
            return;
        }
        self.lifetime = match self.lifetime {
            GrantLifetime::Once => GrantLifetime::Conversation,
            GrantLifetime::Conversation => GrantLifetime::Project,
            GrantLifetime::Project => GrantLifetime::Global,
            GrantLifetime::Global => GrantLifetime::Once,
        };
        self.awaiting_broad_confirmation = false;
    }

    /// Returns whether the currently selected `(rung, lifetime)` requires secondary broad-grant confirmation.
    #[must_use]
    pub fn requires_secondary_confirm(&self) -> bool {
        self.lifetime != GrantLifetime::Once
            && self
                .prompt
                .ladder
                .get(self.selected_rung)
                .is_some_and(|r| r.broad_grant)
    }

    /// Attempts to approve the current selection:
    /// - If secondary broad confirmation is required and not yet shown, enters `awaiting_broad_confirmation = true` and returns `None`.
    /// - Otherwise returns `Some(ApprovalResolution::Approve { .. })`.
    pub fn confirm_approve(&mut self) -> Option<ApprovalResolution> {
        if self.requires_secondary_confirm() && !self.awaiting_broad_confirmation {
            self.awaiting_broad_confirmation = true;
            return None;
        }
        let scope = self
            .prompt
            .ladder
            .get(self.selected_rung)
            .map(|r| r.scope.clone());
        Some(ApprovalResolution::Approve {
            scope,
            lifetime: self.lifetime,
            confirmed_broad: self.awaiting_broad_confirmation,
        })
    }

    /// Denies the pending prompt.
    #[must_use]
    pub fn deny(&self) -> ApprovalResolution {
        ApprovalResolution::Deny {
            reason: Some("Denied by user in TUI approval dialog.".to_string()),
        }
    }
}

/// Interactive state for the `/tasks` (`Ctrl-X`) subagent view switcher and live steerer.
#[derive(Debug, Clone)]
pub struct TasksOverlayState {
    /// Entry `0` is `[Main Session]`; `1..=entries.len()` correspond to `entries[idx - 1]`.
    pub entries: Vec<SubagentEntry>,
    /// Currently highlighted row (`0` = Main Session).
    pub selected_index: usize,
    /// Optional inline steering message being typed for the highlighted subagent.
    pub steer_input: String,
    /// Selected steering delivery mode (`Guide` or `Replace`).
    pub steer_delivery: InputDeliveryMode,
}

impl TasksOverlayState {
    /// Creates a [`TasksOverlayState`] from live subagent entries.
    #[must_use]
    pub fn new(entries: Vec<SubagentEntry>) -> Self {
        Self {
            entries,
            selected_index: 0,
            steer_input: String::new(),
            steer_delivery: InputDeliveryMode::Guide,
        }
    }

    /// Total rows including row `0` (`[Main Session]`).
    #[must_use]
    pub fn total_rows(&self) -> usize {
        1 + self.entries.len()
    }

    /// Moves cursor down.
    pub fn next(&mut self) {
        self.selected_index = (self.selected_index + 1) % self.total_rows();
    }

    /// Moves cursor up.
    pub fn prev(&mut self) {
        self.selected_index = if self.selected_index == 0 {
            self.total_rows() - 1
        } else {
            self.selected_index - 1
        };
    }

    /// Returns the selected `task_id` (`None` when `[Main Session]` row `0` is selected).
    #[must_use]
    pub fn selected_task_id(&self) -> Option<&str> {
        if self.selected_index == 0 {
            None
        } else {
            self.entries
                .get(self.selected_index - 1)
                .map(|e| e.task_id.as_str())
        }
    }

    /// Toggles steering mode between `Guide` and `Replace`.
    pub fn toggle_delivery_mode(&mut self) {
        self.steer_delivery = match self.steer_delivery {
            InputDeliveryMode::Guide | InputDeliveryMode::Next => InputDeliveryMode::Replace,
            InputDeliveryMode::Replace => InputDeliveryMode::Guide,
        };
    }
}

/// Interactive state for the `/search` FTS5 history session picker.
#[derive(Debug, Clone)]
pub struct SearchOverlayState {
    /// Search query string.
    pub query: String,
    /// Ranked FTS5 matches.
    pub hits: Vec<HistorySearchHit>,
    /// Highlighted match index.
    pub selected: usize,
}

/// Single file entry shown in the `/revert` workspace preview dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertPreviewItem {
    /// Workspace-relative path.
    pub path: String,
    /// Human-readable restoration action (`"delete newly created file"` or `"restore pre-turn content"`).
    pub action: String,
}

/// Interactive state for the `/revert` confirmation & file-restoration preview modal.
#[derive(Debug, Clone)]
pub struct RevertOverlayState {
    /// Target turn id to revert from.
    pub target_turn_id: String,
    /// Selected revert scope (`ConversationAndFiles`, `FilesOnly`, `ConversationOnly`).
    pub scope: RevertScope,
    /// Preview of affected workspace files derived from `SnapshotManifest`s.
    pub affected_files: Vec<RevertPreviewItem>,
}

impl RevertOverlayState {
    /// Builds a [`RevertOverlayState`] from the session's recorded [`SnapshotManifest`]s for `reverted_turn_ids`.
    #[must_use]
    pub fn from_manifests(
        target_turn_id: String,
        manifests: &[SnapshotManifest],
        reverted_turn_ids: &[String],
    ) -> Self {
        let mut seen = std::collections::BTreeMap::new();
        for m in manifests
            .iter()
            .rev()
            .filter(|m| reverted_turn_ids.iter().any(|t| t == &m.turn_id))
        {
            for (path, pre) in &m.entries {
                let desc = match pre {
                    FilePreImage::Absent => "delete newly created file".to_string(),
                    FilePreImage::Existed { sha256, .. } => {
                        format!(
                            "restore pre-turn snapshot ({})",
                            &sha256[..8.min(sha256.len())]
                        )
                    }
                };
                seen.insert(path.clone(), desc);
            }
        }
        let affected_files = seen
            .into_iter()
            .map(|(path, action)| RevertPreviewItem { path, action })
            .collect();
        Self {
            target_turn_id,
            scope: RevertScope::ConversationAndFiles,
            affected_files,
        }
    }

    /// Cycles between `ConversationAndFiles` -> `FilesOnly` -> `ConversationOnly`.
    pub fn cycle_scope(&mut self) {
        self.scope = match self.scope {
            RevertScope::ConversationAndFiles => RevertScope::FilesOnly,
            RevertScope::FilesOnly => RevertScope::ConversationOnly,
            RevertScope::ConversationOnly => RevertScope::ConversationAndFiles,
        };
    }
}

/// Interactive state for the `/sessions` (`/resume`) recent-session browser modal.
#[derive(Debug, Clone)]
pub struct SessionsOverlayState {
    /// Indexed sessions ordered by `updated_at DESC`.
    pub sessions: Vec<SessionSummary>,
    /// Highlighted session row.
    pub selected: usize,
    /// When `true`, `Enter` forks a new child session instead of resuming in place.
    pub fork_mode: bool,
}

impl SessionsOverlayState {
    /// Creates a [`SessionsOverlayState`] from indexed sessions.
    #[must_use]
    pub fn new(sessions: Vec<SessionSummary>) -> Self {
        Self {
            sessions,
            selected: 0,
            fork_mode: false,
        }
    }

    /// Moves selection down.
    pub fn next(&mut self) {
        if !self.sessions.is_empty() {
            self.selected = (self.selected + 1) % self.sessions.len();
        }
    }

    /// Moves selection up.
    pub fn prev(&mut self) {
        if !self.sessions.is_empty() {
            self.selected = if self.selected == 0 {
                self.sessions.len() - 1
            } else {
                self.selected - 1
            };
        }
    }

    /// Toggles between `Resume` (`fork_mode = false`) and `Fork` (`fork_mode = true`).
    pub fn toggle_fork_mode(&mut self) {
        self.fork_mode = !self.fork_mode;
    }

    /// Returns the highlighted session identifier, if any.
    #[must_use]
    pub fn selected_session_id(&self) -> Option<&str> {
        self.sessions.get(self.selected).map(|s| s.id.as_str())
    }
}

/// Inline editor draft for one queued prompt in the `/queue` overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEditDraft {
    /// Id of the prompt being edited.
    pub id: String,
    /// Editable text buffer.
    pub buffer: String,
    /// UTF-8 char-aligned byte cursor position within `buffer`.
    pub cursor: usize,
}

impl QueueEditDraft {
    /// Starts editing `text` for prompt `id`, with the cursor at the end.
    #[must_use]
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        let buffer = text.into();
        let cursor = buffer.len();
        Self {
            id: id.into(),
            buffer,
            cursor,
        }
    }

    /// Inserts `ch` at the cursor and advances past it.
    pub fn insert_char(&mut self, ch: char) {
        let pos = self.cursor.min(self.buffer.len());
        let pos = floor_char_boundary(&self.buffer, pos);
        self.buffer.insert(pos, ch);
        self.cursor = pos + ch.len_utf8();
    }

    /// Removes the character before the cursor, if any.
    pub fn backspace(&mut self) {
        let pos = floor_char_boundary(&self.buffer, self.cursor.min(self.buffer.len()));
        if let Some((start, _)) = self.buffer[..pos].char_indices().next_back() {
            self.buffer.remove(start);
            self.cursor = start;
        }
    }

    /// Removes the character after the cursor, if any.
    pub fn delete(&mut self) {
        let pos = floor_char_boundary(&self.buffer, self.cursor.min(self.buffer.len()));
        if self.buffer[pos..].chars().next().is_some() {
            self.buffer.remove(pos);
        }
    }

    /// Moves the cursor one character left.
    pub fn move_left(&mut self) {
        let pos = floor_char_boundary(&self.buffer, self.cursor.min(self.buffer.len()));
        if let Some((start, _)) = self.buffer[..pos].char_indices().next_back() {
            self.cursor = start;
        }
    }

    /// Moves the cursor one character right.
    pub fn move_right(&mut self) {
        let pos = floor_char_boundary(&self.buffer, self.cursor.min(self.buffer.len()));
        if let Some(ch) = self.buffer[pos..].chars().next() {
            self.cursor = pos + ch.len_utf8();
        }
    }

    /// Moves the cursor to the start of the buffer.
    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    /// Moves the cursor to the end of the buffer.
    pub fn move_end(&mut self) {
        self.cursor = self.buffer.len();
    }

    /// Returns the `Edit` request for the current buffer, or `None` when the trimmed text is
    /// empty (an empty prompt is never saved).
    #[must_use]
    pub fn save(&self) -> Option<QueueEdit> {
        let text = self.buffer.trim();
        (!text.is_empty()).then(|| QueueEdit::Edit {
            id: self.id.clone(),
            text: text.to_string(),
        })
    }
}

fn floor_char_boundary(text: &str, mut pos: usize) -> usize {
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Interactive state for the `/queue` message-queue overlay.
#[derive(Debug, Clone)]
pub struct QueueOverlayState {
    /// Full ordered queue snapshot mirrored from the session.
    pub items: Vec<QueuedPrompt>,
    /// Highlighted row.
    pub selected: usize,
    /// Inline editor for the selected prompt, when open.
    pub editing: Option<QueueEditDraft>,
}

impl QueueOverlayState {
    /// Creates a [`QueueOverlayState`] from the current queue snapshot.
    #[must_use]
    pub fn new(items: Vec<QueuedPrompt>) -> Self {
        Self {
            items,
            selected: 0,
            editing: None,
        }
    }

    /// Applies a fresh full snapshot, clamping the selection and dropping an editor whose prompt
    /// is no longer queued.
    pub fn apply_snapshot(&mut self, items: Vec<QueuedPrompt>) {
        self.items = items;
        if self
            .editing
            .as_ref()
            .is_some_and(|draft| !self.items.iter().any(|item| item.id == draft.id))
        {
            self.editing = None;
        }
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.items.len() {
            self.selected = self.items.len() - 1;
        }
    }

    /// Returns the highlighted prompt, if any.
    #[must_use]
    pub fn selected_item(&self) -> Option<&QueuedPrompt> {
        self.items.get(self.selected)
    }

    /// Moves the selection down (wrapping).
    pub fn next(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1) % self.items.len();
        }
    }

    /// Moves the selection up (wrapping).
    pub fn prev(&mut self) {
        if !self.items.is_empty() {
            self.selected = if self.selected == 0 {
                self.items.len() - 1
            } else {
                self.selected - 1
            };
        }
    }

    /// Opens the inline editor on the selected prompt; `false` when the queue is empty.
    pub fn begin_edit(&mut self) -> bool {
        let Some(item) = self.selected_item() else {
            return false;
        };
        self.editing = Some(QueueEditDraft::new(item.id.clone(), item.text.clone()));
        true
    }

    /// Moves the selected prompt one position up (no-op at the top).
    #[must_use]
    pub fn move_up(&self) -> Option<QueueEdit> {
        if self.selected == 0 {
            return None;
        }
        let item = self.selected_item()?;
        Some(QueueEdit::Move {
            id: item.id.clone(),
            position: u32::try_from(self.selected - 1).ok()?,
        })
    }

    /// Moves the selected prompt one position down (no-op at the bottom).
    #[must_use]
    pub fn move_down(&self) -> Option<QueueEdit> {
        if self.selected + 1 >= self.items.len() {
            return None;
        }
        let item = self.selected_item()?;
        Some(QueueEdit::Move {
            id: item.id.clone(),
            position: u32::try_from(self.selected + 1).ok()?,
        })
    }

    /// Removes the selected prompt.
    #[must_use]
    pub fn remove_selected(&self) -> Option<QueueEdit> {
        let item = self.selected_item()?;
        Some(QueueEdit::Remove {
            id: item.id.clone(),
        })
    }

    /// Toggles the selected prompt's held flag.
    #[must_use]
    pub fn toggle_held_selected(&self) -> Option<QueueEdit> {
        let item = self.selected_item()?;
        Some(QueueEdit::SetHeld {
            id: item.id.clone(),
            held: !item.held,
        })
    }

    /// Sends the selected prompt now.
    #[must_use]
    pub fn send_now_selected(&self) -> Option<QueueEdit> {
        let item = self.selected_item()?;
        Some(QueueEdit::SendNow {
            id: item.id.clone(),
        })
    }
}

/// Kind of active inline composer completion popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    /// Leading `/command` completion.
    SlashCommand,
    /// `@path/to/file` workspace file mention completion.
    WorkspaceFile,
    /// `<name>` argument completion directly following `/skill`.
    SkillName,
}

/// Single ranked candidate in [`CompletionPopupState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCandidate {
    /// Text inserted in place of `input_buffer[token_start..token_end]`.
    pub replacement: String,
    /// Display label (`"/model"` or `"@crates/tekvra-core/src/lib.rs"`).
    pub label: String,
    /// Short description shown next to `label`.
    pub description: String,
    /// Relevance score (higher is better).
    pub score: u32,
}

/// Inline composer fuzzy-completion popup state (`/` commands and `@file` mentions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionPopupState {
    /// Trigger kind (`SlashCommand` or `WorkspaceFile`).
    pub kind: CompletionKind,
    /// UTF-8 byte start of the active token (`/` or `@`).
    pub token_start: usize,
    /// UTF-8 byte end of the active token (`cursor_byte_pos`).
    pub token_end: usize,
    /// Raw query after `/` or `@`.
    pub query: String,
    /// Ranked completion candidates.
    pub candidates: Vec<CompletionCandidate>,
    /// Currently highlighted candidate index.
    pub selected: usize,
    /// True once the user explicitly navigated candidates via `Up`/`Down`.
    pub navigated: bool,
}

impl CompletionPopupState {
    /// Moves highlight to the next candidate.
    pub fn next(&mut self) {
        if !self.candidates.is_empty() {
            self.selected = (self.selected + 1) % self.candidates.len();
            self.navigated = true;
        }
    }

    /// Moves highlight to the previous candidate.
    pub fn prev(&mut self) {
        if !self.candidates.is_empty() {
            self.selected = if self.selected == 0 {
                self.candidates.len() - 1
            } else {
                self.selected - 1
            };
            self.navigated = true;
        }
    }

    /// Returns the currently highlighted candidate.
    #[must_use]
    pub fn selected_candidate(&self) -> Option<&CompletionCandidate> {
        self.candidates.get(self.selected)
    }
}

/// One built-in slash command: `(name, argument usage, description)`. The empty argument usage
/// means the command takes none.
pub type BuiltinSlashCommand = (&'static str, &'static str, &'static str);

/// Single roster of built-in slash commands, rendered by both `/help` and `/` completion.
pub const BUILTIN_SLASH_COMMANDS: &[BuiltinSlashCommand] = &[
    ("help", "", "Show available slash commands and shortcuts"),
    (
        "model",
        "[provider/model]",
        "Switch active provider/model (bare /model opens picker)",
    ),
    (
        "mode",
        "<plan|readonly|build|auto|yolo>",
        "Switch permission mode",
    ),
    ("sessions", "", "Browse recent sessions to resume or fork"),
    (
        "resume",
        "[id]",
        "Open interactive session picker or resume ID",
    ),
    (
        "fork",
        "<id> [turn]",
        "Fork a new branch from a session ID (/fork <id> [turn])",
    ),
    (
        "undo",
        "",
        "Undo the most recent user turn (files + transcript)",
    ),
    (
        "compact",
        "",
        "Manually compact context and show token delta",
    ),
    ("skill", "<name> [prompt]", "Inject a discovered SKILL.md"),
    (
        "trust",
        "[status|allow|revoke]",
        "Inspect or toggle workspace folder trust",
    ),
    (
        "copy",
        "[code|all]",
        "Copy latest reply/code block (OSC-52)",
    ),
    (
        "memory",
        "[edit]",
        "Print the project memory path and content",
    ),
    ("tasks", "", "Switch or steer active subagents (Ctrl-X)"),
    (
        "queue",
        "[text]",
        "Review, edit, reorder, hold, or send queued prompts (Ctrl-N adds)",
    ),
    (
        "mcp",
        "[status | login <server> | logout <server>]",
        "Show connected MCP servers and tools",
    ),
    (
        "review",
        "[uncommitted|base <branch>|commit <sha>]",
        "Run read-only code review over Git diffs",
    ),
    (
        "goal",
        "<cond|clear>",
        "Set or clear autonomous completion condition",
    ),
    (
        "search",
        "<query>",
        "Full-text search across session history",
    ),
    (
        "revert",
        "<turn_id>",
        "Preview and revert conversation/files to turn",
    ),
    (
        "reload",
        "",
        "Hot-reload Luau plugins and rediscover skills",
    ),
    (
        "context",
        "",
        "Inspect the frame composition and estimated context tokens",
    ),
    (
        "usage",
        "",
        "Show the session token/cost ledger and the global rollup",
    ),
    (
        "permissions",
        "",
        "Show the permission mode, rules, grants, and folder trust",
    ),
    ("quit", "", "Exit Tekvra TUI"),
];

/// Returns `true` if `rel_path` points into `.git` or a sensitive credential file that MUST
/// never surface in `@file` TUI completions.
#[must_use]
pub fn is_excluded_mention_path(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    for seg in normalized.split('/') {
        if seg == ".git" {
            return true;
        }
    }
    let file_name = normalized
        .rsplit('/')
        .next()
        .unwrap_or(&normalized)
        .to_ascii_lowercase();
    file_name == ".env"
        || (file_name.starts_with(".env.")
            && !matches!(
                file_name.as_str(),
                ".env.example" | ".env.sample" | ".env.template"
            ))
        || PathHasSecretExt::matches(&file_name)
        || matches!(
            file_name.as_str(),
            "id_rsa" | "id_ed25519" | "id_ecdsa" | ".npmrc" | ".pypirc" | ".netrc"
        )
}

struct PathHasSecretExt;

impl PathHasSecretExt {
    fn matches(lower_file_name: &str) -> bool {
        lower_file_name.ends_with(".pem")
            || lower_file_name.ends_with(".key")
            || lower_file_name.ends_with(".p12")
            || lower_file_name.ends_with(".pfx")
    }
}

/// Computes the inline fuzzy-completion popup for `input[..cursor_byte_pos]`, if the cursor is
/// currently positioned inside a leading `/command` token, an `@file` mention token, or a
/// `<name>` argument token directly following `/skill`.
#[must_use]
pub fn build_completion_popup(
    input: &str,
    cursor_byte_pos: usize,
    workspace_files: &[String],
    extra_slash_commands: &[(String, String)],
    skills: &[(String, String)],
    max_items: usize,
) -> Option<CompletionPopupState> {
    let pos = cursor_byte_pos.min(input.len());
    if !input.is_char_boundary(pos) {
        return None;
    }
    let before = &input[..pos];
    let token_start = before.rfind(char::is_whitespace).map_or(0, |idx| {
        idx + before[idx..].chars().next().map_or(1, char::len_utf8)
    });
    let token = &before[token_start..pos];

    // 0. `/skill <name>` argument completion (second token right after the `/skill` command)
    if token_start > 0 {
        let before_token = before[..token_start].trim_end();
        if before_token == "/skill" {
            let query = token.to_ascii_lowercase();
            let mut candidates = Vec::new();
            for (name, description) in skills {
                if let Some(score) = fuzzy_score_token(name, &query) {
                    candidates.push(CompletionCandidate {
                        replacement: name.clone(),
                        label: name.clone(),
                        description: description.clone(),
                        score,
                    });
                }
            }
            candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
            candidates.truncate(max_items.max(1));
            if candidates.is_empty() {
                return None;
            }
            return Some(CompletionPopupState {
                kind: CompletionKind::SkillName,
                token_start,
                token_end: pos,
                query,
                candidates,
                selected: 0,
                navigated: false,
            });
        }
    }

    // 1. Leading `/command` completion (only when `/` starts at byte 0 with no whitespace yet)
    if token_start == 0
        && let Some(query) = token.strip_prefix('/')
        && !query.contains('/')
    {
        let mut candidates = Vec::new();
        for &(name, args, desc) in BUILTIN_SLASH_COMMANDS {
            if let Some(score) = fuzzy_score_token(name, query) {
                candidates.push(CompletionCandidate {
                    replacement: format!("/{name} "),
                    label: format!("/{name}"),
                    description: if args.is_empty() {
                        desc.to_string()
                    } else {
                        format!("{desc} ({args})")
                    },
                    score,
                });
            }
        }
        for (name, desc) in extra_slash_commands {
            if BUILTIN_SLASH_COMMANDS.iter().any(|(b, _, _)| b == name) {
                continue;
            }
            if let Some(score) = fuzzy_score_token(name, query) {
                candidates.push(CompletionCandidate {
                    replacement: format!("/{name} "),
                    label: format!("/{name}"),
                    description: if desc.trim().is_empty() {
                        "Luau plugin command".to_string()
                    } else {
                        desc.clone()
                    },
                    score,
                });
            }
        }
        candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
        candidates.truncate(max_items.max(1));
        if candidates.is_empty() {
            return None;
        }
        return Some(CompletionPopupState {
            kind: CompletionKind::SlashCommand,
            token_start,
            token_end: pos,
            query: query.to_string(),
            candidates,
            selected: 0,
            navigated: false,
        });
    }

    // 2. `@file` workspace path completion
    if let Some(query) = token.strip_prefix('@') {
        let mut candidates = Vec::new();
        for raw_path in workspace_files {
            if is_excluded_mention_path(raw_path) {
                continue;
            }
            let file_name = raw_path.rsplit('/').next().unwrap_or(raw_path.as_str());
            let path_score = fuzzy_score_token(raw_path, query);
            let name_bonus = fuzzy_score_token(file_name, query).map_or(0, |s| s / 2);
            if let Some(base) = path_score {
                candidates.push(CompletionCandidate {
                    replacement: format!("@{raw_path} "),
                    label: format!("@{raw_path}"),
                    description: "workspace file".to_string(),
                    score: base.saturating_add(name_bonus),
                });
            }
        }
        candidates.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.label.len().cmp(&b.label.len()))
                .then_with(|| a.label.cmp(&b.label))
        });
        candidates.truncate(max_items.max(1));
        if candidates.is_empty() {
            return None;
        }
        return Some(CompletionPopupState {
            kind: CompletionKind::WorkspaceFile,
            token_start,
            token_end: pos,
            query: query.to_string(),
            candidates,
            selected: 0,
            navigated: false,
        });
    }

    None
}

/// Interactive fuzzy-filterable `/model` picker modal opened when `/model` is submitted bare.
#[derive(Debug, Clone)]
pub struct ModelPickerState {
    /// All selectable models as `(spec, description)` pairs.
    pub all_models: Vec<(String, String)>,
    /// Active fuzzy filter query typed by the user.
    pub query: String,
    /// Highlighted index within the filtered list.
    pub selected: usize,
}

impl ModelPickerState {
    /// Creates a [`ModelPickerState`] over `all_models`.
    #[must_use]
    pub fn new(all_models: Vec<(String, String)>) -> Self {
        Self {
            all_models,
            query: String::new(),
            selected: 0,
        }
    }

    /// Fuzzy-filtered `(spec, description)` candidates in score order.
    #[must_use]
    pub fn filtered(&self) -> Vec<(String, String)> {
        let mut scored: Vec<(u32, (String, String))> = self
            .all_models
            .iter()
            .filter_map(|(spec, desc)| {
                fuzzy_score_token(spec, &self.query)
                    .map(|score| (score, (spec.clone(), desc.clone())))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));
        scored.into_iter().map(|(_, m)| m).collect()
    }

    /// Moves highlight down within the filtered list.
    pub fn next(&mut self) {
        let len = self.filtered().len();
        if len > 0 {
            self.selected = (self.selected + 1) % len;
        }
    }

    /// Moves highlight up within the filtered list.
    pub fn prev(&mut self) {
        let len = self.filtered().len();
        if len > 0 {
            self.selected = if self.selected == 0 {
                len - 1
            } else {
                self.selected - 1
            };
        }
    }

    /// Appends `ch` to the filter query (resets selection to the top match).
    pub fn push_filter_char(&mut self, ch: char) {
        self.query.push(ch);
        self.selected = 0;
    }

    /// Removes the last character from the filter query.
    pub fn pop_filter_char(&mut self) {
        self.query.pop();
        self.selected = 0;
    }

    /// Returns the currently highlighted `provider/model` spec.
    #[must_use]
    pub fn selected_model(&self) -> Option<String> {
        self.filtered()
            .get(self.selected)
            .map(|(spec, _)| spec.clone())
    }
}

/// Folder-trust action dispatched from the TUI `/trust` command to the host runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustUiCommand {
    /// Print whether the workspace root is trusted and what is withheld.
    Status,
    /// Grant canonical folder trust for the workspace root.
    Allow,
    /// Revoke canonical folder trust for the workspace root.
    Revoke,
}

fn fuzzy_score_token(candidate: &str, query: &str) -> Option<u32> {
    if query.is_empty() {
        return Some(10);
    }
    let cand_lower = candidate.to_ascii_lowercase();
    let q_lower = query.to_ascii_lowercase();

    if cand_lower == q_lower {
        return Some(2_000);
    }
    if cand_lower.starts_with(&q_lower) {
        let penalty = u32::try_from(cand_lower.len().min(200)).unwrap_or(200);
        return Some(1_500_u32.saturating_sub(penalty));
    }
    if let Some(pos) = cand_lower.find(&q_lower) {
        let penalty = u32::try_from(pos.min(300)).unwrap_or(300);
        return Some(1_000_u32.saturating_sub(penalty));
    }

    // Subsequence match with boundary bonus (`/`, `_`, `-`, `.`)
    let mut q_chars = q_lower.chars().peekable();
    let mut prev_boundary = true;
    let mut boundary_hits = 0_u32;
    for ch in cand_lower.chars() {
        if q_chars.peek() == Some(&ch) {
            let _ = q_chars.next();
            if prev_boundary {
                boundary_hits = boundary_hits.saturating_add(25);
            }
        }
        prev_boundary = matches!(ch, '/' | '_' | '-' | '.');
    }
    if q_chars.peek().is_none() {
        let len_penalty = u32::try_from(cand_lower.len().min(150)).unwrap_or(150);
        Some(
            300_u32
                .saturating_add(boundary_hits)
                .saturating_sub(len_penalty),
        )
    } else {
        None
    }
}

/// Interactive state for the `question` tool modal (`SessionEvent::UserInputRequested`).
#[derive(Debug, Clone)]
pub struct QuestionModalState {
    /// Correlating item id for `SessionCommand::ResolveUserInput`.
    pub item_id: String,
    /// Turn the question belongs to.
    pub turn_id: String,
    /// `(id, prompt)` pairs in asked order.
    pub questions: Vec<(String, String)>,
    /// Focused question row.
    pub selected: usize,
    /// Per-question draft answers (parallel to `questions`).
    pub drafts: Vec<String>,
}

impl QuestionModalState {
    /// Creates a [`QuestionModalState`] with one empty draft per question.
    #[must_use]
    pub fn new(item_id: String, turn_id: String, questions: Vec<(String, String)>) -> Self {
        let drafts = vec![String::new(); questions.len()];
        Self {
            item_id,
            turn_id,
            questions,
            selected: 0,
            drafts,
        }
    }

    /// Appends `ch` to the focused question's draft answer.
    pub fn type_char(&mut self, ch: char) {
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.push(ch);
        }
    }

    /// Removes the last character from the focused question's draft answer.
    pub fn backspace(&mut self) {
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.pop();
        }
    }

    /// Moves focus down, clamped at the last question.
    pub fn next(&mut self) {
        if self.selected + 1 < self.questions.len() {
            self.selected += 1;
        }
    }

    /// Moves focus up, clamped at the first question.
    pub fn prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    /// Builds the `question id -> answer strings` map (empty drafts skipped so the
    /// model sees unanswered questions rather than empty noise).
    #[must_use]
    pub fn answers(&self) -> BTreeMap<String, Vec<String>> {
        let mut map = BTreeMap::new();
        for ((id, _), draft) in self.questions.iter().zip(&self.drafts) {
            let trimmed = draft.trim();
            if !trimmed.is_empty() {
                map.insert(id.clone(), vec![trimmed.to_string()]);
            }
        }
        map
    }
}
