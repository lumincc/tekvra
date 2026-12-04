//! Append-only `Frame` engine, `SessionHandle` actor loop (`Next` / `Guide` / `Replace`),
//! Caudra-style automatic steering nudges, durable steerable `task` subagents,
//! tool-less `/goal` transcript evaluator, and read-only `/review` workflow.

pub mod context;
pub mod frame;
pub mod goal_and_review;
pub mod hooks;
pub mod queue;
pub mod session;
pub mod skills;
pub mod steering;
pub mod subagents;
pub mod worktree;

use thiserror::Error;

pub use context::{
    AttachmentExpansion, MAX_IMAGE_BYTES, MAX_IMAGES_PER_TURN, MAX_TEXT_FILE_BYTES,
    MAX_TURN_TEXT_BYTES, SkillInvocation, expand_prompt_attachments, expand_skill_invocation,
};
pub use frame::{CompactionConfig, Frame, FrameSnapshot};
pub use goal_and_review::{
    GoalVerdict, ReviewOutcome, ReviewTarget, collect_review_diff, evaluate_goal, run_code_review,
};
pub use hooks::{HookEvent, HookEventPayload, HookOutcome};
pub use queue::{MessageQueue, QueueError};
pub use session::{
    PluginToolExecutor, SessionBootstrap, SessionHandle, SessionRuntimeState,
    USER_SHELL_OUTPUT_CAP_BYTES, USER_SHELL_TRUNCATED_LINE, spawn_session,
};
pub use skills::{
    MAX_SKILL_BODY_BYTES, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_ERROR_NAMES,
    loaded_skills_in_frame, render_roster, render_skill_instructions, resolve_skill_call,
};
pub use steering::{
    SteeringAction, SteeringDetector, ToolFailureTracker, detect_abandoned_turn_intent,
};
pub use subagents::{
    BackgroundSubagentNotice, SubagentEntry, SubagentManager, SubagentManagerDeps,
    SubagentSpawnRequest,
};

/// Errors returned by `tekvra-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Append-only conversation prefix invariant was violated.
    #[error("append-only frame invariant violated at index {index}: {detail}")]
    FramePrefixMutated {
        /// Message index or 0 for developer header.
        index: usize,
        /// Explanation of mutation.
        detail: String,
    },
    /// Provider or model routing failure.
    #[error("provider error: {0}")]
    Provider(#[from] tekvra_providers::ProviderError),
    /// Rollout, snapshot, or SQLite index failure.
    #[error("storage error: {0}")]
    Storage(#[from] tekvra_storage::StorageError),
    /// Native tool or permission error.
    #[error("tool error: {0}")]
    Tools(#[from] tekvra_tools::ToolsError),
    /// Session actor channel closed.
    #[error("session `{session_id}` actor has stopped")]
    SessionClosed {
        /// Stopped session id.
        session_id: String,
    },
    /// Git or diff collection error during `/review`.
    #[error("review error: {message}")]
    Review {
        /// Explanation.
        message: String,
    },
    /// Subagent management error.
    #[error("subagent error: {message}")]
    Subagent {
        /// Explanation.
        message: String,
    },
    /// Revert rejected by the session actor (unmatched turn id or storage failure).
    #[error("revert error: {message}")]
    Revert {
        /// Explanation.
        message: String,
    },
    /// Project-memory store failure (size caps, unreadable path).
    #[error("memory error: {message}")]
    Memory {
        /// Explanation.
        message: String,
    },
    /// Configuration resolution failure while a session resolves its workspace's
    /// project scope.
    #[error("config error: {message}")]
    Config {
        /// Explanation.
        message: String,
    },
}
