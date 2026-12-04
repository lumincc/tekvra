//! Tauri window wiring (design P-D3/P-D4/P-D7): the whole webview API is four commands
//! plus one event channel; no network listener, no plugins.
//!
//! Security posture: the webview loads local content only, capabilities are
//! `core:default` (application commands from a local origin are not ACL-gated, verified
//! against tauri 2.13 `webview/mod.rs`), and no Tauri plugin is enabled.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use crate::app_server::{ConnectionEvent, Host, HostError, InboundMessage, SpawnConfig};
use serde_json::{Value, json};
use tauri::{Emitter, Manager, State, WindowEvent};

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
            set_title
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
