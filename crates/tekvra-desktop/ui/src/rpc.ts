// RpcClient over the three host primitives (design P-D3/P-D6): a pending-request map
// for correlation and a listener registry that fans inbound frames out to feature
// modules. Two transports:
//  - Tauri: `invoke`/`listen` (native WebKitGTK window),
//  - Bridge: a loopback WebSocket with a per-launch token (P-D8 browser contingency),
//    selected automatically by the presence of the Tauri IPC injection.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { InboundMsg } from "./types";

type InboundListener = (msg: InboundMsg) => void;
type FrameHandler = (frame: unknown) => void;

interface PendingRequest {
  resolve: (value: unknown) => void;
  reject: (reason: string) => void;
}

/** Settles a pending request from a transport response frame. */
function settleResponse(
  frame: unknown,
  pending: Map<number, PendingRequest>,
): boolean {
  const f = frame as { type?: string; id?: number; ok?: boolean; result?: unknown; error?: string };
  if (f?.type !== "response" || f.id == null) return false;
  const entry = pending.get(f.id);
  if (!entry) return true;
  pending.delete(f.id);
  if (f.ok) entry.resolve(f.result);
  else entry.reject(f.error ?? "bridge request failed");
  return true;
}

class TauriTransport {
  private ready: Promise<void>;

  constructor(onFrame: FrameHandler) {
    this.ready = listen<InboundMsg>("app-server-message", (event) => {
      onFrame(event.payload);
    }).then(() => undefined);
  }

  initialized(): Promise<void> {
    return this.ready;
  }

  rawRequest(method: string, params: Record<string, unknown>): Promise<unknown> {
    return invoke<unknown>("app_server_request", { params: { method, params } });
  }

  async respond(id: string | number, result: unknown): Promise<void> {
    await invoke("app_server_respond", { id, result });
  }

  async shutdown(): Promise<void> {
    await invoke("app_server_shutdown");
  }
}

class BridgeTransport {
  private ws: WebSocket;
  private ready: Promise<void>;

  constructor(token: string, onFrame: FrameHandler) {
    this.ws = new WebSocket(`ws://${window.location.host}/ws?t=${token}`);
    this.ready = new Promise((resolve, reject) => {
      this.ws.onopen = () => resolve();
      this.ws.onerror = () => reject(new Error("bridge websocket failed to connect"));
    });
    this.ws.onmessage = (event) => {
      try {
        onFrame(JSON.parse(event.data as string) as unknown);
      } catch {
        // Ignore malformed frames; the PoC treats them as no-ops.
      }
    };
  }

  initialized(): Promise<void> {
    return this.ready;
  }

  async request(
    method: string,
    params: Record<string, unknown>,
    localId: number,
  ): Promise<void> {
    this.ws.send(JSON.stringify({ type: "request", id: localId, method, params }));
  }

  async respond(id: string | number, result: unknown): Promise<void> {
    this.ws.send(JSON.stringify({ type: "respond", id, result }));
  }

  async shutdown(): Promise<void> {
    this.ws.send(JSON.stringify({ type: "shutdown" }));
  }
}

export class RpcClient {
  private pending = new Map<number, PendingRequest>();
  private pendingServerRequests = new Map<string, () => void>();
  private listeners = new Set<InboundListener>();
  private nextId = 1;
  private ready: Promise<void>;
  private tauri: TauriTransport | null;
  private bridge: BridgeTransport | null;

  constructor() {
    const isTauri = "__TAURI_INTERNALS__" in window;
    const token = new URLSearchParams(window.location.search).get("t");
    const onFrame = (frame: unknown) => this.onFrame(frame);

    if (isTauri || !token) {
      const transport = new TauriTransport(onFrame);
      this.tauri = transport;
      this.bridge = null;
      this.ready = transport.initialized();
    } else {
      const transport = new BridgeTransport(token, onFrame);
      this.tauri = null;
      this.bridge = transport;
      this.ready = transport.initialized();
    }
  }

  /** Resolves once the transport can deliver frames. */
  initialized(): Promise<void> {
    return this.ready;
  }

  /** Registers an inbound-frame listener; returns an unregister function. */
  addListener(listener: InboundListener): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Client → backend request; correlation ids are local to the UI. */
  async request(method: string, params: Record<string, unknown> = {}): Promise<unknown> {
    const localId = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(localId, { resolve, reject });
      if (this.bridge) {
        void this.bridge.request(method, params, localId);
      } else if (this.tauri) {
        this.tauri
          .rawRequest(method, params)
          .then(resolve, (err: unknown) => reject(String(err)))
          .finally(() => this.pending.delete(localId));
      }
    });
  }

  /** Client → backend response to a server-initiated request. */
  async respond(id: string | number, result: unknown): Promise<void> {
    this.pendingServerRequests.delete(String(id));
    await (this.bridge ?? this.tauri)?.respond(id, result);
  }

  /** Kills the backend child. */
  async shutdown(): Promise<void> {
    await (this.bridge ?? this.tauri)?.shutdown();
  }

  /** Tracks an outstanding server request so the UI can drop its dialog on exit. */
  trackServerRequest(id: string | number, abandon: () => void): void {
    this.pendingServerRequests.set(String(id), abandon);
  }

  /** Number of client requests currently in flight (diagnostics). */
  inFlight(): number {
    return this.pending.size;
  }

  private onFrame(frame: unknown): void {
    if (settleResponse(frame, this.pending)) return;
    const msg = frame as InboundMsg;
    if (msg && (msg.kind === "notification" || msg.kind === "serverRequest" || msg.kind === "exited")) {
      for (const listener of this.listeners) {
        listener(msg);
      }
      if (msg.kind === "exited") {
        // Fail closed: abandon every dialog waiting on a server request.
        for (const [id, abandon] of this.pendingServerRequests) {
          this.pendingServerRequests.delete(id);
          abandon();
        }
      }
    }
  }
}
