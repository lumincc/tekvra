//! Integration tests for the firmware subagent workflow against a fake
//! command runner: step order, stop-on-failure, dry-run planning, and the
//! local report artifact. No hardware is involved.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tekvra_tools::{
    CommandOutcome, CommandRunner, FirmwareError, FirmwareWorkflow, FlashDriver, FlashRequest,
    TestRequest, WorkflowRequest,
};
use tempfile::TempDir;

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

    fn fail(output: &str) -> Result<CommandOutcome, FirmwareError> {
        Ok(CommandOutcome {
            exit_code: Some(1),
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

fn download_payload(path: &Path) -> Value {
    json!({
        "kind": "aimachip-download",
        "url": "https://agent.aimachip.com/api/tasks/t1/artifacts/a1/download",
        "path": path.to_string_lossy(),
        "success": true,
    })
}

fn request(tmp: &TempDir, firmware: &Path, dry_run: bool) -> WorkflowRequest {
    WorkflowRequest {
        download: download_payload(firmware),
        flash: FlashRequest {
            driver: FlashDriver::EspTool,
            firmware_path: firmware.to_path_buf(),
            port: Some("COM3".to_string()),
            address: None,
            chip: None,
            config: None,
            device: None,
            dry_run,
            timeout_ms: 1_000,
        },
        test: TestRequest {
            driver: FlashDriver::EspTool,
            firmware_path: None,
            port: Some("COM3".to_string()),
            address: None,
            chip: None,
            config: None,
            device: None,
            serial_port: None,
            expected_pattern: Some("BOOT OK".to_string()),
            dry_run: false,
            timeout_ms: 1_000,
        },
        report_path: tmp.path().join("reports").join("run.json"),
    }
}

fn make_firmware(tmp: &TempDir) -> PathBuf {
    let path = tmp.path().join("firmware.bin");
    std::fs::write(&path, b"fake firmware").expect("write firmware");
    path
}

fn always_present() -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
    Arc::new(|_| true)
}

#[tokio::test]
async fn workflow_runs_download_flash_serial_report_in_order() {
    let tmp = TempDir::new().expect("tempdir");
    let firmware = make_firmware(&tmp);
    let runner = Arc::new(FakeRunner::new(vec![
        FakeRunner::ok("Writing at 0x10000... Hash verified"),
        FakeRunner::ok("BOOT OK\nready"),
    ]));
    let workflow = FirmwareWorkflow::with_binary_check(runner.clone(), always_present());
    let req = request(&tmp, &firmware, false);
    let report = workflow.run(&req).await.expect("workflow runs");

    assert_eq!(report.status, "passed");
    assert!(!report.dry_run);
    let names: Vec<&str> = report.steps.iter().map(|s| s.name).collect();
    assert_eq!(names, vec!["download", "flash", "serial_check", "report"]);
    assert!(report.steps.iter().all(|s| s.status == "passed"));

    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].contains(&"write-flash".to_string()), "{calls:?}");
    assert!(calls[1].contains(&"flash-id".to_string()), "{calls:?}");

    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&req.report_path).expect("report artifact"))
            .expect("report is JSON");
    assert_eq!(on_disk["status"], "passed");
    assert_eq!(on_disk["driver"], "esptool");
    assert_eq!(on_disk["steps"].as_array().expect("steps").len(), 4);
    assert_eq!(on_disk["steps"][1]["argv"][0], "esptool.py");
}

#[tokio::test]
async fn workflow_stops_on_flash_failure_and_still_writes_a_report() {
    let tmp = TempDir::new().expect("tempdir");
    let firmware = make_firmware(&tmp);
    let runner = Arc::new(FakeRunner::new(vec![FakeRunner::fail(
        "A fatal error occurred: Failed to connect",
    )]));
    let workflow = FirmwareWorkflow::with_binary_check(runner.clone(), always_present());
    let req = request(&tmp, &firmware, false);
    let report = workflow.run(&req).await.expect("failure is a report");

    assert_eq!(report.status, "failed");
    let names: Vec<&str> = report.steps.iter().map(|s| s.name).collect();
    assert_eq!(names, vec!["download", "flash", "report"]);
    assert_eq!(report.steps[1].status, "failed");
    assert_eq!(runner.calls().len(), 1, "serial check must not run");
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&req.report_path).expect("report artifact"))
            .expect("report is JSON");
    assert_eq!(on_disk["status"], "failed");
}

#[tokio::test]
async fn workflow_stops_when_the_download_event_reports_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let firmware = make_firmware(&tmp);
    let runner = Arc::new(FakeRunner::new(Vec::new()));
    let workflow = FirmwareWorkflow::with_binary_check(runner.clone(), always_present());
    let mut req = request(&tmp, &firmware, false);
    req.download = json!({
        "kind": "aimachip-download",
        "url": "https://agent.aimachip.com/firmware.bin",
        "path": Value::Null,
        "success": false,
    });
    let report = workflow.run(&req).await.expect("failure is a report");
    assert_eq!(report.status, "failed");
    assert_eq!(report.steps.len(), 2);
    assert_eq!(report.steps[0].name, "download");
    assert!(runner.calls().is_empty());
    assert!(req.report_path.is_file(), "report artifact must exist");
}

#[tokio::test]
async fn workflow_dry_run_plans_every_step_and_runs_no_command() {
    let tmp = TempDir::new().expect("tempdir");
    let firmware = make_firmware(&tmp);
    let runner = Arc::new(FakeRunner::new(Vec::new()));
    let workflow = FirmwareWorkflow::with_binary_check(runner.clone(), always_present());
    let req = request(&tmp, &firmware, true);
    let report = workflow.run(&req).await.expect("dry run");

    assert_eq!(report.status, "dry_run");
    assert!(report.dry_run);
    assert_eq!(report.steps[1].status, "planned");
    assert_eq!(report.steps[2].status, "planned");
    assert!(runner.calls().is_empty(), "dry run must run no command");
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&req.report_path).expect("report artifact"))
            .expect("report is JSON");
    assert_eq!(on_disk["status"], "dry_run");
}

#[tokio::test]
async fn workflow_rejects_a_download_event_of_another_kind() {
    let tmp = TempDir::new().expect("tempdir");
    let firmware = make_firmware(&tmp);
    let runner = Arc::new(FakeRunner::new(Vec::new()));
    let workflow = FirmwareWorkflow::with_binary_check(runner.clone(), always_present());
    let mut req = request(&tmp, &firmware, false);
    req.download = json!({ "kind": "other", "url": "https://example.com/x", "path": Value::Null, "success": true });
    let report = workflow.run(&req).await.expect("failure is a report");
    assert_eq!(report.status, "failed");
    assert_eq!(report.steps[0].name, "download");
    assert!(runner.calls().is_empty());
}
