//! Bit-perfect output on Windows that bypasses libVLC and the Windows mixer.
//!
//! A worker thread decodes the track into a ring of right-aligned `i32` samples. A sink
//! (WASAPI exclusive or ASIO) drains the ring from its own render thread at the track's sample
//! rate, converting each sample into the device's format. With unity gain and a device format
//! at least as wide as the source, the samples reach the driver unchanged.

// The sinks are Windows-only; elsewhere only the system output is offered.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use serde::Serialize;
use tracing::{error, info};

use crate::output::OutputInfo;
use crate::settings::OutputMode;

#[cfg(windows)]
mod asio;
mod source;
#[cfg(windows)]
mod wasapi;

pub use source::Media;

/// How a sample is laid out in the device buffer, little-endian throughout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    I16,
    /// Packed 24-bit (3 bytes).
    I24,
    /// 32-bit container, `valid_bits` in the most significant bits (WASAPI, ASIO Int32LSB).
    I32 { valid_bits: u32 },
    /// 32-bit container, `valid_bits` in the least significant bits (ASIO Int32LSB16..24).
    I32Lsb { valid_bits: u32 },
    F32,
    F64,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::I32 { .. } | Self::I32Lsb { .. } | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    /// Integer bits the format carries exactly (f32 holds 24-bit PCM exactly).
    pub fn precision(self) -> u32 {
        match self {
            Self::I16 => 16,
            Self::I24 | Self::F32 => 24,
            Self::I32 { valid_bits } | Self::I32Lsb { valid_bits } => valid_bits,
            Self::F64 => 32,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::I16 => "S16LE".into(),
            Self::I24 => "S24LE".into(),
            Self::I32 { valid_bits: 32 } | Self::I32Lsb { valid_bits: 32 } => "S32LE".into(),
            Self::I32 { valid_bits } | Self::I32Lsb { valid_bits } => format!("S32LE ({valid_bits}-bit)"),
            Self::F32 => "F32LE".into(),
            Self::F64 => "F64LE".into(),
        }
    }

    /// Writes `s`, a sample right-aligned at `src_bits`, into `out[..self.bytes()]`. Without
    /// `gain` and with `precision() >= src_bits` the conversion is a pure shift.
    pub fn encode(self, s: i32, src_bits: u32, gain: Option<f64>, out: &mut [u8]) {
        let int = |bits: u32| -> i32 {
            match gain {
                None if bits >= src_bits => s << (bits - src_bits),
                None => s >> (src_bits - bits),
                Some(g) => {
                    let max = (1i64 << (bits - 1)) as f64;
                    let scaled = (s as f64 * g * max / (1i64 << (src_bits - 1)) as f64).round();
                    scaled.clamp(-max, max - 1.0) as i64 as i32
                }
            }
        };
        let float = || s as f64 * gain.unwrap_or(1.0) / (1i64 << (src_bits - 1)) as f64;
        match self {
            Self::I16 => out[..2].copy_from_slice(&(int(16) as i16).to_le_bytes()),
            Self::I24 => out[..3].copy_from_slice(&int(24).to_le_bytes()[..3]),
            Self::I32 { valid_bits } => {
                let v = int(valid_bits);
                let v = if valid_bits < 32 { v << (32 - valid_bits) } else { v };
                out[..4].copy_from_slice(&v.to_le_bytes());
            }
            Self::I32Lsb { valid_bits } => out[..4].copy_from_slice(&int(valid_bits).to_le_bytes()),
            Self::F32 => out[..4].copy_from_slice(&(float() as f32).to_le_bytes()),
            Self::F64 => out[..8].copy_from_slice(&float().to_le_bytes()),
        }
    }
}

/// What a sink negotiated with the device.
#[derive(Debug, Clone)]
pub struct SinkInfo {
    pub device: String,
    pub format: SampleFormat,
    pub sample_rate: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("{0} is in use by another app in exclusive mode")]
    Busy(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    Failed(String),
}

/// Keeps the device open and rendering until dropped.
pub trait Sink: Send {
    fn info(&self) -> &SinkInfo;
}

#[derive(Debug, Clone, Serialize)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OutputDevices {
    pub wasapi: Vec<OutputDevice>,
    pub asio: Vec<OutputDevice>,
}

/// WASAPI render endpoints and installed ASIO drivers. Empty off Windows.
pub fn list_devices() -> OutputDevices {
    #[cfg(windows)]
    {
        OutputDevices { wasapi: wasapi::list_devices(), asio: asio::list_drivers() }
    }
    #[cfg(not(windows))]
    {
        OutputDevices::default()
    }
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn open_sink(
    mode: OutputMode,
    device: &str,
    sample_rate: u32,
    channels: u32,
    src_bits: u32,
    shared: Arc<Shared>,
) -> Result<Box<dyn Sink>, OpenError> {
    match mode {
        OutputMode::System => Err(OpenError::Failed("system output does not use a native sink".into())),
        #[cfg(windows)]
        OutputMode::WasapiExclusive => {
            wasapi::open(device, sample_rate, channels, src_bits, shared).map(|s| Box::new(s) as Box<dyn Sink>)
        }
        #[cfg(windows)]
        OutputMode::Asio => asio::open(device, sample_rate, channels, shared).map(|s| Box::new(s) as Box<dyn Sink>),
        #[cfg(not(windows))]
        _ => Err(OpenError::Unsupported("Exclusive output is only available on Windows".into())),
    }
}

struct RingState {
    buf: VecDeque<i32>,
    /// Bumped by every flush, so a producer can tell its data went stale.
    epoch: u64,
    eof: bool,
    paused: bool,
    stopped: bool,
    /// Frames handed to the device since the last flush.
    played_frames: u64,
    /// Whether any real audio has been handed to the device since the last flush.
    started: bool,
}

/// State shared by the decode worker, the sink's render thread and the player.
pub struct Shared {
    channels: usize,
    capacity: usize,
    src_bits: u32,
    state: Mutex<RingState>,
    cond: Condvar,
    /// `f64` bits of the linear gain; exactly 1.0 means bit-perfect.
    gain: AtomicU64,
    muted: AtomicBool,
    /// Set by a sink whose device stopped working (unplugged, reset by the driver).
    device_error: Mutex<Option<String>>,
}

impl Shared {
    fn new(sample_rate: u32, channels: u32, src_bits: u32) -> Arc<Self> {
        // Half a second of audio between decoder and device.
        let capacity = (sample_rate as usize / 2).max(4096) * channels as usize;
        Arc::new(Self {
            channels: channels as usize,
            capacity,
            src_bits,
            state: Mutex::new(RingState {
                buf: VecDeque::with_capacity(capacity),
                epoch: 0,
                eof: false,
                paused: false,
                stopped: false,
                played_frames: 0,
                started: false,
            }),
            cond: Condvar::new(),
            gain: AtomicU64::new(1.0f64.to_bits()),
            muted: AtomicBool::new(false),
            device_error: Mutex::new(None),
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn src_bits(&self) -> u32 {
        self.src_bits
    }

    /// The gain to apply, `None` when samples pass through unchanged.
    pub fn gain(&self) -> Option<f64> {
        if self.muted.load(Ordering::Relaxed) {
            return Some(0.0);
        }
        let g = f64::from_bits(self.gain.load(Ordering::Relaxed));
        (g != 1.0).then_some(g)
    }

    /// Fills `out` with `frames` interleaved frames for the device. Missing audio (paused,
    /// buffering, ended) is silence and does not advance the position.
    pub fn pull(&self, frames: usize, out: &mut Vec<i32>) {
        let want = frames * self.channels;
        out.clear();
        let mut st = self.state.lock().unwrap();
        if !st.paused {
            let take = want.min(st.buf.len());
            out.extend(st.buf.drain(..take));
            st.played_frames += (take / self.channels) as u64;
            st.started |= take > 0;
        }
        drop(st);
        self.cond.notify_all();
        out.resize(want, 0);
    }

    pub fn fail_device(&self, msg: String) {
        *self.device_error.lock().unwrap() = Some(msg);
    }

    /// Appends samples, blocking while the ring is full. Returns false once `epoch` is stale
    /// or the session stopped.
    fn push(&self, epoch: u64, mut samples: &[i32]) -> bool {
        let mut st = self.state.lock().unwrap();
        while !samples.is_empty() {
            if st.stopped || st.epoch != epoch {
                return false;
            }
            let room = self.capacity.saturating_sub(st.buf.len());
            if room == 0 {
                st = self.cond.wait(st).unwrap();
                continue;
            }
            let n = room.min(samples.len());
            st.buf.extend(&samples[..n]);
            samples = &samples[n..];
        }
        true
    }

    fn flush(&self) -> u64 {
        let mut st = self.state.lock().unwrap();
        st.buf.clear();
        st.epoch += 1;
        st.eof = false;
        st.played_frames = 0;
        st.started = false;
        self.cond.notify_all();
        st.epoch
    }
}

#[derive(Clone, Copy)]
enum Command {
    Seek { epoch: u64, frame: u64 },
}

struct Session {
    shared: Arc<Shared>,
    sink: Box<dyn Sink>,
    worker: Option<JoinHandle<()>>,
    commands: Arc<(Mutex<Option<Command>>, Condvar)>,
    base_ms: i64,
    sample_rate: u32,
    error: Arc<Mutex<Option<String>>>,
}

impl Session {
    fn stop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap();
            st.stopped = true;
        }
        self.shared.cond.notify_all();
        self.commands.1.notify_all();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct NativeStatus {
    pub position_ms: i64,
    pub state: &'static str,
}

/// Plays one track at a time through a native sink.
pub struct NativePlayer {
    session: Mutex<Option<Session>>,
    gain: Mutex<f64>,
    muted: AtomicBool,
}

impl Default for NativePlayer {
    fn default() -> Self {
        Self { session: Mutex::new(None), gain: Mutex::new(1.0), muted: AtomicBool::new(false) }
    }
}

/// A track for the native player. The format comes from the catalog or download index, so the
/// device opens before any audio has been decoded.
pub struct NativeTrack {
    pub media: Media,
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub channels: u32,
    pub start_ms: i64,
}

impl NativePlayer {
    /// Opens the device in `mode` and starts playing `track`. On error nothing is playing and
    /// the media is handed back for another output.
    pub fn load(&self, track: NativeTrack, mode: OutputMode, device: &str) -> Result<SinkInfo, (OpenError, Media)> {
        self.stop();
        let shared = Shared::new(track.sample_rate, track.channels, track.bit_depth);
        shared.gain.store(self.gain.lock().unwrap().to_bits(), Ordering::Relaxed);
        shared.muted.store(self.muted.load(Ordering::Relaxed), Ordering::Relaxed);
        let sink = match open_sink(mode, device, track.sample_rate, track.channels, track.bit_depth, Arc::clone(&shared)) {
            Ok(sink) => sink,
            Err(e) => return Err((e, track.media)),
        };
        let info = sink.info().clone();

        let commands: Arc<(Mutex<Option<Command>>, Condvar)> = Arc::new((Mutex::new(None), Condvar::new()));
        let error = Arc::new(Mutex::new(None));
        let start_frame = ms_to_frames(track.start_ms, track.sample_rate);
        let worker = {
            let shared = Arc::clone(&shared);
            let commands = Arc::clone(&commands);
            let error = Arc::clone(&error);
            let media = track.media;
            std::thread::Builder::new()
                .name("native-decode".into())
                .spawn(move || {
                    if let Err(e) = decode_loop(&media, &shared, &commands, start_frame) {
                        error!(error = %e, "Native output decode failed");
                        *error.lock().unwrap() = Some(e.to_string());
                    }
                })
                .expect("spawn native decode thread")
        };
        info!(device = %info.device, rate = info.sample_rate, format = %info.format.label(), ?mode, "Native output opened");
        *self.session.lock().unwrap() = Some(Session {
            shared,
            sink,
            worker: Some(worker),
            commands,
            base_ms: track.start_ms.max(0),
            sample_rate: track.sample_rate,
            error,
        });
        Ok(info)
    }

    pub fn is_active(&self) -> bool {
        self.session.lock().unwrap().is_some()
    }

    pub fn stop(&self) {
        let session = self.session.lock().unwrap().take();
        drop(session);
    }

    pub fn pause(&self) {
        self.set_paused(true);
    }

    pub fn resume(&self) {
        self.set_paused(false);
    }

    fn set_paused(&self, paused: bool) {
        if let Some(s) = self.session.lock().unwrap().as_ref() {
            s.shared.state.lock().unwrap().paused = paused;
        }
    }

    pub fn seek_ms(&self, pos_ms: i64) {
        let mut guard = self.session.lock().unwrap();
        let Some(s) = guard.as_mut() else { return };
        let epoch = s.shared.flush();
        s.base_ms = pos_ms.max(0);
        *s.commands.0.lock().unwrap() = Some(Command::Seek { epoch, frame: ms_to_frames(pos_ms, s.sample_rate) });
        s.commands.1.notify_all();
    }

    /// Linear amplitude; anything other than exactly 1.0 is applied in software.
    pub fn set_gain(&self, amplitude: f64) {
        *self.gain.lock().unwrap() = amplitude;
        if let Some(s) = self.session.lock().unwrap().as_ref() {
            s.shared.gain.store(amplitude.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn set_mute(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        if let Some(s) = self.session.lock().unwrap().as_ref() {
            s.shared.muted.store(muted, Ordering::Relaxed);
        }
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> NativeStatus {
        let guard = self.session.lock().unwrap();
        let Some(s) = guard.as_ref() else {
            return NativeStatus { position_ms: 0, state: "idle" };
        };
        let failed = s.error.lock().unwrap().is_some() || s.shared.device_error.lock().unwrap().is_some();
        let st = s.shared.state.lock().unwrap();
        let position_ms = s.base_ms + (st.played_frames * 1000 / s.sample_rate.max(1) as u64) as i64;
        let state = if failed {
            "error"
        } else if st.paused {
            "paused"
        } else if st.eof && st.buf.is_empty() {
            "ended"
        } else if !st.started {
            "loading"
        } else {
            "playing"
        };
        NativeStatus { position_ms, state }
    }

    pub fn error(&self) -> Option<String> {
        let guard = self.session.lock().unwrap();
        let s = guard.as_ref()?;
        let decode = s.error.lock().unwrap().clone();
        decode.or_else(|| s.shared.device_error.lock().unwrap().clone())
    }

    /// Where the audio goes and whether it is bit-perfect, for the quality badge.
    pub fn output_info(&self, mode: OutputMode) -> Option<OutputInfo> {
        let guard = self.session.lock().unwrap();
        let s = guard.as_ref()?;
        let info = s.sink.info();
        let mut reasons = Vec::new();
        if s.shared.gain().is_some() {
            reasons.push("Volume or Sound Check is changing the level".to_string());
        }
        if info.format.precision() < s.shared.src_bits {
            reasons.push(format!("Output is {}-bit", info.format.precision()));
        }
        let label = match mode {
            OutputMode::Asio => "ASIO",
            _ => "WASAPI exclusive",
        };
        Some(OutputInfo {
            device: format!("{} ({label})", info.device),
            sample_rate: info.sample_rate,
            format: info.format.label(),
            bit_perfect: reasons.is_empty(),
            reasons,
        })
    }
}

fn ms_to_frames(ms: i64, rate: u32) -> u64 {
    (ms.max(0) as u64) * rate as u64 / 1000
}

fn decode_loop(
    media: &Media,
    shared: &Shared,
    commands: &(Mutex<Option<Command>>, Condvar),
    start_frame: u64,
) -> anyhow::Result<()> {
    let stopped = || shared.state.lock().unwrap().stopped;
    // A newer seek or stop makes the current skip pointless.
    let superseded = || stopped() || commands.0.lock().unwrap().is_some();
    let mut epoch = shared.state.lock().unwrap().epoch;
    let mut source = media.open()?;
    source.skip(start_frame, &superseded)?;
    let mut chunk = Vec::with_capacity(4096 * shared.channels);
    loop {
        if stopped() {
            return Ok(());
        }
        let command = commands.0.lock().unwrap().take();
        if let Some(Command::Seek { epoch: e, frame }) = command {
            epoch = e;
            source = media.open()?;
            source.skip(frame, &superseded)?;
        }
        chunk.clear();
        let n = source.read(4096, &mut chunk)?;
        if n == 0 {
            {
                let mut st = shared.state.lock().unwrap();
                if st.epoch == epoch {
                    st.eof = true;
                }
            }
            // Ended: wait for a seek back into the track, or for stop.
            let mut cmd = commands.0.lock().unwrap();
            while cmd.is_none() && !stopped() {
                cmd = commands.1.wait_timeout(cmd, std::time::Duration::from_millis(200)).unwrap().0;
            }
            continue;
        }
        shared.push(epoch, &chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(f: SampleFormat, s: i32, bits: u32, gain: Option<f64>) -> Vec<u8> {
        let mut out = vec![0u8; f.bytes()];
        f.encode(s, bits, gain, &mut out);
        out
    }

    #[test]
    fn integer_formats_are_lossless_shifts() {
        let s = -0x123456; // 24-bit sample
        assert_eq!(enc(SampleFormat::I24, s, 24, None), (s).to_le_bytes()[..3].to_vec());
        assert_eq!(enc(SampleFormat::I32 { valid_bits: 24 }, s, 24, None), (s << 8).to_le_bytes().to_vec());
        assert_eq!(enc(SampleFormat::I32 { valid_bits: 32 }, s, 24, None), (s << 8).to_le_bytes().to_vec());
        assert_eq!(enc(SampleFormat::I32Lsb { valid_bits: 24 }, s, 24, None), s.to_le_bytes().to_vec());
        assert_eq!(enc(SampleFormat::I16, 1234, 16, None), 1234i16.to_le_bytes().to_vec());
        assert_eq!(enc(SampleFormat::I32 { valid_bits: 24 }, 1234, 16, None), (1234i32 << 16).to_le_bytes().to_vec());
    }

    #[test]
    fn float_holds_24_bit_exactly() {
        for s in [-(1 << 23), -1, 0, 1, (1 << 23) - 1, 0x123456] {
            let b = enc(SampleFormat::F32, s, 24, None);
            let f = f32::from_le_bytes(b.try_into().unwrap());
            assert_eq!((f as f64 * (1 << 23) as f64) as i32, s);
        }
    }

    #[test]
    fn gain_scales_and_clamps() {
        let half = enc(SampleFormat::I32Lsb { valid_bits: 24 }, 1000, 24, Some(0.5));
        assert_eq!(i32::from_le_bytes(half.try_into().unwrap()), 500);
        let loud = enc(SampleFormat::I16, 30000, 16, Some(2.0));
        assert_eq!(i16::from_le_bytes(loud.try_into().unwrap()), i16::MAX);
        let mute = enc(SampleFormat::I16, 30000, 16, Some(0.0));
        assert_eq!(i16::from_le_bytes(mute.try_into().unwrap()), 0);
    }

    /// Opens real devices with one second of digital silence. Run on Windows with
    /// `cargo test -- --ignored --nocapture hardware`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn hardware_open_each_output() {
        let devices = list_devices();
        println!("{devices:#?}");
        let mut targets = vec![(OutputMode::WasapiExclusive, String::new())];
        targets.extend(devices.asio.iter().map(|d| (OutputMode::Asio, d.id.clone())));
        for (mode, device) in targets {
            for rate in [44100, 96000, 192000] {
                let shared = Shared::new(rate, 2, 24);
                let epoch = shared.state.lock().unwrap().epoch;
                match open_sink(mode, &device, rate, 2, 24, Arc::clone(&shared)) {
                    Ok(sink) => {
                        let feeder = {
                            let shared = Arc::clone(&shared);
                            std::thread::spawn(move || shared.push(epoch, &vec![0; rate as usize * 2]))
                        };
                        std::thread::sleep(std::time::Duration::from_millis(1200));
                        let played = shared.state.lock().unwrap().played_frames;
                        println!("{mode:?} {device:?} {rate}: {:?} played {played} frames", sink.info());
                        drop(sink);
                        shared.state.lock().unwrap().stopped = true;
                        shared.cond.notify_all();
                        let _ = feeder.join();
                        assert!(played as f64 > rate as f64 * 0.9, "device consumed audio at the track rate");
                    }
                    Err(e) => println!("{mode:?} {device:?} {rate}: {e}"),
                }
            }
        }
    }

    /// Plays a FLAC through WASAPI exclusive, muted, with a seek to near the end. Run with
    /// `CL_TEST_FLAC=<file> CL_TEST_RATE=<hz> CL_TEST_BITS=<bits> cargo test -- --ignored hardware_play`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn hardware_play_file() {
        let path = std::env::var("CL_TEST_FLAC").expect("CL_TEST_FLAC");
        let rate: u32 = std::env::var("CL_TEST_RATE").unwrap().parse().unwrap();
        let bits: u32 = std::env::var("CL_TEST_BITS").unwrap().parse().unwrap();
        let player = NativePlayer::default();
        player.set_mute(true);
        let track = NativeTrack { media: Media::File { path: path.into(), bit_depth: bits }, sample_rate: rate, bit_depth: bits, channels: 2, start_ms: 10_000 };
        let info = player.load(track, OutputMode::WasapiExclusive, "").map_err(|(e, _)| e).unwrap();
        println!("{info:?}");
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let st = player.status();
        println!("after 1.5 s: {} ms, {} {:?}", st.position_ms, st.state, player.error());
        assert_eq!(st.state, "playing");
        assert!((11_300..=11_600).contains(&st.position_ms), "position follows the device clock");

        player.pause();
        let paused_at = player.status().position_ms;
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(player.status().state, "paused");
        assert_eq!(player.status().position_ms, paused_at, "position holds while paused");
        player.resume();

        let duration_ms = {
            let mut src = Media::File { path: std::env::var("CL_TEST_FLAC").unwrap().into(), bit_depth: bits }.open().unwrap();
            let (mut frames, mut buf) = (0u64, Vec::new());
            loop {
                buf.clear();
                let n = src.read(65536, &mut buf).unwrap();
                if n == 0 { break; }
                frames += n as u64;
            }
            frames * 1000 / rate as u64
        };
        let started = std::time::Instant::now();
        player.seek_ms(duration_ms as i64 - 1000);
        while player.status().state != "ended" {
            assert!(started.elapsed().as_secs() < 5, "track ends after the seek");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        println!("ended at {} ms of {duration_ms} ms, {:?} after seek", player.status().position_ms, started.elapsed());
        assert!((player.status().position_ms - duration_ms as i64).abs() < 50);
        player.stop();
        assert_eq!(player.status().state, "idle");
    }

    #[test]
    fn ring_tracks_position_and_silence() {
        let shared = Shared::new(44100, 2, 16);
        let epoch = shared.state.lock().unwrap().epoch;
        assert!(shared.push(epoch, &[1, 2, 3, 4, 5, 6]));
        let mut out = Vec::new();
        shared.pull(2, &mut out);
        assert_eq!(out, vec![1, 2, 3, 4]);
        shared.pull(2, &mut out);
        assert_eq!(out, vec![5, 6, 0, 0], "underrun pads with silence");
        assert_eq!(shared.state.lock().unwrap().played_frames, 3);

        shared.state.lock().unwrap().paused = true;
        assert!(shared.push(epoch, &[7, 8]));
        shared.pull(1, &mut out);
        assert_eq!(out, vec![0, 0], "paused outputs silence and keeps the queue");

        let next = shared.flush();
        assert!(!shared.push(epoch, &[9, 9]), "stale epoch is dropped");
        assert!(shared.push(next, &[9, 9]));
        assert_eq!(shared.state.lock().unwrap().played_frames, 0);
    }
}
