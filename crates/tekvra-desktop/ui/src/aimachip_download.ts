// The `aimachip-download` event the Rust host emits to the main window when an
// Aimachip download finishes (Phase 3 handoff prep). Pure text derivation so the
// status bar and error surfacing stay testable without the Tauri runtime.

export interface AimachipDownloadPayload {
  kind: string;
  url: string;
  path: string | null;
  success: boolean;
}

/** The status-bar text for a finished download, plus an error message on failure. */
export function aimachipDownloadStatus(payload: AimachipDownloadPayload): {
  status: string;
  error: string | null;
} {
  if (!payload.success || !payload.path) {
    return {
      status: "aimachip download failed",
      error: `aimachip download failed: ${payload.url}`,
    };
  }
  const file = payload.path.split("/").pop() ?? payload.path;
  return { status: `aimachip download: ${file}`, error: null };
}
