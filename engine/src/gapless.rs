//! Joins tracks into one uninterrupted run of PCM.
//!
//! The output (libVLC or a native sink) plays a [`PcmQueue`] as a single endless track. When one
//! track's last sample has been read, the next track's first sample follows it directly, so the
//! output never stops, drains or reopens. Positions on the queue are frames since its first
//! track started; [`PcmQueue::at`] says which track a position belongs to.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::cache::ProgressiveStream;
use crate::pcm::{Media, PcmFormat, PcmSource};
use crate::playback::TrackInfo;

/// A track that is ready to play: its header has been read, so its format is certain.
pub struct QueuedTrack {
    pub track_id: String,
    pub media: Media,
    pub format: PcmFormat,
    pub info: Mutex<TrackInfo>,
    /// The source that was opened to read the header, for the first play from the start. Holding
    /// it also keeps the file readable if the cache evicts it meanwhile.
    opened: Mutex<Option<Box<dyn PcmSource>>>,
}

impl QueuedTrack {
    /// Blocks until the track's header is available.
    pub fn open(track_id: String, media: Media, info: TrackInfo) -> anyhow::Result<Self> {
        let source = media.open()?;
        Ok(Self { track_id, media, format: source.format(), info: Mutex::new(info), opened: Mutex::new(Some(source)) })
    }

    pub fn plays(&self, stream: &Arc<ProgressiveStream>) -> bool {
        matches!(&self.media, Media::Stream(s) if Arc::ptr_eq(s, stream))
    }

    fn source(&self) -> anyhow::Result<Box<dyn PcmSource>> {
        match self.opened.lock().unwrap().take() {
            Some(source) => Ok(source),
            None => self.media.open(),
        }
    }
}

/// Where a track sits on the queue.
#[derive(Clone)]
pub struct Segment {
    pub track: Arc<QueuedTrack>,
    pub start: u64,
    /// Exact length, known once the track has been read to its end.
    pub frames: Option<u64>,
}

struct State {
    /// Consecutive tracks: each starts where the one before it ends.
    segments: Vec<Segment>,
    /// Joined when the last segment ends.
    next: Option<Arc<QueuedTrack>>,
}

pub struct PcmQueue {
    format: PcmFormat,
    state: Mutex<State>,
    aborted: AtomicBool,
}

impl PcmQueue {
    /// `bits` is the sample width handed to the output, at least that of the first track.
    pub fn new(first: Arc<QueuedTrack>, bits: u32) -> Arc<Self> {
        Arc::new(Self {
            format: PcmFormat { bits, ..first.format },
            state: Mutex::new(State { segments: vec![Segment { track: first, start: 0, frames: None }], next: None }),
            aborted: AtomicBool::new(false),
        })
    }

    pub fn format(&self) -> PcmFormat {
        self.format
    }

    /// Whether `track` can follow without reopening the output or resampling.
    fn fits(&self, track: &QueuedTrack) -> bool {
        let f = track.format;
        f.sample_rate == self.format.sample_rate && f.channels == self.format.channels && f.bits <= self.format.bits
    }

    /// Sets the track that follows the last one; ignored if it needs a different output format.
    pub fn set_next(&self, next: Option<Arc<QueuedTrack>>) {
        self.state.lock().unwrap().next = next.filter(|t| self.fits(t));
    }

    /// The segment that `frame` falls in.
    pub fn at(&self, frame: u64) -> Segment {
        let st = self.state.lock().unwrap();
        st.segments.iter().rev().find(|s| s.start <= frame).unwrap_or(&st.segments[0]).clone()
    }

    /// Whether a track after the one starting at `start` has already been handed to the output.
    pub fn joined_after(&self, start: u64) -> bool {
        self.state.lock().unwrap().segments.last().is_some_and(|s| s.start > start)
    }

    /// Forgets tracks before the one starting at `start`; seeks no longer reach them.
    pub fn forget_before(&self, start: u64) {
        self.state.lock().unwrap().segments.retain(|s| s.start >= start);
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        let st = self.state.lock().unwrap();
        for track in st.segments.iter().map(|s| &s.track).chain(&st.next) {
            track.media.abort();
        }
    }

    pub fn aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Records that the segment starting at `start` ended at `end`, and returns the one after it.
    fn finish(&self, start: u64, end: u64) -> Option<Segment> {
        let mut st = self.state.lock().unwrap();
        let i = st.segments.iter().position(|s| s.start == start)?;
        st.segments[i].frames.get_or_insert(end - start);
        if i + 1 == st.segments.len() {
            let track = st.next.take()?;
            st.segments.push(Segment { track, start: end, frames: None });
        }
        Some(st.segments[i + 1].clone())
    }

    pub fn reader(self: &Arc<Self>) -> QueueReader {
        QueueReader { queue: Arc::clone(self), pos: 0, open: None }
    }
}

struct OpenSegment {
    start: u64,
    source: Box<dyn PcmSource>,
}

/// Reads the queue's PCM, right-aligned at the queue's bit depth.
pub struct QueueReader {
    queue: Arc<PcmQueue>,
    pos: u64,
    open: Option<OpenSegment>,
}

impl QueueReader {
    /// Appends up to `max_frames` frames; 0 once the last track ends with nothing queued.
    pub fn read(&mut self, max_frames: usize, out: &mut Vec<i32>) -> anyhow::Result<usize> {
        loop {
            if self.queue.aborted() {
                return Ok(0);
            }
            let Some(open) = self.open.as_mut() else {
                self.seek(self.pos, &|| false)?;
                continue;
            };
            let from = out.len();
            let n = match open.source.read(max_frames, out) {
                Err(_) if self.queue.aborted() => 0,
                read => read?,
            };
            if n > 0 {
                let shift = self.queue.format.bits - open.source.format().bits;
                if shift > 0 {
                    out[from..].iter_mut().for_each(|s| *s <<= shift);
                }
                self.pos += n as u64;
                return Ok(n);
            }
            if self.queue.aborted() {
                return Ok(0); // an aborted download reads as the end of the track
            }
            let Some(next) = self.queue.finish(open.start, self.pos) else { return Ok(0) };
            self.open = Some(OpenSegment { start: next.start, source: next.track.source()? });
        }
    }

    /// Moves to `frame`. Stops early once `cancelled` returns true; the caller then seeks again.
    pub fn seek(&mut self, frame: u64, cancelled: &dyn Fn() -> bool) -> anyhow::Result<()> {
        let segment = self.queue.at(frame);
        let mut source = segment.track.source()?;
        let into = frame.saturating_sub(segment.start);
        let reached = if into > 0 { source.skip(into, &|| cancelled() || self.queue.aborted())? } else { 0 };
        self.pos = segment.start + reached;
        self.open = Some(OpenSegment { start: segment.start, source });
        Ok(())
    }
}

/// The queue as a byte stream of interleaved 32-bit little-endian samples, for libVLC.
pub struct QueueBytes {
    reader: QueueReader,
    samples: Vec<i32>,
    buf: Vec<u8>,
    buf_pos: usize,
}

impl QueueBytes {
    /// The bit depth a queue read through this must have.
    pub const BITS: u32 = 32;

    pub fn new(queue: &Arc<PcmQueue>) -> Self {
        debug_assert_eq!(queue.format().bits, Self::BITS);
        Self { reader: queue.reader(), samples: Vec::new(), buf: Vec::new(), buf_pos: 0 }
    }

    pub fn queue(&self) -> &PcmQueue {
        &self.reader.queue
    }

    pub fn read(&mut self, out: &mut [u8]) -> anyhow::Result<usize> {
        if self.buf_pos == self.buf.len() {
            self.samples.clear();
            self.reader.read(4096, &mut self.samples)?;
            self.buf.clear();
            self.buf.extend(self.samples.iter().flat_map(|s| s.to_le_bytes()));
            self.buf_pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.buf_pos);
        out[..n].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
        self.buf_pos += n;
        Ok(n)
    }

    pub fn seek(&mut self, offset: u64) -> anyhow::Result<()> {
        let frame_bytes = self.queue().format().channels as u64 * 4;
        self.buf.clear();
        self.buf_pos = 0;
        self.reader.seek(offset / frame_bytes, &|| false)?;
        // libVLC may ask for an offset inside a frame.
        let mut partial = vec![0u8; (offset % frame_bytes) as usize];
        if !partial.is_empty() {
            self.read(&mut partial)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("cider-lossless-gapless-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A stereo WAV counting up from `first`, one step per sample.
    fn track(dir: &Path, first: i32, frames: i32, rate: u32, bits: u32) -> Arc<QueuedTrack> {
        let path = dir.join(format!("{first}-{rate}-{bits}.wav"));
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: bits as u16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        (first..first + frames * 2).for_each(|s| w.write_sample(s).unwrap());
        w.finalize().unwrap();
        let media = Media::File { path, bit_depth: bits };
        Arc::new(QueuedTrack::open(first.to_string(), media, TrackInfo::default()).unwrap())
    }

    fn read_all(r: &mut QueueReader) -> Vec<i32> {
        let mut out = Vec::new();
        while r.read(1000, &mut out).unwrap() > 0 {}
        out
    }

    #[test]
    fn next_track_follows_without_a_missing_or_extra_sample() {
        let dir = TempDir::new();
        let queue = PcmQueue::new(track(&dir.0, 0, 5001, 44100, 16), 16);
        queue.set_next(Some(track(&dir.0, 10002, 3333, 44100, 16)));
        let out = read_all(&mut queue.reader());
        assert_eq!(out, (0..10002 + 6666).collect::<Vec<i32>>());
        assert_eq!(queue.at(5000).track.track_id, "0");
        assert_eq!(queue.at(5001).track.track_id, "10002");
        assert_eq!((queue.at(5001).start, queue.at(5001).frames), (5001, Some(3333)));
    }

    #[test]
    fn seeks_back_across_a_join_and_plays_through_it_again() {
        let dir = TempDir::new();
        let queue = PcmQueue::new(track(&dir.0, 0, 5001, 44100, 16), 16);
        queue.set_next(Some(track(&dir.0, 10002, 3333, 44100, 16)));
        let mut reader = queue.reader();
        read_all(&mut reader);
        reader.seek(4321, &|| false).unwrap();
        assert_eq!(read_all(&mut reader), (8642..16668).collect::<Vec<i32>>());
        queue.forget_before(5001);
        reader.seek(5101, &|| false).unwrap();
        assert_eq!(read_all(&mut reader), (10202..16668).collect::<Vec<i32>>());
    }

    #[test]
    fn narrower_track_joins_scaled_and_other_rates_do_not() {
        let dir = TempDir::new();
        let queue = PcmQueue::new(track(&dir.0, 0, 100, 48000, 24), 24);
        queue.set_next(Some(track(&dir.0, 200, 100, 44100, 24)));
        let mut reader = queue.reader();
        assert_eq!(read_all(&mut reader).len(), 200, "a 44.1 kHz track can't join a 48 kHz output");
        assert!(!queue.joined_after(0));

        queue.set_next(Some(track(&dir.0, 200, 100, 48000, 16)));
        assert_eq!(read_all(&mut reader), (200..400).map(|s| s << 8).collect::<Vec<i32>>());
        assert!(queue.joined_after(0));
    }

    #[test]
    fn byte_stream_is_left_aligned_and_seekable() {
        let dir = TempDir::new();
        let queue = PcmQueue::new(track(&dir.0, 0, 2000, 44100, 16), QueueBytes::BITS);
        let mut bytes = QueueBytes::new(&queue);
        bytes.seek(1500 * 8 + 4).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(bytes.read(&mut buf).unwrap(), 4);
        assert_eq!(i32::from_le_bytes(buf), 3001 << 16);
    }
}
