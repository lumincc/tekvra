//! Tauri build hook (feature-gated: the headless replay/host layer builds without it).
fn main() {
    #[cfg(feature = "shell")]
    tauri_build::build();
}
