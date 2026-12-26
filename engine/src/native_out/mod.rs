//! Bit-perfect output that bypasses libVLC and the system mixer.
//!
//! A worker thread decodes the queued tracks into a ring of right-aligned `i32` samples. A sink
//! (ALSA, WASAPI exclusive or ASIO) drains the ring from its own render thread at the track's sample
//! rate, converting each sample into the device's format. With unity gain and a device format
//! at least as wide as the source, the samples reach the driver unchanged.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use serde::Serialize;
use tracing::{error, info};

use crate::gapless::{PcmQueue, QueueReader};
use crate::output::OutputInfo;
use crate::settings::OutputMode;

#[cfg(target_os = "linux")]
mod alsa;
#[cfg(windows)]
mod asio;
#[cfg(windows)]
mod wasapi;

/// How a sample is laid out in the device buffer, little-endian throughout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    I16,
    /// Packed 24-bit (3 bytes).
    I24,
    /// 32-bit container, `valid_bits` in the most significant bits (WASAPI, ASIO Int32LSB).
    I32 {
        valid_bits: u32,
    },
    /// 32-bit container, `valid_bits` in the least significant bits (ASIO Int32LSB16..24).
    I32Lsb {
        valid_bits: u32,
    },
    #[cfg_attr(not(windows), allow(dead_code))]
    F32,
    #[cfg_attr(not(windows), allow(dead_code))]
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

/// The devices each exclusive mode can open; empty for modes this platform lacks.
#[derive(Debug, Clone, Default, Serialize)]
pub struct OutputDevices {
    pub wasapi: Vec<OutputDevice>,
    pub asio: Vec<OutputDevice>,
    pub alsa: Vec<OutputDevice>,
}

pub fn list_devices() -> OutputDevices {
    OutputDevices {
        #[cfg(windows)]
        wasapi: wasapi::list_devices(),
        #[cfg(windows)]
        asio: asio::list_drivers(),
        #[cfg(target_os = "linux")]
        alsa: alsa::list_devices(),
        ..Default::default()
    }
}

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
        #[cfg(target_os = "linux")]
        OutputMode::AlsaExclusive => {
            alsa::open(device, sample_rate, channels, src_bits, shared).map(|s| Box::new(s) as Box<dyn Sink>)
        }
        #[cfg(windows)]
        OutputMode::WasapiExclusive => {
            wasapi::open(device, sample_rate, channels, src_bits, shared).map(|s| Box::new(s) as Box<dyn Sink>)
        }
        #[cfg(windows)]
        OutputMode::Asio => asio::open(device, sample_rate, channels, shared).map(|s| Box::new(s) as Box<dyn Sink>),
        _ => Err(OpenError::Unsupported("This output isn't available on this system".into())),
    }
}

/// A single-producer, single-consumer ring between the decode worker and the device.
///
/// The device's render thread runs at real-time priority and must never wait on another
/// thread: with a lock, a normal-priority thread preempted while holding it (under CPU load,
/// e.g. downloads encoding) made the device miss its deadline and click. Everything the render
/// thread touches is therefore atomic.
///
/// A flush (seek) bumps `epoch`. Data written for an older epoch is stale: before the worker
/// writes the first samples of a new epoch it publishes `mark`, the epoch and the write position
/// where that epoch's data begins, and the reader skips everything before it. Until the mark
/// for the current epoch appears, everything buffered is stale and is dropped.
pub struct Shared {
    channels: usize,
    src_bits: u32,
    slots: Box<[AtomicI32]>,
    /// Samples ever written (worker) and read (render thread); the ring holds `head - tail`.
    head: AtomicU64,
    tail: AtomicU64,
    epoch: AtomicU64,
    /// `epoch` (low 16 bits) << 48 | the `head` where that epoch's data starts.
    mark: AtomicU64,
    /// The epoch the worker last wrote for; only the worker touches it.
    writer_epoch: AtomicU64,
    /// `epoch + 1` of an epoch whose tracks have been fully decoded, 0 when none.
    eof: AtomicU64,
    paused: AtomicBool,
    stopped: AtomicBool,
    /// Frames handed to the device since the last flush.
    played_frames: AtomicU64,
    /// Whether any real audio has been handed to the device since the last flush.
    started: AtomicBool,
    /// `f64` bits of the linear gain; exactly 1.0 means bit-perfect.
    gain: AtomicU64,
    muted: AtomicBool,
    /// Set by a sink whose device stopped working (unplugged, reset by the driver).
    device_error: Mutex<Option<String>>,
}

const MARK_POS_BITS: u32 = 48;

fn pack_mark(epoch: u64, pos: u64) -> u64 {
    ((epoch & 0xffff) << MARK_POS_BITS) | (pos & ((1 << MARK_POS_BITS) - 1))
}

impl Shared {
    fn new(sample_rate: u32, channels: u32, src_bits: u32) -> Arc<Self> {
        // A second of audio between decoder and device, so a busy CPU can stall decoding
        // for a while without the device running dry.
        let capacity = (sample_rate as usize).max(8192) * channels as usize;
        Arc::new(Self {
            channels: channels as usize,
            src_bits,
            slots: (0..capacity).map(|_| AtomicI32::new(0)).collect(),
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            mark: AtomicU64::new(pack_mark(0, 0)),
            writer_epoch: AtomicU64::new(0),
            eof: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            played_frames: AtomicU64::new(0),
            started: AtomicBool::new(false),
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
        ((g - 1.0).abs() > 1e-4).then_some(g)
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn set_eof(&self, epoch: u64) {
        if self.epoch() == epoch {
            self.eof.store(epoch + 1, Ordering::Release);
        }
    }

    fn played_frames(&self) -> u64 {
        self.played_frames.load(Ordering::Acquire)
    }

    /// Fills `out` with `frames` interleaved frames for the device. Missing audio (paused,
    /// buffering, ended) is silence and does not advance the position. Never blocks.
    pub fn pull(&self, frames: usize, out: &mut Vec<i32>) {
        let want = frames * self.channels;
        out.clear();
        if !self.paused.load(Ordering::Acquire) {
            let cur = self.epoch();
            // `head` before `mark`: the worker publishes a mark before the data after it, so a
            // head that already covers new-epoch data comes with that epoch's mark.
            let head = self.head.load(Ordering::Acquire);
            let mark = self.mark.load(Ordering::Acquire);
            let mut tail = self.tail.load(Ordering::Relaxed);
            if mark >> MARK_POS_BITS == cur & 0xffff {
                tail = tail.max((mark & ((1 << MARK_POS_BITS) - 1)).min(head));
            } else {
                tail = head; // nothing for the current epoch yet; all of it is stale
            }
            let avail = (head - tail) as usize;
            let take = want.min(avail) / self.channels * self.channels;
            let cap = self.slots.len() as u64;
            out.extend((0..take as u64).map(|i| self.slots[((tail + i) % cap) as usize].load(Ordering::Relaxed)));
            self.tail.store(tail + take as u64, Ordering::Release);
            // A flush in the meantime zeroed the count for the new epoch; don't add stale frames to it.
            if take > 0 && self.epoch() == cur {
                self.played_frames.fetch_add((take / self.channels) as u64, Ordering::AcqRel);
                self.started.store(true, Ordering::Release);
            }
        }
        out.resize(want, 0);
    }

    pub fn fail_device(&self, msg: String) {
        *self.device_error.lock().unwrap() = Some(msg);
    }

    /// Appends samples, waiting while the ring is full. Returns false once `epoch` is stale or
    /// the session stopped. Only the decode worker calls this.
    fn push(&self, epoch: u64, mut samples: &[i32]) -> bool {
        let cap = self.slots.len() as u64;
        while !samples.is_empty() {
            if self.stopped() || self.epoch() != epoch {
                return false;
            }
            let head = self.head.load(Ordering::Relaxed);
            if self.writer_epoch.load(Ordering::Relaxed) != epoch {
                self.mark.store(pack_mark(epoch, head), Ordering::Release);
                self.writer_epoch.store(epoch, Ordering::Relaxed);
            }
            let room = (cap - (head - self.tail.load(Ordering::Acquire))) as usize / self.channels * self.channels;
            if room == 0 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            let n = room.min(samples.len());
            for (i, s) in samples[..n].iter().enumerate() {
                self.slots[((head + i as u64) % cap) as usize].store(*s, Ordering::Relaxed);
            }
            self.head.store(head + n as u64, Ordering::Release);
            samples = &samples[n..];
        }
        true
    }

    /// Drops everything buffered and starts a new epoch, returned for the next pushes.
    fn flush(&self) -> u64 {
        let epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.eof.store(0, Ordering::Release);
        self.played_frames.store(0, Ordering::Release);
        self.started.store(false, Ordering::Release);
        epoch
    }

    /// Whether the current epoch's tracks have been decoded to the end and fully played.
    fn ended(&self) -> bool {
        let cur = self.epoch();
        self.eof.load(Ordering::Acquire) == cur + 1
            && self.head.load(Ordering::Acquire) == self.tail.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy)]
enum Command {
    Seek { epoch: u64, frame: u64 },
}

struct Session {
    mode: OutputMode,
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
        self.shared.stop();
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

/// Plays one queue of tracks at a time through a native sink.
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

impl NativePlayer {
    /// Opens the device in `mode` and plays `queue` from `start_ms` until it runs out of tracks.
    /// On error nothing is playing.
    pub fn load(
        &self,
        queue: &Arc<PcmQueue>,
        start_ms: i64,
        mode: OutputMode,
        device: &str,
    ) -> Result<SinkInfo, OpenError> {
        self.stop();
        let format = queue.format();
        let shared = Shared::new(format.sample_rate, format.channels, format.bits);
        shared.gain.store(self.gain.lock().unwrap().to_bits(), Ordering::Relaxed);
        shared.muted.store(self.muted.load(Ordering::Relaxed), Ordering::Relaxed);
        let sink = open_sink(mode, device, format.sample_rate, format.channels, format.bits, Arc::clone(&shared))?;
        let info = sink.info().clone();

        let commands: Arc<(Mutex<Option<Command>>, Condvar)> = Arc::new((Mutex::new(None), Condvar::new()));
        let error = Arc::new(Mutex::new(None));
        let start_frame = ms_to_frames(start_ms, format.sample_rate);
        let worker = {
            let shared = Arc::clone(&shared);
            let commands = Arc::clone(&commands);
            let error = Arc::clone(&error);
            let reader = queue.reader();
            std::thread::Builder::new()
                .name("native-decode".into())
                .spawn(move || {
                    // Decoding is cheap, but it must keep up while downloads keep every core busy.
                    #[cfg(windows)]
                    unsafe {
                        use windows::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                        };
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                    }
                    if let Err(e) = decode_loop(reader, &shared, &commands, start_frame) {
                        error!(error = %e, "Native output decode failed");
                        *error.lock().unwrap() = Some(e.to_string());
                    }
                })
                .expect("spawn native decode thread")
        };
        info!(device = %info.device, rate = info.sample_rate, format = %info.format.label(), ?mode, "Native output opened");
        *self.session.lock().unwrap() = Some(Session {
            mode,
            shared,
            sink,
            worker: Some(worker),
            commands,
            base_ms: start_ms.max(0),
            sample_rate: format.sample_rate,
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
            s.shared.set_paused(paused);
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
        let sh = &s.shared;
        let position_ms = s.base_ms + (sh.played_frames() * 1000 / s.sample_rate.max(1) as u64) as i64;
        let state = if failed {
            "error"
        } else if sh.paused.load(Ordering::Acquire) {
            "paused"
        } else if sh.ended() {
            "ended"
        } else if !sh.started.load(Ordering::Acquire) {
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
    pub fn output_info(&self) -> Option<OutputInfo> {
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
        let label = match s.mode {
            OutputMode::Asio => "ASIO",
            OutputMode::AlsaExclusive => "ALSA exclusive",
            OutputMode::WasapiExclusive | OutputMode::System => "WASAPI exclusive",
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
    mut reader: QueueReader,
    shared: &Shared,
    commands: &(Mutex<Option<Command>>, Condvar),
    start_frame: u64,
) -> anyhow::Result<()> {
    let stopped = || shared.stopped();
    // A newer seek or stop makes the current skip pointless.
    let superseded = || stopped() || commands.0.lock().unwrap().is_some();
    let mut epoch = shared.epoch();
    reader.seek(start_frame, &superseded)?;
    let mut chunk = Vec::with_capacity(4096 * shared.channels);
    loop {
        if stopped() {
            return Ok(());
        }
        let command = commands.0.lock().unwrap().take();
        if let Some(Command::Seek { epoch: e, frame }) = command {
            epoch = e;
            reader.seek(frame, &superseded)?;
        }
        chunk.clear();
        let n = reader.read(4096, &mut chunk)?;
        if n == 0 {
            shared.set_eof(epoch);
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
                let epoch = shared.epoch();
                match open_sink(mode, &device, rate, 2, 24, Arc::clone(&shared)) {
                    Ok(sink) => {
                        let feeder = {
                            let shared = Arc::clone(&shared);
                            std::thread::spawn(move || shared.push(epoch, &vec![0; rate as usize * 2]))
                        };
                        std::thread::sleep(std::time::Duration::from_millis(1200));
                        let played = shared.played_frames();
                        println!("{mode:?} {device:?} {rate}: {:?} played {played} frames", sink.info());
                        drop(sink);
                        shared.stop();
                        let _ = feeder.join();
                        assert!(played as f64 > rate as f64 * 0.9, "device consumed audio at the track rate");
                    }
                    Err(e) => println!("{mode:?} {device:?} {rate}: {e}"),
                }
            }
        }
    }

    /// Plays a FLAC through the platform's exclusive output, muted, with a seek to near the end.
    /// `CL_TEST_DEVICE` picks a device other than the default. Run with
    /// `CL_TEST_FLAC=<file> CL_TEST_RATE=<hz> CL_TEST_BITS=<bits> cargo test -- --ignored hardware_play`.
    #[test]
    #[ignore]
    fn hardware_play_file() {
        use crate::gapless::QueuedTrack;
        use crate::pcm::Media;
        let path = std::env::var("CL_TEST_FLAC").expect("CL_TEST_FLAC");
        let rate: u32 = std::env::var("CL_TEST_RATE").unwrap().parse().unwrap();
        let bits: u32 = std::env::var("CL_TEST_BITS").unwrap().parse().unwrap();
        let device = std::env::var("CL_TEST_DEVICE").unwrap_or_default();
        let mode = if cfg!(windows) { OutputMode::WasapiExclusive } else { OutputMode::AlsaExclusive };
        let player = NativePlayer::default();
        player.set_mute(true);
        let media = Media::File { path: path.into(), bit_depth: bits };
        let track = QueuedTrack::open("test".into(), media, Default::default()).unwrap();
        let queue = PcmQueue::new(Arc::new(track), bits);
        let info = player.load(&queue, 10_000, mode, &device).unwrap();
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
            let mut src =
                Media::File { path: std::env::var("CL_TEST_FLAC").unwrap().into(), bit_depth: bits }.open().unwrap();
            let (mut frames, mut buf) = (0u64, Vec::new());
            loop {
                buf.clear();
                let n = src.read(65536, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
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
    fn queued_track_reaches_the_device_without_a_gap() {
        use crate::gapless::QueuedTrack;
        use crate::pcm::Media;
        let dir = std::env::temp_dir().join(format!("cider-lossless-native-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let track = |first: i32| {
            let path = dir.join(format!("{first}.wav"));
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 44100,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&path, spec).unwrap();
            (first..first + 10_000).for_each(|s| w.write_sample(s).unwrap());
            w.finalize().unwrap();
            Arc::new(
                QueuedTrack::open(first.to_string(), Media::File { path, bit_depth: 16 }, Default::default()).unwrap(),
            )
        };
        let queue = PcmQueue::new(track(1), 16);
        queue.set_next(Some(track(10_001)));
        let shared = Shared::new(44100, 2, 16);
        let worker = {
            let (shared, reader) = (Arc::clone(&shared), queue.reader());
            std::thread::spawn(move || decode_loop(reader, &shared, &(Mutex::new(None), Condvar::new()), 0))
        };
        while shared.eof.load(Ordering::Acquire) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut out = Vec::new();
        shared.pull(10_000, &mut out);
        assert_eq!(out, (1..20_001).collect::<Vec<i32>>());
        assert!(shared.ended());
        shared.stop();
        worker.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ring_tracks_position_and_silence() {
        let shared = Shared::new(44100, 2, 16);
        let epoch = shared.epoch();
        assert!(shared.push(epoch, &[1, 2, 3, 4, 5, 6]));
        let mut out = Vec::new();
        shared.pull(2, &mut out);
        assert_eq!(out, vec![1, 2, 3, 4]);
        shared.pull(2, &mut out);
        assert_eq!(out, vec![5, 6, 0, 0], "underrun pads with silence");
        assert_eq!(shared.played_frames(), 3);

        shared.set_paused(true);
        assert!(shared.push(epoch, &[7, 8]));
        shared.pull(1, &mut out);
        assert_eq!(out, vec![0, 0], "paused outputs silence and keeps the queue");

        let next = shared.flush();
        assert!(!shared.push(epoch, &[9, 9]), "stale epoch is dropped");
        assert_eq!(shared.played_frames(), 0);
        shared.set_paused(false);
        shared.pull(1, &mut out);
        assert_eq!(out, vec![0, 0], "a flush drops what was queued before it");
        assert!(shared.push(next, &[9, 9]));
        shared.pull(1, &mut out);
        assert_eq!(out, vec![9, 9]);
        assert_eq!(shared.played_frames(), 1);
    }
}
