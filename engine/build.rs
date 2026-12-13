use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let drm_dir = manifest_dir.join("../drm").canonicalize().expect("drm directory must exist");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // scripts/build-windows.sh builds drm/build-windows/libdrm_client.dll and unpacks VLC's
        // SDK; the DLLs are shipped next to the .exe, where Windows looks for them first.
        let drm_win = drm_dir.join("build-windows");
        println!("cargo:rustc-link-search=native={}", drm_win.display());
        println!("cargo:rustc-link-lib=dylib=drm_client");
        println!("cargo:rerun-if-changed={}", drm_win.join("libdrm_client.dll").display());
        println!("cargo:rerun-if-env-changed=VLC_SDK_LIB");
        if let Ok(vlc) = std::env::var("VLC_SDK_LIB") {
            println!("cargo:rustc-link-search=native={vlc}");
        }
        println!("cargo:rustc-link-lib=dylib=vlc");
        return;
    }

    println!("cargo:rustc-link-search=native={}", drm_dir.display());
    println!("cargo:rustc-link-lib=dylib=drm_client");
    println!("cargo:rustc-link-lib=dylib=vlc");

    // Embed rpath so both `cargo run` and installed binaries locate libdrm_client.so.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", drm_dir.display());
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../drm");

    println!("cargo:rerun-if-changed={}", drm_dir.join("libdrm_client.so").display());
}
