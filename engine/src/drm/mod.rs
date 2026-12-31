pub mod device_id;
pub mod ffi;

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{info, warn};

/// Shared FairPlay prefetch key URI used by Apple Music's enhanced HLS playlists
/// for segment 0; must be opened with adamID `"0"`.
pub const CBCS_PREFETCH_KEY_URI: &str = "skd://itunes.apple.com/P000000000/s1/e1";

#[derive(Debug, Error)]
pub enum DrmError {
    #[error("FairPlay libraries missing in {0} — run scripts/fetch-fairplay-libs.sh")]
    MissingLibraries(PathBuf),
    #[error("hybris linker q.so missing in {0}")]
    MissingLinker(PathBuf),
    #[error("hybris_backend_init failed")]
    BackendInitFailed,
    #[error("FairPlay sign-in failed: {0}")]
    FairPlayInitFailed(String),
    #[error("FairPlay is not ready (sign in first)")]
    NotReady,
    #[error("Failed to open FairPlay key context for adam={adam_id} uri={uri}")]
    KeyContextFailed { adam_id: String, uri: String },
    #[error("FairPlay key context invalidated by lease refresh")]
    StaleContext,
    #[error("FairPlay decrypt failed (code={0})")]
    DecryptFailed(i32),
    #[error("Invalid C string: {0}")]
    InvalidCString(#[from] std::ffi::NulError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DrmState {
    MissingLibs,
    SignedOut,
    SigningIn,
    WaitingChallenge,
    Ready,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingChallenge {
    pub kind: String,
    pub title: String,
    pub buttons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrmStatusSnapshot {
    pub state: DrmState,
    pub fairplay_ready: bool,
    pub libs_present: bool,
    pub account_hint: Option<String>,
    pub last_error: Option<String>,
    pub pending_challenge: Option<PendingChallenge>,
}

/// Trait abstracting FairPlay CBCS key opening and in-place AES-CBC decryption
/// so the fMP4/CBCS pipeline is unit-testable without native FairPlay libraries.
pub trait FairPlayKeySession: Send {
    fn open_key(&mut self, adam_id: &str, key_uri: &str) -> Result<(), DrmError>;
    fn decrypt_in_place(&mut self, data: &mut [u8]) -> Result<(), DrmError>;
}

struct ChallengeWaiter {
    tx: std::sync::mpsc::Sender<String>,
}

struct DrmInner {
    state: DrmState,
    backend_loaded: bool,
    fairplay_ready: bool,
    account_hint: Option<String>,
    last_error: Option<String>,
    pending_challenge: Option<PendingChallenge>,
    challenge_waiter: Option<ChallengeWaiter>,
}

pub struct DrmManager {
    base_dir: PathBuf,
    lib64_dir: PathBuf,
    linker_dir: PathBuf,
    inner: Arc<Mutex<DrmInner>>,
    /// Serializes calls into libdrm_client / libhybris init & sign-in.
    native_lock: Mutex<()>,
    #[cfg(test)]
    test_failures: std::sync::atomic::AtomicI32,
}

// Safety: DrmManager synchronizes all FFI access through internal mutexes.
unsafe impl Send for DrmManager {}
unsafe impl Sync for DrmManager {}

impl DrmManager {
    pub fn new(base_dir: PathBuf, lib64_dir: PathBuf, linker_dir: PathBuf) -> Arc<Self> {
        let libs_present =
            lib64_dir.join("libandroidappmusic.so").exists() && lib64_dir.join("libstoreservicescore.so").exists();
        let state = if libs_present { DrmState::SignedOut } else { DrmState::MissingLibs };
        let account_hint = std::fs::read_to_string(base_dir.join("account-hint"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Arc::new(Self {
            base_dir,
            lib64_dir,
            linker_dir,
            inner: Arc::new(Mutex::new(DrmInner {
                state,
                backend_loaded: false,
                fairplay_ready: false,
                account_hint,
                last_error: None,
                pending_challenge: None,
                challenge_waiter: None,
            })),
            native_lock: Mutex::new(()),
            #[cfg(test)]
            test_failures: Default::default(),
        })
    }

    pub fn libs_present(&self) -> bool {
        self.lib64_dir.join("libandroidappmusic.so").exists() && self.lib64_dir.join("libstoreservicescore.so").exists()
    }

    /// Re-checks the FairPlay libraries after they were downloaded at runtime.
    pub fn refresh_libs(&self) {
        if !self.libs_present() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.state == DrmState::MissingLibs {
            inner.state = DrmState::SignedOut;
        }
    }

    pub fn has_saved_session(&self) -> bool {
        // Apple's Android FairPlay library persists session state under base_dir/mpl_db or base_dir/adi
        self.base_dir.join("mpl_db").exists() || self.base_dir.join("account-hint").exists()
    }

    pub fn music_user_token(&self) -> Option<String> {
        std::fs::read_to_string(self.base_dir.join("MUSIC_TOKEN"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn storefront_id(&self) -> Option<String> {
        std::fs::read_to_string(self.base_dir.join("STOREFRONT_ID"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() == 2 && s.chars().all(|c| c.is_ascii_alphabetic()))
            .map(|s| s.to_ascii_lowercase())
    }

    pub fn status(&self) -> DrmStatusSnapshot {
        let libs_present = self.libs_present();
        let recovering = self.is_recovering();
        let inner = self.inner.lock().unwrap();
        if recovering {
            return DrmStatusSnapshot {
                state: DrmState::SigningIn,
                fairplay_ready: false,
                libs_present,
                account_hint: inner.account_hint.clone(),
                last_error: Some("Apple's DRM session stopped working. Reconnecting…".into()),
                pending_challenge: None,
            };
        }
        DrmStatusSnapshot {
            state: if !libs_present && !inner.fairplay_ready { DrmState::MissingLibs } else { inner.state.clone() },
            fairplay_ready: inner.fairplay_ready,
            libs_present,
            account_hint: inner.account_hint.clone(),
            last_error: inner.last_error.clone(),
            pending_challenge: inner.pending_challenge.clone(),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.inner.lock().unwrap().fairplay_ready && self.recovery_failures() == 0
    }

    /// How many times in a row Apple's code failed to repair a session that broke; 0 while it works.
    pub fn recovery_failures(&self) -> i32 {
        let failures = unsafe { ffi::hybris_recovery_failures() };
        #[cfg(test)]
        let failures = failures + self.test_failures.load(std::sync::atomic::Ordering::SeqCst);
        failures
    }

    fn is_recovering(&self) -> bool {
        self.inner.lock().unwrap().fairplay_ready && self.recovery_failures() > 0
    }

    /// A sign-in, session resume or repair is in progress; DRM may become ready shortly.
    pub fn is_signing_in(&self) -> bool {
        if self.is_recovering() {
            return true;
        }
        let inner = self.inner.lock().unwrap();
        !inner.fairplay_ready && inner.state == DrmState::SigningIn
    }

    /// Marks a session resume as started before it runs in the background, so work that
    /// needs DRM waits for it instead of failing during startup.
    pub fn mark_resuming(&self) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.fairplay_ready {
            inner.state = DrmState::SigningIn;
        }
    }

    #[cfg(test)]
    pub fn set_ready_for_test(&self, ready: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.fairplay_ready = ready;
        inner.state = if ready { DrmState::Ready } else { DrmState::SignedOut };
    }

    #[cfg(test)]
    pub fn set_recovery_failures_for_test(&self, failures: i32) {
        self.test_failures.store(failures, std::sync::atomic::Ordering::SeqCst);
    }

    /// Submit a 2FA verification code or dialog choice index for an active sign-in challenge.
    pub fn submit_challenge(&self, answer: String) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if let Some(waiter) = inner.challenge_waiter.take() {
            inner.pending_challenge = None;
            inner.state = DrmState::SigningIn;
            let _ = waiter.tx.send(answer);
            true
        } else {
            false
        }
    }

    /// Attempt to reuse a saved FairPlay session without credentials.
    pub fn try_resume_session(&self) -> Result<(), DrmError> {
        if !self.libs_present() || !self.has_saved_session() {
            return Ok(());
        }
        info!("Attempting to resume saved FairPlay session...");
        self.init_fairplay(None, None)
    }

    /// Sign in with an Apple ID and password (blocks; run via spawn_blocking).
    pub fn sign_in(&self, username: &str, password: &str) -> Result<(), DrmError> {
        let res = self.init_fairplay(Some(username), Some(password));
        if res.is_ok() {
            let _ = std::fs::create_dir_all(&self.base_dir);
            let _ = std::fs::write(self.base_dir.join("account-hint"), username);
            let mut inner = self.inner.lock().unwrap();
            inner.account_hint = Some(username.to_string());
        }
        res
    }

    /// Clear local session files and mark signed out.
    pub fn sign_out(&self) -> std::io::Result<()> {
        let _guard = self.native_lock.lock().unwrap();
        let _ = std::fs::remove_file(self.base_dir.join("account-hint"));
        let _ = std::fs::remove_file(self.base_dir.join("MUSIC_TOKEN"));
        let _ = std::fs::remove_file(self.base_dir.join("STOREFRONT_ID"));
        let _ = std::fs::remove_dir_all(self.base_dir.join("mpl_db"));
        let mut inner = self.inner.lock().unwrap();
        inner.fairplay_ready = false;
        inner.account_hint = None;
        inner.last_error = None;
        inner.pending_challenge = None;
        inner.challenge_waiter = None;
        inner.state = if self.libs_present() { DrmState::SignedOut } else { DrmState::MissingLibs };
        Ok(())
    }

    fn init_fairplay(&self, username: Option<&str>, password: Option<&str>) -> Result<(), DrmError> {
        let _guard = self.native_lock.lock().unwrap();

        if !self.libs_present() {
            return Err(DrmError::MissingLibraries(self.lib64_dir.clone()));
        }
        if !self.linker_dir.join("q.so").exists() {
            return Err(DrmError::MissingLinker(self.linker_dir.clone()));
        }
        std::fs::create_dir_all(&self.base_dir)?;

        {
            let mut inner = self.inner.lock().unwrap();
            inner.state = DrmState::SigningIn;
            inner.last_error = None;
        }

        let c_linker = CString::new(self.linker_dir.to_string_lossy().as_ref())?;
        let c_lib64 = CString::new(self.lib64_dir.to_string_lossy().as_ref())?;
        let c_base = CString::new(self.base_dir.to_string_lossy().as_ref())?;
        let dev_info = device_id::device_info(&self.base_dir)?;
        let c_device = CString::new(dev_info)?;

        let already_loaded = self.inner.lock().unwrap().backend_loaded;
        if !already_loaded {
            let ret = unsafe { ffi::hybris_backend_init(c_linker.as_ptr(), c_lib64.as_ptr(), ptr::null()) };
            if ret != 0 {
                let mut inner = self.inner.lock().unwrap();
                inner.state = DrmState::Error;
                inner.last_error = Some("Failed to initialize libhybris FairPlay backend".into());
                return Err(DrmError::BackendInitFailed);
            }
            self.inner.lock().unwrap().backend_loaded = true;
        }

        let c_user = match username {
            Some(u) if !u.is_empty() => Some(CString::new(u)?),
            _ => None,
        };
        let c_pass = match password {
            Some(p) if !p.is_empty() => Some(CString::new(p)?),
            _ => None,
        };

        let ctx_ptr = Arc::as_ptr(&self.inner) as *mut c_void;
        let ret = unsafe {
            ffi::hybris_fairplay_init(
                c_base.as_ptr(),
                c_device.as_ptr(),
                c_lib64.as_ptr(),
                c_user.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_pass.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                Some(auth_callback_trampoline),
                ctx_ptr,
            )
        };

        if ret != 0 {
            let reason = unsafe {
                let p = ffi::hybris_last_error();
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().trim().to_string()
                }
            };
            let msg = if reason.is_empty() { format!("hybris_fairplay_init returned {ret}") } else { reason };
            warn!(error = %msg, "FairPlay initialization failed");
            let mut inner = self.inner.lock().unwrap();
            inner.fairplay_ready = false;
            inner.pending_challenge = None;
            inner.challenge_waiter = None;
            inner.state = if username.is_some() { DrmState::Error } else { DrmState::SignedOut };
            inner.last_error = Some(msg.clone());
            return Err(DrmError::FairPlayInitFailed(msg));
        }

        info!("FairPlay DRM session is ready for ALAC lossless playback");
        let mut inner = self.inner.lock().unwrap();
        inner.fairplay_ready = true;
        inner.state = DrmState::Ready;
        inner.last_error = None;
        inner.pending_challenge = None;
        inner.challenge_waiter = None;
        Ok(())
    }

    pub fn open_session(self: &Arc<Self>) -> Result<HybrisKeySession, DrmError> {
        if !self.is_ready() {
            return Err(DrmError::NotReady);
        }
        Ok(HybrisKeySession {
            _drm: Arc::clone(self),
            ctx: ptr::null_mut(),
            epoch: 0,
            current_uri: String::new(),
            current_adam: String::new(),
        })
    }
}

pub struct HybrisKeySession {
    _drm: Arc<DrmManager>,
    ctx: *mut c_void,
    epoch: c_uint,
    current_uri: String,
    current_adam: String,
}

// Safety: HybrisKeySession is used sequentially per stream and the underlying
// libandroidappmusic key context handle is owned by the native library.
unsafe impl Send for HybrisKeySession {}

impl FairPlayKeySession for HybrisKeySession {
    fn open_key(&mut self, adam_id: &str, key_uri: &str) -> Result<(), DrmError> {
        if key_uri.is_empty() || key_uri == self.current_uri && !self.ctx.is_null() {
            return Ok(());
        }
        // Apple's shared prefetch key must be opened under adamID "0".
        let effective_adam = if key_uri.eq_ignore_ascii_case(CBCS_PREFETCH_KEY_URI) { "0" } else { adam_id };
        let c_adam = CString::new(effective_adam)?;
        let c_uri = CString::new(key_uri)?;
        let mut epoch: c_uint = 0;
        let ctx = unsafe { ffi::hybris_open_kd_ctx_from_uri(c_adam.as_ptr(), c_uri.as_ptr(), &mut epoch) };
        if ctx.is_null() {
            return Err(DrmError::KeyContextFailed { adam_id: effective_adam.to_string(), uri: key_uri.to_string() });
        }
        self.ctx = ctx;
        self.epoch = epoch;
        self.current_uri = key_uri.to_string();
        self.current_adam = adam_id.to_string();
        Ok(())
    }

    fn decrypt_in_place(&mut self, data: &mut [u8]) -> Result<(), DrmError> {
        if data.len() < 16 {
            return Ok(());
        }
        if self.ctx.is_null() {
            return Err(DrmError::NotReady);
        }
        let mut ret =
            unsafe { ffi::hybris_backend_decrypt(self.ctx, self.epoch, data.as_mut_ptr(), data.len() as u32) };
        if ret == ffi::HYBRIS_ERR_STALE_CONTEXT {
            // A lease refresh freed the context before touching `data`; reopen the same key and decrypt again.
            let (adam, uri) = (std::mem::take(&mut self.current_adam), std::mem::take(&mut self.current_uri));
            self.ctx = ptr::null_mut();
            if self.open_key(&adam, &uri).is_ok() {
                ret =
                    unsafe { ffi::hybris_backend_decrypt(self.ctx, self.epoch, data.as_mut_ptr(), data.len() as u32) };
            }
        }
        match ret {
            0 => Ok(()),
            ffi::HYBRIS_ERR_STALE_CONTEXT => {
                self.ctx = ptr::null_mut();
                self.current_uri.clear();
                Err(DrmError::StaleContext)
            }
            other => Err(DrmError::DecryptFailed(other)),
        }
    }
}

unsafe extern "C" fn auth_callback_trampoline(
    challenge_type: *const c_char,
    out_buf: *mut c_char,
    out_size: c_int,
    user_data: *mut c_void,
) {
    if out_buf.is_null() || out_size <= 0 || user_data.is_null() {
        return;
    }
    *out_buf = 0;

    let kind_raw = if challenge_type.is_null() { "" } else { CStr::from_ptr(challenge_type).to_str().unwrap_or("") };

    let challenge = if let Some(rest) = kind_raw.strip_prefix("dialog_choice:") {
        let mut parts = rest.split('\n');
        let title = parts.next().unwrap_or("Apple ID verification").to_string();
        let buttons = parts.map(|s| s.to_string()).filter(|s| !s.is_empty()).collect();
        PendingChallenge { kind: "dialog_choice".into(), title, buttons }
    } else if kind_raw == "2fa" {
        PendingChallenge {
            kind: "2fa".into(),
            title: "Enter the 6-digit Apple ID verification code".into(),
            buttons: vec![],
        }
    } else {
        return;
    };

    let inner_ref = &*(user_data as *const Mutex<DrmInner>);
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    {
        let mut inner = inner_ref.lock().unwrap();
        inner.state = DrmState::WaitingChallenge;
        inner.pending_challenge = Some(challenge);
        inner.challenge_waiter = Some(ChallengeWaiter { tx });
    }

    info!(kind = %kind_raw, "Waiting up to 5 minutes for user auth challenge response");
    if let Ok(answer) = rx.recv_timeout(Duration::from_secs(300)) {
        let cleaned = if kind_raw == "2fa" && answer != "__resend__" && answer != "__cant_devices__" {
            answer.chars().filter(|c| c.is_ascii_digit()).collect::<String>()
        } else {
            answer
        };
        let bytes = cleaned.as_bytes();
        let copy_len = bytes.len().min((out_size as usize).saturating_sub(1));
        ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf as *mut u8, copy_len);
        *(out_buf.add(copy_len)) = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_session_counts_as_starting_until_it_works_again() {
        let dir = std::env::temp_dir().join(format!("cl-drm-rec-{}", uuid::Uuid::new_v4()));
        let mgr = DrmManager::new(dir.clone(), dir.join("lib64"), dir.join("linker"));

        // Signed out: failures left over from an earlier session don't matter.
        mgr.set_recovery_failures_for_test(1);
        assert!(!mgr.is_signing_in());

        mgr.set_ready_for_test(true);
        assert!(!mgr.is_ready() && mgr.is_signing_in());
        assert!(matches!(mgr.open_session(), Err(DrmError::NotReady)));
        let status = mgr.status();
        assert!(!status.fairplay_ready && status.last_error.is_some());
        assert_eq!(status.state, DrmState::SigningIn);

        mgr.set_recovery_failures_for_test(0);
        assert!(mgr.is_ready() && !mgr.is_signing_in());
        assert!(mgr.status().fairplay_ready);
    }

    #[test]
    fn storefront_id_accepts_two_letter_codes_and_rejects_numeric_storefronts() {
        let dir = std::env::temp_dir().join(format!("cl-drm-sf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = DrmManager::new(dir.clone(), dir.join("lib64"), dir.join("linker"));

        std::fs::write(dir.join("STOREFRONT_ID"), "US\n").unwrap();
        assert_eq!(mgr.storefront_id().as_deref(), Some("us"));

        std::fs::write(dir.join("STOREFRONT_ID"), "143441-1,29\n").unwrap();
        assert_eq!(mgr.storefront_id(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
