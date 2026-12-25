fn main() {
    println!("cargo:rerun-if-changed=shaders_bytes.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR");
        let dest = std::path::Path::new(&out_dir).join("shaders_bytes.rs");
        std::fs::copy("shaders_bytes.rs", &dest).expect("copy prebuilt shaders_bytes.rs");
    }
}
