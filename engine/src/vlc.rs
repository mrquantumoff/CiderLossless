use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;
use std::sync::{Arc, Mutex};

use thiserror::Error;
use tracing::warn;

use crate::gapless::{PcmQueue, QueueBytes};

#[repr(C)]
struct LibVlcInstance {
    _private: [u8; 0],
}

#[repr(C)]
struct LibVlcMedia {
    _private: [u8; 0],
}

#[repr(C)]
struct LibVlcMediaPlayer {
    _private: [u8; 0],
}

type LibVlcMediaOpenCb = unsafe extern "C" fn(opaque: *mut c_void, datap: *mut *mut c_void, sizep: *mut u64) -> c_int;
type LibVlcMediaReadCb = unsafe extern "C" fn(opaque: *mut c_void, buf: *mut u8, len: usize) -> isize;
type LibVlcMediaSeekCb = unsafe extern "C" fn(opaque: *mut c_void, offset: u64) -> c_int;
type LibVlcMediaCloseCb = unsafe extern "C" fn(opaque: *mut c_void);

#[allow(dead_code)]
const LIBVLC_NOTHING_SPECIAL: c_int = 0;
const LIBVLC_OPENING: c_int = 1;
const LIBVLC_BUFFERING: c_int = 2;
const LIBVLC_PLAYING: c_int = 3;
const LIBVLC_PAUSED: c_int = 4;
const LIBVLC_STOPPED: c_int = 5;
const LIBVLC_ENDED: c_int = 6;
const LIBVLC_ERROR: c_int = 7;

extern "C" {
    fn libvlc_new(argc: c_int, argv: *const *const c_char) -> *mut LibVlcInstance;
    fn libvlc_release(instance: *mut LibVlcInstance);
    fn libvlc_set_user_agent(instance: *mut LibVlcInstance, name: *const c_char, http: *const c_char);
    fn libvlc_set_app_id(
        instance: *mut LibVlcInstance,
        id: *const c_char,
        version: *const c_char,
        icon: *const c_char,
    );

    fn libvlc_media_new_callbacks(
        instance: *mut LibVlcInstance,
        open_cb: Option<LibVlcMediaOpenCb>,
        read_cb: Option<LibVlcMediaReadCb>,
        seek_cb: Option<LibVlcMediaSeekCb>,
        close_cb: Option<LibVlcMediaCloseCb>,
        opaque: *mut c_void,
    ) -> *mut LibVlcMedia;
    fn libvlc_media_release(media: *mut LibVlcMedia);
    fn libvlc_media_add_option(media: *mut LibVlcMedia, options: *const c_char);

    fn libvlc_media_player_new(instance: *mut LibVlcInstance) -> *mut LibVlcMediaPlayer;
    fn libvlc_media_player_release(mp: *mut LibVlcMediaPlayer);
    fn libvlc_media_player_set_media(mp: *mut LibVlcMediaPlayer, media: *mut LibVlcMedia);
    fn libvlc_media_player_play(mp: *mut LibVlcMediaPlayer) -> c_int;
    fn libvlc_media_player_set_pause(mp: *mut LibVlcMediaPlayer, do_pause: c_int);
    fn libvlc_media_player_stop(mp: *mut LibVlcMediaPlayer);
    fn libvlc_media_player_get_state(mp: *mut LibVlcMediaPlayer) -> c_int;
    fn libvlc_media_player_get_time(mp: *mut LibVlcMediaPlayer) -> i64;
    fn libvlc_media_player_set_time(mp: *mut LibVlcMediaPlayer, time_ms: i64);
    fn libvlc_media_player_get_length(mp: *mut LibVlcMediaPlayer) -> i64;

    fn libvlc_audio_set_volume(mp: *mut LibVlcMediaPlayer, volume: c_int) -> c_int;
    fn libvlc_audio_get_mute(mp: *mut LibVlcMediaPlayer) -> c_int;
    fn libvlc_audio_set_mute(mp: *mut LibVlcMediaPlayer, mute: c_int);
    fn libvlc_audio_output_device_enum(mp: *mut LibVlcMediaPlayer) -> *mut LibVlcAudioOutputDevice;
    fn libvlc_audio_output_device_list_release(list: *mut LibVlcAudioOutputDevice);
    fn libvlc_audio_output_device_set(mp: *mut LibVlcMediaPlayer, module: *const c_char, device_id: *const c_char);
}

#[repr(C)]
struct LibVlcAudioOutputDevice {
    next: *mut LibVlcAudioOutputDevice,
    device: *mut c_char,
    description: *mut c_char,
}

#[derive(Debug, Error)]
pub enum VlcError {
    #[error("libvlc_new failed — ensure libvlc is installed")]
    InitFailed,
    #[error("libvlc_media_player_new failed")]
    PlayerFailed,
    #[error("libvlc_media_new_callbacks failed")]
    MediaFailed,
    #[error("libvlc_media_player_play failed (code={0})")]
    PlayFailed(i32),
}

/// How far libVLC reads ahead of its decoder.
const PREFETCH_KIB: u32 = 256;

struct CallbackBox {
    reader: QueueBytes,
}

unsafe extern "C" fn vlc_open_cb(opaque: *mut c_void, datap: *mut *mut c_void, sizep: *mut u64) -> c_int {
    if opaque.is_null() {
        return -1;
    }
    *datap = opaque;
    *sizep = u64::MAX; // unknown: tracks are added while it plays
    0
}

unsafe extern "C" fn vlc_read_cb(opaque: *mut c_void, buf: *mut u8, len: usize) -> isize {
    if opaque.is_null() || buf.is_null() {
        return -1;
    }
    let cb = &mut *(opaque as *mut CallbackBox);
    let slice = std::slice::from_raw_parts_mut(buf, len);
    match cb.reader.read(slice) {
        Ok(n) => n as isize,
        Err(e) => {
            warn!(error = %e, "Reading the track failed");
            -1
        }
    }
}

unsafe extern "C" fn vlc_seek_cb(opaque: *mut c_void, offset: u64) -> c_int {
    if opaque.is_null() {
        return -1;
    }
    let cb = &mut *(opaque as *mut CallbackBox);
    match cb.reader.seek(offset) {
        Ok(()) => 0,
        Err(e) => {
            warn!(error = %e, "Seeking the track failed");
            -1
        }
    }
}

unsafe extern "C" fn vlc_close_cb(_opaque: *mut c_void) {
    // Ownership remains with VlcPlayer::current_cb so stop/drop frees it safely once libvlc joins.
}

struct VlcInner {
    inst: *mut LibVlcInstance,
    mp: *mut LibVlcMediaPlayer,
    current_cb: Option<Box<CallbackBox>>,
    volume: i32,
    muted: bool,
}

unsafe impl Send for VlcInner {}

pub struct VlcPlayer {
    inner: Mutex<VlcInner>,
}

unsafe impl Send for VlcPlayer {}
unsafe impl Sync for VlcPlayer {}

#[derive(Debug, Clone)]
pub struct VlcStatus {
    pub position_ms: i64,
    #[allow(dead_code)]
    pub length_ms: i64,
    pub state: &'static str,
    pub muted: bool,
}

impl VlcPlayer {
    pub fn new() -> Result<Self, VlcError> {
        let arg_novideo = CString::new("--no-video").unwrap();
        let arg_quiet = CString::new("--quiet").unwrap();
        let argv = [arg_novideo.as_ptr(), arg_quiet.as_ptr()];

        let inst = unsafe { libvlc_new(argv.len() as c_int, argv.as_ptr()) };
        if inst.is_null() {
            return Err(VlcError::InitFailed);
        }

        let name = CString::new("Cider Lossless").unwrap();
        let agent = CString::new("CiderLossless/0.1.0").unwrap();
        let app_id = CString::new("sh.cider.lossless").unwrap();
        let version = CString::new("0.1.0").unwrap();
        let icon = CString::new("audio-x-generic").unwrap();
        unsafe {
            libvlc_set_user_agent(inst, name.as_ptr(), agent.as_ptr());
            libvlc_set_app_id(inst, app_id.as_ptr(), version.as_ptr(), icon.as_ptr());
        }

        let mp = unsafe { libvlc_media_player_new(inst) };
        if mp.is_null() {
            unsafe { libvlc_release(inst) };
            return Err(VlcError::PlayerFailed);
        }

        Ok(Self {
            inner: Mutex::new(VlcInner {
                inst,
                mp,
                current_cb: None,
                volume: 100,
                muted: false,
            }),
        })
    }

    /// Plays `queue` from `start_ms` until it runs out of tracks.
    pub fn load(&self, queue: &Arc<PcmQueue>, start_ms: i64) -> Result<(), VlcError> {
        let mut inner = self.inner.lock().unwrap();
        Self::detach_locked(&mut inner);

        let mut cb_box = Box::new(CallbackBox { reader: QueueBytes::new(queue) });
        let opaque = (&mut *cb_box as *mut CallbackBox) as *mut c_void;

        let media = unsafe {
            libvlc_media_new_callbacks(
                inner.inst,
                Some(vlc_open_cb),
                Some(vlc_read_cb),
                Some(vlc_seek_cb),
                Some(vlc_close_cb),
                opaque,
            )
        };
        if media.is_null() {
            return Err(VlcError::MediaFailed);
        }
        let format = queue.format();
        for option in [
            ":demux=rawaud".to_string(),
            ":rawaud-fourcc=s32l".to_string(),
            format!(":rawaud-channels={}", format.channels),
            format!(":rawaud-samplerate={}", format.sample_rate),
            // libVLC reads 16 MiB ahead by default, up to 48 s of audio. What it has read can't
            // change any more, so that would settle what comes next far too early.
            format!(":prefetch-buffer-size={PREFETCH_KIB}"),
            format!(":prefetch-read-size={}", PREFETCH_KIB * 1024 / 4),
        ] {
            let option = CString::new(option).unwrap();
            unsafe { libvlc_media_add_option(media, option.as_ptr()) };
        }

        unsafe {
            libvlc_media_player_set_media(inner.mp, media);
            libvlc_media_release(media);
            libvlc_audio_set_volume(inner.mp, inner.volume);
            libvlc_audio_set_mute(inner.mp, if inner.muted { 1 } else { 0 });
        }
        inner.current_cb = Some(cb_box);

        let ret = unsafe { libvlc_media_player_play(inner.mp) };
        if ret != 0 {
            Self::detach_locked(&mut inner);
            return Err(VlcError::PlayFailed(ret));
        }

        if start_ms > 0 {
            unsafe { libvlc_media_player_set_time(inner.mp, start_ms) };
        }
        Ok(())
    }

    pub fn pause(&self) {
        let inner = self.inner.lock().unwrap();
        unsafe { libvlc_media_player_set_pause(inner.mp, 1) };
    }

    pub fn resume(&self) {
        let inner = self.inner.lock().unwrap();
        unsafe { libvlc_media_player_set_pause(inner.mp, 0) };
    }

    pub fn stop(&self) {
        let mut inner = self.inner.lock().unwrap();
        Self::detach_locked(&mut inner);
    }

    pub fn seek_ms(&self, pos_ms: i64) {
        if pos_ms < 0 {
            return;
        }
        let inner = self.inner.lock().unwrap();
        let st = unsafe { libvlc_media_player_get_state(inner.mp) };
        if st == LIBVLC_PLAYING || st == LIBVLC_PAUSED || st == LIBVLC_BUFFERING {
            unsafe { libvlc_media_player_set_time(inner.mp, pos_ms) };
        }
    }

    pub fn set_volume(&self, volume: i32) {
        // libVLC allows up to 200% (+6 dB) for Sound Check boosts on quiet tracks.
        let clamped = volume.clamp(0, 200);
        let mut inner = self.inner.lock().unwrap();
        inner.volume = clamped;
        unsafe { libvlc_audio_set_volume(inner.mp, clamped) };
    }

    pub fn set_mute(&self, muted: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.muted = muted;
        unsafe { libvlc_audio_set_mute(inner.mp, if muted { 1 } else { 0 }) };
    }

    /// Audio output devices as (id, description), as the current audio output names them.
    pub fn devices(&self) -> Vec<(String, String)> {
        let inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        unsafe {
            let list = libvlc_audio_output_device_enum(inner.mp);
            let mut cur = list;
            while !cur.is_null() {
                let s = |p: *mut c_char| if p.is_null() { String::new() } else { std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned() };
                out.push((s((*cur).device), s((*cur).description)));
                cur = (*cur).next;
            }
            if !list.is_null() {
                libvlc_audio_output_device_list_release(list);
            }
        }
        out
    }

    /// Moves output to `device_id` ("" is the system default), also while playing. On Windows
    /// the IDs are WASAPI endpoint IDs, the same ones the exclusive output uses.
    pub fn set_device(&self, device_id: &str) {
        let Ok(id) = CString::new(device_id) else { return };
        let inner = self.inner.lock().unwrap();
        unsafe { libvlc_audio_output_device_set(inner.mp, ptr::null(), id.as_ptr()) };
    }

    pub fn status(&self) -> VlcStatus {
        let inner = self.inner.lock().unwrap();
        let raw_state = unsafe { libvlc_media_player_get_state(inner.mp) };
        let state = match raw_state {
            LIBVLC_OPENING | LIBVLC_BUFFERING => "loading",
            LIBVLC_PLAYING => "playing",
            LIBVLC_PAUSED => "paused",
            LIBVLC_STOPPED => "idle",
            LIBVLC_ENDED => "ended",
            LIBVLC_ERROR => "error",
            _ => "idle",
        };
        let pos = unsafe { libvlc_media_player_get_time(inner.mp) }.max(0);
        let len = unsafe { libvlc_media_player_get_length(inner.mp) }.max(0);
        let muted = if raw_state == LIBVLC_PLAYING || raw_state == LIBVLC_PAUSED {
            (unsafe { libvlc_audio_get_mute(inner.mp) }) == 1
        } else {
            inner.muted
        };

        VlcStatus {
            position_ms: pos,
            length_ms: len,
            state,
            muted,
        }
    }

    fn detach_locked(inner: &mut VlcInner) {
        if let Some(ref cb) = inner.current_cb {
            cb.reader.queue().abort();
        }
        unsafe {
            libvlc_media_player_stop(inner.mp);
            libvlc_media_player_set_media(inner.mp, ptr::null_mut());
        }
        inner.current_cb = None;
    }
}

impl Drop for VlcPlayer {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap();
        Self::detach_locked(&mut inner);
        unsafe {
            libvlc_media_player_release(inner.mp);
            libvlc_release(inner.inst);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::gapless::QueuedTrack;
    use crate::pcm::Media;

    /// `CL_TEST_FLAC=<file> cargo test -- --ignored vlc_switches_device`
    #[test]
    #[ignore]
    fn vlc_switches_device_while_playing() {
        let vlc = super::VlcPlayer::new().unwrap();
        let devices = vlc.devices();
        println!("{devices:?}");
        vlc.set_mute(true);
        vlc.set_device("");
        let media = Media::File { path: std::env::var("CL_TEST_FLAC").unwrap().into(), bit_depth: 24 };
        let track = QueuedTrack::open("test".into(), media, Default::default()).unwrap();
        vlc.load(&PcmQueue::new(Arc::new(track), QueueBytes::BITS), 0).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let before = vlc.status();
        for (id, _) in devices.iter().rev() {
            vlc.set_device(id);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        let after = vlc.status();
        println!("{} ms {} -> {} ms {}", before.position_ms, before.state, after.position_ms, after.state);
        assert_eq!(after.state, "playing");
        assert!(after.position_ms > before.position_ms + 1000, "kept playing across device switches");
    }
}
