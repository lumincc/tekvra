//! Opt-in OTLP/HTTP JSON telemetry export (`[telemetry.otlp]`, global config only).
//!
//! Every export sends the ledger's **cumulative** per-model totals as monotonic sums, so nothing
//! is buffered and an export that never happens (the session ended between intervals) loses
//! nothing. With trace export on, the same export also drains the in-process span buffer: one
//! root `turn` span per agent turn with one `tool` child per model-initiated tool call, attributed
//! by workspace slug. Failures are logged and never affect the session.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tekvra_config::{OtlpConfig, TelemetrySettings};
use tekvra_storage::{StateIndex, UsageGroupBy, UsageRow};

/// OTLP `AggregationTemporality::CUMULATIVE`.
const TEMPORALITY_CUMULATIVE: u8 = 2;
/// Finished spans kept per process; overflow drops the oldest.
const TRACE_BUFFER_CAP: usize = 4096;
/// Spans sent per export; the rest go out on the next interval.
const TRACE_EXPORT_CAP: usize = 1024;
/// Workspace roots whose slug is memoized.
const WORKSPACE_MEMO_CAP: usize = 8;

/// Sends OTLP/JSON metric and trace exports for one state directory.
#[derive(Debug)]
pub struct OtlpExporter {
    endpoint: String,
    /// Endpoint without its query string, for logs and errors.
    redacted_endpoint: String,
    /// Trace endpoint; `None` when `traces = false`.
    traces_endpoint: Option<String>,
    /// Trace endpoint without its query string, for logs and errors.
    redacted_traces_endpoint: Option<String>,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
    version: &'static str,
    instance_id: String,
}

/// Outcome of one export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportReport {
    /// Models present in the ledger (rows aggregated).
    pub models: usize,
    /// Data points sent (six per model).
    pub data_points: usize,
    /// Trace spans sent in this export.
    pub spans: usize,
}

impl OtlpExporter {
    /// Builds an exporter from `[telemetry.otlp]`; `state_dir` only feeds the instance id.
    ///
    /// # Errors
    /// Returns a message naming the setting when the endpoint is not an `http(s)` URL or the
    /// intervals are zero.
    pub fn new(config: &OtlpConfig, state_dir: &Path) -> Result<Self, String> {
        let endpoint = config.endpoint.trim().to_string();
        let parsed = reqwest::Url::parse(&endpoint)
            .map_err(|e| format!("`[telemetry.otlp] endpoint` is not a valid URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "`[telemetry.otlp] endpoint` must use `http://` or `https://` (got `{}`)",
                parsed.scheme()
            ));
        }
        if config.interval_secs == 0 || config.timeout_secs == 0 {
            return Err(
                "`[telemetry.otlp]` `interval_secs` and `timeout_secs` must be at least 1"
                    .to_string(),
            );
        }
        let mut headers: Vec<(String, String)> = config
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(var) = &config.auth_token_env_var
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        {
            match std::env::var(var) {
                Ok(token) if !token.is_empty() => {
                    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
                }
                _ => tracing::warn!(
                    "`[telemetry.otlp] auth_token_env_var = {var}` is unset; exporting without authorization"
                ),
            }
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.timeout_secs))
            .user_agent(format!("tekvra/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("`[telemetry.otlp]` failed building the HTTP client: {e}"))?;
        let redacted = |url: &reqwest::Url| {
            url.query().map_or_else(
                || url.as_str().to_string(),
                |_| {
                    url.as_str()
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_string()
                },
            )
        };
        let redacted_endpoint = redacted(&parsed);
        let traces = config.traces.then(|| {
            let url = config.traces_endpoint.as_deref().map_or_else(
                || derive_traces_endpoint(&parsed),
                |custom| custom.trim().to_string(),
            );
            let parsed_traces = reqwest::Url::parse(&url).map_err(|e| {
                format!("`[telemetry.otlp] traces_endpoint` is not a valid URL: {e}")
            })?;
            if !matches!(parsed_traces.scheme(), "http" | "https") {
                return Err(format!(
                    "`[telemetry.otlp] traces_endpoint` must use `http://` or `https://` (got `{}`)",
                    parsed_traces.scheme()
                ));
            }
            Ok((url, redacted(&parsed_traces)))
        });
        let (traces_endpoint, redacted_traces_endpoint) = match traces {
            Some(Ok(pair)) => (Some(pair.0), Some(pair.1)),
            Some(Err(message)) => return Err(message),
            None => (None, None),
        };
        Ok(Self {
            endpoint,
            redacted_endpoint,
            traces_endpoint,
            redacted_traces_endpoint,
            headers,
            client,
            version: env!("CARGO_PKG_VERSION"),
            instance_id: instance_id(state_dir),
        })
    }

    /// Stable, non-revealing identifier for this installation (16 hex characters).
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// POSTs one metrics export (non-empty ledger) and then one trace export (buffered spans);
    /// each is skipped when it has nothing to send and neither failure skips the other.
    ///
    /// # Errors
    /// Returns a bounded message for ledger, transport, and HTTP status failures.
    pub async fn export_once(
        &self,
        index: &Arc<Mutex<StateIndex>>,
    ) -> Result<ExportReport, String> {
        let metrics = self.export_metrics(index).await;
        let spans = self.export_traces().await;
        match (metrics, spans) {
            (Err(message), _) | (_, Err(message)) => Err(message),
            (Ok(report), Ok(spans)) => Ok(ExportReport { spans, ..report }),
        }
    }

    /// Reads the ledger and POSTs one export; an empty ledger sends nothing.
    async fn export_metrics(&self, index: &Arc<Mutex<StateIndex>>) -> Result<ExportReport, String> {
        let rows = {
            let guard = index
                .lock()
                .map_err(|_| "state index lock poisoned".to_string())?;
            guard
                .usage_aggregate(None, UsageGroupBy::Model)
                .map_err(|e| format!("reading the usage ledger: {e}"))?
        };
        if rows.is_empty() {
            return Ok(ExportReport {
                models: 0,
                data_points: 0,
                spans: 0,
            });
        }
        let stamp = now_nanos();
        let body = build_otlp_metrics(&rows, stamp, self.version, &self.instance_id);
        self.post(&self.endpoint, &self.redacted_endpoint, &body)
            .await?;
        Ok(ExportReport {
            models: rows.len(),
            data_points: rows.len() * 6,
            spans: 0,
        })
    }

    /// POSTs up to [`TRACE_EXPORT_CAP`] buffered spans and forgets them once accepted; a
    /// rejected export leaves them buffered for the next interval.
    async fn export_traces(&self) -> Result<usize, String> {
        let (Some(endpoint), Some(redacted)) = (
            self.traces_endpoint.as_deref(),
            self.redacted_traces_endpoint.as_deref(),
        ) else {
            return Ok(0);
        };
        let Some(collector) = TRACE_COLLECTOR.get() else {
            return Ok(0);
        };
        let spans = collector.pending(TRACE_EXPORT_CAP);
        if spans.is_empty() {
            return Ok(0);
        }
        let body = build_otlp_traces(&spans, self.version, &self.instance_id);
        self.post(endpoint, redacted, &body).await?;
        collector.forget(spans.len());
        Ok(spans.len())
    }

    /// POSTs one OTLP/JSON body with the configured headers; redirects are never followed.
    async fn post(&self, endpoint: &str, redacted: &str, body: &Value) -> Result<(), String> {
        let mut request = self
            .client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let response = request
            .json(body)
            .send()
            .await
            .map_err(|e| format!("OTLP export to `{redacted}` failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "OTLP export to `{redacted}` returned HTTP {status}"
            ));
        }
        Ok(())
    }
}

/// Running export task; dropping it detaches the task, [`OtlpTask::stop`] cancels it.
#[derive(Debug)]
pub struct OtlpTask {
    handle: tokio::task::JoinHandle<()>,
}

impl OtlpTask {
    /// Cancels the export loop.
    pub fn stop(self) {
        self.handle.abort();
    }
}

/// Starts the export loop when `[telemetry.otlp]` is configured, otherwise returns `None`.
/// Invalid settings are logged once and disable the export instead of failing the session.
pub fn spawn_from_config(
    settings: &TelemetrySettings,
    state_dir: &Path,
    index: &Arc<Mutex<StateIndex>>,
) -> Option<OtlpTask> {
    let config = settings.otlp.as_ref()?;
    let exporter = match OtlpExporter::new(config, state_dir) {
        Ok(exporter) => exporter,
        Err(message) => {
            tracing::warn!("telemetry export disabled: {message}");
            return None;
        }
    };
    if config.traces {
        install_trace_collector();
    }
    let index = Arc::clone(index);
    let interval = Duration::from_secs(config.interval_secs);
    Some(OtlpTask {
        handle: tokio::spawn(run_exports(exporter, index, interval)),
    })
}

/// Exports immediately, then every `interval`; logs each distinct failure message once per
/// streak and never returns on failure.
pub async fn run_exports(
    exporter: OtlpExporter,
    index: Arc<Mutex<StateIndex>>,
    interval: Duration,
) {
    let mut seen = HashSet::new();
    loop {
        match exporter.export_once(&index).await {
            Ok(_) => seen.clear(),
            Err(message) => {
                if seen.insert(message.clone()) {
                    tracing::warn!(
                        "telemetry export failed (identical follow-up failures stay silent): {message}"
                    );
                }
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// Identity of one span; a tool span's `parent` is its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanContext {
    trace_id: [u8; 16],
    span_id: [u8; 8],
}

/// One finished span, in the order it ended.
#[derive(Debug, Clone)]
pub struct TraceSpan {
    pub context: SpanContext,
    pub parent: Option<SpanContext>,
    pub name: String,
    pub start_nanos: u128,
    pub end_nanos: u128,
    pub attributes: Vec<(&'static str, String)>,
    /// Sets OTLP `status.code = 2` without a message: error text may quote paths or arguments.
    pub error: bool,
}

/// In-process span buffer shared by every session of the host and drained by the exporter.
#[derive(Debug)]
pub struct TraceCollector {
    spans: Mutex<Vec<TraceSpan>>,
    counter: AtomicU64,
    workspaces: Mutex<Vec<(PathBuf, String)>>,
}

impl TraceCollector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            spans: Mutex::new(Vec::new()),
            counter: AtomicU64::new(0),
            workspaces: Mutex::new(Vec::new()),
        }
    }

    fn start(
        self: &Arc<Self>,
        parent: Option<SpanContext>,
        name: &str,
        workspace_root: &Path,
        session_id: &str,
    ) -> SpanHandle {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        let (mut context, start_nanos) = SpanContext::fresh(counter, name);
        if let Some(parent) = parent {
            context.trace_id = parent.trace_id;
        }
        SpanHandle {
            collector: Arc::clone(self),
            span: TraceSpan {
                context,
                parent,
                name: name.to_string(),
                start_nanos,
                end_nanos: start_nanos,
                attributes: vec![
                    ("tekvra.workspace", self.workspace_slug(workspace_root)),
                    ("tekvra.session.id", session_id.to_string()),
                ],
                error: false,
            },
        }
    }

    fn record(&self, span: TraceSpan) {
        let mut spans = self
            .spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if spans.len() >= TRACE_BUFFER_CAP {
            spans.remove(0);
        }
        spans.push(span);
    }

    /// Oldest finished spans, at most `cap`, left in the buffer.
    #[must_use]
    pub fn pending(&self, cap: usize) -> Vec<TraceSpan> {
        self.spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .take(cap)
            .cloned()
            .collect()
    }

    /// Forgets the `count` oldest spans once the collector accepted them.
    pub fn forget(&self, count: usize) {
        let mut spans = self
            .spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = count.min(spans.len());
        spans.drain(..count);
    }

    /// Removes and returns every buffered span.
    pub fn drain(&self) -> Vec<TraceSpan> {
        std::mem::take(
            &mut *self
                .spans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn workspace_slug(&self, root: &Path) -> String {
        if let Some((_, slug)) = self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(seen, _)| seen == root)
        {
            return slug.clone();
        }
        let slug = workspace_slug(root);
        let mut memo = self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if memo.len() >= WORKSPACE_MEMO_CAP {
            memo.remove(0);
        }
        memo.push((root.to_path_buf(), slug.clone()));
        slug
    }
}

impl Default for TraceCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl SpanContext {
    /// Ids from FNV-1a over the clock, the process, the process-wide counter, and the name.
    fn fresh(counter: u64, name: &str) -> (Self, u128) {
        let start_nanos = now_nanos();
        let pid = u64::from(std::process::id());
        let low = ((start_nanos & u128::from(u64::MAX)) as u64) ^ counter.rotate_left(17) ^ pid;
        let high = (start_nanos >> 64) as u64 ^ counter ^ pid.rotate_left(23);
        let mut trace_id = [0_u8; 16];
        trace_id[..8].copy_from_slice(&fnv1a(low, name).to_be_bytes());
        trace_id[8..].copy_from_slice(&fnv1a(high ^ 0x9e37_79b9_7f4a_7c15, name).to_be_bytes());
        let span_id = fnv1a(low ^ high.rotate_left(29), name).to_be_bytes();
        (Self { trace_id, span_id }, start_nanos)
    }
}

/// A started span; [`SpanHandle::end`] records it, dropping it records nothing.
#[derive(Debug)]
pub struct SpanHandle {
    collector: Arc<TraceCollector>,
    span: TraceSpan,
}

impl SpanHandle {
    /// Identity other spans attach to as their parent.
    #[must_use]
    pub fn context(&self) -> SpanContext {
        self.span.context
    }

    /// Ends the span with `attributes` appended after the workspace and session attributes.
    pub fn end(mut self, attributes: Vec<(&'static str, String)>, error: bool) {
        self.span.end_nanos = now_nanos();
        self.span.attributes.extend(attributes);
        self.span.error = error;
        self.collector.record(self.span);
    }
}

/// Process-wide span sink; empty until the exporting host installs it (`app-server`/`acp`
/// never do), so `OnceLock` rather than `LazyLock`: absence is the "telemetry off" signal.
static TRACE_COLLECTOR: OnceLock<Arc<TraceCollector>> = OnceLock::new();

/// Installs the span sink, returning the live collector.
pub fn install_trace_collector() -> Arc<TraceCollector> {
    Arc::clone(TRACE_COLLECTOR.get_or_init(|| Arc::new(TraceCollector::new())))
}

/// Starts a span attributed to the workspace and session; `None` where telemetry is off.
#[must_use]
pub fn trace_span(
    parent: Option<SpanContext>,
    name: &str,
    workspace_root: &Path,
    session_id: &str,
) -> Option<SpanHandle> {
    TRACE_COLLECTOR
        .get()
        .map(|collector| collector.start(parent, name, workspace_root, session_id))
}

fn fnv1a(seed: u64, text: &str) -> u64 {
    let mut hash = seed ^ 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Builds an OTLP/JSON `ExportMetricsServiceRequest` from per-model ledger rows.
///
/// `tekvra.llm.tokens` carries one point per token kind (`type` attribute) and model,
/// `tekvra.llm.cost` one `asDouble` per model, and `tekvra.llm.turns` one `asInt` per model — all
/// cumulative monotonic sums stamped at `now_nanos`.
#[must_use]
pub fn build_otlp_metrics(
    rows: &[UsageRow],
    now_nanos: u128,
    version: &str,
    instance_id: &str,
) -> Value {
    let attr = |key: &str, value: &str| json!({ "key": key, "value": { "stringValue": value } });
    let stamp = now_nanos.to_string();
    let mut tokens = Vec::new();
    let mut cost = Vec::new();
    let mut turns = Vec::new();
    for row in rows {
        let model = attr("model", &row.key);
        for (kind, value) in [
            ("input", row.input_tokens),
            ("cached", row.cached_input_tokens),
            ("output", row.output_tokens),
            ("reasoning", row.reasoning_tokens),
        ] {
            tokens.push(json!({
                "attributes": [attr("type", kind), model.clone()],
                "timeUnixNano": stamp,
                "asInt": value.to_string(),
            }));
        }
        cost.push(json!({
            "attributes": [model.clone()],
            "timeUnixNano": stamp,
            "asDouble": row.cost_usd,
        }));
        turns.push(json!({
            "attributes": [model],
            "timeUnixNano": stamp,
            "asInt": row.turns.to_string(),
        }));
    }
    let sum = |name: &str, description: &str, unit: &str, points: Vec<Value>| {
        json!({
            "name": name,
            "description": description,
            "unit": unit,
            "sum": {
                "aggregationTemporality": TEMPORALITY_CUMULATIVE,
                "isMonotonic": true,
                "dataPoints": points,
            },
        })
    };
    json!({
        "resourceMetrics": [{
            "resource": {
                "attributes": [
                    attr("service.name", "tekvra"),
                    attr("service.version", version),
                    attr("service.instance.id", instance_id),
                ],
            },
            "scopeMetrics": [{
                "scope": { "name": "tekvra.usage" },
                "metrics": [
                    sum("tekvra.llm.tokens", "Tokens recorded in the usage ledger, by kind and model.", "{token}", tokens),
                    sum("tekvra.llm.cost", "Estimated USD cost recorded in the usage ledger, by model.", "USD", cost),
                    sum("tekvra.llm.turns", "Turns recorded in the usage ledger, by model.", "{turn}", turns),
                ],
            }],
        }],
    })
}

/// Builds an OTLP/JSON `ExportTraceServiceRequest` from finished spans: hex ids, string nanos,
/// `parentSpanId` only for children, `status.code` 1 (`OK`) or 2 (`ERROR`, no message), and the
/// resource attributes of the metrics export.
#[must_use]
pub fn build_otlp_traces(spans: &[TraceSpan], version: &str, instance_id: &str) -> Value {
    let attr = |key: &str, value: &str| json!({ "key": key, "value": { "stringValue": value } });
    let spans = spans
        .iter()
        .map(|span| {
            let mut object = json!({
                "traceId": hex(&span.context.trace_id),
                "spanId": hex(&span.context.span_id),
                "name": span.name,
                "kind": 1,
                "startTimeUnixNano": span.start_nanos.to_string(),
                "endTimeUnixNano": span.end_nanos.to_string(),
                "attributes": span
                    .attributes
                    .iter()
                    .map(|(key, value)| attr(key, value))
                    .collect::<Vec<_>>(),
                "status": { "code": if span.error { 2 } else { 1 } },
            });
            if let Some(parent) = span.parent {
                object["parentSpanId"] = Value::String(hex(&parent.span_id));
            }
            object
        })
        .collect::<Vec<_>>();
    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    attr("service.name", "tekvra"),
                    attr("service.version", version),
                    attr("service.instance.id", instance_id),
                ],
            },
            "scopeSpans": [{ "scope": { "name": "tekvra.traces" }, "spans": spans }],
        }],
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Trace endpoint for a metrics URL: `…/v1/metrics` → `…/v1/traces`, any other path →
/// `<path>/v1/traces`; the query string is kept.
#[must_use]
pub fn derive_traces_endpoint(metrics: &reqwest::Url) -> String {
    let mut traces = metrics.clone();
    let path = traces.path();
    let path = match path.strip_suffix("/v1/metrics") {
        Some(prefix) => format!("{prefix}/v1/traces"),
        None => format!("{}/v1/traces", path.trim_end_matches('/')),
    };
    traces.set_path(&path);
    traces.to_string()
}

/// First 16 hex characters of the FNV-1a 64-bit hash of the state directory path: stable across
/// runs, distinct per installation, and revealing nothing about the path itself.
fn instance_id(state_dir: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in state_dir.to_string_lossy().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// `owner/repo` from the workspace's `origin` remote URL, else the workspace directory name.
/// Reads `.git/config` directly: no `git` process, and a worktree (`.git` file) or a missing
/// remote falls back to the directory name.
#[must_use]
pub fn workspace_slug(workspace_root: &Path) -> String {
    std::fs::read_to_string(workspace_root.join(".git").join("config"))
        .ok()
        .and_then(|text| origin_slug(&text))
        .unwrap_or_else(|| directory_name(workspace_root))
}

fn origin_slug(git_config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in git_config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_origin = line.eq_ignore_ascii_case("[remote \"origin\"]");
        } else if in_origin
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "url"
        {
            return slug_from_url(value.trim());
        }
    }
    None
}

/// `owner/repo` from `https://host/owner/repo.git`, `ssh://git@host/owner/repo`, or
/// `git@host:owner/repo.git`; `None` for anything that is not exactly two plain segments.
fn slug_from_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => url.split_once(':')?.1,
    };
    let path = path.trim_start_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut segments = path.split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    if segments.next().is_some() || !is_slug_segment(owner) || !is_slug_segment(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn is_slug_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn directory_name(root: &Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_is_stable_and_opaque() {
        let a = instance_id(Path::new("/home/me/.local/share/tekvra"));
        let b = instance_id(Path::new("/home/me/.local/share/tekvra"));
        let c = instance_id(Path::new("/home/other/.local/share/tekvra"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|x| x.is_ascii_hexdigit()));
        assert!(!a.contains("home"));
    }

    #[test]
    fn trace_span_is_none_until_a_collector_is_installed() {
        // No unit test installs the sink, so producers in telemetry-off processes cost nothing.
        assert!(TRACE_COLLECTOR.get().is_none());
        assert!(trace_span(None, "turn", Path::new("/tmp/does-not-exist-ws"), "sess_1").is_none());
    }

    #[test]
    fn collector_records_children_after_parents_and_caps_its_buffer() {
        let collector = Arc::new(TraceCollector::new());
        let root = Path::new("/tmp/does-not-exist-ws");
        let turn = collector.start(None, "turn", root, "sess_1");
        let parent = turn.context();
        collector
            .start(Some(parent), "tool file_read", root, "sess_1")
            .end(vec![("tekvra.tool.status", "ok".to_string())], false);
        turn.end(vec![("tekvra.turn.status", "completed".to_string())], false);
        let spans = collector.drain();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[1].parent, None);
        assert_eq!(spans[0].parent, Some(spans[1].context));
        assert_eq!(spans[0].name, "tool file_read");
        assert_eq!(spans[0].context.trace_id, spans[1].context.trace_id);
        assert_ne!(spans[0].context.span_id, spans[1].context.span_id);
        assert_eq!(
            spans[0].attributes[0],
            ("tekvra.workspace", "does-not-exist-ws".to_string())
        );
        assert_eq!(
            spans[0].attributes[1],
            ("tekvra.session.id", "sess_1".to_string())
        );
        assert_eq!(
            spans[0].attributes[2],
            ("tekvra.tool.status", "ok".to_string())
        );
        assert!(spans[0].end_nanos >= spans[0].start_nanos);
        assert!(collector.drain().is_empty());

        for _ in 0..(TRACE_BUFFER_CAP + 3) {
            collector
                .start(None, "turn", root, "sess_1")
                .end(vec![], false);
        }
        assert_eq!(collector.pending(usize::MAX).len(), TRACE_BUFFER_CAP);
        assert_eq!(collector.pending(2).len(), 2);
        collector.forget(2);
        assert_eq!(collector.pending(usize::MAX).len(), TRACE_BUFFER_CAP - 2);
        collector.forget(usize::MAX);
        assert!(collector.pending(usize::MAX).is_empty());
    }

    #[test]
    fn traces_endpoint_follows_the_metrics_path() {
        let cases = [
            (
                "https://otel.example:4318/v1/metrics",
                "https://otel.example:4318/v1/traces",
            ),
            (
                "http://127.0.0.1:4318/v1/metrics",
                "http://127.0.0.1:4318/v1/traces",
            ),
            (
                "https://otel.example/collector",
                "https://otel.example/collector/v1/traces",
            ),
            ("https://otel.example/", "https://otel.example/v1/traces"),
            (
                "https://otel.example/v1/metrics?x=1",
                "https://otel.example/v1/traces?x=1",
            ),
        ];
        for (metrics, traces) in cases {
            assert_eq!(
                derive_traces_endpoint(&reqwest::Url::parse(metrics).expect("metrics url")),
                traces,
                "{metrics}"
            );
        }
    }

    #[test]
    fn workspace_slug_reads_the_origin_remote_or_falls_back() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = tmp.path();
        let fallback = directory_name(root);
        assert!(fallback.starts_with(".tmp"));
        assert_eq!(workspace_slug(root), fallback);
        let config = root.join(".git").join("config");
        std::fs::create_dir_all(root.join(".git")).expect("mkdir .git");
        for (url, expected) in [
            ("https://github.com/acme/widgets.git", "acme/widgets"),
            ("git@github.com:acme/widgets.git", "acme/widgets"),
            ("ssh://git@gitlab.com/acme/widgets", "acme/widgets"),
            ("https://github.com/acme/widgets/", "acme/widgets"),
            ("file:///srv/git/acme/widgets.git", fallback.as_str()),
            ("https://github.com/acme", fallback.as_str()),
            ("https://github.com/a b/widgets", fallback.as_str()),
        ] {
            std::fs::write(
                &config,
                format!(
                    "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
                ),
            )
            .expect("write git config");
            assert_eq!(workspace_slug(root), expected, "{url}");
        }
        std::fs::write(
            &config,
            "[remote \"upstream\"]\n\turl = https://github.com/acme/widgets.git\n",
        )
        .expect("write git config");
        assert_eq!(workspace_slug(root), fallback);
        assert_eq!(workspace_slug(Path::new("/")), "workspace");
    }

    #[test]
    fn build_otlp_traces_links_children_and_marks_errors_without_messages() {
        let collector = Arc::new(TraceCollector::new());
        let root = Path::new("/tmp/does-not-exist-ws");
        let turn = collector.start(None, "turn", root, "sess_1");
        collector
            .start(Some(turn.context()), "tool exec_command", root, "sess_1")
            .end(vec![("tekvra.tool.status", "error".to_string())], true);
        turn.end(vec![], false);
        let body = build_otlp_traces(&collector.drain(), "9.9.9", "instance0123456789");
        let spans = body["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .expect("spans");
        assert_eq!(spans.len(), 2);
        assert_eq!(
            body["resourceSpans"][0]["scopeSpans"][0]["scope"]["name"],
            "tekvra.traces"
        );
        assert_eq!(
            body["resourceSpans"][0]["resource"]["attributes"][1]["value"]["stringValue"],
            "9.9.9"
        );
        assert_eq!(spans[1]["name"], "turn");
        assert_eq!(spans[1]["status"]["code"], 1);
        assert!(spans[1].get("parentSpanId").is_none());
        assert_eq!(spans[1]["traceId"].as_str().expect("hex").len(), 32);
        assert_eq!(spans[1]["spanId"].as_str().expect("hex").len(), 16);
        assert_eq!(spans[0]["parentSpanId"], spans[1]["spanId"]);
        assert_eq!(spans[0]["traceId"], spans[1]["traceId"]);
        assert_eq!(spans[0]["kind"], 1);
        assert_eq!(spans[0]["status"]["code"], 2);
        assert!(spans[0]["status"].get("message").is_none());
        assert_eq!(
            spans[0]["attributes"][0],
            json!({ "key": "tekvra.workspace", "value": { "stringValue": "does-not-exist-ws" } })
        );
        assert!(
            spans[0]["endTimeUnixNano"]
                .as_str()
                .expect("nanos")
                .parse::<u128>()
                .unwrap()
                > 0
        );
    }
}
