use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/brand/Modu.ico");
    println!("cargo:rerun-if-changed=assets/brand/Modu.rc");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("modu_icon.o");
    let status = Command::new("x86_64-w64-mingw32-windres")
        .args(["assets/brand/Modu.rc", "-O", "coff", "-o"])
        .arg(&out)
        .status()
        .expect("run x86_64-w64-mingw32-windres");
    assert!(status.success(), "windres failed");
    println!("cargo:rustc-link-arg={}", out.display());
}
