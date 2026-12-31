//! Tauri window wiring (design P-D3/P-D4/P-D7): the whole webview API is five commands
//! plus one event channel; no network listener, no plugins.
//!
//! Security posture: the main webview loads local content only, capabilities are
//! `core:default` (application commands from a local origin are not ACL-gated, verified
//! against tauri 2.13 `webview/mod.rs`), and no Tauri plugin is enabled.
//!
//! The Aimachip window is the one remote webview: a separate `WebviewWindow` loading
//! `https://agent.aimachip.com` directly. It gets no capability entry
//! (`capabilities/default.json` scopes `windows` to `["main"]`), so the remote page
//! cannot invoke Tauri commands, and its browsing data (cookies, `localStorage`,
//! cache) lives in its own profile — `profile_identifier` on Windows/macOS and a
//! dedicated `data_directory` on Linux — so the platform's `localStorage["token"]`
//! persists across restarts without sharing storage with the main window.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::app_server::{ConnectionEvent, Host, HostError, InboundMessage, SpawnConfig};
use serde_json::{Value, json};
use tauri::{
    AppHandle, Emitter, EventTarget, Manager, PhysicalPosition, PhysicalSize, State, Url,
    WebviewUrl, WindowEvent,
    webview::{DownloadEvent, NewWindowResponse, WebviewWindow, WebviewWindowBuilder},
};

/// The remote platform the prototype window loads, same-origin with its `/api`.
const AIMACHIP_URL: &str = "https://agent.aimachip.com/";

/// Label of the remote window; absent from `capabilities/default.json`, so the
/// remote page receives no Tauri permissions.
const AIMACHIP_LABEL: &str = "aimachip";

/// Fixed profile identifier for the remote window (Tauri 2.13 `profile_identifier`):
/// webviews sharing it share storage, webviews with other identifiers are isolated.
/// Stable across releases so the platform token survives restarts.
const AIMACHIP_PROFILE_ID: [u8; 16] = *b"tekvra-aimachip1";

/// Label of the main (agent) window; the Aimachip window opens beside it and
/// download events are emitted to it.
const MAIN_WINDOW_LABEL: &str = "main";

/// Event emitted to the main window when an Aimachip download finishes, carrying the
/// finished file path so a future local firmware agent can pick it up (Phase 3 handoff).
const AIMACHIP_DOWNLOAD_EVENT: &str = "aimachip-download";

/// Smallest side-by-side Aimachip window; matches the builder's `min_inner_size`.
const AIMACHIP_MIN_WIDTH: u32 = 720;
const AIMACHIP_MIN_HEIGHT: u32 = 520;

/// Managed state: the backend host plus the callback every (re)spawn reuses. A host
/// exists even when the backend could not be started; it reports `Disconnected { cause }`
/// and [`Host::restart`] tries again.
pub struct AppState {
    host: Mutex<Option<Arc<Host>>>,
    callback: Mutex<Option<crate::app_server::InboundCallback>>,
}

/// Runs the desktop window; blocks until the app exits.
pub fn run() {
    tauri::Builder::default()
        .manage(AppState {
            host: Mutex::new(None),
            callback: Mutex::new(None),
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let callback: crate::app_server::InboundCallback =
                Arc::new(move |msg: InboundMessage| {
                    let payload = inbound_to_payload(&msg);
                    let _ = handle.emit("app-server-message", payload);
                });
            let host = Arc::new(Host::start(SpawnConfig {
                callback: Arc::clone(&callback),
                binary: None,
                cwd: None,
            }));
            let state = app.state::<AppState>();
            *state
                .host
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host);
            *state
                .callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { .. } = event {
                // Kill the backend promptly on window close (design P-D3); the managed
                // state's Drop is the backstop.
                if let Some(state) = window.app_handle().try_state::<AppState>()
                    && let Some(host) = current_host(&state)
                {
                    host.shutdown();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_server_request,
            app_server_respond,
            app_server_connection,
            app_server_restart,
            app_server_shutdown,
            pick_folder,
            set_title,
            open_aimachip,
            aimachip_sync
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn inbound_to_payload(msg: &InboundMessage) -> Value {
    match msg {
        InboundMessage::Notification { method, params } => json!({
            "kind": "notification",
            "method": method,
            "params": params.clone().unwrap_or(Value::Null),
        }),
        InboundMessage::ServerRequest { id, method, params } => json!({
            "kind": "serverRequest",
            "id": id,
            "method": method,
            "params": params.clone().unwrap_or(Value::Null),
        }),
        InboundMessage::Connection(event) => connection_to_payload(event),
    }
}

/// The `connection` frame the UI derives its indicator from (design D4).
fn connection_to_payload(event: &ConnectionEvent) -> Value {
    match event {
        ConnectionEvent::Connecting => json!({ "kind": "connection", "state": "connecting" }),
        ConnectionEvent::Connected => json!({ "kind": "connection", "state": "connected" }),
        ConnectionEvent::Restarting => json!({ "kind": "connection", "state": "restarting" }),
        ConnectionEvent::Disconnected { cause } => json!({
            "kind": "connection",
            "state": "disconnected",
            "cause": cause,
        }),
    }
}

/// Sends a JSON-RPC request (`{ method, params }`); the host assigns the id and returns
/// the `result`, or rejects with the JSON-RPC error / connection failure.
#[tauri::command]
async fn app_server_request(state: State<'_, AppState>, params: Value) -> Result<Value, String> {
    let method = params
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "missing `method` in request params".to_owned())?;
    let rpc_params = params.get("params").cloned().unwrap_or_else(|| json!({}));
    let host = current_host(&state).ok_or_else(|| "backend is not running".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || host.request(&method, rpc_params))
        .await
        .map_err(|e| format!("request task failed: {e}"))?
        .map_err(host_error_to_string)
}

/// Answers a server-initiated request by id.
#[tauri::command]
async fn app_server_respond(
    state: State<'_, AppState>,
    id: Value,
    result: Value,
) -> Result<(), String> {
    let host = current_host(&state).ok_or_else(|| "backend is not running".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || host.respond(&id, result))
        .await
        .map_err(|e| format!("respond task failed: {e}"))?
        .map_err(host_error_to_string)
}

/// The connection's current state as a `connection` frame, so a freshly loaded webview
/// (which missed the startup events) starts from the right indicator.
#[tauri::command]
fn app_server_connection(state: State<'_, AppState>) -> Value {
    match current_host(&state) {
        Some(host) => connection_to_payload(&host.connection_event()),
        None => connection_to_payload(&ConnectionEvent::Disconnected {
            cause: "backend is not running".to_owned(),
        }),
    }
}

/// Respawns the backend in place (new child, new handshake), optionally in `cwd`: the
/// app-server loads configuration once at startup, so a workspace change restarts the
/// backend in that folder (design D5). Lifecycle events reach the UI as `connection`
/// frames; the call fails with the cause when the new backend cannot start.
#[tauri::command]
async fn app_server_restart(state: State<'_, AppState>, cwd: Option<String>) -> Result<(), String> {
    let host = current_host(&state).ok_or_else(|| "backend is not running".to_owned())?;
    let callback = state
        .callback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| "backend callback is missing".to_owned())?;
    let config = SpawnConfig {
        callback,
        binary: None,
        cwd: cwd.map(std::path::PathBuf::from),
    };
    tauri::async_runtime::spawn_blocking(move || host.restart_with(config))
        .await
        .map_err(|e| format!("restart task failed: {e}"))?
        .map_err(host_error_to_string)
}

/// Opens the native folder picker; `None` when the user cancels.
#[tauri::command]
async fn pick_folder() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose a workspace folder")
            .pick_folder()
            .map(|path| path.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("folder picker failed: {e}"))
}

/// Reflects the active workspace in the native window title (design D5).
#[tauri::command]
fn set_title(window: tauri::Window<tauri::Wry>, title: String) -> Result<(), String> {
    window.set_title(&title).map_err(|e| e.to_string())
}

/// Kills the backend child and drops pending state.
#[tauri::command]
fn app_server_shutdown(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(host) = current_host(&state) {
        host.shutdown();
    }
    Ok(())
}

/// Opens (or focuses) the remote Aimachip window: a separate `WebviewWindow` loading
/// `https://agent.aimachip.com` directly, so the platform's same-origin
/// `localStorage["token"]` auth works unmodified. The window carries its own
/// browsing-data profile and no capability entry, so the remote page cannot reach
/// Tauri commands or the main window's storage. A fresh window opens beside the main
/// window at half the screen width; reopening focuses the existing one. Downloads are
/// steered into the app data dir's `aimachip/downloads`, logged, and reported to the
/// main window as an `aimachip-download` event; popups open as new windows.
#[tauri::command]
async fn open_aimachip(app: AppHandle) -> Result<(), String> {
    open_aimachip_window(app).await
}

/// JavaScript evaluated in the Aimachip window to read the platform token
/// from `localStorage["token"]` (the key the platform client uses).
const AIMACHIP_TOKEN_SCRIPT: &str = "localStorage.getItem(\"token\")";

/// Cache TTL for synced Aimachip payloads, matching `DEFAULT_CACHE_TTL`
/// in `tekvra-tools` so the desktop writer and the agent's proxy reader
/// agree on freshness.
const AIMACHIP_CACHE_TTL_SECS: u64 = 300;

/// Syncs platform info into the local proxy cache: reads the token from
/// the Aimachip webview's `localStorage` (falling back to the
/// `TEKVRA_AIMACHIP_API_KEY` environment variable), then fetches
/// `GET /api/products` and each product's firmware metadata server-side
/// with the `x-auth-token` header and writes them under the app data
/// dir's `aimachip/cache`. Read-only: nothing is uploaded. The cache
/// files use the same `{fetched_at, expires_at, payload}` shape as the
/// agent's `FileCache`, so `aimachip_products` / `aimachip_firmware`
/// serve the synced data without a token or a network call.
#[tauri::command]
async fn aimachip_sync(app: AppHandle) -> Result<Value, String> {
    let token = read_aimachip_token(&app)
        .or_else(|| {
            std::env::var("TEKVRA_AIMACHIP_API_KEY")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| {
            "no_token: sign in in the Aimachip window or set TEKVRA_AIMACHIP_API_KEY".to_owned()
        })?;
    let base_url = std::env::var("TEKVRA_AIMACHIP_BASE_URL")
        .unwrap_or_else(|_| AIMACHIP_URL.trim_end_matches('/').to_owned());
    let root = std::env::var("TEKVRA_AIMACHIP_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|_| app.path().app_data_dir().map_err(|e| e.to_string()))
        .map_err(|e| format!("app data dir unavailable: {e}"))?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("http client failed: {e}"))?;
    let products = fetch_aimachip_json(&http, &base_url, "/api/products", &token).await?;
    write_aimachip_cache(&root, "products", &products)?;
    let mut firmware_synced = 0usize;
    let mut failures = Vec::new();
    if let Some(items) = products.as_array() {
        for item in items {
            let Some(id) = item.get("id") else { continue };
            let id_text = match id {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if id_text.is_empty() || id_text.contains(['/', '\\']) {
                continue;
            }
            let path = format!("/api/products/{id_text}/sf-artifacts");
            match fetch_aimachip_json(&http, &base_url, &path, &token).await {
                Ok(payload) => {
                    write_aimachip_cache(&root, &format!("firmware-{id_text}"), &payload)?;
                    firmware_synced += 1;
                }
                Err(err) => failures.push(format!("{id_text}: {err}")),
            }
        }
    }
    Ok(json!({
        "status": "ok",
        "products": products.as_array().map_or(0, Vec::len),
        "firmware": firmware_synced,
        "failures": failures,
    }))
}

/// Reads the platform token from the Aimachip window's `localStorage`
/// through `eval_with_callback`; `None` when the window is closed, the
/// page has no token, or the evaluation does not answer within 5 s. The
/// token is never logged.
fn read_aimachip_token(app: &AppHandle) -> Option<String> {
    let window = app.get_webview_window(AIMACHIP_LABEL)?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    window
        .eval_with_callback(AIMACHIP_TOKEN_SCRIPT, move |result| {
            let _ = tx.send(result);
        })
        .ok()?;
    let raw = rx.recv_timeout(std::time::Duration::from_secs(5)).ok()?;
    parse_webview_token(&raw)
}

/// Parses an `eval_with_callback` result: a JSON string holding the
/// `localStorage` value, or `null` when absent.
fn parse_webview_token(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Fetches one platform JSON document with the `x-auth-token` header,
/// mapping failures to distinct error strings (`auth_required`,
/// `upstream_error`, `network`, `invalid_response`).
async fn fetch_aimachip_json(
    http: &reqwest::Client,
    base_url: &str,
    path: &str,
    token: &str,
) -> Result<Value, String> {
    let response = http
        .get(format!("{base_url}{path}"))
        .header("x-auth-token", token)
        .send()
        .await
        .map_err(|e| format!("network: GET {path}: {e}"))?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Err("auth_required: sign in again in the Aimachip window".to_owned());
    }
    if !status.is_success() {
        return Err(format!(
            "upstream_error: HTTP {} for {path}",
            status.as_u16()
        ));
    }
    response
        .json::<Value>()
        .await
        .map_err(|_| format!("invalid_response: GET {path}"))
}

/// Writes one cache entry under `<root>/aimachip/cache/<key>.json` in
/// the `{fetched_at, expires_at, payload}` shape the agent reads.
fn write_aimachip_cache(root: &Path, key: &str, payload: &Value) -> Result<(), String> {
    let dir = root.join("aimachip").join("cache");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cache dir `{}`: {e}", dir.display()))?;
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let entry = json!({
        "fetched_at": fetched_at,
        "expires_at": fetched_at + AIMACHIP_CACHE_TTL_SECS,
        "payload": payload,
    });
    let path = dir.join(format!("{key}.json"));
    let tmp = dir.join(format!(".{key}.tmp"));
    std::fs::write(
        &tmp,
        serde_json::to_string(&entry).expect("cache entry serializes"),
    )
    .map_err(|e| format!("cache write `{}`: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cache write `{}`: {e}", path.display()))
}

/// Opens (or focuses) the remote Aimachip window.
async fn open_aimachip_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(AIMACHIP_LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }
    let url = Url::parse(AIMACHIP_URL).map_err(|e| format!("invalid Aimachip URL: {e}"))?;
    let downloads_dir = app
        .path()
        .app_data_dir()
        .ok()
        .as_deref()
        .map(aimachip_download_dir);
    if let Some(dir) = &downloads_dir {
        let _ = std::fs::create_dir_all(dir);
    }
    let handle = app.clone();
    let destination_dir = downloads_dir.clone();
    let mut builder = WebviewWindowBuilder::new(&app, AIMACHIP_LABEL, WebviewUrl::External(url))
        .title("Tekvra — Aimachip")
        .inner_size(1200.0, 860.0)
        .min_inner_size(AIMACHIP_MIN_WIDTH as f64, AIMACHIP_MIN_HEIGHT as f64)
        .profile_identifier(AIMACHIP_PROFILE_ID)
        .on_download(move |_webview, event| match event {
            DownloadEvent::Requested { url, destination } => {
                eprintln!("aimachip download requested: {url}");
                // Steer the file into the dedicated downloads dir when known; the
                // handler must assign an absolute path, so fall back to the
                // webview default only when the app data dir is unavailable.
                if let Some(dir) = &destination_dir {
                    *destination = dir.join(download_file_name(&url));
                }
                true
            }
            DownloadEvent::Finished { url, path, success } => {
                eprintln!("aimachip download finished: {url} -> {path:?} (success={success})");
                let payload = aimachip_download_payload(&url, path.as_deref(), success);
                let _ = handle.emit_to(
                    EventTarget::Window {
                        label: MAIN_WINDOW_LABEL.to_owned(),
                    },
                    AIMACHIP_DOWNLOAD_EVENT,
                    payload,
                );
                true
            }
            _ => true,
        })
        .on_new_window(|_url, _features| NewWindowResponse::Allow);
    // Linux has no profile support, so isolate with a dedicated data directory;
    // on Windows/macOS the profile identifier above is the isolation boundary.
    if let Ok(dir) = app.path().app_data_dir() {
        builder = builder.data_directory(dir.join("aimachip"));
    }
    let window = builder
        .build()
        .map_err(|e| format!("failed to open Aimachip window: {e}"))?;
    position_aimachip_beside_main(&app, &window);
    Ok(())
}

/// Places a fresh Aimachip window beside the main window: half the primary
/// monitor's width, on the half opposite the main window's centre, same top and
/// height as the main window, clamped inside the monitor. Without a monitor, it
/// sits immediately right of the main window at half its width.
fn position_aimachip_beside_main(app: &AppHandle, window: &WebviewWindow) {
    let Some(main) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    let (Ok(position), Ok(size)) = (main.inner_position(), main.inner_size()) else {
        return;
    };
    let main_rect = WindowRect {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    };
    let screen = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|monitor| WindowRect {
            x: monitor.position().x,
            y: monitor.position().y,
            width: monitor.size().width,
            height: monitor.size().height,
        });
    let rect = aimachip_rect(main_rect, screen);
    let _ = window.set_size(PhysicalSize::new(rect.width, rect.height));
    let _ = window.set_position(PhysicalPosition::new(rect.x, rect.y));
}

/// A window's bounds in physical pixels, as reported by `inner_position`/`inner_size`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowRect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl WindowRect {
    fn right(&self) -> i32 {
        self.x + self.width as i32
    }

    fn center_x(&self) -> i32 {
        self.x + self.width as i32 / 2
    }
}

/// The Aimachip window's side-by-side rectangle for a main window and (optionally)
/// the primary monitor. With a monitor wide enough for two minimum windows, the
/// Aimachip window takes the half of the screen opposite the main window's centre.
/// Without one, it sits immediately right of the main window at half its width.
fn aimachip_rect(main: WindowRect, screen: Option<WindowRect>) -> WindowRect {
    let Some(screen) = screen.filter(|s| s.width >= 2 * AIMACHIP_MIN_WIDTH) else {
        return WindowRect {
            x: main.right(),
            y: main.y,
            width: (main.width / 2).max(AIMACHIP_MIN_WIDTH),
            height: main.height.max(AIMACHIP_MIN_HEIGHT),
        };
    };
    let width = screen.width / 2;
    let height = main
        .height
        .max(AIMACHIP_MIN_HEIGHT)
        .min(screen.height.max(AIMACHIP_MIN_HEIGHT));
    let x = if main.center_x() < screen.center_x() {
        screen.x + screen.width as i32 / 2
    } else {
        screen.x
    };
    let y = main
        .y
        .max(screen.y)
        .min(screen.y + screen.height as i32 - height as i32);
    WindowRect {
        x,
        y,
        width,
        height,
    }
}

/// The dedicated download destination under the app data dir, shared by the
/// `on_download` handler and any future firmware agent picking files up.
fn aimachip_download_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("aimachip").join("downloads")
}

/// The file name for a download URL: the last path segment, with separators and
/// dot-only names rejected so the destination stays inside the downloads dir.
/// URLs without a usable final segment download as `download`.
fn download_file_name(url: &Url) -> String {
    let last = url.path().rsplit('/').next().unwrap_or_default();
    let sanitized: String = last
        .chars()
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "download".to_owned()
    } else {
        sanitized
    }
}

/// The `aimachip-download` payload the main window receives when a download
/// finishes: the source URL, the finished file path (`null` when the platform
/// reports none), and whether the download succeeded.
fn aimachip_download_payload(url: &Url, path: Option<&Path>, success: bool) -> Value {
    json!({
        "kind": AIMACHIP_DOWNLOAD_EVENT,
        "url": url.as_str(),
        "path": path.map(|p| p.to_string_lossy().into_owned()),
        "success": success,
    })
}

fn current_host(state: &State<'_, AppState>) -> Option<Arc<Host>> {
    state
        .host
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn host_error_to_string(err: HostError) -> String {
    err.to_string()
}

#[cfg(all(test, feature = "shell"))]
mod tests {
    #[test]
    fn configured_window_carries_an_explicit_theme() {
        // tao 0.38 asks the freedesktop portal for the system theme synchronously (a 25 s
        // D-Bus timeout on sessions without a responding portal) whenever a window is
        // built without one; the UI is dark-only, so the window pins `Dark`.
        // Asserts the raw config instead of a second `generate_context!`: the macro
        // re-embeds the info plist, and two expansions in one crate fail to link on
        // macOS with a duplicate `_EMBED_INFO_PLIST` symbol. The tauri build steps
        // still schema-validate this file.
        let raw = include_str!("../tauri.conf.json");
        let config: serde_json::Value = serde_json::from_str(raw).expect("tauri.conf.json parses");
        let window = &config["app"]["windows"][0];
        assert_eq!(window["theme"], serde_json::json!("Dark"));
        assert_eq!(window["title"], serde_json::json!("Tekvra"));
    }

    #[test]
    fn aimachip_window_is_outside_the_capability_scope() {
        // The remote window must never gain Tauri permissions: the capability file
        // scopes every permission to the main window only.
        let raw = include_str!("../capabilities/default.json");
        let capability: serde_json::Value =
            serde_json::from_str(raw).expect("capabilities/default.json parses");
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        assert_eq!(
            capability["permissions"],
            serde_json::json!(["core:default"])
        );
    }

    #[test]
    fn aimachip_target_is_an_https_url_with_a_stable_profile() {
        let url = super::Url::parse(super::AIMACHIP_URL).expect("Aimachip URL parses");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("agent.aimachip.com"));
        assert_eq!(super::AIMACHIP_PROFILE_ID.len(), 16);
    }

    #[test]
    fn aimachip_rect_takes_the_half_opposite_the_main_window() {
        use super::{WindowRect, aimachip_rect};
        let screen = WindowRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        // Main window in the left half: Aimachip takes the right half.
        assert_eq!(
            aimachip_rect(
                WindowRect {
                    x: 0,
                    y: 0,
                    width: 960,
                    height: 1080
                },
                Some(screen)
            ),
            WindowRect {
                x: 960,
                y: 0,
                width: 960,
                height: 1080
            }
        );
        // Main window in the right half: Aimachip takes the left half.
        assert_eq!(
            aimachip_rect(
                WindowRect {
                    x: 960,
                    y: 0,
                    width: 960,
                    height: 1080
                },
                Some(screen)
            ),
            WindowRect {
                x: 0,
                y: 0,
                width: 960,
                height: 1080
            }
        );
    }

    #[test]
    fn aimachip_rect_clamps_into_the_screen_and_keeps_minimum_size() {
        use super::{WindowRect, aimachip_rect};
        let screen = WindowRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        // A short main window at the bottom edge: height grows to the minimum
        // and the top clamps so the window stays on screen.
        assert_eq!(
            aimachip_rect(
                WindowRect {
                    x: 0,
                    y: 1000,
                    width: 960,
                    height: 100
                },
                Some(screen)
            ),
            WindowRect {
                x: 960,
                y: 1080 - 520,
                width: 960,
                height: 520
            }
        );
    }

    #[test]
    fn aimachip_rect_without_a_monitor_sits_right_of_the_main_window() {
        use super::{WindowRect, aimachip_rect};
        assert_eq!(
            aimachip_rect(
                WindowRect {
                    x: 100,
                    y: 50,
                    width: 1200,
                    height: 900
                },
                None
            ),
            WindowRect {
                x: 1300,
                y: 50,
                // Half of 1200 is 600, clamped up to the 720 minimum.
                width: 720,
                height: 900
            }
        );
    }

    #[test]
    fn aimachip_download_dir_is_under_the_app_data_dir() {
        use std::path::{Path, PathBuf};
        assert_eq!(
            super::aimachip_download_dir(Path::new("/home/u/.local/share/app.tekvra.desktop")),
            PathBuf::from("/home/u/.local/share/app.tekvra.desktop/aimachip/downloads")
        );
    }

    #[test]
    fn download_file_name_uses_the_last_path_segment() {
        use super::Url;
        let firmware = Url::parse("https://agent.aimachip.com/api/tasks/t1/artifacts/a1/download")
            .expect("URL parses");
        assert_eq!(super::download_file_name(&firmware), "download");
        let named =
            Url::parse("https://agent.aimachip.com/firmware.bin?token=abc").expect("URL parses");
        assert_eq!(super::download_file_name(&named), "firmware.bin");
        let trailing = Url::parse("https://agent.aimachip.com/").expect("URL parses");
        assert_eq!(super::download_file_name(&trailing), "download");
        // Percent-encoded dot segments are normalized away by the URL parser,
        // leaving a root path whose usable name falls back to `download`.
        let dotdot = Url::parse("https://agent.aimachip.com/%2e%2e").expect("URL parses");
        assert_eq!(super::download_file_name(&dotdot), "download");
    }

    #[test]
    fn aimachip_download_payload_carries_path_and_success() {
        use super::{Url, aimachip_download_payload};
        use std::path::Path;
        let url = Url::parse("https://agent.aimachip.com/firmware.bin").expect("URL parses");
        assert_eq!(
            aimachip_download_payload(
                &url,
                Some(Path::new("/data/aimachip/downloads/firmware.bin")),
                true
            ),
            serde_json::json!({
                "kind": "aimachip-download",
                "url": "https://agent.aimachip.com/firmware.bin",
                "path": "/data/aimachip/downloads/firmware.bin",
                "success": true
            })
        );
        assert_eq!(
            aimachip_download_payload(&url, None, false),
            serde_json::json!({
                "kind": "aimachip-download",
                "url": "https://agent.aimachip.com/firmware.bin",
                "path": serde_json::Value::Null,
                "success": false
            })
        );
    }

    #[test]
    fn webview_token_script_reads_local_storage_token() {
        assert_eq!(
            super::AIMACHIP_TOKEN_SCRIPT,
            "localStorage.getItem(\"token\")"
        );
    }

    #[test]
    fn parse_webview_token_accepts_json_string_and_rejects_null() {
        assert_eq!(
            super::parse_webview_token(r#""abc123""#),
            Some("abc123".to_owned())
        );
        assert_eq!(super::parse_webview_token("null"), None);
        assert_eq!(super::parse_webview_token(r#""""#), None);
        assert_eq!(super::parse_webview_token("not json"), None);
    }

    #[test]
    fn write_aimachip_cache_uses_the_agent_cache_shape() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        super::write_aimachip_cache(dir.path(), "products", &serde_json::json!([{ "id": 92 }]))
            .expect("cache write");
        let entry: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("aimachip/cache/products.json"))
                .expect("cache file"),
        )
        .expect("cache json");
        assert_eq!(entry["payload"], serde_json::json!([{ "id": 92 }]));
        assert!(
            entry["expires_at"].as_u64().expect("expires")
                > entry["fetched_at"].as_u64().expect("fetched")
        );
    }

    #[test]
    fn connection_events_serialize_to_the_ui_frames() {
        use super::{ConnectionEvent, connection_to_payload};
        assert_eq!(
            connection_to_payload(&ConnectionEvent::Connected),
            serde_json::json!({ "kind": "connection", "state": "connected" })
        );
        assert_eq!(
            connection_to_payload(&ConnectionEvent::Disconnected {
                cause: "backend not found: x".to_owned()
            }),
            serde_json::json!({
                "kind": "connection",
                "state": "disconnected",
                "cause": "backend not found: x"
            })
        );
    }
}
