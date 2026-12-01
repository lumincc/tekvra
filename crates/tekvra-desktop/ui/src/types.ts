// Codex v2 app-server wire shapes the PoC UI consumes (mirrors crates/tekvra-protocol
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

export type ThreadItem =
  | UserMessageItem
  | AgentMessageItem
  | ReasoningItem
  | PlanItem
  | CommandExecutionItem
  | FileChangeItem;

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
  approvalPolicy: string;
  approvalsReviewer: string;
  cwd: string;
  model: string;
  modelProvider: string;
  sandbox: { type: string };
  thread: CodexThread;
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

/** One frame delivered over the `app-server-message` event channel. */
export interface InboundMsg {
  kind: "notification" | "serverRequest" | "exited";
  method?: string;
  params?: Json;
  id?: string | number;
  code?: number | null;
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
