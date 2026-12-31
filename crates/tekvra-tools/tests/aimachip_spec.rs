//! Integration tests for the Aimachip proxy against a fake platform
//! server on loopback: fetch, cache hit without re-fetch, expiry and
//! force-refresh behaviour, and upstream error mapping.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tekvra_tools::{
    AimachipError, AimachipProxy, FileCache, PlatformClient, ReqwestPlatformClient,
    StaticTokenSource, Token, TokenResolver, TokenSource,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One recorded request: method, path, and the `x-auth-token` header.
#[derive(Debug, Clone, PartialEq)]
struct Recorded {
    method: String,
    path: String,
    token: Option<String>,
}

/// Serves canned responses keyed by path; counts hits per path.
struct FakePlatform {
    addr: String,
    hits: Arc<Mutex<Vec<Recorded>>>,
}

impl FakePlatform {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake platform");
        let addr = listener.local_addr().expect("addr").to_string();
        let hits: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
        let hits_task = Arc::clone(&hits);
        tokio::spawn(async move {
            let listener = listener;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let hits = Arc::clone(&hits_task);
                tokio::spawn(handle(stream, hits));
            }
        });
        Self { addr, hits }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn hits(&self) -> Vec<Recorded> {
        self.hits.lock().expect("lock").clone()
    }
}

async fn handle(mut stream: TcpStream, hits: Arc<Mutex<Vec<Recorded>>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let token = lines
        .find(|line| line.to_ascii_lowercase().starts_with("x-auth-token:"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim().to_owned());
    hits.lock().expect("lock").push(Recorded {
        method,
        path: path.clone(),
        token,
    });

    let (status, body) = match path.as_str() {
        "/api/products" => ("200 OK", r#"[{"id":92,"name":"thermometer"}]"#),
        "/api/products/92/sf-artifacts" => ("200 OK", r#"[{"file":"firmware.bin","size":370240}]"#),
        "/api/products/401/sf-artifacts" => ("401 Unauthorized", r#"{"error":"未登录"}"#),
        "/api/products/500/sf-artifacts" => ("500 Internal Server Error", r#"{"error":"boom"}"#),
        "/api/products/204/sf-artifacts" => ("200 OK", "not json"),
        _ => ("404 Not Found", r#"{"error":"nope"}"#),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

fn token() -> Token {
    Token::parse("test-token").expect("token")
}

fn static_source(value: &str) -> Arc<dyn TokenSource> {
    Arc::new(StaticTokenSource(Some(value.to_owned())))
}

#[tokio::test]
async fn client_fetches_products_and_firmware_with_auth_header() {
    let platform = FakePlatform::start().await;
    let client = ReqwestPlatformClient::new(&platform.base_url());
    let products = client.products(&token()).await.expect("products");
    assert_eq!(products, json!([{ "id": 92, "name": "thermometer" }]));
    let firmware = client
        .firmware_metadata(&token(), "92")
        .await
        .expect("firmware");
    assert_eq!(
        firmware,
        json!([{ "file": "firmware.bin", "size": 370240 }])
    );
    let hits = platform.hits();
    assert_eq!(
        hits,
        vec![
            Recorded {
                method: "GET".to_owned(),
                path: "/api/products".to_owned(),
                token: Some("test-token".to_owned()),
            },
            Recorded {
                method: "GET".to_owned(),
                path: "/api/products/92/sf-artifacts".to_owned(),
                token: Some("test-token".to_owned()),
            },
        ]
    );
}

#[tokio::test]
async fn client_maps_upstream_statuses_to_structured_errors() {
    let platform = FakePlatform::start().await;
    let client = ReqwestPlatformClient::new(&platform.base_url());
    assert_eq!(
        client.firmware_metadata(&token(), "401").await,
        Err(AimachipError::AuthRequired)
    );
    assert_eq!(
        client.firmware_metadata(&token(), "500").await,
        Err(AimachipError::Upstream {
            status: 500,
            path: "/api/products/500/sf-artifacts".to_owned(),
        })
    );
    assert_eq!(
        client.firmware_metadata(&token(), "204").await,
        Err(AimachipError::InvalidResponse {
            path: "/api/products/204/sf-artifacts".to_owned(),
        })
    );
    assert_eq!(
        client.firmware_metadata(&token(), "999").await,
        Err(AimachipError::Upstream {
            status: 404,
            path: "/api/products/999/sf-artifacts".to_owned(),
        })
    );
}

#[tokio::test]
async fn proxy_caches_under_app_data_dir_and_serves_hit_without_refetch() {
    let platform = FakePlatform::start().await;
    let dir = TempDir::new().expect("tempdir");
    let proxy = AimachipProxy::new(
        Arc::new(ReqwestPlatformClient::new(&platform.base_url())),
        FileCache::with_default_ttl(dir.path()),
        TokenResolver::new(Some(static_source("test-token")), None),
    );
    let first = proxy.products(false).await.expect("first fetch");
    assert!(!first.cached);
    let second = proxy.products(false).await.expect("cache hit");
    assert!(second.cached);
    assert_eq!(second.payload, first.payload);
    assert_eq!(platform.hits().len(), 1);
    // Cache lives under <app data dir>/aimachip/cache.
    let cached = std::fs::read_to_string(dir.path().join("aimachip/cache/products.json"))
        .expect("cache file");
    let entry: Value = serde_json::from_str(&cached).expect("cache json");
    assert_eq!(
        entry["payload"],
        json!([{ "id": 92, "name": "thermometer" }])
    );
    assert!(
        entry["expires_at"].as_u64().expect("expires")
            > entry["fetched_at"].as_u64().expect("fetched")
    );
}

#[tokio::test]
async fn proxy_force_refresh_and_expiry_refetch() {
    let platform = FakePlatform::start().await;
    let dir = TempDir::new().expect("tempdir");
    let proxy = AimachipProxy::new(
        Arc::new(ReqwestPlatformClient::new(&platform.base_url())),
        FileCache::new(dir.path(), Duration::ZERO),
        TokenResolver::new(Some(static_source("test-token")), None),
    );
    proxy.products(false).await.expect("first");
    // Zero TTL: the entry is stale immediately, so the second call refetches.
    let second = proxy.products(false).await.expect("expired refetch");
    assert!(!second.cached);
    assert_eq!(platform.hits().len(), 2);
    proxy.products(true).await.expect("forced refresh");
    assert_eq!(platform.hits().len(), 3);
}

#[tokio::test]
async fn proxy_maps_upstream_errors_and_does_not_cache_failures() {
    let platform = FakePlatform::start().await;
    let dir = TempDir::new().expect("tempdir");
    let proxy = AimachipProxy::new(
        Arc::new(ReqwestPlatformClient::new(&platform.base_url())),
        FileCache::with_default_ttl(dir.path()),
        TokenResolver::new(Some(static_source("test-token")), None),
    );
    let err = proxy
        .firmware_metadata("401", false)
        .await
        .expect_err("401 maps to auth_required");
    assert_eq!(err.kind(), "auth_required");
    // No cache file was written for the failed fetch.
    assert!(!dir.path().join("aimachip/cache/firmware-401.json").exists());
}

#[tokio::test]
async fn proxy_without_token_reports_no_token_state() {
    let platform = FakePlatform::start().await;
    let dir = TempDir::new().expect("tempdir");
    let proxy = AimachipProxy::new(
        Arc::new(ReqwestPlatformClient::new(&platform.base_url())),
        FileCache::with_default_ttl(dir.path()),
        TokenResolver::new(None, None),
    );
    let err = proxy.products(false).await.expect_err("no token");
    assert_eq!(err.kind(), "no_token");
    assert!(platform.hits().is_empty());
}
