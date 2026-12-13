//! The Windows engine starts at logon without a console, so its stdout and stderr, which carry
//! both the engine's log and the DRM library's, are pointed at a file in the config directory.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::IntoRawHandle;
use std::path::{Path, PathBuf};

const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

extern "system" {
    fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
}

extern "C" {
    fn __acrt_iob_func(index: u32) -> *mut c_void;
    fn _wfreopen(path: *const u16, mode: *const u16, stream: *mut c_void) -> *mut c_void;
}

pub fn log_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("cider-lossless").join("engine.log")
}

/// Sends stdout and stderr to `path`, for Rust code (which reads the process's standard handles)
/// and for C code (which writes through the C runtime's `stdout`/`stderr` streams) alike. A
/// process started without standard handles has C streams bound to no file at all, so they are
/// reopened on the log rather than pointed at a new descriptor.
pub fn redirect_output(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let handle = file.into_raw_handle();
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mode: Vec<u16> = "a".encode_utf16().chain(Some(0)).collect();
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, handle);
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        _wfreopen(wide_path.as_ptr(), mode.as_ptr(), __acrt_iob_func(1));
        _wfreopen(wide_path.as_ptr(), mode.as_ptr(), __acrt_iob_func(2));
    }
    Ok(())
}
