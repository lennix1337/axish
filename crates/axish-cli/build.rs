use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../axish-win32/src");
    println!("cargo:rerun-if-changed=../axish-builtins/src");
    println!("cargo:rerun-if-changed=../axish-pypool/src");
    println!("cargo:rerun-if-changed=../axish-pypool/worker.py");
    println!("cargo:rerun-if-changed=../axish-daemon/src");
    println!("cargo:rerun-if-changed=../axish-core/src");

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    println!("cargo:rustc-env=AXISH_BUILD_ID={ver}-{secs:x}");
}
