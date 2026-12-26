//! Decoded PCM of one track: the decrypted ALAC stream, or a downloaded FLAC/WAV.

use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::Context;
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::probe::Hint;

use crate::cache::{ProgressiveStream, StreamReader};
use crate::transcode::{extract_right_aligned_samples, AlacPcmDecoder};

/// Interleaved integer PCM, `bits` significant bits per sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u32,
    pub bits: u32,
}

pub enum Media {
    /// Decrypted fragmented ALAC MP4, possibly still downloading.
    Stream(Arc<ProgressiveStream>),
    /// A downloaded FLAC or WAV.
    File { path: PathBuf, bit_depth: u32 },
}

impl Media {
    /// Opens a fresh decoder at the start of the track.
    pub fn open(&self) -> anyhow::Result<Box<dyn PcmSource>> {
        match self {
            Self::Stream(stream) => {
                let reader = stream.open_reader()?;
                Ok(Box::new(AlacSource(AlacPcmDecoder::open(reader)?)))
            }
            Self::File { path, bit_depth } => Ok(Box::new(FileSource::open(path, *bit_depth)?)),
        }
    }

    /// Ends blocked reads of a track that is still downloading, and its download.
    pub fn abort(&self) {
        if let Self::Stream(stream) = self {
            stream.abort();
        }
    }
}

/// Interleaved samples, right-aligned at the track's bit depth.
pub trait PcmSource: Send {
    fn format(&self) -> PcmFormat;

    /// Appends up to `max_frames` frames to `out`; 0 at the end of the track.
    fn read(&mut self, max_frames: usize, out: &mut Vec<i32>) -> anyhow::Result<usize>;

    /// Moves a freshly opened source `frames` frames in and returns how far it got: less than
    /// asked at the end of the track, or once `cancelled` returns true.
    fn skip(&mut self, frames: u64, cancelled: &dyn Fn() -> bool) -> anyhow::Result<u64>;
}

/// Decodes and drops `frames` frames.
fn read_past(src: &mut dyn PcmSource, frames: u64, cancelled: &dyn Fn() -> bool) -> anyhow::Result<u64> {
    let mut scratch = Vec::new();
    let mut done = 0;
    while done < frames && !cancelled() {
        scratch.clear();
        let n = src.read((frames - done).min(16384) as usize, &mut scratch)?;
        if n == 0 {
            break;
        }
        done += n as u64;
    }
    Ok(done)
}

struct AlacSource(AlacPcmDecoder<StreamReader>);

impl PcmSource for AlacSource {
    fn format(&self) -> PcmFormat {
        PcmFormat { sample_rate: self.0.sample_rate(), channels: self.0.channels(), bits: self.0.bit_depth() }
    }

    fn skip(&mut self, frames: u64, cancelled: &dyn Fn() -> bool) -> anyhow::Result<u64> {
        let skipped = self.0.skip_packets(frames, cancelled)?;
        Ok(skipped + read_past(self, frames - skipped, cancelled)?)
    }

    fn read(&mut self, max_frames: usize, out: &mut Vec<i32>) -> anyhow::Result<usize> {
        // An aborted stream reads as end of file, so there is nothing else to cancel.
        static NEVER: AtomicBool = AtomicBool::new(false);
        self.0.read_frames(max_frames, out, &NEVER)
    }
}

struct FileSource {
    path: PathBuf,
    sample_rate: u32,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    channels: usize,
    bit_depth: u32,
    pending: Vec<i32>,
    pending_pos: usize,
}

impl FileSource {
    fn open(path: &PathBuf, bit_depth: u32) -> anyhow::Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe().format(&hint, mss, &Default::default(), &Default::default())?;
        let format = probed.format;
        let track = format.default_track().context("no audio track")?;
        let decoder = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
        let channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(2);
        let sample_rate = track.codec_params.sample_rate.context("no sample rate")?;
        Ok(Self {
            path: path.clone(),
            sample_rate,
            track_id: track.id,
            format,
            decoder,
            channels,
            bit_depth,
            pending: Vec::new(),
            pending_pos: 0,
        })
    }
}

impl PcmSource for FileSource {
    fn format(&self) -> PcmFormat {
        PcmFormat { sample_rate: self.sample_rate, channels: self.channels as u32, bits: self.bit_depth }
    }

    fn skip(&mut self, frames: u64, cancelled: &dyn Fn() -> bool) -> anyhow::Result<u64> {
        // Seeking lands on the packet at or before `frames`. It fails past the end of the file.
        let to = SeekTo::TimeStamp { ts: frames, track_id: self.track_id };
        let landed = match self.format.seek(SeekMode::Accurate, to) {
            Ok(s) if s.actual_ts <= frames => s.actual_ts,
            _ => {
                *self = Self::open(&self.path, self.bit_depth)?;
                0
            }
        };
        self.decoder.reset();
        Ok(landed + read_past(self, frames - landed, cancelled)?)
    }

    fn read(&mut self, max_frames: usize, out: &mut Vec<i32>) -> anyhow::Result<usize> {
        let want = max_frames * self.channels;
        let mut got = 0;
        while got < want {
            if self.pending_pos < self.pending.len() {
                let take = (self.pending.len() - self.pending_pos).min(want - got);
                out.extend_from_slice(&self.pending[self.pending_pos..self.pending_pos + take]);
                self.pending_pos += take;
                got += take;
                continue;
            }
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(symphonia::core::errors::Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break
                }
                Err(e) => return Err(e.into()),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            self.pending.clear();
            self.pending_pos = 0;
            extract_right_aligned_samples(self.decoder.decode(&packet)?, self.bit_depth, &mut self.pending)?;
        }
        Ok(got / self.channels)
    }
}
