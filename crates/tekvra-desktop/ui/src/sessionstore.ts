// Session store (phase 5): the multi-session client's state. One window, many sessions; each
// session owns its transcript, its dialog overlay, its changes view, and its composer draft,
// while the status bar and the composer render whichever session is active. Every inbound
// frame carries the owning `threadId`, so routing picks the owning session instead of
// assuming one (the phase-3 client had a single `activeThreadId`). The store holds no DOM of
// its own — the surfaces live with the session that owns them — so switching a session is a
// pointer move plus a visibility toggle and no surface is rebuilt.

import type { InboundMsg } from "./types";

/** Live status of a session's most recent turn. */
export type SessionStatus = "idle" | "running";

/**
 * The element surface the store toggles and detaches. A real `HTMLElement` satisfies it,
 * and a test fake satisfies it too, which keeps the routing rules testable without a DOM.
 */
export interface ToggleHost {
  classList: {
    toggle(name: string, force?: boolean): void;
    add(name: string): void;
    remove(name: string): void;
  };
  remove(): void;
}

/** The surfaces one session owns; main builds them and swaps them on activation. */
export interface SessionSurfaces {
  /** The loaded thread id (`null` while the session is the empty "new session" state). */
  threadId: string | null;
  /** The session's workspace directory. */
  cwd: string;
  model: string;
  modelProvider: string;
  approvalPolicy: string | Record<string, unknown> | null;
  status: SessionStatus;
  /** Prompts queued in this session's live message queue. */
  queuedCount: number;
  /** Composer draft preserved across a session switch. */
  draft: string;
  /** Model override staged for this session's next turn. */
  nextModelOverride: string | null;
  /** The transcript host element (one per session, only the active one shown). */
  transcriptHost: ToggleHost;
  /** The server-request dialog overlay (one per session, only the active one shown). */
  overlay: ToggleHost;
  /** The phase-4 changes column host (one per session). */
  changesHost: ToggleHost;
  /** Whether this session's changes column is open (restored when it becomes active). */
  changesOpen: boolean;
  /** Which inspector view the session had open, restored on switch. */
  inspector: string | null;
}

export interface SessionEvents {
  /** A different session became active (`null` = the empty "new session" state). */
  onActivated: (session: SessionSurfaces | null) => void;
  /** The active session was removed; the caller switches to another one or the empty state. */
  onClosed: (removed: SessionSurfaces) => void;
  /** A frame named a thread this client no longer holds. */
  onUnknownThread: (threadId: string) => void;
  /** A server request for a session that is gone must be answered to release the backend. */
  onOrphanServerRequest: (id: string | number) => void;
}

/** The `threadId` a notification frame names, or `null` when it is session-scoped. */
export function frameThreadId(msg: InboundMsg): string | null {
  const params = (msg.params ?? {}) as Record<string, unknown>;
  const threadId = params.threadId;
  return typeof threadId === "string" && threadId.length > 0 ? threadId : null;
}

export class SessionStore {
  private readonly sessions = new Map<string, SessionSurfaces>();
  private readonly events: SessionEvents;
  private activeId: string | null = null;
  private readonly warnedUnknown = new Set<string>();

  constructor(events: SessionEvents) {
    this.events = events;
  }

  /** The active session, or `null` in the empty "new session" state. */
  active(): SessionSurfaces | null {
    return this.activeId ? this.sessions.get(this.activeId) ?? null : null;
  }

  /** The active session's thread id, or `null` when no thread is open yet. */
  activeThreadId(): string | null {
    return this.active()?.threadId ?? null;
  }

  /** Every session the client holds, in open order. */
  list(): SessionSurfaces[] {
    return [...this.sessions.values()];
  }

  get(threadId: string): SessionSurfaces | null {
    return this.sessions.get(threadId) ?? null;
  }

  /** Registers a session and makes it active. */
  add(session: SessionSurfaces): void {
    this.sessions.set(session.threadId as string, session);
    this.activate(session.threadId as string);
  }

  /** Activates a session, swapping the shared surfaces over to it. */
  activate(threadId: string): void {
    const session = this.sessions.get(threadId);
    if (!session) return;
    this.activeId = threadId;
    for (const entry of this.sessions.values()) {
      const visible = entry === session;
      entry.transcriptHost.classList.toggle("hidden", !visible);
      entry.overlay.classList.toggle("hidden", !visible);
      entry.changesHost.classList.toggle("hidden", !visible);
    }
    this.events.onActivated(session);
  }

  /** Clears the active session, returning to the empty "new session" state. */
  clearActive(): void {
    this.activeId = null;
    for (const entry of this.sessions.values()) {
      entry.transcriptHost.classList.add("hidden");
      entry.overlay.classList.add("hidden");
      entry.changesHost.classList.add("hidden");
    }
    this.events.onActivated(null);
  }

  /**
   * Drops every session, returning to the empty state. A backend respawn unloads every
   * thread it held, so the sessions the client keeps would name threads nobody serves;
   * their stored history stays resumable through the sidebar's thread list.
   */
  clearAll(): void {
    for (const threadId of [...this.sessions.keys()]) {
      this.forget(threadId);
    }
    this.activeId = null;
    this.events.onActivated(null);
  }

  /** Drops a session's surfaces; the caller unloads the thread over the protocol. */
  remove(threadId: string): void {
    const wasActive = this.activeId === threadId;
    this.forget(threadId);
    if (!wasActive) return;
    const next = this.list()[0];
    if (next) {
      this.activate(next.threadId as string);
    } else {
      // The last session closed: the empty state takes over, so the composer has a home.
      this.clearActive();
    }
  }

  /** Detaches one session's surfaces and drops it from the registry. */
  private forget(threadId: string): void {
    const session = this.sessions.get(threadId);
    if (!session) return;
    this.sessions.delete(threadId);
    this.warnedUnknown.delete(threadId);
    session.transcriptHost.remove();
    session.overlay.remove();
    session.changesHost.remove();
    this.events.onClosed(session);
  }

  /** Applies one inbound frame to the session that owns it. */
  route(msg: InboundMsg): SessionSurfaces | null {
    if (msg.kind === "serverRequest") {
      return this.routeServerRequest(msg);
    }
    const threadId = frameThreadId(msg);
    if (!threadId) {
      // Session-scoped frames (startup notices, config warnings) belong to the active
      // session, which is the only one a user can see.
      return this.active();
    }
    const session = this.sessions.get(threadId);
    if (!session) {
      if (!this.warnedUnknown.has(threadId)) {
        this.warnedUnknown.add(threadId);
        this.events.onUnknownThread(threadId);
      }
      return null;
    }
    return session;
  }

  /** Routes a server-initiated request, answering one whose session is gone. */
  private routeServerRequest(msg: InboundMsg): SessionSurfaces | null {
    const threadId = frameThreadId(msg);
    if (!threadId) return this.active();
    const session = this.sessions.get(threadId);
    if (session) return session;
    const id = (msg as unknown as { id?: string | number }).id;
    if (id === undefined) return null;
    if (!this.warnedUnknown.has(threadId)) {
      this.warnedUnknown.add(threadId);
      this.events.onUnknownThread(threadId);
    }
    this.events.onOrphanServerRequest(id);
    return null;
  }
}