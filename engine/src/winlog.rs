//! The Windows engine starts at logon without a console, so its stdout and stderr, which carry
//! both the engine's log and the DRM library's, are pointed at a file in the config directory.

use std::ffi::{c_int, c_void};
use std::os::windows::io::IntoRawHandle;
use std::path::{Path, PathBuf};

const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

extern "system" {
    fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
}

extern "C" {
    fn _open_osfhandle(handle: isize, flags: c_int) -> c_int;
    fn _dup2(from: c_int, to: c_int) -> c_int;
}

pub fn log_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("cider-lossless").join("engine.log")
}

/// Sends stdout and stderr to `path`, for Rust code (which reads the process's standard handles)
/// and for C code (which writes through the C runtime's file descriptors 1 and 2) alike.
pub fn redirect_output(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let handle = file.into_raw_handle();
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, handle);
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        let fd = _open_osfhandle(handle as isize, 0);
        if fd >= 0 {
            _dup2(fd, 1);
            _dup2(fd, 2);
        }
    }
    Ok(())
}
