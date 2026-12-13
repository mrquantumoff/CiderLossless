//! A smooth playback clock on top of libVLC, whose `get_time` only advances in steps of
//! a few hundred milliseconds. Cider re-aligns its (muted) clock to this one so lyrics and
//! the scrubber follow the audio that is actually heard.

use std::time::Instant;

/// Re-anchor outright when VLC's time and the clock disagree by more than this (seeks, stalls).
const HARD_RESET_MS: f64 = 400.0;
/// Fraction of a small disagreement corrected per VLC update, so the clock never steps back audibly.
const SLEW: f64 = 0.15;

#[derive(Debug)]
pub struct SmoothClock {
    anchor_ms: f64,
    anchor_at: Instant,
    running: bool,
    last_raw: i64,
}

impl SmoothClock {
    pub fn new() -> Self {
        Self { anchor_ms: 0.0, anchor_at: Instant::now(), running: false, last_raw: -1 }
    }

    pub fn now_ms(&self, at: Instant) -> f64 {
        if self.running {
            self.anchor_ms + at.duration_since(self.anchor_at).as_secs_f64() * 1000.0
        } else {
            self.anchor_ms
        }
    }

    /// Feeds one poll of VLC's raw time. `playing` is false while paused, buffering or stopped.
    pub fn observe(&mut self, raw_ms: i64, playing: bool, at: Instant) {
        let changed = raw_ms != self.last_raw;
        self.last_raw = raw_ms;

        if !playing {
            if self.running {
                self.anchor_ms = self.now_ms(at);
                self.anchor_at = at;
                self.running = false;
            }
            if changed {
                self.reset(raw_ms, at, false);
            }
            return;
        }
        if !self.running {
            self.reset(raw_ms, at, true);
            return;
        }
        // VLC's value is freshest right when it changes; only then compare against it.
        if !changed {
            return;
        }
        let predicted = self.now_ms(at);
        let error = raw_ms as f64 - predicted;
        if error.abs() > HARD_RESET_MS {
            self.reset(raw_ms, at, true);
        } else {
            self.anchor_ms = predicted + error * SLEW;
            self.anchor_at = at;
        }
    }

    fn reset(&mut self, raw_ms: i64, at: Instant, running: bool) {
        self.anchor_ms = raw_ms as f64;
        self.anchor_at = at;
        self.running = running;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn interpolates_between_coarse_vlc_updates() {
        let t0 = Instant::now();
        let mut c = SmoothClock::new();
        c.observe(10_000, true, t0);
        // VLC keeps reporting the same value for 500 ms, but the clock keeps moving.
        c.observe(10_000, true, t0 + Duration::from_millis(250));
        assert!((c.now_ms(t0 + Duration::from_millis(250)) - 10_250.0).abs() < 1.0);
        // An update that agrees within a few ms barely moves the clock.
        c.observe(10_520, true, t0 + Duration::from_millis(500));
        let at = c.now_ms(t0 + Duration::from_millis(500));
        assert!((at - 10_503.0).abs() < 1.0, "{at}");
    }

    #[test]
    fn jumps_on_seek_and_holds_while_paused() {
        let t0 = Instant::now();
        let mut c = SmoothClock::new();
        c.observe(1_000, true, t0);
        c.observe(60_000, true, t0 + Duration::from_millis(100));
        assert!((c.now_ms(t0 + Duration::from_millis(100)) - 60_000.0).abs() < 1.0);
        c.observe(60_000, false, t0 + Duration::from_millis(300));
        let paused = c.now_ms(t0 + Duration::from_millis(300));
        assert!((c.now_ms(t0 + Duration::from_secs(5)) - paused).abs() < 1e-9);
    }
}
