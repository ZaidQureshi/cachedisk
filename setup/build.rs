//! Puts the files the installer holds in it, and gives it cachedisk's icon,
//! version information and a manifest that says it runs as the person who
//! starts it (Windows would otherwise ask for an administrator for any
//! program with "setup" in its name; the app asks once, for the install).
//!
//! `CACHEDISK_SETUP_FILES` names a folder with cachedisk.exe,
//! cachedisk-app.exe, LICENSE-MIT, LICENSE-APACHE and
//! THIRD-PARTY-NOTICES.txt, as the release signs and writes them. Without
//! it the installer is built empty (for tests and `cargo check`) and says
//! so when it runs.

#[allow(dead_code)]
#[path = "../crates/cachedisk/icon/icon.rs"]
mod icon;
#[allow(dead_code)]
#[path = "../crates/cachedisk/icon/winres.rs"]
mod winres;

use std::path::PathBuf;

/// What the installer holds, as `src/main.rs` lists them too.
const FILES: [&str; 5] =
    ["cachedisk.exe", "cachedisk-app.exe", "LICENSE-MIT", "LICENSE-APACHE", "THIRD-PARTY-NOTICES.txt"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../crates/cachedisk/icon/icon.rs");
    println!("cargo:rerun-if-changed=../crates/cachedisk/icon/winres.rs");
    println!("cargo:rerun-if-env-changed=CACHEDISK_SETUP_FILES");
    println!("cargo::rustc-check-cfg=cfg(empty)");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    match std::env::var_os("CACHEDISK_SETUP_FILES").filter(|d| !d.is_empty()) {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            for name in FILES {
                let from = dir.join(name);
                println!("cargo:rerun-if-changed={}", from.display());
                std::fs::copy(&from, out.join(name))
                    .unwrap_or_else(|e| panic!("CACHEDISK_SETUP_FILES: cannot read {}: {e}", from.display()));
            }
        }
        None => {
            for name in FILES {
                std::fs::write(out.join(name), b"").expect("cannot write to OUT_DIR");
            }
            println!("cargo:rustc-cfg=empty");
        }
    }

    let target = |key: &str| std::env::var(key).unwrap_or_default();
    // MSVC's linker reads .res files and makes the manifest.
    if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let images: Vec<(u32, Vec<u8>)> =
        [16, 20, 24, 32, 40, 48, 64, 256].into_iter().map(|size| (size, icon::app(size).rgba)).collect();
    let version = winres::Version {
        version: env!("CARGO_PKG_VERSION"),
        description: "$disk setup",
        product: "$disk",
        file_name: "cachedisk-setup.exe",
    };
    let res = out.join("cachedisk-setup.res");
    std::fs::write(&res, winres::res(&images, &version)).expect("cannot write the .res file");
    println!("cargo:rustc-link-arg-bins={}", res.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:level='asInvoker'");
}
