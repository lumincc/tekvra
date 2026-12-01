//! Tekvra desktop-shell proof of concept.
//!
//! Throwaway-quality crate behind the openspec change `desktop-shell-poc-tauri-app-server`.
//! The shell drives Tekvra exclusively through the `app-server` JSON-RPC 2.0 protocol
//! (design P-D4): it links no Tekvra crate.

#![forbid(unsafe_code)]
#![deny(clippy::dbg_macro)]

/// Host protocol layer: owns the `tekvra app-server` child process and speaks
/// newline-delimited JSON-RPC 2.0 over its stdio (design P-D3).
pub mod app_server;

/// Loopback browser bridge: the P-D8 contingency path for machines where the native
/// WebKitGTK view cannot render.
pub mod bridge;

/// Tauri window wiring (only compiled with the `shell` feature).
#[cfg(feature = "shell")]
pub mod shell;
