use std::ffi::{c_char, c_int, c_uint, c_void};

pub const HYBRIS_ERR_STALE_CONTEXT: c_int = -2;

pub type DrmAuthCallback =
    Option<unsafe extern "C" fn(challenge_type: *const c_char, out_buf: *mut c_char, out_size: c_int, user_data: *mut c_void)>;

extern "C" {
    pub fn hybris_backend_init(
        hybris_linker_dir: *const c_char,
        lib64_dir: *const c_char,
        hybris_core_path: *const c_char,
    ) -> c_int;

    pub fn hybris_fairplay_init(
        base_dir: *const c_char,
        device_info: *const c_char,
        lib64_dir: *const c_char,
        username: *const c_char,
        password: *const c_char,
        auth_cb: DrmAuthCallback,
        auth_ud: *mut c_void,
    ) -> c_int;

    pub fn hybris_last_error() -> *const c_char;

    pub fn hybris_open_kd_ctx_from_uri(
        adam: *const c_char,
        uri: *const c_char,
        epoch: *mut c_uint,
    ) -> *mut c_void;

    pub fn hybris_backend_decrypt(
        ctx: *mut c_void,
        epoch: c_uint,
        data: *mut u8,
        len: u32,
    ) -> c_int;
}
