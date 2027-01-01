//! Per-player audio output tap and output delay.
//!
//! The tap records the mono downmix actually handed to the output device
//! between a `begin_capture` and `take_capture` call, resampled to
//! [`CAPTURE_RATE`] for the sync-group correlator, and holds an output delay
//! that a group sync uses to line streams up without touching their
//! decoders: silence for a large one, and slower playback for a small one. The
//! callback feeds it a buffer at a time under a short mutex
//! hold; `begin_capture` reserves the samples, so the real-time callback
//! never allocates.

use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// Rate of captured samples in hertz.
pub const CAPTURE_RATE: u32 = 8_000;

/// The longest delay made by playing slower. A longer one is silence.
const GLIDE_WITHIN: Duration = Duration::from_millis(150);

/// How much slower a stream plays while it is delayed without silence. The
/// stretcher only resamples at this speed.
const GLIDE: f32 = 0.03;

#[derive(Default)]
struct Capture {
    generation: u64,
    /// Samples to collect.
    target: usize,
    /// What the first sample's moment of playback should be. `None` once the
    /// capture has started.
    from: Option<Instant>,
    /// Whether the output ran dry or was delayed since: what follows is then
    /// later than its place in `samples` says.
    broken: bool,
    samples: Vec<f32>,
    /// Device frames averaged into the next sample.
    sum: f32,
    count: u32,
    /// Progress towards the next sample, in 1 / device rate of one.
    phase: u32,
}

impl Capture {
    /// See [`AudioTap::record`]. Returns whether the capture is over.
    fn record(
        &mut self,
        data: &[f32],
        channels: usize,
        plays_at: Instant,
        whole: bool,
        device_rate: u32,
    ) -> bool {
        let mut frames = data.chunks_exact(channels);
        if let Some(from) = self.from {
            let early = from.saturating_duration_since(plays_at).as_secs_f64();
            let skip = (early * f64::from(device_rate)).round() as usize;
            if skip >= frames.len() && skip > 0 {
                return false;
            }
            self.from = None;
            // What played between `from` and this buffer was not seen.
            let late = plays_at.saturating_duration_since(from).as_secs_f64();
            let missed = (late * f64::from(CAPTURE_RATE)).round() as usize;
            self.samples.resize(missed.min(self.target), 0.0);
            if skip > 0 {
                frames.nth(skip - 1);
            }
        }
        for frame in frames {
            if self.samples.len() >= self.target {
                break;
            }
            self.sum += frame.iter().sum::<f32>() / channels as f32;
            self.count += 1;
            self.phase += CAPTURE_RATE;
            if self.phase >= device_rate {
                self.phase -= device_rate;
                self.samples.push(self.sum / self.count as f32);
                self.sum = 0.0;
                self.count = 0;
            }
        }
        let full = self.samples.len() >= self.target;
        self.broken = !whole && !full;
        full || self.broken
    }
}

/// Shared between one player's UI handle and its output callback.
pub struct AudioTap {
    capture: Mutex<Capture>,
    capturing: AtomicBool,
    /// Frames of silence still to play.
    delay: AtomicUsize,
    /// Microseconds still to fall back by playing slower.
    glide: AtomicU64,
    device_rate: u32,
}

impl AudioTap {
    #[must_use]
    pub fn new(device_rate: u32) -> Self {
        Self {
            capture: Mutex::default(),
            capturing: AtomicBool::new(false),
            delay: AtomicUsize::new(0),
            glide: AtomicU64::new(0),
            device_rate: device_rate.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Capture> {
        self.capture.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a capture of `target` samples for one sync pass. Its first
    /// sample is what plays at `from`, which the pass shares between its
    /// members: their output callbacks run at different moments.
    pub fn begin_capture(&self, generation: u64, target: usize, from: Instant) {
        let mut capture = self.lock();
        *capture = Capture {
            generation,
            target,
            from: Some(from),
            samples: Vec::with_capacity(target),
            ..Capture::default()
        };
        drop(capture);
        self.capturing.store(true, Ordering::Relaxed);
    }

    /// Takes the capture for `generation`: the samples collected, possibly
    /// none. `None` when another pass replaced it or the output was
    /// interrupted.
    #[must_use]
    pub fn take_capture(&self, generation: u64) -> Option<Vec<f32>> {
        let mut capture = self.lock();
        if capture.generation != generation {
            return None;
        }
        self.capturing.store(false, Ordering::Relaxed);
        let samples = std::mem::take(&mut capture.samples);
        (!capture.broken).then_some(samples)
    }

    /// Records one output buffer of interleaved samples, its first frame heard
    /// at `plays_at`. `whole` is false when silence fills part of the buffer.
    pub(crate) fn record(&self, data: &[f32], channels: usize, plays_at: Instant, whole: bool) {
        if !self.capturing.load(Ordering::Relaxed) {
            return;
        }
        if self
            .lock()
            .record(data, channels, plays_at, whole, self.device_rate)
        {
            self.capturing.store(false, Ordering::Relaxed);
        }
    }

    /// Plays the rest of the stream `delay` later. Used by group sync to delay
    /// an early stream onto the group's latest one.
    pub fn delay_by(&self, delay: Duration) {
        if delay <= GLIDE_WITHIN {
            let micros = u64::try_from(delay.as_micros()).unwrap_or(0);
            self.glide.store(micros, Ordering::Relaxed);
            return;
        }
        let frames = delay.as_secs_f64() * f64::from(self.device_rate);
        self.delay.store(frames.round() as usize, Ordering::Relaxed);
    }

    pub fn clear_delay(&self) {
        self.delay.store(0, Ordering::Relaxed);
        self.glide.store(0, Ordering::Relaxed);
    }

    /// Whether the last delay is over.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.delay.load(Ordering::Relaxed) == 0 && self.glide.load(Ordering::Relaxed) == 0
    }

    /// What the speed is multiplied by until [`AudioTap::glided`] ends the delay.
    pub(crate) fn glide(&self) -> f32 {
        if self.glide.load(Ordering::Relaxed) == 0 {
            1.0
        } else {
            1.0 - GLIDE
        }
    }

    /// Counts `seconds` of output that played at the speed of
    /// [`AudioTap::glide`].
    pub(crate) fn glided(&self, seconds: f64) {
        let micros = (seconds * f64::from(GLIDE) * 1e6).round() as u64;
        self.glide
            .update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.saturating_sub(micros)
            });
    }

    /// Takes up to `frames` of the silence still to play.
    pub(crate) fn take_delay(&self, frames: usize) -> usize {
        self.delay
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                Some(left.saturating_sub(frames))
            })
            .map_or(0, |left| left.min(frames))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays `source` (44.1 kHz stereo) in 10 ms callbacks, the first heard
    /// `offset` after `from`.
    fn play(tap: &AudioTap, from: Instant, offset: Duration, source: impl Fn(f64) -> f32) {
        let frames = 441;
        for callback in 0..60u32 {
            let at = offset + Duration::from_millis(10) * callback;
            let data: Vec<f32> = (0..frames)
                .flat_map(|frame| [source(at.as_secs_f64() + f64::from(frame) / 44_100.0); 2])
                .collect();
            tap.record(&data, 2, from + at, true);
        }
    }

    #[test]
    fn captures_line_up_whatever_the_callback_phase() {
        let from = Instant::now();
        // A ramp: a sample's value is its moment, in seconds after `from`.
        let source = |seconds: f64| seconds as f32;
        for offset in [0, 3, 7] {
            let tap = AudioTap::new(44_100);
            tap.begin_capture(1, 4_000, from);
            play(&tap, from, Duration::from_millis(offset), source);
            let samples = tap.take_capture(1).expect("uninterrupted");
            assert_eq!(samples.len(), 4_000);
            for at in [100, 2_000, 3_999] {
                let expected = at as f32 / CAPTURE_RATE as f32;
                let got = samples[at];
                assert!((got - expected).abs() < 0.000_3, "{at}: {got} {expected}");
            }
        }
    }

    #[test]
    fn a_capture_starts_inside_a_buffer() {
        let tap = AudioTap::new(8_000);
        let now = Instant::now();
        tap.begin_capture(1, 4, now + Duration::from_millis(1));
        let data: Vec<f32> = (0..16i16).map(f32::from).collect();
        tap.record(&data, 1, now, true);
        assert_eq!(tap.take_capture(1), Some(vec![8.0, 9.0, 10.0, 11.0]));
    }

    #[test]
    fn an_interrupted_capture_is_void() {
        let tap = AudioTap::new(8_000);
        let now = Instant::now();
        tap.begin_capture(1, 8, now);
        tap.record(&[0.5; 4], 1, now, false);
        tap.record(&[0.5; 8], 1, now, true);
        assert_eq!(tap.take_capture(1), None);
        // Running dry after the last sample does not matter.
        tap.begin_capture(2, 4, now);
        tap.record(&[0.5; 4], 1, now, false);
        assert_eq!(tap.take_capture(1), None, "another pass's");
        assert_eq!(tap.take_capture(2), Some(vec![0.5; 4]));
    }

    #[test]
    fn a_delay_ends_inside_a_buffer() {
        let tap = AudioTap::new(8_000);
        tap.delay_by(Duration::from_millis(253));
        assert!(!tap.is_settled());
        assert_eq!([(); 3].map(|()| tap.take_delay(2_000)), [2_000, 24, 0]);
        assert!(tap.is_settled());
    }

    #[test]
    fn a_small_delay_is_played_slower_and_not_as_silence() {
        let (tap, chunk) = (AudioTap::new(48_000), 0.006);
        tap.delay_by(Duration::from_millis(30));
        assert_eq!(tap.take_delay(1_000), 0);
        let (mut played, mut source) = (0.0, 0.0);
        while !tap.is_settled() {
            source = f64::from(tap.glide()).mul_add(chunk, source);
            tap.glided(chunk);
            played += chunk;
        }
        assert!((played - source - 0.03f64).abs() < 0.001);
        assert!((tap.glide() - 1.0).abs() < f32::EPSILON);
    }
}
