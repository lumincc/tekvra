//! Subagent workflow for local firmware testing: Aimachip download, flash,
//! serial check, local report. A subagent runs this sequence by invoking the
//! `firmware_flash` and `firmware_test` tools; this module is the
//! deterministic orchestration behind it, testable with a fake
//! [`CommandRunner`] and no hardware.
//!
//! The download step consumes the `aimachip-download` event emitted by the
//! desktop host in PR #10 (`crates/tekvra-desktop/src/shell.rs`): a JSON
//! object with `kind`, `url`, `path`, and `success`. The workflow accepts
//! exactly that shape and no other download format.
//!
//! Steps always run in order: `download`, `flash`, `serial_check`, `report`.
//! The first failed step stops the workflow; later steps do not run. The
//! report is written even when a step fails, so a failed run still leaves a
//! local artifact. Report JSON:
//!
//! ```json
//! {
//!   "status": "passed | failed | dry_run",
//!   "dry_run": false,
//!   "driver": "esptool",
//!   "firmware_path": "/data/aimachip/downloads/firmware.bin",
//!   "steps": [
//!     { "name": "download", "status": "passed", "detail": "...", "argv": null },
//!     { "name": "flash", "status": "passed", "detail": "...", "argv": ["esptool.py", "..."] },
//!     { "name": "serial_check", "status": "passed", "detail": "...", "argv": ["esptool.py", "..."] },
//!     { "name": "report", "status": "passed", "detail": "...", "argv": null }
//!   ]
//! }
//! ```
//!
//! Step `status` values are `passed`, `failed`, or `planned` (dry run).
//! `run` returns the report even when a step failed; only a report-write
//! failure returns an error, because then no artifact exists.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::firmware::{
    CommandRunner, FirmwareError, FlashRequest, TestRequest, binary_on_path, flash_firmware,
    test_firmware,
};

/// One workflow step record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStep {
    /// Step name: `download`, `flash`, `serial_check`, or `report`.
    pub name: &'static str,
    /// `passed`, `failed`, or `planned`.
    pub status: &'static str,
    /// Human-readable outcome detail.
    pub detail: String,
    /// Executed or planned command, when the step ran a driver.
    pub argv: Option<Vec<String>>,
}

/// Local report artifact for one workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowReport {
    /// `passed`, `failed`, or `dry_run`.
    pub status: &'static str,
    /// Whether the run planned without flashing.
    pub dry_run: bool,
    /// Flash driver used.
    pub driver: String,
    /// Downloaded firmware file, when the download step produced one.
    pub firmware_path: Option<PathBuf>,
    /// Steps that ran, in order.
    pub steps: Vec<WorkflowStep>,
}

/// Inputs for one workflow run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRequest {
    /// The `aimachip-download` event payload from the desktop host.
    pub download: Value,
    /// Flash request. Its `dry_run` flag applies to the whole workflow:
    /// a dry run plans the flash and the serial check and runs neither.
    pub flash: FlashRequest,
    /// Serial check request.
    pub test: TestRequest,
    /// Local report artifact path.
    pub report_path: PathBuf,
}

/// Orchestrates download -> flash -> serial check -> report over a
/// [`CommandRunner`].
pub struct FirmwareWorkflow<R: CommandRunner + ?Sized> {
    runner: Arc<R>,
    binary_present: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

impl<R: CommandRunner + ?Sized> FirmwareWorkflow<R> {
    /// Creates a workflow over `runner`. `binary_present` defaults to the
    /// real `PATH` lookup; tests inject a fixed answer.
    #[must_use]
    pub fn new(runner: Arc<R>) -> Self {
        Self {
            runner,
            binary_present: Arc::new(binary_on_path),
        }
    }

    /// Creates a workflow with an injected binary-presence check.
    #[must_use]
    pub fn with_binary_check(
        runner: Arc<R>,
        binary_present: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> Self {
        Self {
            runner,
            binary_present,
        }
    }

    /// Runs the workflow and writes the report artifact. Step failures are
    /// recorded in the returned report; only a report-write failure errors.
    ///
    /// # Errors
    /// [`FirmwareError::ReportWrite`] when the report cannot be written.
    pub async fn run(&self, req: &WorkflowRequest) -> Result<WorkflowReport, FirmwareError> {
        let dry_run = req.flash.dry_run;
        let mut steps: Vec<WorkflowStep> = Vec::new();
        let mut firmware_path: Option<PathBuf> = None;

        let download_ok = match parse_download(&req.download) {
            Ok(download) if download.success => {
                if let Some(path) = &download.path {
                    if path.is_file() {
                        firmware_path = Some(path.clone());
                        steps.push(WorkflowStep {
                            name: "download",
                            status: "passed",
                            detail: format!("downloaded {} from {}", path.display(), download.url),
                            argv: None,
                        });
                        true
                    } else {
                        steps.push(WorkflowStep {
                            name: "download",
                            status: "failed",
                            detail: format!("downloaded file `{}` is missing", path.display()),
                            argv: None,
                        });
                        false
                    }
                } else {
                    steps.push(WorkflowStep {
                        name: "download",
                        status: "failed",
                        detail: "download event reported no file path".to_string(),
                        argv: None,
                    });
                    false
                }
            }
            Ok(download) => {
                steps.push(WorkflowStep {
                    name: "download",
                    status: "failed",
                    detail: format!("download from {} reported success=false", download.url),
                    argv: None,
                });
                false
            }
            Err(err) => {
                steps.push(WorkflowStep {
                    name: "download",
                    status: "failed",
                    detail: err.to_string(),
                    argv: None,
                });
                false
            }
        };
        if !download_ok {
            return self.finish(req, dry_run, firmware_path, steps).await;
        }

        let mut flash_req = req.flash.clone();
        flash_req.dry_run = dry_run;
        match flash_firmware(self.runner.as_ref(), &*self.binary_present, &flash_req).await {
            Ok(result) if result.status == "passed" || result.status == "dry_run" => {
                steps.push(WorkflowStep {
                    name: "flash",
                    status: if dry_run { "planned" } else { "passed" },
                    detail: format!(
                        "flashed {} with {} (exit {:?})",
                        result.firmware_path.display(),
                        result.driver.as_str(),
                        result.exit_code
                    ),
                    argv: Some(result.argv),
                });
            }
            Ok(result) => {
                steps.push(WorkflowStep {
                    name: "flash",
                    status: "failed",
                    detail: format!(
                        "flash exited {:?}: {}",
                        result.exit_code,
                        first_log_line(&result.log)
                    ),
                    argv: Some(result.argv),
                });
                return self.finish(req, dry_run, firmware_path, steps).await;
            }
            Err(err) => {
                steps.push(WorkflowStep {
                    name: "flash",
                    status: "failed",
                    detail: err.to_string(),
                    argv: None,
                });
                return self.finish(req, dry_run, firmware_path, steps).await;
            }
        }

        let mut test_req = req.test.clone();
        test_req.dry_run = dry_run;
        match test_firmware(self.runner.as_ref(), &*self.binary_present, &test_req).await {
            Ok(result) if result.status == "passed" || result.status == "dry_run" => {
                steps.push(WorkflowStep {
                    name: "serial_check",
                    status: if dry_run { "planned" } else { "passed" },
                    detail: if dry_run {
                        format!("serial check planned: {}", result.argv.join(" "))
                    } else {
                        format!(
                            "serial check passed (exit {:?}, pattern {:?})",
                            result.exit_code, result.pattern_found
                        )
                    },
                    argv: Some(result.argv),
                });
            }
            Ok(result) => {
                steps.push(WorkflowStep {
                    name: "serial_check",
                    status: "failed",
                    detail: format!(
                        "serial check failed (exit {:?}, pattern {:?}): {}",
                        result.exit_code,
                        result.pattern_found,
                        first_log_line(&result.serial_log)
                    ),
                    argv: Some(result.argv),
                });
                return self.finish(req, dry_run, firmware_path, steps).await;
            }
            Err(err) => {
                steps.push(WorkflowStep {
                    name: "serial_check",
                    status: "failed",
                    detail: err.to_string(),
                    argv: None,
                });
                return self.finish(req, dry_run, firmware_path, steps).await;
            }
        }

        self.finish(req, dry_run, firmware_path, steps).await
    }

    async fn finish(
        &self,
        req: &WorkflowRequest,
        dry_run: bool,
        firmware_path: Option<PathBuf>,
        mut steps: Vec<WorkflowStep>,
    ) -> Result<WorkflowReport, FirmwareError> {
        let failed = steps.iter().any(|step| step.status == "failed");
        let status = if failed {
            "failed"
        } else if dry_run {
            "dry_run"
        } else {
            "passed"
        };
        steps.push(WorkflowStep {
            name: "report",
            status: "passed",
            detail: format!("report written to {}", req.report_path.display()),
            argv: None,
        });
        let report = WorkflowReport {
            status,
            dry_run,
            driver: req.flash.driver.as_str().to_string(),
            firmware_path,
            steps,
        };
        write_report(&req.report_path, &report)?;
        Ok(report)
    }
}

/// Parsed `aimachip-download` event payload.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AimachipDownload {
    url: String,
    path: Option<PathBuf>,
    success: bool,
}

fn parse_download(payload: &Value) -> Result<AimachipDownload, FirmwareError> {
    let invalid = |message: &str| FirmwareError::InvalidInput {
        message: format!("invalid aimachip-download event: {message}"),
    };
    if payload.get("kind").and_then(Value::as_str) != Some("aimachip-download") {
        return Err(invalid("`kind` is not `aimachip-download`"));
    }
    let Some(url) = payload.get("url").and_then(Value::as_str) else {
        return Err(invalid("missing string `url`"));
    };
    let Some(success) = payload.get("success").and_then(Value::as_bool) else {
        return Err(invalid("missing boolean `success`"));
    };
    let path = match payload.get("path") {
        Some(Value::String(raw)) => Some(PathBuf::from(raw)),
        Some(Value::Null) | None => None,
        Some(_) => return Err(invalid("`path` must be a string or null")),
    };
    Ok(AimachipDownload {
        url: url.to_string(),
        path,
        success,
    })
}

fn write_report(path: &Path, report: &WorkflowReport) -> Result<(), FirmwareError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| FirmwareError::ReportWrite {
            path: path.to_path_buf(),
            message: format!("creating report directory failed: {e}"),
        })?;
    }
    let body = serde_json::to_string_pretty(report).map_err(|e| FirmwareError::ReportWrite {
        path: path.to_path_buf(),
        message: format!("serializing report failed: {e}"),
    })?;
    std::fs::write(path, format!("{body}\n")).map_err(|e| FirmwareError::ReportWrite {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

fn first_log_line(log: &str) -> String {
    log.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

/// Serializes a report for inspection (tests and callers that keep the
/// artifact elsewhere).
#[must_use]
pub fn report_to_json(report: &WorkflowReport) -> Value {
    serde_json::to_value(report).unwrap_or_else(|_| json!({}))
}
