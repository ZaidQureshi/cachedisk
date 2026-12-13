//! Puts cachedisk's icon and version information in `cachedisk-app.exe` on
//! Windows: crates/cachedisk/icon/icon.rs draws the icon at each size Windows
//! shows it, crates/cachedisk/icon/winres.rs writes them and the version
//! information as a `.res` file, and the linker takes that file as it is.

#[allow(dead_code)]
#[path = "../crates/cachedisk/icon/icon.rs"]
mod icon;
#[allow(dead_code)]
#[path = "../crates/cachedisk/icon/winres.rs"]
mod winres;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../crates/cachedisk/icon/icon.rs");
    println!("cargo:rerun-if-changed=../crates/cachedisk/icon/winres.rs");
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    // MSVC's linker reads .res files; the GNU one would want them made into
    // an object first.
    if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let images: Vec<(u32, Vec<u8>)> =
        [16, 20, 24, 32, 40, 48, 64, 256].into_iter().map(|size| (size, icon::app(size).rgba)).collect();
    let version = winres::Version {
        version: env!("CARGO_PKG_VERSION"),
        description: "cachedisk",
        product: "cachedisk",
        file_name: "cachedisk-app.exe",
    };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("cachedisk-app.res");
    std::fs::write(&out, winres::res(&images, &version)).expect("cannot write the .res file");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
