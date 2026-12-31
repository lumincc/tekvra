//! Native zero-Lua tool suite, `apply_patch` engine, interactive Tokio PTY sessions,
//! RTK-inspired output filtering, tree-sitter Bash AST permission decomposition,
//! SSRF-safe `webfetch`, and isolated Monty Python `code` + MCP gateway.

pub mod aimachip;
pub mod elicit_form;
pub mod firmware;
pub mod firmware_workflow;
pub mod fs_tools;
pub mod lsp_client;
pub mod mcp_client;
pub mod mcp_oauth;
pub mod memory;
pub mod output_filter;
pub mod patch;
pub mod permissions;
pub mod powershell_syntax;
pub mod pty;
pub mod registry;
pub mod telemetry;
pub mod web_and_code;
pub mod web_search;

use std::path::PathBuf;

use thiserror::Error;

pub use aimachip::{
    AimachipError, AimachipProxy, EnvTokenSource, FileCache, PlatformClient, ProxyResult,
    ReqwestPlatformClient, StaticTokenSource, Token, TokenResolver, TokenSource,
};
pub use firmware::{
    CommandOutcome, CommandRunner, FirmwareError, FlashDriver, FlashRequest, FlashResult,
    PtyCommandRunner, TestRequest, TestResult, binary_on_path, check_spend_cap, flash_argv,
    flash_firmware, shell_join, test_argv, test_firmware,
};
pub use firmware_workflow::{FirmwareWorkflow, WorkflowReport, WorkflowRequest, WorkflowStep};
pub use fs_tools::{
    FileEditSpec, FileStamp, ReadStamps, WorkspacePathLocks, extract_file_outline, file_edit,
    file_glob, file_grep, file_read, file_write, is_sensitive_credential_path, view_image,
};
pub use lsp_client::{LspDiagnostic, LspManager};
pub use mcp_client::{
    ConfiguredMcpGateway, MCP_SERVER_INSTRUCTIONS_MAX_CHARS, McpClientCapabilities, McpLogout,
    McpReconnect, McpServerInfo, McpStartupReport, NegotiatedProtocolVersion, ServerCapabilities,
    ServerHandshake,
};
pub use mcp_oauth::{
    AuthorizationUrlSink, LoginOptions, McpAuthStatus, McpOAuthError, McpOAuthStore,
    OAuthCredential, RegisteredClient, StoredMcpOAuth, canonical_server_uri, login, login_command,
    sign_in_required,
};
pub use memory::{MEMORY_ENTRY_LIMIT, MEMORY_FILE_LIMIT, MemoryStore, memory_slug};
pub use output_filter::{
    Corpus, FilteredOutput, RowRenderer, collapse_progress_lines, filter_command_output,
    render_terminal, strip_escape_sequences,
};
pub use patch::{
    PatchHunk, apply_patch_to_workspace, build_unified_diff, parse_patch, resolve_inside_workspace,
};
pub use permissions::{
    BashSubcommand, DecomposedBashCommand, DecomposedShellCommand, PermissionDecision,
    PermissionEvaluator, ShellSyntax, ToolAction, active_shell_syntax, build_command_scope_ladder,
    decompose_bash_command, decompose_shell_command, decompose_shell_command_for,
};
pub use powershell_syntax::decompose_powershell_command;
pub use pty::{
    PtyCommandRequest, PtyCompletionNotice, PtySessionManager, build_sanitized_shell_env,
};
pub use registry::{
    ApprovalCallback, MAX_TODO_ACTIVE_FORM_CHARS, MAX_TODO_CONTENT_CHARS, MAX_TODO_ITEMS,
    NativeToolRegistry, QuestionCallback, SessionMcpAuthorizer, ToolExecutionContext, ToolScope,
    build_tool_definitions_for_model, run_permission_ladder, validate_todo_list,
};
pub use web_and_code::{
    McpCallAuthorizer, McpElicitationHook, McpGateway, McpProgressHook, McpPromptArgument,
    McpPromptDescriptor, McpResourceDescriptor, McpResourceTemplateDescriptor, McpSamplingHook,
    McpServerHooks, McpToolDescriptor, MontyCodeSandbox, SafeWebFetcher, format_mcp_status,
    mcp_catalog_lines,
};
pub use web_search::{DEFAULT_WEBSEARCH_BASE_URL, WebSearcher};

/// Errors emitted by `tekvra-tools`.
#[derive(Debug, Error)]
pub enum ToolsError {
    /// Invalid tool arguments or malformed `apply_patch` text.
    #[error("invalid tool input: {message}")]
    InvalidInput {
        /// Diagnostic message.
        message: String,
    },
    /// Rejected by permission mode, explicit `deny` rule, or user denial.
    #[error("permission denied: {message}")]
    PermissionDenied {
        /// Diagnostic message.
        message: String,
    },
    /// Path escaped workspace root without authorization or targeted sensitive files.
    #[error("path violation for `{}`: {message}", path.display())]
    PathViolation {
        /// Rejected path.
        path: PathBuf,
        /// Explanation.
        message: String,
    },
    /// Filesystem I/O failure.
    #[error("I/O error on `{}`: {source}", path.display())]
    Io {
        /// Target path.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// PTY or subprocess execution error.
    #[error("PTY error: {message}")]
    Pty {
        /// Explanation.
        message: String,
    },
    /// Blocked SSRF address or outbound HTTP transport failure.
    #[error("webfetch blocked or failed: {message}")]
    WebFetch {
        /// Explanation.
        message: String,
    },
    /// Isolated Monty Python interpreter or MCP gateway error.
    #[error("code sandbox error: {message}")]
    CodeSandbox {
        /// Explanation.
        message: String,
    },
    /// HTTP MCP server answered `401` and no valid credential is available.
    #[error("{message}")]
    McpAuthRequired {
        /// Server name.
        server: String,
        /// Diagnostic, including the `tekvra mcp login` hint when OAuth applies.
        message: String,
    },
    /// Storage/snapshot layer failure.
    #[error("storage error: {0}")]
    Storage(#[from] tekvra_storage::StorageError),
    /// Requested native tool does not exist.
    #[error("unknown tool `{name}`")]
    UnknownTool {
        /// Tool name.
        name: String,
    },
}

impl ToolsError {
    /// Helper for constructing [`ToolsError::InvalidInput`].
    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidInput {
            message: message.into(),
        }
    }
}
