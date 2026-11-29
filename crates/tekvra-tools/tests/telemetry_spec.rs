//! Specification tests for the OTLP/HTTP JSON usage export (`phase8-otlp-usage-export`): request
//! shape against a mock collector, cumulative data points per model and token kind, installation
//! identity, and fail-safe behavior.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tekvra_config::{OtlpConfig, TelemetrySettings};
use tekvra_protocol::TokenUsage;
use tekvra_storage::StateIndex;
use tekvra_tools::telemetry::{
    ExportReport, OtlpExporter, build_otlp_metrics, install_trace_collector, run_exports,
    spawn_from_config, trace_span,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
const SERVER_ERROR: &str = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";

/// Accepts one connection per response, records each request (`head\r\n\r\nbody`) on the
/// channel, and answers with the matching response. Returns the metrics endpoint URL.
async fn spawn_collector(
    responses: Vec<&'static str>,
) -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind collector");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut raw = Vec::new();
            let mut buf = [0_u8; 4096];
            loop {
                let text = String::from_utf8_lossy(&raw).to_string();
                let body_start = text.find("\r\n\r\n").map(|i| i + 4);
                let content_length = text
                    .to_ascii_lowercase()
                    .split("content-length:")
                    .nth(1)
                    .and_then(|rest| rest.trim().split(['\r', ' ']).next())
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0);
                if let Some(start) = body_start
                    && raw.len() >= start + content_length
                {
                    break;
                }
                let n = match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                raw.extend_from_slice(&buf[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&raw).to_string());
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });
    (format!("http://127.0.0.1:{port}/v1/metrics"), rx)
}

fn open_index(tmp: &TempDir) -> Arc<Mutex<StateIndex>> {
    let dir = tmp.path().join("state");
    std::fs::create_dir_all(&dir).expect("mkdir state");
    Arc::new(Mutex::new(StateIndex::open(&dir).expect("open index")))
}

fn usage(input: u64, cached: u64, output: u64, reasoning: u64, cost: f64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        cached_input_tokens: cached,
        output_tokens: output,
        reasoning_tokens: reasoning,
        cost_usd: cost,
    }
}

fn record(index: &Arc<Mutex<StateIndex>>, model: &str, turn: &str, usage: &TokenUsage) {
    index
        .lock()
        .expect("lock")
        .record_usage("sess", turn, model, usage, 1_700_000_000)
        .expect("record usage");
}

fn config(endpoint: &str) -> OtlpConfig {
    OtlpConfig {
        endpoint: endpoint.to_string(),
        interval_secs: 60,
        headers: BTreeMap::from([
            ("x-tenant".to_string(), "acme".to_string()),
            (
                "Authorization".to_string(),
                "Bearer static-token".to_string(),
            ),
        ]),
        auth_token_env_var: Some("TEKVRA_SPEC_UNSET_TOKEN".to_string()),
        timeout_secs: 5,
        traces: true,
        traces_endpoint: None,
    }
}

/// `[{key, value: {stringValue}}]` → sorted map.
fn attributes(point: &Value) -> BTreeMap<String, String> {
    point["attributes"]
        .as_array()
        .expect("attributes array")
        .iter()
        .map(|a| {
            (
                a["key"].as_str().expect("key").to_string(),
                a["value"]["stringValue"]
                    .as_str()
                    .expect("value")
                    .to_string(),
            )
        })
        .collect()
}

fn point<'a>(metric: &'a Value, attrs: &[(&str, &str)]) -> &'a Value {
    metric["sum"]["dataPoints"]
        .as_array()
        .expect("data points")
        .iter()
        .find(|p| {
            let got = attributes(p);
            attrs
                .iter()
                .all(|(k, v)| got.get(*k).is_some_and(|g| g == v))
        })
        .unwrap_or_else(|| panic!("no data point for {attrs:?} in {metric}"))
}

#[tokio::test]
async fn otlp_export_posts_cumulative_totals_with_configured_headers() {
    let _trace_lock = trace_tests_lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let index = open_index(&tmp);
    record(&index, "openai/gpt-a", "t1", &usage(100, 40, 20, 5, 0.01));
    record(&index, "openai/gpt-a", "t2", &usage(100, 40, 20, 5, 0.01));
    record(
        &index,
        "anthropic/claude-b",
        "t3",
        &usage(1000, 0, 300, 120, 0.3),
    );
    let (endpoint, mut requests) = spawn_collector(vec![OK]).await;
    let exporter = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");

    let report = exporter.export_once(&index).await.expect("export succeeds");
    assert_eq!(
        report,
        ExportReport {
            models: 2,
            data_points: 12,
            spans: 0
        }
    );

    // One POST to the configured path with the content type and every configured header.
    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("collector received the export")
        .expect("channel");
    assert!(
        request.starts_with("POST /v1/metrics HTTP/1.1\r\n"),
        "{request}"
    );
    let head = request
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        head.contains("content-type: application/json\r\n"),
        "{head}"
    );
    assert!(
        head.contains("authorization: bearer static-token\r\n"),
        "{head}"
    );
    assert!(head.contains("x-tenant: acme\r\n"), "{head}");

    // OTLP/JSON body: resource identity, cumulative monotonic sums, per-model data points.
    let body: Value =
        serde_json::from_str(request.split("\r\n\r\n").nth(1).expect("body")).expect("json body");
    let resource =
        attributes(&json!({ "attributes": body["resourceMetrics"][0]["resource"]["attributes"] }));
    assert_eq!(resource["service.name"], "tekvra");
    assert_eq!(resource["service.version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(resource["service.instance.id"], exporter.instance_id());
    assert_eq!(exporter.instance_id().len(), 16);
    let scope = &body["resourceMetrics"][0]["scopeMetrics"][0];
    assert_eq!(scope["scope"]["name"], "tekvra.usage");
    let metrics = scope["metrics"].as_array().expect("metrics");
    let names = metrics
        .iter()
        .map(|m| m["name"].as_str().expect("name"))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        ["tekvra.llm.tokens", "tekvra.llm.cost", "tekvra.llm.turns"]
    );
    for metric in metrics {
        assert_eq!(metric["sum"]["aggregationTemporality"], 2, "{metric}");
        assert_eq!(metric["sum"]["isMonotonic"], true, "{metric}");
        for p in metric["sum"]["dataPoints"].as_array().expect("points") {
            let stamp = p["timeUnixNano"].as_str().expect("timeUnixNano string");
            assert!(stamp.len() >= 18 && stamp.bytes().all(|b| b.is_ascii_digit()));
        }
    }
    let (tokens, cost, turns) = (&metrics[0], &metrics[1], &metrics[2]);
    assert_eq!(
        tokens["sum"]["dataPoints"]
            .as_array()
            .expect("points")
            .len(),
        8
    );
    for (kind, expected) in [
        ("input", "200"),
        ("cached", "80"),
        ("output", "40"),
        ("reasoning", "10"),
    ] {
        assert_eq!(
            point(tokens, &[("type", kind), ("model", "openai/gpt-a")])["asInt"],
            expected
        );
    }
    assert_eq!(
        point(
            tokens,
            &[("type", "input"), ("model", "anthropic/claude-b")]
        )["asInt"],
        "1000"
    );
    assert_eq!(
        point(
            tokens,
            &[("type", "reasoning"), ("model", "anthropic/claude-b")]
        )["asInt"],
        "120"
    );
    let cost_a = point(cost, &[("model", "openai/gpt-a")])["asDouble"]
        .as_f64()
        .expect("asDouble");
    assert!((cost_a - 0.02).abs() < 1e-9, "{cost_a}");
    assert_eq!(
        point(cost, &[("model", "anthropic/claude-b")])["asDouble"],
        json!(0.3)
    );
    assert_eq!(point(turns, &[("model", "openai/gpt-a")])["asInt"], "2");
    assert_eq!(
        point(turns, &[("model", "anthropic/claude-b")])["asInt"],
        "1"
    );
}

/// An empty ledger sends nothing; the instance id is stable per state directory and distinct
/// elsewhere; an empty body still has the three metric families.
#[tokio::test]
async fn otlp_export_skips_empty_ledgers_and_identifies_installations_stably() {
    let _trace_lock = trace_tests_lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let index = open_index(&tmp);
    let (endpoint, mut requests) = spawn_collector(vec![OK]).await;
    let exporter = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");
    assert_eq!(
        exporter.export_once(&index).await.expect("export"),
        ExportReport {
            models: 0,
            data_points: 0,
            spans: 0
        }
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), requests.recv())
            .await
            .is_err(),
        "nothing is posted for an empty ledger"
    );

    let same_dir = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");
    let other_dir =
        OtlpExporter::new(&config(&endpoint), &tmp.path().join("elsewhere")).expect("exporter");
    assert_eq!(same_dir.instance_id(), exporter.instance_id());
    assert_ne!(other_dir.instance_id(), exporter.instance_id());

    let empty = build_otlp_metrics(&[], 7, "9.9.9", "instance");
    assert_eq!(
        empty["resourceMetrics"][0]["resource"]["attributes"][1]["value"]["stringValue"],
        "9.9.9"
    );
    let metrics = empty["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
        .as_array()
        .expect("metrics");
    assert_eq!(metrics.len(), 3);
    assert!(metrics.iter().all(|m| {
        m["sum"]["dataPoints"]
            .as_array()
            .expect("points")
            .is_empty()
    }));
}

/// Collector errors and unreachable endpoints return bounded errors, the loop keeps running
/// after a failure, and invalid or missing configuration starts nothing.
#[tokio::test]
async fn otlp_export_failures_are_bounded_and_the_loop_keeps_running() {
    let _trace_lock = trace_tests_lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let index = open_index(&tmp);
    record(&index, "openai/gpt-a", "t1", &usage(10, 0, 1, 0, 0.001));

    // HTTP 500 is a bounded error that names the status.
    let (endpoint, _requests) = spawn_collector(vec![SERVER_ERROR]).await;
    let exporter = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");
    let err = exporter
        .export_once(&index)
        .await
        .expect_err("500 must fail");
    assert!(err.contains("HTTP 500"), "{err}");
    assert!(!err.contains("static-token"), "{err}");

    // The loop exports again after a failure.
    let (endpoint, mut requests) = spawn_collector(vec![SERVER_ERROR, OK]).await;
    let exporter = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");
    let task_index = Arc::clone(&index);
    let task = tokio::spawn(run_exports(exporter, task_index, Duration::from_millis(50)));
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .expect("the loop keeps exporting")
            .expect("channel");
    }
    task.abort();

    // Connection refused and malformed settings.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let exporter = OtlpExporter::new(
        &config(&format!("http://127.0.0.1:{port}/v1/metrics")),
        tmp.path(),
    )
    .expect("exporter");
    let err = exporter
        .export_once(&index)
        .await
        .expect_err("refused must fail");
    assert!(err.contains("failed"), "{err}");

    let mut bad = config("ftp://collector.example/v1/metrics");
    let err = OtlpExporter::new(&bad, tmp.path()).expect_err("scheme");
    assert!(err.contains("must use `http://` or `https://`"), "{err}");
    bad.endpoint = "not a url".to_string();
    assert!(
        OtlpExporter::new(&bad, tmp.path())
            .expect_err("url")
            .contains("not a valid URL")
    );
    bad = config("https://collector.example/v1/metrics");
    bad.interval_secs = 0;
    assert!(
        OtlpExporter::new(&bad, tmp.path())
            .expect_err("interval")
            .contains("at least 1")
    );

    assert!(spawn_from_config(&TelemetrySettings::default(), tmp.path(), &index).is_none());
    let valid = TelemetrySettings {
        otlp: Some(config("https://collector.example/v1/metrics")),
    };
    let task = spawn_from_config(&valid, Path::new("/tmp/tekvra-state"), &index).expect("task");
    task.stop();
    // A default (empty-endpoint) table is invalid and disables the export instead of failing.
    let invalid = TelemetrySettings {
        otlp: Some(OtlpConfig::default()),
    };
    assert!(spawn_from_config(&invalid, tmp.path(), &index).is_none());
}

/// Every exporter drains the process-wide span sink, so the tests take turns.
async fn trace_tests_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

fn body_of(raw: &str) -> Value {
    serde_json::from_str(raw.split("\r\n\r\n").nth(1).expect("body")).expect("json body")
}

#[tokio::test]
async fn otlp_export_posts_turn_and_tool_spans_to_the_derived_traces_endpoint() {
    let _trace_lock = trace_tests_lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let index = open_index(&tmp);
    let collector = install_trace_collector();
    collector.drain();
    let (endpoint, mut requests) = spawn_collector(vec![OK]).await;
    let workspace = tmp.path();
    let turn = trace_span(None, "turn", workspace, "sess_trace").expect("collector");
    let tool = trace_span(
        Some(turn.context()),
        "tool file_read",
        workspace,
        "sess_trace",
    )
    .expect("collector");
    tool.end(
        vec![
            ("tekvra.tool.name", "file_read".to_string()),
            ("tekvra.tool.call_id", "call_1".to_string()),
            ("tekvra.tool.status", "ok".to_string()),
        ],
        false,
    );
    turn.end(vec![("tekvra.turn.status", "completed".to_string())], false);

    // The ledger is empty: metrics are skipped, the spans still go out.
    let exporter = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");
    assert_eq!(exporter.export_once(&index).await.expect("export").spans, 2);
    let raw = requests.recv().await.expect("trace request");
    assert!(raw.starts_with("POST /v1/traces HTTP/1.1\r\n"), "{raw}");
    let lower = raw.to_ascii_lowercase();
    assert!(lower.contains("content-type: application/json"), "{raw}");
    assert!(lower.contains("x-tenant: acme"), "{raw}");
    assert!(
        lower.contains("authorization: bearer static-token"),
        "{raw}"
    );
    let body = body_of(&raw);
    assert_eq!(
        body["resourceSpans"][0]["scopeSpans"][0]["scope"]["name"],
        "tekvra.traces"
    );
    assert_eq!(
        body["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
        "tekvra"
    );
    let spans = body["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("spans");
    assert_eq!(spans.len(), 2);
    let slug = workspace.file_name().unwrap().to_string_lossy().to_string();
    let tool_attrs = attributes(&spans[0]);
    let turn_attrs = attributes(&spans[1]);
    assert_eq!(spans[0]["name"], "tool file_read");
    assert_eq!(spans[1]["name"], "turn");
    assert_eq!(spans[0]["parentSpanId"], spans[1]["spanId"]);
    assert_eq!(spans[0]["traceId"], spans[1]["traceId"]);
    assert!(spans[1].get("parentSpanId").is_none());
    assert_eq!(spans[0]["status"]["code"], 1);
    assert_eq!(tool_attrs["tekvra.workspace"], slug);
    assert_eq!(turn_attrs["tekvra.workspace"], slug);
    assert_eq!(tool_attrs["tekvra.session.id"], "sess_trace");
    assert_eq!(tool_attrs["tekvra.tool.call_id"], "call_1");
    assert_eq!(tool_attrs["tekvra.tool.status"], "ok");
    assert_eq!(turn_attrs["tekvra.turn.status"], "completed");

    // Drained once: the next export has nothing to send and never connects.
    assert_eq!(exporter.export_once(&index).await.expect("export").spans, 0);
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn otlp_export_buffers_spans_while_disabled_or_rejected_and_honors_a_custom_endpoint() {
    let _trace_lock = trace_tests_lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let index = open_index(&tmp);
    let collector = install_trace_collector();
    collector.drain();
    let workspace = tmp.path();
    trace_span(None, "turn", workspace, "sess_trace")
        .expect("collector")
        .end(vec![], false);

    // `traces = false`: no trace request, the span stays buffered.
    let (endpoint, mut requests) = spawn_collector(vec![OK]).await;
    let mut disabled = config(&endpoint);
    disabled.traces = false;
    let exporter = OtlpExporter::new(&disabled, tmp.path()).expect("exporter");
    assert_eq!(
        exporter.export_once(&index).await.expect("export"),
        ExportReport {
            models: 0,
            data_points: 0,
            spans: 0
        }
    );
    assert!(requests.try_recv().is_err());
    assert_eq!(collector.pending(usize::MAX).len(), 1);

    // A rejected export is a bounded error naming the traces endpoint; the span is kept.
    let (endpoint, _rejected) = spawn_collector(vec![SERVER_ERROR]).await;
    let exporter = OtlpExporter::new(&config(&endpoint), tmp.path()).expect("exporter");
    let err = exporter
        .export_once(&index)
        .await
        .expect_err("500 must fail");
    assert!(
        err.contains("/v1/traces") && err.contains("HTTP 500"),
        "{err}"
    );
    assert!(!err.contains("static-token"), "{err}");
    assert_eq!(collector.pending(usize::MAX).len(), 1);

    // `traces_endpoint` is used verbatim, independently of the metrics endpoint.
    let (traces, mut requests) = spawn_collector(vec![OK]).await;
    let mut custom = config("http://127.0.0.1:9/v1/metrics");
    custom.traces_endpoint = Some(traces.replace("/v1/metrics", "/v1/traces"));
    let exporter = OtlpExporter::new(&custom, tmp.path()).expect("exporter");
    assert_eq!(exporter.export_once(&index).await.expect("export").spans, 1);
    assert!(
        requests
            .recv()
            .await
            .expect("trace request")
            .starts_with("POST /v1/traces HTTP/1.1\r\n")
    );
    assert!(collector.pending(usize::MAX).is_empty());

    // A malformed custom endpoint disables the export with a message naming the setting.
    let mut bad = config("https://collector.example/v1/metrics");
    bad.traces_endpoint = Some("ftp://collector.example/v1/traces".to_string());
    let err = OtlpExporter::new(&bad, tmp.path()).expect_err("scheme");
    assert!(
        err.contains("traces_endpoint") && err.contains("http://"),
        "{err}"
    );
    bad.traces_endpoint = Some("not a url".to_string());
    assert!(
        OtlpExporter::new(&bad, tmp.path())
            .expect_err("url")
            .contains("not a valid URL")
    );
}
