//! Tauri app entry point: `--bridge` runs the loopback browser bridge (design P-D8);
//! the default runs the native window (the `shell` feature compiles it).
#![forbid(unsafe_code)]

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
