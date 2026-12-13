//! Puts cachedisk's icon and version information in `cachedisk.exe` on Windows,
//! as app/build.rs does for the app: File Explorer, Task Manager and the
//! permission prompt (when the app asks to run it as administrator) show
//! them. icon/icon.rs draws the icon and icon/winres.rs writes the `.res`
//! file (the app uses both too), and the linker takes that file as it is.

#[allow(dead_code)]
#[path = "icon/icon.rs"]
mod icon;
#[allow(dead_code)]
#[path = "icon/winres.rs"]
mod winres;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=icon/icon.rs");
    println!("cargo:rerun-if-changed=icon/winres.rs");
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    // MSVC's linker reads .res files; the GNU one would want them made into
    // an object first.
    if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    // Up to 64 pixels: a 256-pixel one would add a quarter of a megabyte,
    // for the largest icons File Explorer draws (the app has it).
    let images: Vec<(u32, Vec<u8>)> =
        [16, 20, 24, 32, 40, 48, 64].into_iter().map(|size| (size, icon::app(size).rgba)).collect();
    let version = winres::Version {
        version: env!("CARGO_PKG_VERSION"),
        description: "cachedisk",
        product: "cachedisk",
        file_name: "cachedisk.exe",
    };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("cachedisk.res");
    std::fs::write(&out, winres::res(&images, &version)).expect("cannot write the .res file");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
