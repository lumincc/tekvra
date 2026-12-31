//! Local firmware flashing and serial checks for the Aimachip handoff.
//!
//! `firmware_flash` drives `esptool.py`, `openocd`, or `dfu-util` through the
//! existing PTY execution path ([`PtyCommandRunner`] wraps
//! [`PtySessionManager`]). `firmware_test` runs a driver probe and treats the
//! captured output as the serial log. Both tools return structured JSON.
//!
//! Result JSON shapes (the tool output is a JSON text document):
//!
//! ```json
//! {
//!   "tool": "firmware_flash",
//!   "driver": "esptool",
//!   "status": "passed | failed | dry_run",
//!   "dry_run": false,
//!   "firmware_path": "/path/to/firmware.bin",
//!   "port": "COM3",
//!   "argv": ["esptool.py", "--chip", "esp32", "--port", "COM3", "write-flash", "0x10000", "/path/to/firmware.bin"],
//!   "exit_code": 0,
//!   "log": "captured PTY output"
//! }
//! ```
//!
//! ```json
//! {
//!   "tool": "firmware_test",
//!   "driver": "esptool",
//!   "status": "passed | failed | dry_run",
//!   "passed": true,
//!   "dry_run": false,
//!   "firmware_path": null,
//!   "port": "COM3",
//!   "serial_port": null,
//!   "expected_pattern": "BOOT OK",
//!   "pattern_found": true,
//!   "argv": ["esptool.py", "--chip", "esp32", "--port", "COM3", "flash-id"],
//!   "exit_code": 0,
//!   "serial_log": "captured probe output"
//! }
//! ```
//!
//! Errors are structured values, never panics. A missing driver binary yields
//! `kind: "binary_missing"`, a runner failure yields `kind: "execution"`, and a
//! non-zero exit yields a `failed` result with the captured log. The registry
//! renders [`FirmwareError`] as
//! `{"status": "error", "error": {"kind": ..., "message": ...}}`.
//!
//! Dry-run validates the request shape and returns the planned `argv` without
//! checking for the binary, the firmware file, permissions, or the spend cap,
//! and without invoking the runner.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tekvra_config::{AgentSettings, SpendWindow};
use tekvra_protocol::ToolOutput;
use tekvra_storage::StateIndex;
use thiserror::Error;

use crate::pty::{PtyCommandRequest, PtySessionManager};

/// Maximum captured log bytes kept in a result. Longer output is truncated
/// with a marker so a chatty device cannot flood the model context.
pub const MAX_FIRMWARE_LOG_BYTES: usize = 65_536;

/// Default timeout for one driver invocation through the PTY.
pub const DEFAULT_FIRMWARE_TIMEOUT_MS: u64 = 120_000;

/// Flash driver selected by the `driver` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlashDriver {
    /// `esptool.py` (ESP chips).
    #[serde(rename = "esptool")]
    EspTool,
    /// `openocd` (JTAG/SWD targets driven by a board config file).
    #[serde(rename = "openocd")]
    OpenOcd,
    /// `dfu-util` (DFU bootloader targets).
    #[serde(rename = "dfu-util")]
    DfuUtil,
}

impl FlashDriver {
    /// Parses the `driver` argument.
    ///
    /// # Errors
    /// [`FirmwareError::InvalidInput`] for an unknown driver name.
    pub fn parse(raw: &str) -> Result<Self, FirmwareError> {
        match raw {
            "esptool" => Ok(Self::EspTool),
            "openocd" => Ok(Self::OpenOcd),
            "dfu-util" | "dfu_util" => Ok(Self::DfuUtil),
            other => Err(FirmwareError::InvalidInput {
                message: format!(
                    "unknown firmware driver `{other}`; expected `esptool`, `openocd`, or `dfu-util`"
                ),
            }),
        }
    }

    /// Driver name as it appears in JSON results.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EspTool => "esptool",
            Self::OpenOcd => "openocd",
            Self::DfuUtil => "dfu-util",
        }
    }

    /// Executable program for the driver.
    #[must_use]
    pub const fn program(self) -> &'static str {
        match self {
            Self::EspTool => "esptool.py",
            Self::OpenOcd => "openocd",
            Self::DfuUtil => "dfu-util",
        }
    }
}

/// Structured firmware error. Every variant serializes with a stable `kind`.
#[derive(Debug, Clone, PartialEq, Error, Serialize)]
pub enum FirmwareError {
    /// Request shape is invalid (missing field, unknown driver, missing file).
    #[error("invalid firmware input: {message}")]
    InvalidInput {
        /// Diagnostic message.
        message: String,
    },
    /// Driver binary is not on `PATH`.
    #[error("firmware driver binary `{binary}` is not on PATH")]
    BinaryMissing {
        /// Missing program name.
        binary: String,
    },
    /// PTY runner or other execution failure.
    #[error("firmware execution failed: {message}")]
    Execution {
        /// Diagnostic message.
        message: String,
    },
    /// The session or day spend cap is already reached.
    #[error("spend cap reached: ${spent:.4} of the ${limit:.2} {window} cap")]
    SpendCapExceeded {
        /// Spend recorded in the cap window.
        spent: f64,
        /// Configured cap in USD.
        limit: f64,
        /// Cap window label (`session` or `day`).
        window: &'static str,
    },
    /// The workflow report could not be written.
    #[error("failed to write firmware report to `{path}`: {message}")]
    ReportWrite {
        /// Report path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
}

impl FirmwareError {
    /// Stable `kind` string for the JSON error document.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "invalid_input",
            Self::BinaryMissing { .. } => "binary_missing",
            Self::Execution { .. } => "execution",
            Self::SpendCapExceeded { .. } => "spend_cap_exceeded",
            Self::ReportWrite { .. } => "report_write",
        }
    }

    /// JSON document the registry returns for this error.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut error = json!({ "kind": self.kind(), "message": self.to_string() });
        match self {
            Self::BinaryMissing { binary } => {
                error["binary"] = Value::from(binary.as_str());
            }
            Self::SpendCapExceeded {
                spent,
                limit,
                window,
                ..
            } => {
                error["spent"] = json!(spent);
                error["limit"] = json!(limit);
                error["window"] = Value::from(*window);
            }
            Self::ReportWrite { path, .. } => {
                error["path"] = Value::from(path.to_string_lossy().into_owned());
            }
            Self::InvalidInput { .. } | Self::Execution { .. } => {}
        }
        json!({ "status": "error", "error": error })
    }
}

/// Outcome of one driver invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    /// Process exit code, when the process terminated.
    pub exit_code: Option<i32>,
    /// Captured stdout/stderr text.
    pub output: String,
}

/// Executes one `argv` and returns its outcome. The production implementation
/// runs through the PTY; tests substitute a fake.
#[async_trait]
pub trait CommandRunner: Send + Sync {
    /// Runs `argv` and returns the captured outcome.
    ///
    /// # Errors
    /// [`FirmwareError::Execution`] when the command cannot be started.
    async fn run(&self, argv: &[String]) -> Result<CommandOutcome, FirmwareError>;
}

/// Validated `firmware_flash` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashRequest {
    /// Driver to flash with.
    pub driver: FlashDriver,
    /// Firmware image to write.
    pub firmware_path: PathBuf,
    /// Device port (`esptool`). Ignored by `openocd` and `dfu-util`.
    pub port: Option<String>,
    /// Flash address (`esptool`, default `0x10000`).
    pub address: Option<String>,
    /// Chip name (`esptool`, default `esp32`).
    pub chip: Option<String>,
    /// Board config file (`openocd`, required).
    pub config: Option<PathBuf>,
    /// DFU device selector `VID:PID` (`dfu-util`).
    pub device: Option<String>,
    /// Plan only; run no command.
    pub dry_run: bool,
    /// PTY timeout in milliseconds.
    pub timeout_ms: u64,
}

impl FlashRequest {
    /// Parses a tool argument object. Relative `firmware_path` and `config`
    /// resolve against `workspace_root`; absolute paths are used as given so
    /// Aimachip downloads under the app data dir work unchanged.
    ///
    /// # Errors
    /// [`FirmwareError::InvalidInput`] for missing or mistyped fields.
    pub fn from_args(args: &Value, workspace_root: &Path) -> Result<Self, FirmwareError> {
        let driver = FlashDriver::parse(req_str(args, "driver")?)?;
        let firmware_path = resolve_path(workspace_root, req_str(args, "firmware_path")?);
        let config = opt_path(args, "config", workspace_root);
        Ok(Self {
            driver,
            firmware_path,
            port: opt_str(args, "port"),
            address: opt_str(args, "address"),
            chip: opt_str(args, "chip"),
            config,
            device: opt_str(args, "device"),
            dry_run: opt_bool(args, "dry_run"),
            timeout_ms: opt_u64(args, "timeout_ms").unwrap_or(DEFAULT_FIRMWARE_TIMEOUT_MS),
        })
    }
}

/// Validated `firmware_test` request. The probe verifies the device responds
/// and, when `expected_pattern` is set, that the captured serial log contains
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRequest {
    /// Driver to probe with.
    pub driver: FlashDriver,
    /// Firmware image, used by the `openocd` `verify_image` probe.
    pub firmware_path: Option<PathBuf>,
    /// Device port. Falls back to `serial_port` when unset.
    pub port: Option<String>,
    /// Flash address (`esptool`).
    pub address: Option<String>,
    /// Chip name (`esptool`, default `esp32`).
    pub chip: Option<String>,
    /// Board config file (`openocd`, required).
    pub config: Option<PathBuf>,
    /// DFU device selector `VID:PID` (`dfu-util`).
    pub device: Option<String>,
    /// Serial capture port; recorded in the result and used as `port` when
    /// `port` is unset.
    pub serial_port: Option<String>,
    /// Substring the captured serial log must contain for the check to pass.
    pub expected_pattern: Option<String>,
    /// Plan only; run no command.
    pub dry_run: bool,
    /// PTY timeout in milliseconds.
    pub timeout_ms: u64,
}

impl TestRequest {
    /// Parses a tool argument object, resolving relative paths against
    /// `workspace_root`.
    ///
    /// # Errors
    /// [`FirmwareError::InvalidInput`] for missing or mistyped fields.
    pub fn from_args(args: &Value, workspace_root: &Path) -> Result<Self, FirmwareError> {
        let driver = FlashDriver::parse(req_str(args, "driver")?)?;
        Ok(Self {
            driver,
            firmware_path: opt_path(args, "firmware_path", workspace_root),
            port: opt_str(args, "port"),
            address: opt_str(args, "address"),
            chip: opt_str(args, "chip"),
            config: opt_path(args, "config", workspace_root),
            device: opt_str(args, "device"),
            serial_port: opt_str(args, "serial_port"),
            expected_pattern: opt_str(args, "expected_pattern"),
            dry_run: opt_bool(args, "dry_run"),
            timeout_ms: opt_u64(args, "timeout_ms").unwrap_or(DEFAULT_FIRMWARE_TIMEOUT_MS),
        })
    }

    /// Effective device port: `port`, falling back to `serial_port`.
    #[must_use]
    pub fn effective_port(&self) -> Option<&str> {
        self.port.as_deref().or(self.serial_port.as_deref())
    }
}

/// Structured `firmware_flash` result (see module docs for the JSON shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashResult {
    /// Tool name.
    pub tool: &'static str,
    /// Driver used.
    pub driver: FlashDriver,
    /// `passed`, `failed`, or `dry_run`.
    pub status: &'static str,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// Firmware image written (or planned).
    pub firmware_path: PathBuf,
    /// Device port, when supplied.
    pub port: Option<String>,
    /// Planned or executed `argv`.
    pub argv: Vec<String>,
    /// Process exit code, when the process terminated.
    pub exit_code: Option<i32>,
    /// Captured PTY output.
    pub log: String,
}

/// Structured `firmware_test` result (see module docs for the JSON shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    /// Tool name.
    pub tool: &'static str,
    /// Driver used.
    pub driver: FlashDriver,
    /// `passed`, `failed`, or `dry_run`.
    pub status: &'static str,
    /// Whether the probe exited zero and the expected pattern matched.
    pub passed: bool,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// Firmware image verified, when supplied.
    pub firmware_path: Option<PathBuf>,
    /// Device port used.
    pub port: Option<String>,
    /// Serial capture port, when supplied.
    pub serial_port: Option<String>,
    /// Expected serial log substring, when supplied.
    pub expected_pattern: Option<String>,
    /// Whether the expected pattern was found, when a pattern was supplied.
    pub pattern_found: Option<bool>,
    /// Planned or executed `argv`.
    pub argv: Vec<String>,
    /// Process exit code, when the process terminated.
    pub exit_code: Option<i32>,
    /// Captured probe output, treated as the serial log.
    pub serial_log: String,
}

/// Builds the flash `argv` for `req`, validating driver-specific fields.
///
/// # Errors
/// [`FirmwareError::InvalidInput`] when a required driver field is missing.
pub fn flash_argv(req: &FlashRequest) -> Result<Vec<String>, FirmwareError> {
    let firmware = req.firmware_path.to_string_lossy().into_owned();
    match req.driver {
        FlashDriver::EspTool => {
            let Some(port) = &req.port else {
                return Err(FirmwareError::InvalidInput {
                    message: "`firmware_flash` with driver `esptool` requires `port`".to_string(),
                });
            };
            Ok(vec![
                "esptool.py".to_string(),
                "--chip".to_string(),
                req.chip.clone().unwrap_or_else(|| "esp32".to_string()),
                "--port".to_string(),
                port.clone(),
                "write-flash".to_string(),
                req.address.clone().unwrap_or_else(|| "0x10000".to_string()),
                firmware,
            ])
        }
        FlashDriver::OpenOcd => {
            let Some(config) = &req.config else {
                return Err(FirmwareError::InvalidInput {
                    message: "`firmware_flash` with driver `openocd` requires `config`".to_string(),
                });
            };
            Ok(vec![
                "openocd".to_string(),
                "-f".to_string(),
                config.to_string_lossy().into_owned(),
                "-c".to_string(),
                format!("program {firmware} verify reset exit"),
            ])
        }
        FlashDriver::DfuUtil => {
            let mut argv = vec!["dfu-util".to_string()];
            if let Some(device) = &req.device {
                argv.push("--device".to_string());
                argv.push(device.clone());
            }
            argv.push("-D".to_string());
            argv.push(firmware);
            Ok(argv)
        }
    }
}

/// Builds the probe `argv` for `req`, validating driver-specific fields.
///
/// # Errors
/// [`FirmwareError::InvalidInput`] when a required driver field is missing.
pub fn test_argv(req: &TestRequest) -> Result<Vec<String>, FirmwareError> {
    match req.driver {
        FlashDriver::EspTool => {
            let Some(port) = req.effective_port() else {
                return Err(FirmwareError::InvalidInput {
                    message:
                        "`firmware_test` with driver `esptool` requires `port` or `serial_port`"
                            .to_string(),
                });
            };
            Ok(vec![
                "esptool.py".to_string(),
                "--chip".to_string(),
                req.chip.clone().unwrap_or_else(|| "esp32".to_string()),
                "--port".to_string(),
                port.to_string(),
                "flash-id".to_string(),
            ])
        }
        FlashDriver::OpenOcd => {
            let Some(config) = &req.config else {
                return Err(FirmwareError::InvalidInput {
                    message: "`firmware_test` with driver `openocd` requires `config`".to_string(),
                });
            };
            let commands = match &req.firmware_path {
                Some(firmware) => {
                    format!("init; verify_image {}; shutdown", firmware.display())
                }
                None => "init; targets; shutdown".to_string(),
            };
            Ok(vec![
                "openocd".to_string(),
                "-f".to_string(),
                config.to_string_lossy().into_owned(),
                "-c".to_string(),
                commands,
            ])
        }
        FlashDriver::DfuUtil => {
            let mut argv = vec!["dfu-util".to_string()];
            if let Some(device) = &req.device {
                argv.push("--device".to_string());
                argv.push(device.clone());
            }
            argv.push("-l".to_string());
            Ok(argv)
        }
    }
}

/// Flashes `req` through `runner`, or returns the plan when `dry_run`.
///
/// # Errors
/// [`FirmwareError`] for invalid input, a missing binary, or a runner
/// failure. A non-zero exit is a `failed` result, not an error.
pub async fn flash_firmware<R: CommandRunner + ?Sized>(
    runner: &R,
    binary_present: &(dyn Fn(&str) -> bool + Send + Sync),
    req: &FlashRequest,
) -> Result<FlashResult, FirmwareError> {
    let argv = flash_argv(req)?;
    if req.dry_run {
        return Ok(FlashResult {
            tool: "firmware_flash",
            driver: req.driver,
            status: "dry_run",
            dry_run: true,
            firmware_path: req.firmware_path.clone(),
            port: req.port.clone(),
            argv,
            exit_code: None,
            log: String::new(),
        });
    }
    if !req.firmware_path.is_file() {
        return Err(FirmwareError::InvalidInput {
            message: format!(
                "firmware file `{}` does not exist",
                req.firmware_path.display()
            ),
        });
    }
    if !binary_present(req.driver.program()) {
        return Err(FirmwareError::BinaryMissing {
            binary: req.driver.program().to_string(),
        });
    }
    let outcome = runner.run(&argv).await?;
    Ok(FlashResult {
        tool: "firmware_flash",
        driver: req.driver,
        status: if outcome.exit_code == Some(0) {
            "passed"
        } else {
            "failed"
        },
        dry_run: false,
        firmware_path: req.firmware_path.clone(),
        port: req.port.clone(),
        argv,
        exit_code: outcome.exit_code,
        log: truncate_log(&outcome.output),
    })
}

/// Probes the device for `req`, or returns the plan when `dry_run`.
///
/// # Errors
/// [`FirmwareError`] for invalid input, a missing binary, or a runner
/// failure. A non-zero exit or a missing expected pattern is a `failed`
/// result, not an error.
pub async fn test_firmware<R: CommandRunner + ?Sized>(
    runner: &R,
    binary_present: &(dyn Fn(&str) -> bool + Send + Sync),
    req: &TestRequest,
) -> Result<TestResult, FirmwareError> {
    let argv = test_argv(req)?;
    if req.dry_run {
        return Ok(TestResult {
            tool: "firmware_test",
            driver: req.driver,
            status: "dry_run",
            passed: false,
            dry_run: true,
            firmware_path: req.firmware_path.clone(),
            port: req.effective_port().map(str::to_string),
            serial_port: req.serial_port.clone(),
            expected_pattern: req.expected_pattern.clone(),
            pattern_found: None,
            argv,
            exit_code: None,
            serial_log: String::new(),
        });
    }
    if !binary_present(req.driver.program()) {
        return Err(FirmwareError::BinaryMissing {
            binary: req.driver.program().to_string(),
        });
    }
    let outcome = runner.run(&argv).await?;
    let found = req
        .expected_pattern
        .as_ref()
        .map(|pattern| outcome.output.contains(pattern.as_str()));
    let passed = outcome.exit_code == Some(0) && found != Some(false);
    Ok(TestResult {
        tool: "firmware_test",
        driver: req.driver,
        status: if passed { "passed" } else { "failed" },
        passed,
        dry_run: false,
        firmware_path: req.firmware_path.clone(),
        port: req.effective_port().map(str::to_string),
        serial_port: req.serial_port.clone(),
        expected_pattern: req.expected_pattern.clone(),
        pattern_found: found,
        argv,
        exit_code: outcome.exit_code,
        serial_log: truncate_log(&outcome.output),
    })
}

/// Checks the configured spend cap against the usage ledger, mirroring the
/// turn-start gate in `tekvra-core`. No ledger means no check. The registry
/// runs this for destructive flash operations before the permission ladder.
///
/// # Errors
/// [`FirmwareError::SpendCapExceeded`] when the window spend reaches the cap,
/// or [`FirmwareError::Execution`] when the ledger cannot be read.
pub fn check_spend_cap(
    settings: &AgentSettings,
    state_index: Option<&Arc<Mutex<StateIndex>>>,
    session_id: &str,
) -> Result<(), FirmwareError> {
    let Some(limit) = settings.spend_limit_usd else {
        return Ok(());
    };
    let Some(index_arc) = state_index else {
        return Ok(());
    };
    let index = index_arc
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let spent = match settings.spend_limit_window {
        SpendWindow::Session => index
            .session_usage_totals(session_id)
            .map(|totals| totals.cost_usd),
        SpendWindow::Day => {
            let now = jiff::Timestamp::now().as_second();
            let day_start = now.div_euclid(86_400) * 86_400;
            index
                .usage_totals_since(day_start)
                .map(|totals| totals.cost_usd)
        }
    };
    let spent = spent.map_err(|e| FirmwareError::Execution {
        message: format!("spend cap check failed: {e}"),
    })?;
    if spent >= limit {
        return Err(FirmwareError::SpendCapExceeded {
            spent,
            limit,
            window: match settings.spend_limit_window {
                SpendWindow::Session => "session",
                SpendWindow::Day => "day",
            },
        });
    }
    Ok(())
}

/// Returns whether `binary` resolves on `PATH`.
#[must_use]
pub fn binary_on_path(binary: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidates = if cfg!(windows) && !binary.contains('.') {
            vec![dir.join(binary), dir.join(format!("{binary}.exe"))]
        } else {
            vec![dir.join(binary)]
        };
        candidates.iter().any(|candidate| candidate.is_file())
    })
}

/// Joins `argv` into one shell command string, quoting arguments that need it.
/// Used both to launch the PTY and to present the command to the permission
/// ladder, so both see the same text.
#[must_use]
pub fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '+' | ',' | '@' | '%')
                })
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_log(output: &str) -> String {
    if output.len() <= MAX_FIRMWARE_LOG_BYTES {
        return output.to_string();
    }
    let mut cut = MAX_FIRMWARE_LOG_BYTES;
    while cut > 0 && !output.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}... [truncated at {MAX_FIRMWARE_LOG_BYTES} bytes]",
        &output[..cut]
    )
}

fn resolve_path(workspace_root: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        workspace_root.join(path)
    }
}

fn req_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, FirmwareError> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| FirmwareError::InvalidInput {
            message: format!("missing required string argument `{field}`"),
        })
}

fn opt_path(args: &Value, field: &str, workspace_root: &Path) -> Option<PathBuf> {
    args.get(field)
        .and_then(Value::as_str)
        .map(|raw| resolve_path(workspace_root, raw))
}

fn opt_str(args: &Value, field: &str) -> Option<String> {
    args.get(field).and_then(Value::as_str).map(str::to_string)
}

fn opt_bool(args: &Value, field: &str) -> bool {
    args.get(field).and_then(Value::as_bool).unwrap_or(false)
}

fn opt_u64(args: &Value, field: &str) -> Option<u64> {
    args.get(field).and_then(Value::as_u64)
}

/// Production [`CommandRunner`] backed by the PTY session manager. The
/// command runs through the platform shell exactly like `exec_command`;
/// when the first call returns a running session, `write_stdin` polls it
/// until exit or `timeout_ms` elapses.
pub struct PtyCommandRunner {
    manager: PtySessionManager,
    settings: AgentSettings,
    cwd: PathBuf,
    session_id: String,
    timeout_ms: u64,
}

impl PtyCommandRunner {
    /// Creates a runner bound to one session.
    #[must_use]
    pub fn new(
        manager: PtySessionManager,
        settings: AgentSettings,
        cwd: PathBuf,
        session_id: String,
        timeout_ms: u64,
    ) -> Self {
        Self {
            manager,
            settings,
            cwd,
            session_id,
            timeout_ms: if timeout_ms == 0 {
                DEFAULT_FIRMWARE_TIMEOUT_MS
            } else {
                timeout_ms
            },
        }
    }
}

#[async_trait]
impl CommandRunner for PtyCommandRunner {
    async fn run(&self, argv: &[String]) -> Result<CommandOutcome, FirmwareError> {
        if argv.is_empty() {
            return Err(FirmwareError::Execution {
                message: "empty firmware command".to_string(),
            });
        }
        let command = shell_join(argv);
        let first = self
            .manager
            .exec_command(
                PtyCommandRequest {
                    conversation_id: self.session_id.clone(),
                    command: command.clone(),
                    cwd: self.cwd.clone(),
                    yield_time_ms: self.timeout_ms,
                    background: false,
                    rows: 24,
                    cols: 80,
                },
                &self.settings,
                None,
            )
            .await
            .map_err(|e| FirmwareError::Execution {
                message: format!("PTY execution of `{command}` failed: {e}"),
            })?;
        let ToolOutput::Terminal {
            session_id,
            exit_code,
            raw_output,
            filtered_output,
            ..
        } = first
        else {
            return Err(FirmwareError::Execution {
                message: format!("unexpected PTY output for `{command}`"),
            });
        };
        if let Some(exit_code) = exit_code {
            return Ok(CommandOutcome {
                exit_code: Some(exit_code),
                output: raw_output,
            });
        }
        let Some(session_id) = session_id else {
            return Ok(CommandOutcome {
                exit_code: None,
                output: filtered_output,
            });
        };
        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
        let mut accumulated = raw_output;
        loop {
            if Instant::now() >= deadline {
                return Ok(CommandOutcome {
                    exit_code: None,
                    output: accumulated,
                });
            }
            let next = self
                .manager
                .write_stdin(&session_id, "", 1_000, None)
                .await
                .map_err(|e| FirmwareError::Execution {
                    message: format!("polling PTY session `{session_id}` failed: {e}"),
                })?;
            let ToolOutput::Terminal {
                exit_code,
                raw_output,
                ..
            } = next
            else {
                return Err(FirmwareError::Execution {
                    message: format!("unexpected PTY output polling `{session_id}`"),
                });
            };
            if let Some(exit_code) = exit_code {
                // A finished poll carries the full retained output.
                return Ok(CommandOutcome {
                    exit_code: Some(exit_code),
                    output: raw_output,
                });
            }
            accumulated.push_str(&raw_output);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::json;
    use tekvra_config::AgentSettings;
    use tekvra_protocol::TokenUsage;
    use tekvra_storage::StateIndex;

    use super::*;

    struct FakeRunner {
        outcomes: Mutex<VecDeque<Result<CommandOutcome, FirmwareError>>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeRunner {
        fn new(outcomes: Vec<Result<CommandOutcome, FirmwareError>>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn ok(output: &str) -> Result<CommandOutcome, FirmwareError> {
            Ok(CommandOutcome {
                exit_code: Some(0),
                output: output.to_string(),
            })
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn run(&self, argv: &[String]) -> Result<CommandOutcome, FirmwareError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(argv.to_vec());
            self.outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or_else(|| {
                    Err(FirmwareError::Execution {
                        message: "fake runner exhausted".to_string(),
                    })
                })
        }
    }

    fn firmware_file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("firmware.bin");
        std::fs::write(&path, b"fake firmware").expect("write firmware");
        (dir, path)
    }

    fn flash_req(path: &Path) -> FlashRequest {
        FlashRequest {
            driver: FlashDriver::EspTool,
            firmware_path: path.to_path_buf(),
            port: Some("COM3".to_string()),
            address: None,
            chip: None,
            config: None,
            device: None,
            dry_run: false,
            timeout_ms: 1_000,
        }
    }

    fn argv_of(parts: Vec<&str>) -> Vec<String> {
        parts.into_iter().map(str::to_string).collect()
    }

    #[test]
    fn flash_argv_uses_driver_defaults_and_overrides() {
        let (_dir, path) = firmware_file();
        let req = flash_req(&path);
        let fw = path.to_string_lossy().into_owned();
        assert_eq!(
            flash_argv(&req).expect("argv"),
            argv_of(vec![
                "esptool.py",
                "--chip",
                "esp32",
                "--port",
                "COM3",
                "write-flash",
                "0x10000",
                &fw,
            ])
        );
        let openocd = FlashRequest {
            driver: FlashDriver::OpenOcd,
            config: Some(PathBuf::from("/cfg/board.cfg")),
            port: None,
            ..req.clone()
        };
        assert_eq!(
            flash_argv(&openocd).expect("argv"),
            argv_of(vec![
                "openocd",
                "-f",
                "/cfg/board.cfg",
                "-c",
                &format!("program {} verify reset exit", path.display()),
            ])
        );
        let dfu = FlashRequest {
            driver: FlashDriver::DfuUtil,
            device: Some("0483:df11".to_string()),
            port: None,
            ..req
        };
        assert_eq!(
            flash_argv(&dfu).expect("argv"),
            argv_of(vec!["dfu-util", "--device", "0483:df11", "-D", &fw])
        );
    }

    #[test]
    fn flash_argv_rejects_missing_driver_fields() {
        let (_dir, path) = firmware_file();
        let no_port = FlashRequest {
            port: None,
            ..flash_req(&path)
        };
        assert!(matches!(
            flash_argv(&no_port),
            Err(FirmwareError::InvalidInput { .. })
        ));
        let no_config = FlashRequest {
            driver: FlashDriver::OpenOcd,
            port: None,
            ..flash_req(&path)
        };
        assert!(matches!(
            flash_argv(&no_config),
            Err(FirmwareError::InvalidInput { .. })
        ));
    }

    #[test]
    fn test_argv_probes_each_driver() {
        let esp = TestRequest {
            driver: FlashDriver::EspTool,
            firmware_path: None,
            port: Some("COM3".to_string()),
            address: None,
            chip: None,
            config: None,
            device: None,
            serial_port: None,
            expected_pattern: None,
            dry_run: false,
            timeout_ms: 1_000,
        };
        assert_eq!(
            test_argv(&esp).expect("argv"),
            argv_of(vec![
                "esptool.py",
                "--chip",
                "esp32",
                "--port",
                "COM3",
                "flash-id"
            ])
        );
        let serial_only = TestRequest {
            port: None,
            serial_port: Some("/dev/ttyUSB0".to_string()),
            ..esp.clone()
        };
        assert_eq!(test_argv(&serial_only).expect("argv")[4], "/dev/ttyUSB0");
        let dfu = TestRequest {
            driver: FlashDriver::DfuUtil,
            port: None,
            ..esp
        };
        assert_eq!(
            test_argv(&dfu).expect("argv"),
            argv_of(vec!["dfu-util", "-l"])
        );
    }

    #[tokio::test]
    async fn flash_success_captures_log_and_records_argv() {
        let (_dir, path) = firmware_file();
        let runner = FakeRunner::new(vec![FakeRunner::ok("Writing at 0x10000... Hash verified")]);
        let result = flash_firmware(&runner, &|_| true, &flash_req(&path))
            .await
            .expect("flash");
        assert_eq!(result.status, "passed");
        assert_eq!(result.exit_code, Some(0));
        assert!(result.log.contains("Hash verified"));
        assert_eq!(runner.calls().len(), 1);
        assert_eq!(runner.calls()[0][0], "esptool.py");
    }

    #[tokio::test]
    async fn flash_nonzero_exit_is_a_failed_result_with_log() {
        let (_dir, path) = firmware_file();
        let runner = FakeRunner::new(vec![Ok(CommandOutcome {
            exit_code: Some(1),
            output: "A fatal error occurred: Failed to connect".to_string(),
        })]);
        let result = flash_firmware(&runner, &|_| true, &flash_req(&path))
            .await
            .expect("flash returns a result");
        assert_eq!(result.status, "failed");
        assert_eq!(result.exit_code, Some(1));
        assert!(result.log.contains("Failed to connect"));
    }

    #[tokio::test]
    async fn flash_missing_binary_is_a_structured_error_without_running() {
        let (_dir, path) = firmware_file();
        let runner = FakeRunner::new(Vec::new());
        let err = flash_firmware(&runner, &|_| false, &flash_req(&path))
            .await
            .expect_err("missing binary");
        assert_eq!(err.kind(), "binary_missing");
        assert_eq!(err.to_json()["error"]["binary"], json!("esptool.py"));
        assert!(runner.calls().is_empty());
    }

    #[tokio::test]
    async fn flash_runner_error_is_structured_and_does_not_panic() {
        let (_dir, path) = firmware_file();
        let runner = FakeRunner::new(vec![Err(FirmwareError::Execution {
            message: "pty boom".to_string(),
        })]);
        let err = flash_firmware(&runner, &|_| true, &flash_req(&path))
            .await
            .expect_err("runner failure");
        assert_eq!(err.kind(), "execution");
    }

    #[tokio::test]
    async fn flash_dry_run_plans_without_binary_file_or_runner() {
        let req = FlashRequest {
            dry_run: true,
            firmware_path: PathBuf::from("/not/yet/downloaded/firmware.bin"),
            ..flash_req(Path::new("/not/yet/downloaded/firmware.bin"))
        };
        let runner = FakeRunner::new(Vec::new());
        let result = flash_firmware(&runner, &|_| false, &req)
            .await
            .expect("dry run");
        assert_eq!(result.status, "dry_run");
        assert!(result.dry_run);
        assert_eq!(result.argv[0], "esptool.py");
        assert_eq!(result.exit_code, None);
        assert!(runner.calls().is_empty());
    }

    #[tokio::test]
    async fn flash_missing_file_is_invalid_input() {
        let req = flash_req(Path::new("/definitely/not/here.bin"));
        let runner = FakeRunner::new(Vec::new());
        assert!(matches!(
            flash_firmware(&runner, &|_| true, &req).await,
            Err(FirmwareError::InvalidInput { .. })
        ));
    }

    #[tokio::test]
    async fn test_checks_expected_pattern_against_serial_log() {
        let req = TestRequest {
            driver: FlashDriver::DfuUtil,
            firmware_path: None,
            port: None,
            address: None,
            chip: None,
            config: None,
            device: None,
            serial_port: None,
            expected_pattern: Some("BOOT OK".to_string()),
            dry_run: false,
            timeout_ms: 1_000,
        };
        let runner = FakeRunner::new(vec![FakeRunner::ok("BOOT OK\nready")]);
        let result = test_firmware(&runner, &|_| true, &req).await.expect("test");
        assert!(result.passed);
        assert_eq!(result.pattern_found, Some(true));
        assert!(result.serial_log.contains("BOOT OK"));

        let runner = FakeRunner::new(vec![FakeRunner::ok("no boot banner")]);
        let result = test_firmware(&runner, &|_| true, &req).await.expect("test");
        assert!(!result.passed);
        assert_eq!(result.status, "failed");
        assert_eq!(result.pattern_found, Some(false));
    }

    #[tokio::test]
    async fn test_dry_run_plans_without_running() {
        let req = TestRequest {
            driver: FlashDriver::EspTool,
            firmware_path: None,
            port: Some("COM3".to_string()),
            address: None,
            chip: None,
            config: None,
            device: None,
            serial_port: None,
            expected_pattern: None,
            dry_run: true,
            timeout_ms: 1_000,
        };
        let runner = FakeRunner::new(Vec::new());
        let result = test_firmware(&runner, &|_| false, &req)
            .await
            .expect("dry run");
        assert_eq!(result.status, "dry_run");
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn shell_join_quotes_only_when_needed() {
        assert_eq!(
            shell_join(&["esptool.py".into(), "--port".into(), "COM3".into()]),
            "esptool.py --port COM3"
        );
        assert_eq!(
            shell_join(&[
                "openocd".into(),
                "-c".into(),
                "program fw.bin verify reset exit".into()
            ]),
            "openocd -c 'program fw.bin verify reset exit'"
        );
        assert_eq!(shell_join(&["x".into(), "".into()]), "x ''");
    }

    #[test]
    fn binary_on_path_finds_missing_names_absent() {
        assert!(!binary_on_path("definitely-not-a-real-binary-tekvra-xyz"));
    }

    #[test]
    fn from_args_resolves_relative_paths_against_workspace() {
        let args = json!({ "driver": "esptool", "firmware_path": "fw.bin", "port": "COM3" });
        let req = FlashRequest::from_args(&args, Path::new("/ws")).expect("parse");
        assert_eq!(req.firmware_path, PathBuf::from("/ws/fw.bin"));
        let absolute = json!({ "driver": "esptool", "firmware_path": "/data/aimachip/downloads/fw.bin", "port": "COM3" });
        let req = FlashRequest::from_args(&absolute, Path::new("/ws")).expect("parse");
        assert_eq!(
            req.firmware_path,
            PathBuf::from("/data/aimachip/downloads/fw.bin")
        );
    }

    #[test]
    fn spend_cap_blocks_at_the_configured_limit() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let index = StateIndex::open(dir.path()).expect("state index");
        index
            .record_usage(
                "sess_cap",
                "turn_1",
                "model",
                &TokenUsage {
                    input_tokens: 1,
                    cached_input_tokens: 0,
                    output_tokens: 1,
                    reasoning_tokens: 0,
                    cost_usd: 1.0,
                },
                1_700_000_000,
            )
            .expect("record usage");
        let arc = Arc::new(Mutex::new(index));
        let capped = AgentSettings {
            spend_limit_usd: Some(0.5),
            ..Default::default()
        };
        assert!(matches!(
            check_spend_cap(&capped, Some(&arc), "sess_cap"),
            Err(FirmwareError::SpendCapExceeded { .. })
        ));
        let raised = AgentSettings {
            spend_limit_usd: Some(2.0),
            ..Default::default()
        };
        assert!(check_spend_cap(&raised, Some(&arc), "sess_cap").is_ok());
        assert!(check_spend_cap(&AgentSettings::default(), Some(&arc), "sess_cap").is_ok());
    }
}
