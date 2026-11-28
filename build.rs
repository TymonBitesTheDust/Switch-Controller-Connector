use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.ico");
    println!("cargo:rerun-if-changed=res/app.manifest");

    check_rc_version();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("app_res.o");
    let res_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("res");
    let windres = env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".into());
    let ok = Command::new(&windres)
        .current_dir(&res_dir)
        .args(["app.rc", "-O", "coff", "-o"])
        .arg(&out)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg-bins={}", out.display());
    } else {
        println!("cargo:warning=`{windres}` not found or failed: building without the icon/manifest resources (set WINDRES to a windres binary to include them)");
    }
}

/// The window shows the version from Cargo.toml; warn if res/app.rc (the exe's file properties)
/// still says something else.
fn check_rc_version() {
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let numbers = format!("{},0", version.replace('.', ","));
    let rc = std::fs::read_to_string("res/app.rc").unwrap_or_default();
    let ok = rc.contains(&format!("FILEVERSION {numbers}"))
        && rc.contains(&format!("PRODUCTVERSION {numbers}"))
        && rc.contains(&format!("\"FileVersion\", \"{version}\""))
        && rc.contains(&format!("\"ProductVersion\", \"{version}\""));
    if !ok {
        println!("cargo:warning=res/app.rc doesn't match version {version} in Cargo.toml: update FILEVERSION, PRODUCTVERSION and the version strings");
    }
}
