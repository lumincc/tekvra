//! Opt-in OTLP/HTTP JSON export of the usage ledger (`[telemetry.otlp]`, global config only).
//!
//! Every export sends the ledger's **cumulative** per-model totals as monotonic sums, so nothing
//! is buffered and an export that never happens (the session ended between intervals) loses
//! nothing. Failures are logged and never affect the session.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tekvra_config::{OtlpConfig, TelemetrySettings};
use tekvra_storage::{StateIndex, UsageGroupBy, UsageRow};

/// Delay before the first export so short `tekvra exec` runs still export once.
pub const STARTUP_DELAY: Duration = Duration::from_secs(5);

/// OTLP `AggregationTemporality::CUMULATIVE`.
const TEMPORALITY_CUMULATIVE: u8 = 2;

/// Sends OTLP/JSON metric exports for one state directory.
#[derive(Debug)]
pub struct OtlpExporter {
    endpoint: String,
    /// Endpoint without its query string, for logs and errors.
    redacted_endpoint: String,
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
        let redacted_endpoint = parsed.query().map_or(endpoint.clone(), |_| {
            parsed
                .as_str()
                .split('?')
                .next()
                .unwrap_or_default()
                .to_string()
        });
        Ok(Self {
            endpoint,
            redacted_endpoint,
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

    /// Reads the ledger and POSTs one export; an empty ledger sends nothing.
    ///
    /// # Errors
    /// Returns a bounded message for ledger, transport, and HTTP status failures.
    pub async fn export_once(
        &self,
        index: &Arc<Mutex<StateIndex>>,
    ) -> Result<ExportReport, String> {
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
            });
        }
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let body = build_otlp_metrics(&rows, now_nanos, self.version, &self.instance_id);
        let mut request = self
            .client
            .post(&self.endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("OTLP export to `{}` failed: {e}", self.redacted_endpoint))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "OTLP export to `{}` returned HTTP {status}",
                self.redacted_endpoint
            ));
        }
        Ok(ExportReport {
            models: rows.len(),
            data_points: rows.len() * 6,
        })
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
    match OtlpExporter::new(config, state_dir) {
        Ok(exporter) => {
            let index = Arc::clone(index);
            let interval = Duration::from_secs(config.interval_secs);
            Some(OtlpTask {
                handle: tokio::spawn(run_exports(exporter, index, STARTUP_DELAY, interval)),
            })
        }
        Err(message) => {
            tracing::warn!("telemetry export disabled: {message}");
            None
        }
    }
}

/// Exports after `startup_delay`, then every `interval`; logs each distinct failure message once
/// per streak and never returns on failure.
pub async fn run_exports(
    exporter: OtlpExporter,
    index: Arc<Mutex<StateIndex>>,
    startup_delay: Duration,
    interval: Duration,
) {
    let mut seen = HashSet::new();
    tokio::time::sleep(startup_delay).await;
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
    })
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
}
