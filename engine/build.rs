use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let drm_dir = manifest_dir.join("../drm").canonicalize().expect("drm directory must exist");

    println!("cargo:rustc-link-search=native={}", drm_dir.display());
    println!("cargo:rustc-link-lib=dylib=drm_client");
    println!("cargo:rustc-link-lib=dylib=vlc");

    // Embed rpath so both `cargo run` and installed binaries locate libdrm_client.so.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", drm_dir.display());
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../drm");

    println!("cargo:rerun-if-changed={}", drm_dir.join("libdrm_client.so").display());
}
