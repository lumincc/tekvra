//! Shared harness for the real-implementation contract suites.
//!
//! Every suite is gated twice: `#[ignore = "requires a real implementation"]` keeps it out of the
//! ordinary `cargo test` path, and [`require`] skips (with one counted line) unless
//! `TEKVRA_CONTRACT_TESTS=1` and the tool actually probes successfully. Contract suites run one
//! test binary at a time with `--test-threads=1`, so a skip never hides a later failure.

#![allow(dead_code)]

pub mod mcp_everything;

use std::path::PathBuf;
use std::process::Command;

/// Whether the contract gate is switched on.
#[must_use]
pub fn enabled() -> bool {
    std::env::var("TEKVRA_CONTRACT_TESTS").as_deref() == Ok("1")
}

/// A probed contract tool: its resolved executable and `--version` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolContext {
    /// Resolved executable path.
    pub path: PathBuf,
    /// First line of `--version` (stderr when stdout is empty).
    pub version: String,
}

/// Tools the contract suites may require.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// `rust-analyzer` (LSP contract suite).
    RustAnalyzer,
    /// `node` (MCP everything server runtime).
    Node,
    /// `npx` (MCP everything server launcher).
    Npx,
    /// `otelcol-contrib` (OTLP contract suite).
    Otelcol,
}

impl Tool {
    /// Executable name probed on `PATH`.
    #[must_use]
    pub const fn probe_name(self) -> &'static str {
        match self {
            Self::RustAnalyzer => "rust-analyzer",
            Self::Node => "node",
            Self::Npx => "npx",
            Self::Otelcol => "otelcol-contrib",
        }
    }
}

/// Resolves `name` on `PATH` and runs `name --version`.
///
/// Returns `None` when the contract gate is off or the probe fails, after printing exactly one
/// `contract: skipping <name> (<reason>)` line to stdout.
#[must_use]
pub fn require_on_path(name: &str) -> Option<ToolContext> {
    if !enabled() {
        println!("contract: skipping {name} (TEKVRA_CONTRACT_TESTS is not set to 1)");
        return None;
    }
    match probe(name) {
        Ok(ctx) => Some(ctx),
        Err(reason) => {
            println!("contract: skipping {name} ({reason})");
            None
        }
    }
}

/// Resolves and probes `tool`, delegating to [`require_on_path`] with its executable name.
#[must_use]
pub fn require(tool: Tool) -> Option<ToolContext> {
    require_on_path(tool.probe_name())
}

/// Probes `name` on `PATH` without printing, for gating a sub-case of a test that still runs.
#[must_use]
pub fn has_tool(name: &str) -> bool {
    enabled() && probe(name).is_ok()
}

/// Announces a capability-gated sub-case that did not run. These lines are informational: the
/// contract script counts only whole-test `contract: skipping <test>` lines.
pub fn skip_case(what: &str, reason: &str) {
    println!("contract: skipped case: {what} ({reason})");
}

fn probe(name: &str) -> Result<ToolContext, String> {
    let path = resolve_on_path(name).ok_or_else(|| format!("{name} not found on PATH"))?;
    let output = Command::new(&path)
        .arg("--version")
        .output()
        .map_err(|err| format!("{name} --version failed ({err})"))?;
    if !output.status.success() {
        return Err(format!("{name} --version failed ({})", output.status));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let version = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string();
    if version.is_empty() {
        return Err(format!("{name} --version printed nothing"));
    }
    Ok(ToolContext { path, version })
}

fn resolve_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        for extension in ["exe", "cmd", "bat"] {
            let candidate = dir.join(format!("{name}.{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
