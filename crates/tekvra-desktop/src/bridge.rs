//! Loopback browser bridge (design P-D8 contingency): the same host protocol layer and
//! the same frontend served over `http://127.0.0.1:<port>` with a per-launch random
//! token guarding the WebSocket endpoint. Used when the native WebKitGTK view cannot
//! render (this dev machine's X stack) so pass-1 and the measurements still run.

#![forbid(unsafe_code)]
#![deny(clippy::dbg_macro)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tungstenite::Message as WsMessage;

use crate::app_server::{Host, InboundMessage, SpawnConfig};

const DEFAULT_PORT: u16 = 5190;

/// Registry of connected browser clients for host-event broadcast.
struct Clients {
    map: Mutex<HashMap<u64, mpsc::SyncSender<String>>>,
    next_id: AtomicU64,
}

impl Clients {
    fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    fn insert(&self, tx: mpsc::SyncSender<String>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tx);
        id
    }

    fn remove(&self, id: u64) {
        self.map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    fn broadcast(&self, frame: &str) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, tx| tx.send(frame.to_owned()).is_ok());
    }
}

/// Runs the bridge server; blocks forever.
pub fn run(port: Option<u16>) -> ! {
    let port = port.unwrap_or(DEFAULT_PORT);
    let token = random_token();
    let dist_dir = resolve_dist_dir();

    let clients = Arc::new(Clients::new());
    // A host exists even when the backend failed to start: browsers see its state as the
    // first frame and can restart it through the `restart` frame.
    let host = Arc::new(Host::start(SpawnConfig {
        callback: {
            let callback_clients = Arc::clone(&clients);
            Arc::new(move |msg: InboundMessage| {
                let payload = inbound_to_payload(&msg);
                callback_clients.broadcast(&payload);
            })
        },
        binary: None,
        cwd: None,
    }));

    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("bridge: cannot bind 127.0.0.1:{port}: {e}"));

    println!(
        "bridge: serving {} on http://127.0.0.1:{port}/?t={token}",
        dist_dir.display()
    );
    let _ = std::io::stdout().flush();

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let host = Arc::clone(&host);
        let clients = Arc::clone(&clients);
        let dist_dir = dist_dir.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            let _ = handle_connection(stream, host, clients, dist_dir, token);
        });
    }
    unreachable!("listener.incoming() never returns None");
}

fn handle_connection(
    stream: std::net::TcpStream,
    host: Arc<Host>,
    clients: Arc<Clients>,
    dist_dir: std::path::PathBuf,
    token: String,
) -> std::io::Result<()> {
    let mut stream = stream;
    // Route via peek: tungstenite::accept parses the whole upgrade request itself, so
    // the socket must stay untouched for the WS path.
    let head = loop {
        let mut buf = [0u8; 2048];
        stream.set_nonblocking(true)?;
        let n = stream.peek(&mut buf);
        stream.set_nonblocking(false)?;
        match n {
            Ok(0) => return Ok(()),
            Ok(available) => {
                let bytes = buf[..available].to_vec();
                let head = String::from_utf8_lossy(&bytes).into_owned();
                if head.contains("\r\n\r\n") || head.contains("\n\n") {
                    break head;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    if head.starts_with("GET /ws") {
        if !head.contains(&format!("t={token}")) {
            let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n");
            return Ok(());
        }
        serve_ws(stream, host, clients);
        return Ok(());
    }

    // Static file request: consume the headers, then serve.
    let path = head
        .lines()
        .next()
        .unwrap_or("GET /")
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let mut reader = BufReader::new(stream.try_clone()?);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
    }
    serve_static(stream, &path, &dist_dir)
}

/// Upgrades to WebSocket (token already checked) and relays frames both ways.
fn serve_ws(stream: std::net::TcpStream, host: Arc<Host>, clients: Arc<Clients>) {
    let mut ws = match tungstenite::accept(stream) {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("bridge: websocket handshake failed: {e}");
            return;
        }
    };
    let _ = ws.get_ref().set_nonblocking(true);

    let (tx, rx) = mpsc::sync_channel::<String>(256);
    let client_id = clients.insert(tx);

    // The startup lifecycle events fired before this browser connected; replay the
    // current connection state so the indicator starts correct.
    let _ = ws.send(WsMessage::Text(
        inbound_to_payload(&InboundMessage::Connection(host.connection_event())).into(),
    ));

    loop {
        // Outbound frames from the host callback.
        match rx.try_recv() {
            Ok(frame) => {
                if ws.send(WsMessage::Text(frame.into())).is_err() {
                    break;
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        // Inbound frames from the browser.
        match ws.read() {
            Ok(WsMessage::Text(text)) => {
                handle_browser_frame(&host, &clients, client_id, &text);
            }
            Ok(WsMessage::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
    clients.remove(client_id);
}

fn handle_browser_frame(host: &Arc<Host>, clients: &Arc<Clients>, client_id: u64, text: &str) {
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let reply = |frame: Value| {
        if let Some(tx) = clients
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&client_id)
        {
            let _ = tx.send(serde_json::to_string(&frame).unwrap_or_default());
        }
    };
    match frame.get("type").and_then(Value::as_str) {
        Some("request") => {
            // Echo the browser's id: its pending map keys on it. (A bridge-side counter
            // would answer a different slot and hang the requester.)
            let local_id = frame.get("id").cloned().unwrap_or(Value::Null);
            let method = frame
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
            let host = Arc::clone(host);
            let clients = Arc::clone(clients);
            std::thread::spawn(move || {
                let result = host.request(&method, params);
                let payload = match result {
                    Ok(result) => {
                        json!({ "type": "response", "id": local_id, "ok": true, "result": result })
                    }
                    Err(e) => {
                        json!({ "type": "response", "id": local_id, "ok": false, "error": e.to_string() })
                    }
                };
                if let Some(tx) = clients
                    .map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&client_id)
                {
                    let _ = tx.send(serde_json::to_string(&payload).unwrap_or_default());
                }
            });
        }
        Some("respond") => {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            let result = frame.get("result").cloned().unwrap_or(Value::Null);
            let outcome = host.respond(&id, result).is_ok();
            reply(json!({ "type": "responded", "ok": outcome }));
        }
        Some("restart") => {
            // Respawn in place (optionally in a new working directory) on a dedicated
            // thread; the host broadcasts the lifecycle.
            let cwd = frame
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from);
            let host = Arc::clone(host);
            std::thread::spawn(move || {
                let mut config = host.config_snapshot();
                config.cwd = cwd;
                let _ = host.restart_with(config);
            });
        }
        Some("connection") => {
            // The current lifecycle state, for a browser that connected after startup.
            // A normal response frame carrying the browser's id: `RpcClient.connection()`
            // settles it through its pending map, the boot chain resumes.
            let state = serde_json::from_str::<Value>(&inbound_to_payload(
                &InboundMessage::Connection(host.connection_event()),
            ))
            .unwrap_or(Value::Null);
            reply(json!({
                "type": "response",
                "id": frame.get("id").cloned().unwrap_or(Value::Null),
                "ok": true,
                "result": state,
            }));
        }
        Some("shutdown") => {
            host.shutdown();
        }
        _ => {}
    }
}

fn serve_static(
    mut stream: std::net::TcpStream,
    path: &str,
    dist_dir: &std::path::Path,
) -> std::io::Result<()> {
    let rel = path.split('?').next().unwrap_or("/");
    let rel = rel.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.contains("..") {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return Ok(());
    }
    let file_path = dist_dir.join(rel);
    match std::fs::read(&file_path) {
        Ok(bytes) => {
            let mime = mime_for(&file_path);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            stream.write_all(head.as_bytes())?;
            stream.write_all(&bytes)?;
        }
        Err(_) => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nnot found");
        }
    }
    Ok(())
}

fn mime_for(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn resolve_dist_dir() -> std::path::PathBuf {
    // 1. `ui/dist` relative to the current directory (crate root), 2. relative to the
    // executable (`<crate>/target/debug/bridge` -> `<crate>/ui/dist`).
    let cwd = std::path::PathBuf::from("ui/dist");
    if cwd.is_dir() {
        return cwd;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.ancestors().nth(2)
    {
        let candidate = dir.join("ui/dist");
        if candidate.is_dir() {
            return candidate;
        }
    }
    std::path::PathBuf::from("ui/dist")
}

fn inbound_to_payload(msg: &InboundMessage) -> String {
    let value = match msg {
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
        InboundMessage::Connection(crate::app_server::ConnectionEvent::Connecting) => {
            json!({ "kind": "connection", "state": "connecting" })
        }
        InboundMessage::Connection(crate::app_server::ConnectionEvent::Connected) => {
            json!({ "kind": "connection", "state": "connected" })
        }
        InboundMessage::Connection(crate::app_server::ConnectionEvent::Restarting) => {
            json!({ "kind": "connection", "state": "restarting" })
        }
        InboundMessage::Connection(crate::app_server::ConnectionEvent::Disconnected { cause }) => {
            json!({ "kind": "connection", "state": "disconnected", "cause": cause })
        }
    };
    serde_json::to_string(&value).unwrap_or_default()
}

fn random_token() -> String {
    use std::fmt::Write as _;
    let mut bytes = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !ok {
        // Fallback: time-based; acceptable for the loopback PoC.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        bytes = now.to_le_bytes().to_vec().try_into().unwrap_or([0u8; 16]);
    }
    let mut out = String::new();
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `connection` control reply is a response frame carrying the browser's id:
    /// `RpcClient.connection()` settles it through its pending map, so the boot chain
    /// (initialized -> connection -> refresh -> booted) cannot hang on the bridge.
    #[test]
    fn connection_control_frame_settles_with_the_browser_id() {
        let clients = Arc::new(Clients::new());
        let host = Arc::new(Host::start(SpawnConfig {
            callback: Arc::new(|_| {}),
            binary: None,
            cwd: None,
        }));
        let (tx, rx) = mpsc::sync_channel(4);
        let client_id = clients.insert(tx);
        handle_browser_frame(
            &host,
            &clients,
            client_id,
            r#"{"type":"connection","id":7}"#,
        );
        clients.remove(client_id);
        drop(host);

        let frame: Value = serde_json::from_str(
            &rx.recv_timeout(Duration::from_secs(5))
                .expect("one reply frame"),
        )
        .expect("reply is JSON");
        assert_eq!(frame["type"], "response");
        assert_eq!(frame["id"], 7);
        assert_eq!(frame["ok"], true);
        assert_eq!(frame["result"]["kind"], "connection");
        assert!(matches!(
            frame["result"]["state"].as_str(),
            Some("connecting" | "connected" | "restarting" | "disconnected")
        ));
    }
}
