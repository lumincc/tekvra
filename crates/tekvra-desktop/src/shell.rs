//! Tauri window wiring (design P-D3/P-D7): the whole webview API is three commands
//! plus one event channel; no network listener, no plugins.
//!
//! Security posture: the webview loads local content only, capabilities are
//! `core:default` (application commands from a local origin are not ACL-gated, verified
//! against tauri 2.13 `webview/mod.rs`), and no Tauri plugin is enabled.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use crate::app_server::{Host, HostError, InboundMessage, SpawnConfig};
use serde_json::{Value, json};
use tauri::{Emitter, Manager, State, WindowEvent};

/// Managed state: the running backend host (or the recorded startup failure).
pub struct AppState {
    host: Mutex<Option<Arc<Host>>>,
    startup_error: Mutex<Option<String>>,
}

/// Runs the desktop window; blocks until the app exits.
pub fn run() {
    tauri::Builder::default()
        .manage(AppState {
            host: Mutex::new(None),
            startup_error: Mutex::new(None),
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let state = app.state::<AppState>();
            let callback = Arc::new(move |msg: InboundMessage| {
                let payload = inbound_to_payload(&msg);
                let _ = handle.emit("app-server-message", payload);
            });
            match Host::spawn(SpawnConfig {
                callback,
                binary: None,
            }) {
                Ok(host) => {
                    *state
                        .host
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(host));
                }
                Err(e) => {
                    *state
                        .startup_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e.to_string());
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { .. } = event {
                // Kill the backend promptly on window close (design P-D3); the managed
                // state's Drop is the backstop.
                if let Some(state) = window.app_handle().try_state::<AppState>()
                    && let Some(host) = state
                        .host
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                {
                    host.shutdown();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_server_request,
            app_server_respond,
            app_server_shutdown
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
        InboundMessage::Exited { code } => json!({ "kind": "exited", "code": code }),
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
    let host = current_host(&state).ok_or_else(|| startup_error_message(&state))?;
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
    let host = current_host(&state).ok_or_else(|| startup_error_message(&state))?;
    tauri::async_runtime::spawn_blocking(move || host.respond(&id, result))
        .await
        .map_err(|e| format!("respond task failed: {e}"))?
        .map_err(host_error_to_string)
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

fn startup_error_message(state: &State<'_, AppState>) -> String {
    state
        .startup_error
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| "backend is not running".to_owned())
}

fn host_error_to_string(err: HostError) -> String {
    err.to_string()
}
