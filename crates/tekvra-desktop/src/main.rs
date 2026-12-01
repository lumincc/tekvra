//! Tauri app entry point: `--bridge` runs the loopback browser bridge (design P-D8);
//! the default runs the native window (the `shell` feature compiles it).
#![forbid(unsafe_code)]
// A release build of the native window is a GUI-subsystem binary: launched from Explorer
// it gets no console window of its own (closing that console killed the app). Debug
// builds keep the console for logs; no-shell builds stay console apps because `--bridge`
// prints its URL. (A release `--bridge` therefore prints nothing; use a debug build.)
#![cfg_attr(
    all(windows, feature = "shell", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg(feature = "shell")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--bridge") {
        let port = args
            .iter()
            .position(|a| a == "--port")
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok());
        tekvra_desktop::bridge::run(port);
    }
    tekvra_desktop::shell::run();
}

#[cfg(not(feature = "shell"))]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--bridge") {
        let port = args
            .iter()
            .position(|a| a == "--port")
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok());
        tekvra_desktop::bridge::run(port);
    }
    eprintln!("tekvra-desktop: compiled without the `shell` feature; use --bridge");
    std::process::exit(2);
}
