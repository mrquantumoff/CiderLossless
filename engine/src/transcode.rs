use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Context;
use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, MetadataBlockData};
use flacenc::config::{Encoder as FlacEncoderConfig, OrderSel, Window};
use flacenc::error::{SourceError, Verify};
use flacenc::source::{Fill, Source};
use hound::{SampleFormat, WavSpec, WavWriter};
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, ItemValue, Tag, TagItem, TagType};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_ALAC};
use symphonia::core::formats::Packet;

use crate::alac::mp4::Mp4AlacReader;
use crate::settings::DownloadFormat;

const WAV_SAFE_DATA_LIMIT: u64 = (u32::MAX as u64) - 32 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct TrackMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub track_count: Option<u32>,
    pub disc_number: Option<u32>,
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub isrc: Option<String>,
    pub copyright: Option<String>,
    pub record_label: Option<String>,
    pub lyrics: Option<String>,
    pub artwork: Option<(Vec<u8>, String)>,
    /// Catalog song ID, written as `APPLE_MUSIC_ID` so the download index can find the file.
    pub apple_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranscodeResult {
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub channels: u32,
    pub total_frames: u64,
    pub output_bytes: u64,
}

/// Streams right-aligned signed `i32` PCM samples from an unencrypted fragmented ALAC MP4 stream.
pub struct AlacPcmDecoder<R: Read> {
    mp4: Mp4AlacReader<R>,
    decoder: Box<dyn Decoder>,
    sample_rate: u32,
    bit_depth: u32,
    channels: u32,
    pending: Vec<i32>,
    pending_pos: usize,
    eof: bool,
}

impl<R: Read> AlacPcmDecoder<R> {
    pub fn open(reader: R) -> anyhow::Result<Self> {
        let mp4 = Mp4AlacReader::open(reader).context("failed to read ALAC MP4 header")?;
        let cfg = mp4.config().clone();

        if cfg.sample_rate == 0 || cfg.channels == 0 || cfg.bit_depth == 0 {
            anyhow::bail!(
                "invalid ALAC stream metadata (sr={}, bd={}, ch={})",
                cfg.sample_rate,
                cfg.bit_depth,
                cfg.channels
            );
        }

        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_ALAC)
            .with_sample_rate(cfg.sample_rate)
            .with_bits_per_sample(cfg.bit_depth)
            .with_extra_data(cfg.magic_cookie.into_boxed_slice());

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .context("failed to initialize ALAC decoder")?;

        Ok(Self {
            mp4,
            decoder,
            sample_rate: cfg.sample_rate,
            bit_depth: cfg.bit_depth,
            channels: cfg.channels,
            pending: Vec::new(),
            pending_pos: 0,
            eof: false,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn bit_depth(&self) -> u32 {
        self.bit_depth
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Drops whole packets without decoding them, up to `frames` frames, and returns the frames
    /// dropped. Packets decode independently, and all but the last hold the same frame count.
    pub fn skip_packets(&mut self, frames: u64, cancelled: &dyn Fn() -> bool) -> anyhow::Result<u64> {
        let per_packet = self.mp4.frames_per_packet() as u64;
        let mut skipped = 0;
        // Stops short of the target, so a target inside the track never counts its short last packet.
        while per_packet > 0 && skipped + 2 * per_packet <= frames && !cancelled() {
            if self.mp4.next_packet()?.is_none() {
                self.eof = true;
                break;
            }
            skipped += per_packet;
        }
        Ok(skipped)
    }

    /// Reads up to `max_frames` interleaved frames into `out`, returning the number of frames appended.
    pub fn read_frames(
        &mut self,
        max_frames: usize,
        out: &mut Vec<i32>,
        cancel: &AtomicBool,
    ) -> anyhow::Result<usize> {
        let ch = self.channels as usize;
        let max_samples = max_frames * ch;
        let mut collected = 0usize;

        while collected < max_samples {
            if cancel.load(Ordering::SeqCst) {
                anyhow::bail!("download cancelled");
            }

            if self.pending_pos < self.pending.len() {
                let avail = self.pending.len() - self.pending_pos;
                let take = avail.min(max_samples - collected);
                out.extend_from_slice(&self.pending[self.pending_pos..self.pending_pos + take]);
                self.pending_pos += take;
                collected += take;
                continue;
            }

            if self.eof {
                break;
            }

            let Some(pkt_bytes) = self.mp4.next_packet()? else {
                self.eof = true;
                break;
            };
            let pkt = Packet::new_from_slice(0, 0, 0, &pkt_bytes);
            let audio_buf = self.decoder.decode(&pkt).context("ALAC packet decode failed")?;

            self.pending.clear();
            self.pending_pos = 0;
            extract_right_aligned_samples(audio_buf, self.bit_depth, &mut self.pending)?;
        }

        Ok(collected / ch)
    }
}

pub(crate) fn extract_right_aligned_samples(
    buf: AudioBufferRef<'_>,
    bit_depth: u32,
    out: &mut Vec<i32>,
) -> anyhow::Result<()> {
    match buf {
        AudioBufferRef::S32(b) => {
            let frames = b.frames();
            let chans = b.spec().channels.count();
            let shift = 32u32.saturating_sub(bit_depth);
            out.reserve(frames * chans);
            for frame in 0..frames {
                for ch in 0..chans {
                    out.push(b.chan(ch)[frame] >> shift);
                }
            }
        }
        AudioBufferRef::S24(b) => {
            let frames = b.frames();
            let chans = b.spec().channels.count();
            out.reserve(frames * chans);
            for frame in 0..frames {
                for ch in 0..chans {
                    out.push(b.chan(ch)[frame].inner());
                }
            }
        }
        AudioBufferRef::S16(b) => {
            let frames = b.frames();
            let chans = b.spec().channels.count();
            out.reserve(frames * chans);
            for frame in 0..frames {
                for ch in 0..chans {
                    out.push(i32::from(b.chan(ch)[frame]));
                }
            }
        }
        AudioBufferRef::S8(b) => {
            let frames = b.frames();
            let chans = b.spec().channels.count();
            out.reserve(frames * chans);
            for frame in 0..frames {
                for ch in 0..chans {
                    out.push(i32::from(b.chan(ch)[frame]));
                }
            }
        }
        other => anyhow::bail!(
            "unsupported decoded sample format ({} ch)",
            other.spec().channels.count()
        ),
    }
    Ok(())
}

/// Maps FLAC compression levels 0 (fastest) through 8 (smallest) onto `flacenc` presets.
pub fn flac_config_for_level(level: u8) -> FlacEncoderConfig {
    let mut cfg = FlacEncoderConfig::default();
    // Keep non-experimental verification invariant intact.
    cfg.subframe_coding.qlpc.use_direct_mse = false;
    cfg.subframe_coding.qlpc.mae_optimization_steps = 0;

    match level.min(8) {
        0 => {
            cfg.block_size = 1152;
            cfg.stereo_coding.use_leftside = false;
            cfg.stereo_coding.use_rightside = false;
            cfg.stereo_coding.use_midside = false;
            cfg.subframe_coding.use_lpc = false;
            cfg.subframe_coding.use_fixed = true;
            cfg.subframe_coding.fixed.max_order = 2;
            cfg.subframe_coding.qlpc.lpc_order = 1;
            cfg.subframe_coding.prc.max_parameter = 8;
        }
        1 => {
            cfg.block_size = 1152;
            cfg.stereo_coding.use_leftside = false;
            cfg.stereo_coding.use_rightside = false;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = false;
            cfg.subframe_coding.use_fixed = true;
            cfg.subframe_coding.fixed.max_order = 4;
            cfg.subframe_coding.qlpc.lpc_order = 1;
            cfg.subframe_coding.prc.max_parameter = 10;
        }
        2 => {
            cfg.block_size = 1152;
            cfg.stereo_coding.use_leftside = true;
            cfg.stereo_coding.use_rightside = true;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = false;
            cfg.subframe_coding.use_fixed = true;
            cfg.subframe_coding.fixed.max_order = 4;
            cfg.subframe_coding.fixed.order_sel = OrderSel::BitCount;
            cfg.subframe_coding.qlpc.lpc_order = 1;
            cfg.subframe_coding.prc.max_parameter = 14;
        }
        3 => {
            cfg.block_size = 4096;
            cfg.stereo_coding.use_leftside = false;
            cfg.stereo_coding.use_rightside = false;
            cfg.stereo_coding.use_midside = false;
            cfg.subframe_coding.use_lpc = true;
            cfg.subframe_coding.qlpc.lpc_order = 6;
            cfg.subframe_coding.qlpc.quant_precision = 12;
            cfg.subframe_coding.qlpc.window = Window::Rectangle;
            cfg.subframe_coding.prc.max_parameter = 10;
        }
        4 => {
            cfg.block_size = 4096;
            cfg.stereo_coding.use_leftside = false;
            cfg.stereo_coding.use_rightside = false;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = true;
            cfg.subframe_coding.qlpc.lpc_order = 8;
            cfg.subframe_coding.qlpc.quant_precision = 12;
            cfg.subframe_coding.qlpc.window = Window::Tukey { alpha: 0.4 };
            cfg.subframe_coding.prc.max_parameter = 12;
        }
        5 => {
            cfg.block_size = 4096;
            cfg.stereo_coding.use_leftside = true;
            cfg.stereo_coding.use_rightside = true;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = true;
            cfg.subframe_coding.qlpc.lpc_order = 8;
            cfg.subframe_coding.qlpc.quant_precision = 14;
            cfg.subframe_coding.qlpc.window = Window::Tukey { alpha: 0.4 };
            cfg.subframe_coding.prc.max_parameter = 14;
        }
        6 => {
            cfg.block_size = 4096;
            cfg.stereo_coding.use_leftside = true;
            cfg.stereo_coding.use_rightside = true;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = true;
            cfg.subframe_coding.fixed.order_sel = OrderSel::BitCount;
            cfg.subframe_coding.qlpc.lpc_order = 10;
            cfg.subframe_coding.qlpc.quant_precision = 15;
            cfg.subframe_coding.qlpc.window = Window::Tukey { alpha: 0.4 };
            cfg.subframe_coding.prc.max_parameter = 14;
        }
        7 => {
            cfg.block_size = 4096;
            cfg.stereo_coding.use_leftside = true;
            cfg.stereo_coding.use_rightside = true;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = true;
            cfg.subframe_coding.fixed.order_sel = OrderSel::BitCount;
            cfg.subframe_coding.qlpc.lpc_order = 12;
            cfg.subframe_coding.qlpc.quant_precision = 15;
            cfg.subframe_coding.qlpc.window = Window::Tukey { alpha: 0.4 };
            cfg.subframe_coding.prc.max_parameter = 14;
        }
        _ => {
            cfg.block_size = 4096;
            cfg.stereo_coding.use_leftside = true;
            cfg.stereo_coding.use_rightside = true;
            cfg.stereo_coding.use_midside = true;
            cfg.subframe_coding.use_lpc = true;
            cfg.subframe_coding.fixed.order_sel = OrderSel::BitCount;
            cfg.subframe_coding.qlpc.lpc_order = 12;
            cfg.subframe_coding.qlpc.quant_precision = 15;
            cfg.subframe_coding.qlpc.window = Window::Tukey { alpha: 0.5 };
            cfg.subframe_coding.prc.max_parameter = 14;
        }
    }
    cfg
}

trait SamplePuller {
    fn channels(&self) -> usize;
    fn bits_per_sample(&self) -> usize;
    fn sample_rate(&self) -> usize;
    fn pull_frames(
        &mut self,
        max_frames: usize,
        out: &mut Vec<i32>,
        cancel: &AtomicBool,
    ) -> anyhow::Result<usize>;
}

impl<R: Read> SamplePuller for AlacPcmDecoder<R> {
    fn channels(&self) -> usize {
        self.channels as usize
    }
    fn bits_per_sample(&self) -> usize {
        self.bit_depth as usize
    }
    fn sample_rate(&self) -> usize {
        self.sample_rate as usize
    }
    fn pull_frames(
        &mut self,
        max_frames: usize,
        out: &mut Vec<i32>,
        cancel: &AtomicBool,
    ) -> anyhow::Result<usize> {
        self.read_frames(max_frames, out, cancel)
    }
}

struct StreamingFlacSource<'a, S: SamplePuller> {
    puller: &'a mut S,
    cancel: &'a AtomicBool,
    frames_read: Arc<AtomicU64>,
    scratch: Vec<i32>,
}

impl<S: SamplePuller> Source for StreamingFlacSource<'_, S> {
    fn channels(&self) -> usize {
        self.puller.channels()
    }

    fn bits_per_sample(&self) -> usize {
        self.puller.bits_per_sample()
    }

    fn sample_rate(&self) -> usize {
        self.puller.sample_rate()
    }

    fn read_samples<F: Fill>(
        &mut self,
        block_size: usize,
        dest: &mut F,
    ) -> Result<usize, SourceError> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(SourceError::from_io_error(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "download cancelled",
            )));
        }
        self.scratch.clear();
        let frames = self
            .puller
            .pull_frames(block_size, &mut self.scratch, self.cancel)
            .map_err(|e| SourceError::from_io_error(std::io::Error::other(e.to_string())))?;

        dest.fill_interleaved(&self.scratch)?;
        self.frames_read.fetch_add(frames as u64, Ordering::Relaxed);
        Ok(frames)
    }
}

/// Highest sample rate flacenc 0.5.1 accepts; Hi-Res tracks above it need FFmpeg.
const BUILTIN_FLAC_MAX_SAMPLE_RATE: usize = 96_000;

#[derive(Debug, Clone, Copy)]
pub struct FlacOptions {
    pub level: u8,
    pub use_ffmpeg: bool,
}

/// Finds FFmpeg: the copy downloaded from the plugin's settings (Windows), else `ffmpeg` on `PATH`.
pub fn find_ffmpeg() -> Option<PathBuf> {
    if crate::ffmpeg::DOWNLOADABLE {
        if let Some(managed) = crate::ffmpeg::managed_path().filter(|p| p.is_file()) {
            return Some(managed);
        }
    }
    let path = std::env::var_os("PATH")?;
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    std::env::split_paths(&path).map(|dir| dir.join(exe)).find(|candidate| candidate.is_file())
}

/// Encodes with FFmpeg when it is enabled and installed, or when the track's sample rate
/// is above what the built-in encoder supports; otherwise uses the built-in encoder.
fn encode_flac<S: SamplePuller>(
    puller: &mut S,
    out_path: &Path,
    flac: FlacOptions,
    cancel: &AtomicBool,
) -> anyhow::Result<u64> {
    let rate = puller.sample_rate();
    let needs_ffmpeg = rate > BUILTIN_FLAC_MAX_SAMPLE_RATE;
    let ffmpeg = if flac.use_ffmpeg || needs_ffmpeg { find_ffmpeg() } else { None };
    match ffmpeg {
        Some(ffmpeg) => encode_stream_to_flac_ffmpeg(puller, out_path, flac.level, &ffmpeg, cancel),
        None if needs_ffmpeg => anyhow::bail!(
            "{rate} Hz audio needs FFmpeg to encode FLAC (the built-in encoder stops at \
             {BUILTIN_FLAC_MAX_SAMPLE_RATE} Hz); install ffmpeg or download as WAV"
        ),
        None => encode_stream_to_flac(puller, out_path, flac.level, cancel),
    }
}

/// Pipes decoded PCM into `ffmpeg` and lets its FLAC encoder write `out_path`.
fn encode_stream_to_flac_ffmpeg<S: SamplePuller>(
    puller: &mut S,
    out_path: &Path,
    compression_level: u8,
    ffmpeg: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<u64> {
    let channels = puller.channels();
    let bits = puller.bits_per_sample();
    let rate = puller.sample_rate();
    // FFmpeg reads s32 samples left-aligned and keeps the top `bits_per_raw_sample` bits.
    let (input_format, sample_format, shift) = match bits {
        16 => ("s16le", "s16", 0),
        17..=24 => ("s32le", "s32", 32 - bits),
        _ => anyhow::bail!("unsupported PCM bit depth {bits} for FFmpeg FLAC output"),
    };

    let mut command = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        // The engine has no console, so a console program would open a window of its own.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .args(["-hide_banner", "-loglevel", "error", "-f", input_format])
        .args(["-ar", &rate.to_string(), "-ac", &channels.to_string(), "-i", "pipe:0"])
        .args(["-map_metadata", "-1", "-fflags", "+bitexact", "-flags:a", "+bitexact"])
        .args(["-c:a", "flac", "-sample_fmt", sample_format])
        .args(["-bits_per_raw_sample", &bits.to_string()])
        .args(["-compression_level", &compression_level.to_string(), "-f", "flac", "-y"])
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to start {}", ffmpeg.display()))?;

    let mut stderr = child.stderr.take().expect("stderr is piped");
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let pumped = (|| -> anyhow::Result<u64> {
        let mut stdin = BufWriter::new(child.stdin.take().expect("stdin is piped"));
        let mut samples = Vec::new();
        let mut bytes = Vec::new();
        let mut frames = 0u64;
        loop {
            samples.clear();
            let read = puller.pull_frames(4096, &mut samples, cancel)?;
            if read == 0 {
                break;
            }
            if cancel.load(Ordering::SeqCst) {
                anyhow::bail!("download cancelled");
            }
            bytes.clear();
            if bits == 16 {
                bytes.extend(samples.iter().flat_map(|&v| (v as i16).to_le_bytes()));
            } else {
                bytes.extend(samples.iter().flat_map(|&v| (v << shift).to_le_bytes()));
            }
            stdin.write_all(&bytes).context("FFmpeg stopped reading audio")?;
            frames += read as u64;
        }
        stdin.flush().context("FFmpeg stopped reading audio")?;
        Ok(frames)
    })();

    if pumped.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("failed to wait for FFmpeg")?;
    let stderr_text = stderr_reader.join().unwrap_or_default();
    let frames = pumped?;
    if !status.success() {
        anyhow::bail!("FFmpeg FLAC encoding failed ({status}): {}", stderr_text.trim());
    }
    Ok(frames)
}

/// Encoder config that only allows verbatim (and constant) subframes without stereo
/// decorrelation, so a frame's size is bounded by its raw PCM size.
fn verbatim_fallback_config(
    compression_level: u8,
) -> anyhow::Result<flacenc::error::Verified<FlacEncoderConfig>> {
    let mut cfg = flac_config_for_level(compression_level);
    cfg.stereo_coding.use_leftside = false;
    cfg.stereo_coding.use_rightside = false;
    cfg.stereo_coding.use_midside = false;
    cfg.subframe_coding.use_fixed = false;
    cfg.subframe_coding.use_lpc = false;
    cfg.into_verified()
        .map_err(|(_, e)| anyhow::anyhow!("invalid FLAC fallback configuration: {e}"))
}

/// Upper bound in bits for a frame whose subframes are all verbatim: samples plus
/// generous room for the frame header, subframe headers and CRC-16.
fn verbatim_frame_bits_bound(block_len: usize, channels: usize, bits_per_sample: usize) -> usize {
    block_len * channels * bits_per_sample + 64 * 8
}

/// Same loop as `flacenc::encode_with_fixed_block_size`, but re-encodes any frame that
/// comes out larger than raw PCM with the verbatim-only config. flacenc 0.5.1 keeps its
/// Rice bit estimates in u32; loud 24-bit blocks overflow them, so a FIXED predictor
/// whose residual takes hundreds of MB of unary bits can look like the cheapest choice.
fn encode_frames_bounded<T: Source>(
    config: &flacenc::error::Verified<FlacEncoderConfig>,
    verbatim: &flacenc::error::Verified<FlacEncoderConfig>,
    src: &mut T,
    block_size: usize,
) -> Result<flacenc::component::Stream, flacenc::error::EncodeError> {
    let channels = src.channels();
    let bits_per_sample = src.bits_per_sample();
    let mut stream =
        flacenc::component::Stream::new(src.sample_rate(), channels, bits_per_sample)?;
    let mut buf = (
        flacenc::source::FrameBuf::with_size(channels, block_size)?,
        flacenc::source::Context::new(bits_per_sample, channels),
    );

    loop {
        let read = src.read_samples(block_size, &mut buf)?;
        if read == 0 {
            break;
        }
        let frame_number = buf
            .1
            .current_frame_number()
            .expect("context has a frame after a non-empty read");
        let mut frame =
            flacenc::encode_fixed_size_frame(config, &buf.0, frame_number, stream.stream_info())?;
        if frame.count_bits() > verbatim_frame_bits_bound(read, channels, bits_per_sample) {
            frame = flacenc::encode_fixed_size_frame(
                verbatim,
                &buf.0,
                frame_number,
                stream.stream_info(),
            )?;
        }
        stream.add_frame(frame);
    }

    let (_, context) = buf;
    stream
        .stream_info_mut()
        .set_md5_digest(&context.md5_digest());
    stream
        .stream_info_mut()
        .set_total_samples(context.total_samples());
    Ok(stream)
}

fn encode_stream_to_flac<S: SamplePuller>(
    puller: &mut S,
    out_path: &Path,
    compression_level: u8,
    cancel: &AtomicBool,
) -> anyhow::Result<u64> {
    let verified = flac_config_for_level(compression_level)
        .into_verified()
        .map_err(|(_, e)| anyhow::anyhow!("invalid FLAC encoder configuration: {e}"))?;

    let verbatim = verbatim_fallback_config(compression_level)?;

    let frames_read = Arc::new(AtomicU64::new(0));
    let mut source = StreamingFlacSource {
        puller,
        cancel,
        frames_read: Arc::clone(&frames_read),
        scratch: Vec::new(),
    };

    let mut stream = encode_frames_bounded(&verified, &verbatim, &mut source, verified.block_size)
        .map_err(|e| anyhow::anyhow!("FLAC encoding failed: {e}"))?;

    if cancel.load(Ordering::SeqCst) {
        anyhow::bail!("download cancelled");
    }

    // Fix flacenc 0.5.1 bug where the final shorter frame overwrites min_block_size,
    // which breaks RFC 9639 fixed-blocksize headers (causing seek warnings & decoder errors).
    stream
        .stream_info_mut()
        .set_block_sizes(verified.block_size, verified.block_size)
        .map_err(|e| anyhow::anyhow!("FLAC stream info block size error: {e}"))?;

    // Include a PADDING metadata block (type 1) so STREAMINFO is not marked last and
    // lofty writes VorbisComments + Pictures before PADDING cleanly.
    stream.add_metadata_block(
        MetadataBlockData::new_unknown(1, &[0u8; 64])
            .map_err(|e| anyhow::anyhow!("FLAC padding block error: {e}"))?,
    );

    let mut sink = ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| anyhow::anyhow!("FLAC serialization failed: {e}"))?;

    let mut file = BufWriter::new(File::create(out_path)?);
    file.write_all(sink.as_slice())?;
    file.flush()?;

    Ok(frames_read.load(Ordering::Relaxed))
}

fn encode_stream_to_wav<S: SamplePuller>(
    puller: &mut S,
    out_path: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<u64> {
    let channels = puller.channels();
    let bit_depth = puller.bits_per_sample();
    let sample_rate = puller.sample_rate();

    if bit_depth != 16 && bit_depth != 24 && bit_depth != 32 {
        anyhow::bail!("unsupported PCM bit depth {bit_depth} for WAV output");
    }

    let spec = WavSpec {
        channels: channels as u16,
        sample_rate: sample_rate as u32,
        bits_per_sample: bit_depth as u16,
        sample_format: SampleFormat::Int,
    };

    let file = BufWriter::new(File::create(out_path)?);
    let mut writer = WavWriter::new(file, spec).context("failed to create WAV writer")?;
    let bytes_per_frame = (bit_depth.div_ceil(8) * channels) as u64;
    let mut total_frames = 0u64;
    let mut buf = Vec::with_capacity(4096 * channels);

    loop {
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("download cancelled");
        }
        buf.clear();
        let frames = puller.pull_frames(4096, &mut buf, cancel)?;
        if frames == 0 {
            break;
        }
        total_frames += frames as u64;
        if total_frames.saturating_mul(bytes_per_frame) > WAV_SAFE_DATA_LIMIT {
            anyhow::bail!(
                "Audio exceeds the 4 GB WAV file size limit; switch download format to FLAC in settings"
            );
        }
        for &sample in &buf {
            writer.write_sample(sample)?;
        }
    }

    writer.finalize().context("failed to finalize WAV file")?;
    Ok(total_frames)
}

fn infer_picture_mime(bytes: &[u8], mime_hint: &str) -> MimeType {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        MimeType::Png
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        MimeType::Jpeg
    } else if !mime_hint.trim().is_empty() {
        MimeType::from_str(mime_hint.trim())
    } else {
        MimeType::Jpeg
    }
}

pub fn apply_tags(path: &Path, format: DownloadFormat, meta: &TrackMetadata) -> anyhow::Result<()> {
    let expected_type = match format {
        DownloadFormat::Flac => FileType::Flac,
        DownloadFormat::Wav => FileType::Wav,
    };

    let mut tagged_file = Probe::open(path)?
        .guess_file_type()
        .map_err(|e| anyhow::anyhow!("could not inspect output file: {e}"))?;
    if tagged_file.file_type().is_none() {
        tagged_file = Probe::with_file_type(
            BufReader::new(File::open(path)?),
            expected_type,
        );
    }
    let mut tagged = tagged_file.read().context("failed to read file for tagging")?;

    match format {
        DownloadFormat::Flac => {
            let mut tag = Tag::new(TagType::VorbisComments);
            populate_common_tags(&mut tag, meta, true);
            if let Some((ref bytes, ref mime_hint)) = meta.artwork {
                if !bytes.is_empty() {
                    tag.push_picture(Picture::new_unchecked(
                        PictureType::CoverFront,
                        Some(infer_picture_mime(bytes, mime_hint)),
                        None,
                        bytes.clone(),
                    ));
                }
            }
            tagged.insert_tag(tag);
        }
        DownloadFormat::Wav => {
            let mut id3 = Tag::new(TagType::Id3v2);
            populate_common_tags(&mut id3, meta, true);
            if let Some((ref bytes, ref mime_hint)) = meta.artwork {
                if !bytes.is_empty() {
                    id3.push_picture(Picture::new_unchecked(
                        PictureType::CoverFront,
                        Some(infer_picture_mime(bytes, mime_hint)),
                        None,
                        bytes.clone(),
                    ));
                }
            }
            tagged.insert_tag(id3);

            let mut riff = Tag::new(TagType::RiffInfo);
            populate_common_tags(&mut riff, meta, false);
            tagged.insert_tag(riff);
        }
    }

    tagged
        .save_to_path(path, WriteOptions::default())
        .context("failed to save audio metadata tags")?;
    Ok(())
}

fn populate_common_tags(tag: &mut Tag, meta: &TrackMetadata, full_metadata: bool) {
    if !meta.title.trim().is_empty() {
        tag.insert_text(ItemKey::TrackTitle, meta.title.trim().to_string());
    }
    if !meta.artist.trim().is_empty() {
        tag.insert_text(ItemKey::TrackArtist, meta.artist.trim().to_string());
    }
    if !meta.album.trim().is_empty() {
        tag.insert_text(ItemKey::AlbumTitle, meta.album.trim().to_string());
    }
    if let Some(ref genre) = meta.genre {
        if !genre.trim().is_empty() {
            tag.insert_text(ItemKey::Genre, genre.trim().to_string());
        }
    }
    if let Some(ref date) = meta.release_date {
        let trimmed = date.trim();
        if !trimmed.is_empty() {
            tag.insert_text(ItemKey::RecordingDate, trimmed.to_string());
            if trimmed.len() >= 4 && trimmed[..4].chars().all(|c| c.is_ascii_digit()) {
                tag.insert_text(ItemKey::Year, trimmed[..4].to_string());
            }
        }
    }
    if let Some(tn) = meta.track_number.filter(|&n| n > 0) {
        tag.insert_text(ItemKey::TrackNumber, tn.to_string());
    }

    if !full_metadata {
        return;
    }

    if let Some(ref aa) = meta.album_artist {
        if !aa.trim().is_empty() {
            tag.insert_text(ItemKey::AlbumArtist, aa.trim().to_string());
        }
    }
    if let Some(tc) = meta.track_count.filter(|&n| n > 0) {
        tag.insert_text(ItemKey::TrackTotal, tc.to_string());
    }
    if let Some(dn) = meta.disc_number.filter(|&n| n > 0) {
        tag.insert_text(ItemKey::DiscNumber, dn.to_string());
    }
    if let Some(ref composer) = meta.composer {
        if !composer.trim().is_empty() {
            tag.insert_text(ItemKey::Composer, composer.trim().to_string());
        }
    }
    if let Some(ref isrc) = meta.isrc {
        if !isrc.trim().is_empty() {
            tag.insert_text(ItemKey::Isrc, isrc.trim().to_string());
        }
    }
    if let Some(ref copyright) = meta.copyright {
        if !copyright.trim().is_empty() {
            tag.insert_text(ItemKey::CopyrightMessage, copyright.trim().to_string());
        }
    }
    if let Some(ref label) = meta.record_label {
        if !label.trim().is_empty() {
            tag.insert_text(ItemKey::Publisher, label.trim().to_string());
            if tag.tag_type() == TagType::VorbisComments {
                tag.push_unchecked(TagItem::new(
                    ItemKey::Unknown("LABEL".into()),
                    ItemValue::Text(label.trim().to_string()),
                ));
            }
        }
    }
    if let Some(ref lyrics) = meta.lyrics {
        if !lyrics.trim().is_empty() {
            tag.insert_text(ItemKey::Lyrics, lyrics.clone());
        }
    }
    if let Some(ref id) = meta.apple_id {
        if tag.tag_type() == TagType::VorbisComments && !id.trim().is_empty() {
            tag.push_unchecked(TagItem::new(
                ItemKey::Unknown(crate::download_index::APPLE_MUSIC_ID_TAG.into()),
                ItemValue::Text(id.trim().to_string()),
            ));
        }
    }
}

/// Decodes a decrypted ALAC `.m4a` file and encodes + tags it into `out_part_path` as FLAC or WAV.
/// Note: `out_part_path` should end with `.flac` or `.wav` (e.g. `.song.part.flac`) for tagging.
pub fn transcode_m4a_to_output(
    m4a_path: &Path,
    out_part_path: &Path,
    format: DownloadFormat,
    flac: FlacOptions,
    meta: &TrackMetadata,
    cancel: &AtomicBool,
) -> anyhow::Result<TranscodeResult> {
    if cancel.load(Ordering::SeqCst) {
        anyhow::bail!("download cancelled");
    }

    let file = BufReader::new(File::open(m4a_path).context("failed to open decrypted M4A")?);
    let mut decoder = AlacPcmDecoder::open(file)?;
    let sample_rate = decoder.sample_rate();
    let bit_depth = decoder.bit_depth();
    let channels = decoder.channels();

    let total_frames = match format {
        DownloadFormat::Flac => encode_flac(&mut decoder, out_part_path, flac, cancel)?,
        DownloadFormat::Wav => encode_stream_to_wav(&mut decoder, out_part_path, cancel)?,
    };

    if cancel.load(Ordering::SeqCst) {
        anyhow::bail!("download cancelled");
    }
    if total_frames == 0 {
        anyhow::bail!("decoded ALAC stream contained no audio frames");
    }

    apply_tags(out_part_path, format, meta)?;

    let output_bytes = std::fs::metadata(out_part_path)?.len();
    Ok(TranscodeResult {
        sample_rate,
        bit_depth,
        channels,
        total_frames,
        output_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::probe::Hint;

    struct SlicePuller {
        samples: Vec<i32>,
        channels: usize,
        bits_per_sample: usize,
        sample_rate: usize,
        pos_frames: usize,
    }

    impl SamplePuller for SlicePuller {
        fn channels(&self) -> usize {
            self.channels
        }
        fn bits_per_sample(&self) -> usize {
            self.bits_per_sample
        }
        fn sample_rate(&self) -> usize {
            self.sample_rate
        }
        fn pull_frames(
            &mut self,
            max_frames: usize,
            out: &mut Vec<i32>,
            _cancel: &AtomicBool,
        ) -> anyhow::Result<usize> {
            let total_frames = self.samples.len() / self.channels;
            let avail = total_frames.saturating_sub(self.pos_frames);
            let take = avail.min(max_frames);
            let start = self.pos_frames * self.channels;
            let end = start + take * self.channels;
            out.extend_from_slice(&self.samples[start..end]);
            self.pos_frames += take;
            Ok(take)
        }
    }

    fn decode_audio_with_symphonia(path: &Path, ext: &str, bit_depth: u32) -> Vec<i32> {
        let file = File::open(path).unwrap();
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        hint.with_extension(ext);
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &Default::default(), &Default::default())
            .unwrap();
        let mut format = probed.format;
        let track = format.default_track().unwrap();
        let track_id = track.id;
        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .unwrap();
        let mut decoded = Vec::new();
        while let Ok(packet) = format.next_packet() {
            if packet.track_id() != track_id {
                continue;
            }
            let buf = decoder.decode(&packet).unwrap();
            extract_right_aligned_samples(buf, bit_depth, &mut decoded).unwrap();
        }
        decoded
    }

    fn synthetic_wave(frames: usize, channels: usize, bit_depth: u32) -> Vec<i32> {
        let max_amp = ((1i64 << (bit_depth - 1)) - 1024) as f64;
        let mut out = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            for ch in 0..channels {
                let t = i as f64 / 44100.0;
                let freq = if ch == 0 { 440.0 } else { 660.0 };
                let v = (2.0 * std::f64::consts::PI * freq * t).sin() * max_amp;
                out.push(v.round() as i32);
            }
        }
        out
    }

    fn sample_meta() -> TrackMetadata {
        // Minimal valid 1x1 PNG header bytes so mime detection identifies PNG
        let png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        TrackMetadata {
            title: "Test Track".into(),
            artist: "Test Artist".into(),
            album: "Test Album".into(),
            album_artist: Some("Test Album Artist".into()),
            track_number: Some(3),
            track_count: Some(12),
            disc_number: Some(1),
            release_date: Some("2025-02-01".into()),
            genre: Some("Electronic".into()),
            composer: Some("Test Composer".into()),
            isrc: Some("USRC00000001".into()),
            copyright: Some("℗ 2025 Test".into()),
            record_label: Some("Test Records".into()),
            lyrics: Some("[00:01.00]Hello lossless\n".into()),
            artwork: Some((png, "image/png".into())),
            apple_id: Some("1440857781".into()),
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cl-transcode-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// flacenc 0.5.1 encodes some loud, clipped 24-bit blocks hundreds of MB large (its
    /// u32 Rice estimate overflows). No synthetic signal reproduces this reliably, so the
    /// test reads a real offending block: raw s24le stereo, 4096 frames, at the path in
    /// `CL_FLAC_OVERFLOW_BLOCK`.
    #[test]
    #[ignore = "needs CL_FLAC_OVERFLOW_BLOCK pointing at a real offending PCM block"]
    fn flac_frames_never_exceed_raw_pcm_size() {
        let path = std::env::var("CL_FLAC_OVERFLOW_BLOCK").expect("CL_FLAC_OVERFLOW_BLOCK");
        let raw = std::fs::read(path).unwrap();
        let samples: Vec<i32> = raw
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8)
            .collect();
        let dir = temp_dir("overflow");
        for level in 0u8..=8 {
            let mut puller = SlicePuller {
                samples: samples.clone(),
                channels: 2,
                bits_per_sample: 24,
                sample_rate: 48000,
                pos_frames: 0,
            };
            let out = dir.join(format!("l{level}.flac"));
            encode_stream_to_flac(&mut puller, &out, level, &AtomicBool::new(false)).unwrap();
            let size = std::fs::metadata(&out).unwrap().len() as usize;
            assert!(size < raw.len() + 4096, "level {level}: {size} bytes for {} raw", raw.len());
            assert_eq!(decode_audio_with_symphonia(&out, "flac", 24), samples, "level {level}");
        }
    }

    #[test]
    fn all_flac_compression_levels_verify() {
        for lvl in 0..=8 {
            flac_config_for_level(lvl)
                .into_verified()
                .unwrap_or_else(|(_, e)| panic!("level {lvl} failed verification: {e}"));
        }
    }

    #[test]
    fn roundtrips_16bit_and_24bit_flac_bit_exact_with_tags_and_compression_levels() {
        let dir = temp_dir("flac");
        let cancel = AtomicBool::new(false);
        let meta = sample_meta();

        for (sr, bd) in [(44100usize, 16usize), (96000usize, 24usize)] {
            let pcm = synthetic_wave(10_000, 2, bd as u32);
            let mut sizes = Vec::new();

            for lvl in [0u8, 5, 8] {
                let path = dir.join(format!("test_{sr}_{bd}_lvl{lvl}.part.flac"));
                let mut puller = SlicePuller {
                    samples: pcm.clone(),
                    channels: 2,
                    bits_per_sample: bd,
                    sample_rate: sr,
                    pos_frames: 0,
                };
                encode_stream_to_flac(&mut puller, &path, lvl, &cancel).unwrap();
                apply_tags(&path, DownloadFormat::Flac, &meta).unwrap();
                sizes.push(std::fs::metadata(&path).unwrap().len());

                let decoded = decode_audio_with_symphonia(&path, "flac", bd as u32);
                assert_eq!(decoded, pcm, "FLAC bit-exact mismatch at {sr}/{bd} lvl {lvl}");

                let tagged = lofty::read_from_path(&path).unwrap();
                let tag = tagged.tag(TagType::VorbisComments).unwrap();
                assert_eq!(tag.get_string(&ItemKey::TrackTitle), Some("Test Track"));
                assert_eq!(tag.get_string(&ItemKey::TrackArtist), Some("Test Artist"));
                assert_eq!(tag.get_string(&ItemKey::AlbumArtist), Some("Test Album Artist"));
                assert_eq!(tag.get_string(&ItemKey::Lyrics), Some("[00:01.00]Hello lossless\n"));
                let scanned = crate::download_index::scan_untracked(path.parent().unwrap(), &Default::default());
                let found = scanned.iter().find(|f| f.entry.path == path.to_string_lossy()).unwrap();
                assert_eq!(found.apple_id.as_deref(), Some("1440857781"));
                assert_eq!(found.entry.isrc.as_deref(), Some("USRC00000001"));
                assert_eq!(tag.pictures().len(), 1);
            }

            assert!(
                sizes[2] <= sizes[0],
                "expected level 8 ({}) <= level 0 ({}) for {sr}/{bd}",
                sizes[2],
                sizes[0]
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_flac_is_bit_exact_tagged_and_handles_hi_res_rates() {
        if find_ffmpeg().is_none() {
            eprintln!("skipping: ffmpeg not on PATH");
            return;
        }
        let dir = temp_dir("ffmpeg");
        let cancel = AtomicBool::new(false);
        let meta = sample_meta();

        // (rate, bits, use_ffmpeg): 192 kHz goes to FFmpeg even when not requested.
        for (sr, bd, use_ffmpeg) in [(44100usize, 16usize, true), (48000, 24, true), (192000, 24, false)] {
            let pcm = synthetic_wave(10_000, 2, bd as u32);
            let path = dir.join(format!("ff_{sr}_{bd}.part.flac"));
            let mut puller = SlicePuller {
                samples: pcm.clone(),
                channels: 2,
                bits_per_sample: bd,
                sample_rate: sr,
                pos_frames: 0,
            };
            let frames = encode_flac(&mut puller, &path, FlacOptions { level: 5, use_ffmpeg }, &cancel).unwrap();
            assert_eq!(frames, 10_000);
            apply_tags(&path, DownloadFormat::Flac, &meta).unwrap();

            assert_eq!(decode_audio_with_symphonia(&path, "flac", bd as u32), pcm, "{sr}/{bd}");
            let tagged = lofty::read_from_path(&path).unwrap();
            assert_eq!(tagged.properties().sample_rate(), Some(sr as u32));
            assert_eq!(tagged.properties().bit_depth(), Some(bd as u8));
            let tag = tagged.tag(TagType::VorbisComments).unwrap();
            assert_eq!(tag.get_string(&ItemKey::TrackTitle), Some("Test Track"));
            assert_eq!(tag.pictures().len(), 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_16bit_and_24bit_wav_bit_exact_with_tags() {
        let dir = temp_dir("wav");
        let cancel = AtomicBool::new(false);
        let meta = sample_meta();

        for (sr, bd) in [(44100usize, 16usize), (96000usize, 24usize)] {
            let pcm = synthetic_wave(8_192, 2, bd as u32);
            let path = dir.join(format!("test_{sr}_{bd}.part.wav"));
            let mut puller = SlicePuller {
                samples: pcm.clone(),
                channels: 2,
                bits_per_sample: bd,
                sample_rate: sr,
                pos_frames: 0,
            };
            encode_stream_to_wav(&mut puller, &path, &cancel).unwrap();
            apply_tags(&path, DownloadFormat::Wav, &meta).unwrap();

            let decoded = decode_audio_with_symphonia(&path, "wav", bd as u32);
            assert_eq!(decoded, pcm, "WAV bit-exact mismatch at {sr}/{bd}");

            let tagged = lofty::read_from_path(&path).unwrap();
            let id3 = tagged.tag(TagType::Id3v2).unwrap();
            assert_eq!(id3.get_string(&ItemKey::TrackTitle), Some("Test Track"));
            assert_eq!(id3.get_string(&ItemKey::Lyrics), Some("[00:01.00]Hello lossless\n"));
            assert_eq!(id3.pictures().len(), 1);

            let riff = tagged.tag(TagType::RiffInfo).unwrap();
            assert_eq!(riff.get_string(&ItemKey::TrackTitle), Some("Test Track"));
            assert_eq!(riff.get_string(&ItemKey::TrackArtist), Some("Test Artist"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires local ffmpeg, flac, and ffprobe binaries"]
    fn ffmpeg_fragmented_alac_end_to_end_bit_exact_flac_and_wav() {
        use std::process::Command;

        let dir = temp_dir("ffmpeg-e2e");
        let cancel = AtomicBool::new(false);
        let meta = sample_meta();

        for (sr, bd, codec_pcm) in [
            (44100u32, 16u32, "pcm_s16le"),
            (96000u32, 24u32, "pcm_s24le"),
        ] {
            let ref_wav = dir.join(format!("ref_{sr}_{bd}.wav"));
            let ref_pcm = dir.join(format!("ref_{sr}_{bd}.pcm"));
            let frag_m4a = dir.join(format!("frag_{sr}_{bd}.m4a"));

            // Generate 1 second stereo harmonic tone WAV -> fragmented ALAC fMP4
            let gen = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("aevalsrc=0.5*sin(2*PI*440*t)|0.5*sin(2*PI*660*t):s={sr}:d=1"),
                    "-c:a",
                    codec_pcm,
                    ref_wav.to_str().unwrap(),
                ])
                .output()
                .expect("ffmpeg present");
            assert!(gen.status.success(), "ffmpeg ref wav failed: {}", String::from_utf8_lossy(&gen.stderr));

            let enc_m4a = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-i",
                    ref_wav.to_str().unwrap(),
                    "-c:a",
                    "alac",
                    "-f",
                    "mp4",
                    "-movflags",
                    "frag_keyframe+empty_moov",
                    frag_m4a.to_str().unwrap(),
                ])
                .output()
                .expect("ffmpeg present");
            assert!(enc_m4a.status.success(), "ffmpeg frag m4a failed: {}", String::from_utf8_lossy(&enc_m4a.stderr));

            let ref_raw = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-i",
                    ref_wav.to_str().unwrap(),
                    "-f",
                    if bd == 16 { "s16le" } else { "s24le" },
                    "-c:a",
                    codec_pcm,
                    ref_pcm.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(ref_raw.status.success());
            let expected_pcm = std::fs::read(&ref_pcm).unwrap();

            for lvl in [0u8, 5, 8] {
                let out_flac = dir.join(format!("out_{sr}_{bd}_lvl{lvl}.flac"));
                let res = transcode_m4a_to_output(
                    &frag_m4a,
                    &out_flac,
                    DownloadFormat::Flac,
                    FlacOptions { level: lvl, use_ffmpeg: false },
                    &meta,
                    &cancel,
                )
                .unwrap();
                assert_eq!(res.sample_rate, sr);
                assert_eq!(res.bit_depth, bd);
                assert_eq!(res.channels, 2);

                let flac_check = Command::new("flac")
                    .args(["-t", "--warnings-as-errors"])
                    .arg(&out_flac)
                    .output()
                    .expect("flac cli present");
                assert!(
                    flac_check.status.success(),
                    "flac -t failed/warned on {sr}/{bd} lvl {lvl}: {}",
                    String::from_utf8_lossy(&flac_check.stderr)
                );

                let probe = Command::new("ffprobe")
                    .args(["-v", "error", "-show_entries", "format_tags=title,artist,album,lyrics", "-of", "default=nw=1"])
                    .arg(&out_flac)
                    .output()
                    .expect("ffprobe present");
                assert!(probe.status.success());
                let probe_txt = String::from_utf8_lossy(&probe.stdout);
                assert!(probe_txt.contains("TAG:TITLE=Test Track") || probe_txt.contains("TAG:title=Test Track"), "{probe_txt}");

                let dec_pcm_path = dir.join(format!("dec_flac_{sr}_{bd}_lvl{lvl}.pcm"));
                let dec = Command::new("ffmpeg")
                    .args([
                        "-y",
                        "-i",
                        out_flac.to_str().unwrap(),
                        "-f",
                        if bd == 16 { "s16le" } else { "s24le" },
                        "-c:a",
                        codec_pcm,
                        dec_pcm_path.to_str().unwrap(),
                    ])
                    .output()
                    .unwrap();
                assert!(dec.status.success());
                assert_eq!(
                    std::fs::read(&dec_pcm_path).unwrap(),
                    expected_pcm,
                    "FLAC bit-exact PCM mismatch at {sr}/{bd} lvl {lvl}"
                );
            }

            let out_wav = dir.join(format!("out_{sr}_{bd}.wav"));
            let res = transcode_m4a_to_output(
                &frag_m4a,
                &out_wav,
                DownloadFormat::Wav,
                FlacOptions { level: 5, use_ffmpeg: false },
                &meta,
                &cancel,
            )
            .unwrap();
            assert_eq!(res.sample_rate, sr);
            assert_eq!(res.bit_depth, bd);

            let dec_wav_pcm = dir.join(format!("dec_wav_{sr}_{bd}.pcm"));
            let dec = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-i",
                    out_wav.to_str().unwrap(),
                    "-f",
                    if bd == 16 { "s16le" } else { "s24le" },
                    "-c:a",
                    codec_pcm,
                    dec_wav_pcm.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(dec.status.success());
            assert_eq!(
                std::fs::read(&dec_wav_pcm).unwrap(),
                expected_pcm,
                "WAV bit-exact PCM mismatch at {sr}/{bd}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
