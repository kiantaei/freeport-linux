//! Finds the Psiphon console client built for this target and hands its path
//! to the engine, which embeds it for region unlock. CI builds it into
//! assets/; locally, FREEPORT_PSIPHON may point anywhere.

use std::path::PathBuf;

fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => panic!("no psiphon build for {other}"),
    };
    let ext = if os == "windows" { ".exe" } else { "" };
    let assets = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets");
    println!("cargo:rerun-if-env-changed=FREEPORT_PSIPHON");
    let path = std::env::var("FREEPORT_PSIPHON")
        .map(PathBuf::from)
        .unwrap_or_else(|_| assets.join(format!("psiphon-{os}-{arch}{ext}")));
    println!("cargo:rerun-if-changed={}", path.display());
    if !path.exists() {
        panic!(
            "{} is missing: build it with scripts/build-psiphon.sh, or set FREEPORT_PSIPHON",
            path.display()
        );
    }
    println!("cargo:rustc-env=FREEPORT_PSIPHON={}", path.display());
}
