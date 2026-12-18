// On macOS the prebuilt static ONNX Runtime calls `__isPlatformVersionAtLeast` (from `@available`
// checks in its CoreML code), which lives in clang's compiler runtime. rustc links with
// -nodefaultlibs, so add libclang_rt.osx.a explicitly (release/LTO builds fail without it).
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Ok(out) = std::process::Command::new("clang").arg("--print-resource-dir").output() else { return };
    let dir = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("lib/darwin");
    if dir.join("libclang_rt.osx.a").exists() {
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    }
}
