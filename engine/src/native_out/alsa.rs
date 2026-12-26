//! ALSA exclusive sink: opens the sound card directly at the track's own sample rate, past
//! PipeWire or PulseAudio.
//!
//! The sound server normally holds the card. The `org.freedesktop.ReserveDevice1` D-Bus protocol,
//! which PipeWire's session manager and PulseAudio both implement, asks it to let go; it takes the
//! card back once the reservation ends.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use alsa::pcm::{Access, Format, HwParams, State, PCM};
use alsa::{Ctl, Direction, ValueOr};
use tracing::{debug, error};
use zbus::fdo::RequestNameFlags;

use super::{OpenError, OutputDevice, SampleFormat, Shared, Sink, SinkInfo};

const EBUSY: i32 = 16;
const EAGAIN: i32 = 11;

/// Long enough to ride out a busy CPU, since the render thread has no real-time priority.
const BUFFER_US: u32 = 100_000;
const PERIOD_US: u32 = 20_000;

/// How long the sound server may take to close the card after giving up its reservation.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// How long after closing the default device it is reopened without asking the sound server.
/// Until the server has the card back, it reports some other device as the default.
const DEFAULT_LINGER: Duration = Duration::from_secs(5);

static LAST_DEFAULT: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Formats to try, best first. Every one but the last carries `src_bits` exactly.
fn candidates(src_bits: u32) -> Vec<(Format, SampleFormat)> {
    let wide = [
        (Format::S32LE, SampleFormat::I32 { valid_bits: 32 }),
        (Format::S243LE, SampleFormat::I24),
        (Format::S24LE, SampleFormat::I32Lsb { valid_bits: 24 }),
    ];
    let narrow = (Format::S16LE, SampleFormat::I16);
    if src_bits <= 16 {
        std::iter::once(narrow).chain(wide).collect()
    } else {
        wide.into_iter().chain([narrow]).collect()
    }
}

/// `(hw name, friendly name)` for a playback PCM, or `None` when there is no such device. The
/// name uses the card's ID because card numbers change between boots.
fn describe(card: i32, device: u32) -> Option<(String, String)> {
    let ctl = Ctl::new(&format!("hw:{card}"), true).ok()?;
    let info = ctl.card_info().ok()?;
    let pcm = ctl.pcm_info(device, 0, Direction::Playback).ok()?;
    let id = format!("hw:CARD={},DEV={device}", info.get_id().ok()?);
    let card_name = info.get_name().unwrap_or_default();
    let pcm_name = pcm.get_name().unwrap_or_default();
    Some((id, format!("{card_name}: {pcm_name}")))
}

pub fn list_devices() -> Vec<OutputDevice> {
    let default = crate::output::default_alsa_device();
    let mut devices = Vec::new();
    for card in alsa::card::Iter::new().flatten() {
        let index = card.get_index();
        let Ok(ctl) = Ctl::from_card(&card, true) else { continue };
        for device in alsa::ctl::PcmDeviceIter::new(&ctl).map_while(Result::ok) {
            if let Some((id, name)) = describe(index, device) {
                devices.push(OutputDevice { id, name, is_default: default == Some((index, device)) });
            }
        }
    }
    devices
}

fn resolve_default() -> Result<String, OpenError> {
    if let Some((id, closed)) = LAST_DEFAULT.lock().unwrap().as_ref() {
        if closed.elapsed() < DEFAULT_LINGER {
            return Ok(id.clone());
        }
    }
    crate::output::default_alsa_device()
        .and_then(|(card, device)| describe(card, device))
        .map(|(id, _)| id)
        .ok_or_else(|| OpenError::Unsupported("The system's default output isn't a sound card; choose a device".into()))
}

/// Holds the sound server off a card until dropped.
struct Reservation {
    _bus: zbus::Connection,
}

enum ReserveError {
    /// The holder refused to give the card up.
    Refused,
    /// No session bus, or it failed; the card may still be free.
    Bus(zbus::Error),
}

impl From<zbus::Error> for ReserveError {
    fn from(e: zbus::Error) -> Self {
        Self::Bus(e)
    }
}

impl Reservation {
    fn take(card: i32) -> Result<Self, ReserveError> {
        const INTERFACE: &str = "org.freedesktop.ReserveDevice1";
        const PRIORITY: i32 = 10;
        let name = format!("{INTERFACE}.Audio{card}");
        let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
        zbus::block_on(async {
            let bus = zbus::connection::Builder::session().method_timeout(Duration::from_secs(3)).build().await?;
            // Without a holder this call fails, and the name is free to take.
            let reply = bus
                .call_method(Some(name.as_str()), path.as_str(), Some(INTERFACE), "RequestRelease", &PRIORITY)
                .await;
            if let Ok(reply) = reply {
                if !reply.body().deserialize::<bool>()? {
                    return Err(ReserveError::Refused);
                }
            }
            let flags = RequestNameFlags::REPLACE_EXISTING | RequestNameFlags::DO_NOT_QUEUE;
            match bus.request_name_with_flags(name.as_str(), flags).await {
                Ok(_) => Ok(Self { _bus: bus }),
                Err(zbus::Error::NameTaken) => Err(ReserveError::Refused),
                Err(e) => Err(e.into()),
            }
        })
    }
}

struct Opened {
    pcm: PCM,
    format: SampleFormat,
    channels: usize,
    period: usize,
    rate: u32,
    // After `pcm`, so the card is closed before the sound server may take it back.
    _reservation: Option<Reservation>,
}

fn failed(what: &str, e: alsa::Error) -> OpenError {
    OpenError::Failed(format!("ALSA {what}: {e}"))
}

fn open_pcm(id: &str, name: &str) -> Result<PCM, OpenError> {
    let deadline = Instant::now() + RELEASE_WAIT;
    loop {
        match PCM::new(id, Direction::Playback, true) {
            Ok(pcm) => return Ok(pcm),
            Err(e) if e.errno() == EBUSY && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) if e.errno() == EBUSY => return Err(OpenError::Busy(name.into())),
            Err(e) => return Err(failed("open", e)),
        }
    }
}

fn card_index(id: &str) -> Option<i32> {
    let card = id.strip_prefix("hw:CARD=")?.split(',').next()?;
    Some(alsa::Card::from_str(&std::ffi::CString::new(card).ok()?).ok()?.get_index())
}

/// Opens `id`. Only `hw:` devices belong to a card that needs reserving.
fn open_device(id: &str, name: &str, rate: u32, channels: u32, src_bits: u32) -> Result<Opened, OpenError> {
    let reservation = match card_index(id).map(Reservation::take) {
        Some(Ok(r)) => Some(r),
        Some(Err(ReserveError::Refused)) => return Err(OpenError::Busy(name.into())),
        Some(Err(ReserveError::Bus(e))) => {
            debug!(error = %e, "Could not reserve the sound card");
            None
        }
        None => None,
    };
    let pcm = open_pcm(id, name)?;
    let (format, dev_channels, period) = {
        let hw = HwParams::any(&pcm).map_err(|e| failed("parameters", e))?;
        hw.set_access(Access::RWInterleaved).map_err(|e| failed("access", e))?;
        hw.set_rate_resample(false).map_err(|e| failed("resampling", e))?;
        hw.set_rate(rate, ValueOr::Nearest)
            .map_err(|_| OpenError::Unsupported(format!("{name} can't play {} kHz", rate as f64 / 1000.0)))?;
        // Some interfaces only open with all their channels; the extra ones stay silent.
        let dev_channels = [channels, 2]
            .into_iter()
            .chain(hw.get_channels_min())
            .find(|&c| c >= channels && hw.test_channels(c).is_ok())
            .ok_or_else(|| OpenError::Unsupported(format!("{name} can't play {channels} channels")))?;
        hw.set_channels(dev_channels).map_err(|e| failed("channels", e))?;
        let (alsa_format, format) = candidates(src_bits)
            .into_iter()
            .find(|(f, _)| hw.test_format(*f).is_ok())
            .ok_or_else(|| OpenError::Unsupported(format!("{name} has no usable sample format")))?;
        hw.set_format(alsa_format).map_err(|e| failed("format", e))?;
        hw.set_buffer_time_near(BUFFER_US, ValueOr::Nearest).map_err(|e| failed("buffer", e))?;
        hw.set_period_time_near(PERIOD_US, ValueOr::Nearest).map_err(|e| failed("period", e))?;
        pcm.hw_params(&hw).map_err(|e| failed("setup", e))?;
        let period = hw.get_period_size().map_err(|e| failed("period", e))?;
        let buffer = hw.get_buffer_size().map_err(|e| failed("buffer", e))?;
        let sw = pcm.sw_params_current().map_err(|e| failed("parameters", e))?;
        sw.set_avail_min(period).map_err(|e| failed("wake-up", e))?;
        // Start once the buffer is nearly full instead of on the first write.
        sw.set_start_threshold((buffer - period).max(1)).map_err(|e| failed("start", e))?;
        pcm.sw_params(&sw).map_err(|e| failed("setup", e))?;
        (format, dev_channels, period)
    };
    Ok(Opened {
        pcm,
        format,
        channels: dev_channels as usize,
        period: period.max(1) as usize,
        rate,
        _reservation: reservation,
    })
}

pub struct AlsaSink {
    info: SinkInfo,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Set when the caller asked for the default device.
    default_id: Option<String>,
}

impl Sink for AlsaSink {
    fn info(&self) -> &SinkInfo {
        &self.info
    }
}

impl Drop for AlsaSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(id) = self.default_id.take() {
            *LAST_DEFAULT.lock().unwrap() = Some((id, Instant::now()));
        }
    }
}

/// `device` is an ID from [`list_devices`]; empty means the sound server's default output.
pub fn open(device: &str, rate: u32, channels: u32, src_bits: u32, shared: Arc<Shared>) -> Result<AlsaSink, OpenError> {
    let default_id = if device.is_empty() { Some(resolve_default()?) } else { None };
    let id = default_id.clone().unwrap_or_else(|| device.to_string());
    let name = list_devices().into_iter().find(|d| d.id == id).map_or_else(|| id.clone(), |d| d.name);
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("alsa-render".into())
            .spawn(move || {
                let opened = match open_device(&id, &name, rate, channels, src_bits) {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let _ = tx.send(Ok(SinkInfo { device: name, format: opened.format, sample_rate: rate }));
                if let Err(e) = render_loop(&opened, &shared, &stop) {
                    error!(error = %e, "ALSA render stopped");
                    shared.fail_device(format!("Output device stopped: {e}"));
                }
            })
            .map_err(|e| OpenError::Failed(e.to_string()))?
    };
    match rx.recv() {
        Ok(Ok(info)) => Ok(AlsaSink { info, stop, thread: Some(thread), default_id }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(OpenError::Failed("ALSA render thread exited".into()))
        }
    }
}

/// Lays source frames out in the device's channels: mono plays on both front speakers, and
/// channels the source lacks are silent.
fn encode_frames(o: &Opened, shared: &Shared, samples: &[i32], out: &mut Vec<u8>) {
    let (bytes, src_channels, src_bits, gain) = (o.format.bytes(), shared.channels(), shared.src_bits(), shared.gain());
    out.resize(samples.len() / src_channels * o.channels * bytes, 0);
    for (frame, dst) in samples.chunks_exact(src_channels).zip(out.chunks_exact_mut(o.channels * bytes)) {
        for (c, slot) in dst.chunks_exact_mut(bytes).enumerate() {
            let sample = match frame.get(c) {
                Some(s) => *s,
                None if src_channels == 1 && c == 1 => frame[0],
                None => 0,
            };
            o.format.encode(sample, src_bits, gain, slot);
        }
    }
}

fn render_loop(o: &Opened, shared: &Shared, stop: &AtomicBool) -> anyhow::Result<()> {
    let io = o.pcm.io_bytes();
    let frame_bytes = o.channels * o.format.bytes();
    let (mut samples, mut bytes, mut written) = (Vec::new(), Vec::new(), 0);
    while !stop.load(Ordering::SeqCst) {
        let step = || -> alsa::Result<bool> {
            if !o.pcm.wait(Some(2000))? {
                return Ok(false);
            }
            if written == bytes.len() {
                shared.pull((o.pcm.avail_update()?.max(0) as usize).min(o.period), &mut samples);
                encode_frames(o, shared, &samples, &mut bytes);
                written = 0;
            }
            if written < bytes.len() {
                written += io.writei(&bytes[written..])? * frame_bytes;
            }
            Ok(true)
        };
        match { step }() {
            Ok(true) => {}
            Ok(false) => anyhow::bail!("the device stopped responding"),
            Err(e) if e.errno() == EAGAIN => {}
            Err(e) => {
                debug!(error = %e, "ALSA underrun or suspend; recovering");
                o.pcm.try_recover(e, true)?;
            }
        }
    }
    // The last samples of a track that ended are still in the device's buffer.
    if shared.ended() && o.pcm.state() == State::Running {
        let left = o.pcm.delay().unwrap_or(0).max(0) as u64;
        std::thread::sleep(Duration::from_micros((left * 1_000_000 / o.rate as u64).min(BUFFER_US as u64 * 2)));
    }
    let _ = o.pcm.drop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays `samples` into ALSA's `file` device, which records what a sound card would get.
    fn record(samples: &[i32], channels: u32, src_bits: u32) -> (SinkInfo, Vec<u8>) {
        let path = std::env::temp_dir().join(format!("cider-lossless-alsa-{}.raw", uuid::Uuid::new_v4()));
        let shared = Shared::new(96_000, channels, src_bits);
        let epoch = shared.epoch();
        assert!(shared.push(epoch, samples));
        shared.set_eof(epoch);
        let sink = open(&format!("file:'{}',raw", path.display()), 96_000, channels, src_bits, Arc::clone(&shared)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.ended() {
            assert!(Instant::now() < deadline, "the device consumes the audio");
            std::thread::sleep(Duration::from_millis(1));
        }
        let info = sink.info().clone();
        drop(sink);
        let recorded = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        (info, recorded)
    }

    #[test]
    fn samples_reach_the_device_unchanged() {
        let hires: Vec<i32> = (0..20_000).map(|i| (i * 7919 % (1 << 24)) - (1 << 23)).collect();
        let (info, recorded) = record(&hires, 2, 24);
        assert_eq!((info.sample_rate, info.format), (96_000, SampleFormat::I32 { valid_bits: 32 }));
        let expected: Vec<u8> = hires.iter().flat_map(|s| (s << 8).to_le_bytes()).collect();
        assert_eq!(&recorded[..expected.len()], &expected[..]);

        let cd: Vec<i32> = (0..20_000).map(|i| (i * 7919 % 65_536) - 32_768).collect();
        let (info, recorded) = record(&cd, 2, 16);
        assert_eq!(info.format, SampleFormat::I16);
        let expected: Vec<u8> = cd.iter().flat_map(|s| (*s as i16).to_le_bytes()).collect();
        assert_eq!(&recorded[..expected.len()], &expected[..]);
    }

    #[test]
    fn unknown_device_is_an_error() {
        let shared = Shared::new(44_100, 2, 16);
        assert!(open("hw:CARD=NoSuchCard,DEV=0", 44_100, 2, 16, shared).is_err());
    }

    /// Plays a second of silence on a real card and hands it back to the sound server. Run with
    /// `CL_TEST_ALSA=<id> cargo test -- --ignored --nocapture alsa_hardware`; an unset ID lists
    /// the devices.
    #[test]
    #[ignore]
    fn alsa_hardware() {
        let Ok(id) = std::env::var("CL_TEST_ALSA") else {
            println!("{:#?}", list_devices());
            return;
        };
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let shared = Shared::new(rate, 2, 24);
            let epoch = shared.epoch();
            let sink = match open(&id, rate, 2, 24, Arc::clone(&shared)) {
                Ok(s) => s,
                Err(e) => {
                    println!("{rate}: {e}");
                    continue;
                }
            };
            let feeder = {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || shared.push(epoch, &vec![0; rate as usize * 4]))
            };
            std::thread::sleep(Duration::from_millis(1200));
            let played = shared.played_frames();
            println!("{rate}: {:?} played {played} frames", sink.info());
            drop(sink);
            shared.stop();
            let _ = feeder.join();
            let expected = rate as f64 * 1.3;
            assert!((played as f64 - expected).abs() < rate as f64 * 0.15, "the card's clock runs at the track's rate");
        }
    }
}
