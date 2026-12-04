// Codex v2 app-server wire shapes the desktop UI consumes (mirrors crates/tekvra-protocol
// codex_v2.rs and the notification emitters in crates/tekvra-app-server/src/server.rs).

export type Json = unknown;

export interface ThreadItemBase {
  id: string;
}

export interface UserMessageItem extends ThreadItemBase {
  type: "userMessage";
  content: Array<{ type: "text"; text: string; textElements?: Json[] } | { type: "localImage"; path: string }>;
}

export interface AgentMessageItem extends ThreadItemBase {
  type: "agentMessage";
  text: string;
}

export interface ReasoningItem extends ThreadItemBase {
  type: "reasoning";
  summary: string[];
  content: string[];
}

export interface PlanItem extends ThreadItemBase {
  type: "plan";
  text: string;
}

export interface CommandExecutionItem extends ThreadItemBase {
  type: "commandExecution";
  command: string;
  cwd: string;
  commandActions: Json[];
  status: "inProgress" | "completed" | "failed" | "declined";
  aggregatedOutput?: string | null;
  exitCode?: number | null;
}

export interface FileChangeItem extends ThreadItemBase {
  type: "fileChange";
  changes: Array<{ path: string; diff: string; kind: { type: string } }>;
  status: "inProgress" | "completed" | "failed" | "declined";
}

export type TodoStatus = "pending" | "inProgress" | "completed";

/** `todo_write` result rendered as a Codex `dynamicToolCall` item (phase 2). */
export interface DynamicToolCallItem extends ThreadItemBase {
  type: "dynamicToolCall";
  tool: string;
  arguments: { todos?: Array<{ content: string; status: TodoStatus; active_form?: string | null }> };
  status: string;
  success?: boolean;
}

export type ThreadItem =
  | UserMessageItem
  | AgentMessageItem
  | ReasoningItem
  | PlanItem
  | CommandExecutionItem
  | FileChangeItem
  | DynamicToolCallItem;

export interface CodexThread {
  id: string;
  sessionId: string;
  projectId: string;
  cliVersion: string;
  createdAt: number;
  updatedAt: number;
  cwd: string;
  ephemeral: boolean;
  modelProvider: string;
  preview: string;
  source: string;
  status: { type: string; activeFlags?: string[] };
  turns: Array<{ id: string; items: ThreadItem[]; status: string; error?: Json }>;
  name?: string | null;
}

export interface ThreadStartResult {
  approvalPolicy: string | Record<string, Json>;
  approvalsReviewer: string;
  cwd: string;
  model: string;
  modelProvider: string;
  sandbox: { type: string };
  thread: CodexThread;
}

export interface TurnStartResult {
  turn: { id: string; items: Json[]; status: string };
  approvalPolicy: string | Record<string, Json>;
}

export interface TokenUsageBreakdown {
  inputTokens: number;
  cachedInputTokens: number;
  outputTokens: number;
  reasoningOutputTokens: number;
  totalTokens: number;
}

export interface TokenUsage {
  last: TokenUsageBreakdown;
  total: TokenUsageBreakdown;
  remainingBudget?: { limitUsd: number; spentUsd: number; remainingUsd: number } | null;
}

/** `thread/usage/read` result (phase 3). */
export interface UsageRead {
  usage: TokenUsageBreakdown & { costUsd: number };
  contextWindowTokens: number;
}

/** `thread/context/read` result. */
export interface ContextRead {
  contextWindowTokens: number | null;
  frame: { generation: number; developerPrefixBytes: number; toolsBytes: number; messageCount: number } | null;
  compactionMaxTokens: number | null;
}

export type ConnectionState = "connecting" | "connected" | "restarting" | "disconnected";

/** `project/trust/read` result (`project/trust/set` returns the same shape). */
export interface TrustStatus {
  trusted: boolean;
  status: "trusted" | "untrusted";
  cwd: string;
}

/** A `connection` frame (the host's lifecycle event) or the boot-time query result. */
export interface ConnectionEvent {
  kind: "connection";
  state: ConnectionState;
  cause?: string;
}

/** One frame delivered over the `app-server-message` event channel. */
export interface InboundMsg {
  kind: "notification" | "serverRequest" | "connection";
  method?: string;
  params?: Json;
  id?: string | number;
  state?: ConnectionState;
  cause?: string;
}

export interface QueuedPrompt {
  id: string;
  text: string;
  mode: string;
  held: boolean;
}

export type QueueEdit =
  | { action: "edit"; id: string; text: string }
  | { action: "move"; id: string; position: number }
  | { action: "remove"; id: string }
  | { action: "set_held"; id: string; held: boolean }
  | { action: "release_held" }
  | { action: "send_now"; id: string };

export interface ModelOption {
  id: string;
  model: string;
  displayName: string;
  description?: string;
  defaultReasoningEffort?: string | null;
  supportedReasoningEfforts?: Array<{ reasoningEffort: string; description?: string }>;
}

export interface ProviderOption {
  id: string;
  displayName: string;
  baseUrl?: string | null;
}

export interface AccountState {
  account: { type: "apiKey" } | { type: "chatgpt"; email: string | null; planType: string } | null;
  requiresOpenaiAuth: boolean;
}

export interface SkillEntry {
  name: string;
  description: string;
  path: string;
  scope: "repo" | "user";
  enabled: boolean;
}

export type ApprovalDecision = "accept" | "acceptForSession" | "decline" | "cancel";

export interface CommandApprovalParams {
  threadId: string;
  turnId: string;
  itemId: string;
  startedAtMs: number;
  approvalId?: string;
  command?: string;
  cwd?: string;
  reason?: string;
}

export interface FileChangeApprovalParams {
  threadId: string;
  turnId: string;
  itemId: string;
  startedAtMs: number;
  reason?: string;
  grantRoot?: string;
}

export interface UserInputParams {
  threadId: string;
  turnId: string;
  itemId: string;
  isBlocking: boolean;
  questions: Array<{ id: string; header: string; question: string }>;
}

export interface ElicitationParams {
  serverName: string;
  threadId: string;
  turnId?: string | null;
}

/** `thread/goal/read` result; `thread/goal/set` echoes the requested condition. */
export interface GoalState {
  goal: string | null;
}

/** `memory/read` result. */
export interface MemoryRead {
  path: string;
  content: string;
}

/** `memory/write` result. */
export interface MemoryWrite {
  path: string;
  bytes: number;
}

/** One `files[]` entry of a `thread/snapshot/list` manifest (phase 4). */
export interface SnapshotFileEntry {
  path: string;
  existed: boolean;
  sha256?: string;
  mode?: number | null;
}

/** One manifest of `thread/snapshot/list` (phase 4). */
export interface SnapshotManifestEntry {
  snapshotId: string;
  sessionId: string;
  turnId: string;
  seq: number;
  workspaceRoot: string;
  files: SnapshotFileEntry[];
}

/** `thread/snapshot/read` result: one path's pre-image diff against the current file. */
export interface SnapshotRead {
  threadId: string;
  snapshotId: string;
  turnId: string;
  seq: number;
  path: string;
  existsInWorkspace: boolean;
  existedBeforeTurn: boolean;
  sha256?: string;
  mode?: number | null;
  unifiedDiff: string;
  additions: number;
  deletions: number;
}

/** `thread/revert` result (phase 4). */
export interface RevertResult {
  threadId: string;
  turnId: string;
  scope: "conversation" | "conversationAndFiles";
  restoredPaths: string[];
  remainingRecords: number;
  preservedBranchSessionId: string | null;
}

/** `skills/list` result. */
export interface SkillsList {
  data: Array<{ cwd: string; errors: string[]; skills: SkillEntry[] }>;
}
