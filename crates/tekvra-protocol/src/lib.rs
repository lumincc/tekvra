//! Shared protocol contracts for Tekvra's agent core, native tools, TUI, and Codex `app-server` v2.

pub mod codex_v2;
pub mod keymap;
pub mod permissions;
pub mod session;
pub mod tools;
pub use keymap::{KeyChord, KeySpec, KeymapMode, KeymapSpec, parse_key_chord};
pub use permissions::{
    ApprovalPrompt, ApprovalResolution, ApprovalScope, GrantLifetime, PermissionMode, RuleAction,
    ScopeLadderOption,
};
pub use session::{
    InputDeliveryMode, InputImage, QUEUE_MAX_ITEM_BYTES, QUEUE_MAX_ITEMS, QueueChange, QueueEdit,
    QueuedPrompt, RevertOutcomeReport, RevertScope, SessionCommand, SessionEvent, TokenUsage,
};
pub use tools::{
    FileChangeKind, FileDiffEntry, ReviewFinding, SearchMatch, SymbolOutline, TodoItem, TodoStatus,
    ToolOutput, WebSearchResult,
};
