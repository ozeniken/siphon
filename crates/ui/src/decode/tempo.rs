//! Real-time tempo changes for the player's audio ring.
//!
//! Two ways to play faster or slower, and both are used:
//!
//! - Resampling changes the pitch with the speed and leaves no other mark. It
//!   does all of the work within [`RESAMPLE_WITHIN`] of normal speed.
//! - WSOLA keeps the pitch. The source plays on untouched while the wanted
//!   position moves away from it. Once that is [`SEARCH`] off, playback jumps to
//!   where the sound near the wanted position is most like what comes next, over
//!   a crossfade. The lengths are those of mpv's `scaletempo2`, which comes from
//!   Chromium's `audio_renderer_algorithm.cc`. The search has to span a period
//!   of the lowest voice, or the two sides of the crossfade cancel out.
//!
//! The resampling rate moves gradually ([`PITCH_SLEW`]) and WSOLA makes up the
//! difference, so that going from one to the other is not heard as a step.

/// How far from normal speed resampling does it all: 0.05 is under a semitone.
const RESAMPLE_WITHIN: f64 = 0.05;
/// The most the resampling rate changes in a second of output.
const PITCH_SLEW: f64 = 0.1;
/// Seconds in a chunk, which is also how long a crossfade takes.
const HOP: f64 = 0.006;
/// Seconds of sound compared to find where to jump.
const COMPARED: f64 = 0.012;
/// Seconds the search goes to each side of the wanted position.
const SEARCH: f64 = 0.020;
/// The search looks at every fourth place first, then at all around the best.
const COARSE_STEP: i64 = 4;
/// How much of a chunk the reported time moves towards what plays, while
/// resampling does it all.
const SETTLE: f64 = 0.02;

/// Source frames one interpolated frame is made of.
const TAPS: usize = 32;
/// Places between two source frames that the interpolation table holds.
const PHASES: usize = 256;

/// Changes the tempo of a stream of interleaved `f32` PCM at `sample_rate`.
pub struct TempoStretcher {
    channels: usize,
    sample_rate: u32,
    timescale: u32,
    /// [`HOP`], [`COMPARED`] and [`SEARCH`] in frames.
    hop: usize,
    compared: usize,
    search: i64,
    /// How much of the new place is heard at each frame of a crossfade.
    fade: Vec<f32>,
    /// [`TAPS`] weights for each of the [`PHASES`], and one phase more.
    sinc: Vec<f32>,
    /// Interleaved source samples from `head_frame` onward.
    source: Vec<f32>,
    /// Absolute source frame index of `source[0]`.
    head_frame: i64,
    /// Track ticks of absolute source frame 0, once a chunk has arrived.
    base_pts: Option<i64>,
    /// The absolute source frame that the speeds so far lead to, which is the
    /// reported time. What plays is within [`SEARCH`] of it.
    nominal: f64,
    /// The absolute source frame that goes on where the last chunk ended.
    playing: f64,
    /// Source frames per output frame.
    pitch: f64,
}

impl TempoStretcher {
    #[must_use]
    pub fn new(channels: u16, sample_rate: u32, timescale: u32) -> Self {
        let channels = usize::from(channels).max(1);
        let frames = |seconds: f64| (f64::from(sample_rate) * seconds).round() as usize;
        let hop = frames(HOP).max(16);
        let fade = (0..hop)
            .map(|i| {
                let turn = std::f64::consts::PI * (i as f64 + 0.5) / hop as f64;
                0.5f64.mul_add(-turn.cos(), 0.5) as f32
            })
            .collect();
        Self {
            channels,
            sample_rate,
            timescale,
            hop,
            compared: frames(COMPARED).max(hop),
            search: (frames(SEARCH) as i64).max(COARSE_STEP),
            fade,
            sinc: sinc_table(),
            source: Vec::with_capacity(sample_rate as usize * channels * 2),
            head_frame: 0,
            base_pts: None,
            nominal: 0.0,
            playing: 0.0,
            pitch: 1.0,
        }
    }

    /// Drops all buffered source and timing (seek, config change, mute).
    pub fn clear(&mut self) {
        self.source.clear();
        self.head_frame = 0;
        self.base_pts = None;
        self.nominal = 0.0;
        self.playing = 0.0;
    }

    const fn end_frame(&self) -> i64 {
        self.head_frame + (self.source.len() / self.channels) as i64
    }

    pub const fn timescale(&self) -> u32 {
        self.timescale
    }

    /// The seconds of source that have not been played.
    pub fn waiting(&self) -> f64 {
        (self.end_frame() as f64 - self.nominal).max(0.0) / f64::from(self.sample_rate)
    }

    /// Whether what plays is too far from where it should be.
    fn must_jump(&self) -> bool {
        (self.nominal - self.playing).abs() > self.search as f64
    }

    /// Whether there is enough source for another chunk.
    pub fn is_ready(&self) -> bool {
        // The longest that a chunk gets, and what interpolating its end takes.
        let chunk = (self.hop as f64 * (1.0 + RESAMPLE_WITHIN)).ceil() as i64 + TAPS as i64;
        let needed = if self.must_jump() {
            let furthest = self.playing.max(self.nominal + self.search as f64);
            furthest.ceil() as i64 + chunk.max(self.compared as i64)
        } else {
            self.playing.ceil() as i64 + chunk
        };
        self.base_pts.is_some() && self.end_frame() >= needed
    }

    /// Whether a chunk at `pts` goes on where the source ends.
    pub fn follows(&self, pts: i64) -> bool {
        self.base_pts.is_none_or(|base| {
            let expected = base
                + (self.end_frame() as f64 * f64::from(self.timescale)
                    / f64::from(self.sample_rate))
                .round() as i64;
            let tolerance = (i64::from(self.timescale) / 20).max(1);
            (pts - expected).abs() <= tolerance
        })
    }

    /// Appends one decoded chunk. `pts` is the track-tick timestamp of its
    /// first frame. A timestamp discontinuity (a gap or a replay) starts a
    /// fresh source timeline.
    pub fn push(&mut self, pts: i64, samples: &[f32]) {
        let frames = samples.len() / self.channels;
        if frames == 0 {
            return;
        }
        let keep = frames * self.channels;
        if !self.follows(pts) {
            self.clear();
        }
        if self.base_pts.is_none() {
            self.base_pts = Some(pts);
        }
        self.source.extend_from_slice(&samples[..keep]);
    }

    /// Plays the next [`HOP`] at `speed` (media seconds per output second,
    /// finite and positive) into `out`, returning the track-tick time of the
    /// chunk's first output sample. `None` means more source is needed.
    pub fn next_chunk(&mut self, speed: f32, out: &mut Vec<f32>) -> Option<i64> {
        let base_pts = self.base_pts?;
        if !self.is_ready() {
            return None;
        }
        let speed = f64::from(speed);
        let hop = self.hop as f64;
        let resamples = (speed - 1.0).abs() <= RESAMPLE_WITHIN + 1e-6;
        let slew = PITCH_SLEW * hop / f64::from(self.sample_rate);
        let wanted = if resamples { speed } else { 1.0 };
        self.pitch += (wanted - self.pitch).clamp(-slew, slew);

        let mut next = self.pitch.mul_add(hop, self.playing);
        if self.pitch.to_bits() == 1f64.to_bits() {
            // From a whole frame on, normal speed is a plain copy.
            next = next.round();
        }
        let step = (next - self.playing) / hop;

        out.clear();
        self.read(self.playing, step, out);
        if self.must_jump() {
            let jump = self.best_jump();
            let from = self.playing + jump as f64;
            let split = out.len();
            self.read(from, step, out);
            let (old, new) = out.split_at_mut(split);
            for ((old, new), &weight) in old
                .chunks_exact_mut(self.channels)
                .zip(new.chunks_exact(self.channels))
                .zip(&self.fade)
            {
                for (old, new) in old.iter_mut().zip(new) {
                    *old = (new - *old).mul_add(weight, *old);
                }
            }
            out.truncate(split);
            next += jump as f64;
        }

        let start = base_pts
            + (self.nominal * f64::from(self.timescale) / f64::from(self.sample_rate)).round()
                as i64;
        self.playing = next;
        self.nominal = speed.mul_add(hop, self.nominal);
        if resamples {
            let most = SETTLE * hop;
            self.nominal += (self.playing - self.nominal).clamp(-most, most);
        }
        self.trim();
        Some(start)
    }

    /// Appends [`HOP`] of source to `out`, from frame `from` on and `step`
    /// frames apart.
    fn read(&self, from: f64, step: f64, out: &mut Vec<f32>) {
        let channels = self.channels;
        if from.fract() == 0.0 && (step - 1.0).abs() < 1e-9 {
            let start = (from as i64 - self.head_frame) as usize * channels;
            out.extend_from_slice(&self.source[start..start + self.hop * channels]);
            return;
        }
        for index in 0..self.hop {
            let at = step.mul_add(index as f64, from);
            let whole = at.floor();
            let phase = (at - whole) * PHASES as f64;
            let row = phase as usize;
            let between = (phase - row as f64) as f32;
            let weights = &self.sinc[row * TAPS..(row + 2) * TAPS];
            let first = whole as i64 - self.head_frame - (TAPS as i64 / 2 - 1);
            for channel in 0..channels {
                let mut sum = 0.0f32;
                for tap in 0..TAPS {
                    // Before the start of the source there is silence.
                    let Ok(frame) = usize::try_from(first + tap as i64) else {
                        continue;
                    };
                    let (low, high) = (weights[tap], weights[tap + TAPS]);
                    let weight = (high - low).mul_add(between, low);
                    sum = weight.mul_add(self.source[frame * channels + channel], sum);
                }
                out.push(sum);
            }
        }
    }

    /// How many frames to jump from what plays, to be near the wanted position
    /// and go on as much like now as possible.
    fn best_jump(&self) -> i64 {
        let playing = self.playing.floor() as i64;
        let nominal = self.nominal.round() as i64;
        let first = (nominal - self.search).max(self.head_frame);
        let last = nominal + self.search;
        let block = |frame: i64| {
            let start = (frame - self.head_frame) as usize * self.channels;
            &self.source[start..start + self.compared * self.channels]
        };
        let target = block(playing);
        let score = |frame: i64| {
            let (dot, energy) = dot_and_energy(target, block(frame));
            // The target's own energy is the same for all.
            if energy > 0.0 {
                dot / energy.sqrt()
            } else {
                0.0
            }
        };
        // What is as good as the wanted position does not beat it.
        let mut best = (nominal, score(nominal));
        let consider = |frame: i64, best: &mut (i64, f32)| {
            let value = score(frame);
            if value > best.1 {
                *best = (frame, value);
            }
        };
        let mut frame = first;
        while frame <= last {
            consider(frame, &mut best);
            frame += COARSE_STEP;
        }
        let coarse = best.0;
        for frame in (coarse - COARSE_STEP + 1).max(first)..=(coarse + COARSE_STEP - 1).min(last) {
            consider(frame, &mut best);
        }
        best.0 - playing
    }

    /// Drops source frames no future search can reach. Compaction is
    /// deferred until a few thousand frames are behind the cursor, and as many
    /// as are ahead of it, so that neither the steady stream nor a long backlog
    /// costs a move per chunk.
    fn trim(&mut self) {
        let keep = (self.nominal.min(self.playing) as i64)
            .saturating_sub(self.search)
            .saturating_sub(self.compared as i64);
        if keep <= self.head_frame + 4096 || keep - self.head_frame < self.end_frame() - keep {
            return;
        }
        let drop_frames = (keep - self.head_frame) as usize;
        let available = self.source.len() / self.channels;
        let drop_frames = drop_frames.min(available);
        self.source.drain(..drop_frames * self.channels);
        self.head_frame += drop_frames as i64;
        // A seek brings half a minute at once, and its room would be kept for good.
        let enough = self.source.len().max(self.least_room()) * 2;
        if self.source.capacity() > enough * 2 {
            self.source.shrink_to(enough);
        }
    }

    /// One second of source, in samples.
    const fn least_room(&self) -> usize {
        self.sample_rate as usize * self.channels
    }
}

/// The sum of `a * b`, and that of `b * b`. Added up in lanes, which the
/// compiler turns into vector instructions; one running sum it may not.
fn dot_and_energy(a: &[f32], b: &[f32]) -> (f32, f32) {
    const LANES: usize = 16;
    let (mut dot, mut energy) = ([0.0f32; LANES], [0.0f32; LANES]);
    let (a, a_rest) = a.as_chunks::<LANES>();
    let (b, b_rest) = b.as_chunks::<LANES>();
    for (a, b) in a.iter().zip(b) {
        for lane in 0..LANES {
            dot[lane] = a[lane].mul_add(b[lane], dot[lane]);
            energy[lane] = b[lane].mul_add(b[lane], energy[lane]);
        }
    }
    for (lane, (a, b)) in a_rest.iter().zip(b_rest).enumerate() {
        dot[lane] = a.mul_add(*b, dot[lane]);
        energy[lane] = b.mul_add(*b, energy[lane]);
    }
    (dot.iter().sum(), energy.iter().sum())
}

/// Windowed sinc weights for reading between two source frames. At a whole
/// frame they are that frame alone.
fn sinc_table() -> Vec<f32> {
    use std::f64::consts::PI;
    let half = TAPS as f64 / 2.0;
    let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
    for phase in 0..=PHASES {
        let row: Vec<f64> = (0..TAPS)
            .map(|tap| {
                let x = tap as f64 - (half - 1.0) - phase as f64 / PHASES as f64;
                let sinc = if x.abs() < 1e-9 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                let window = (PI * x / (2.0 * half)).cos().max(0.0).powi(2);
                sinc * window
            })
            .collect();
        let sum: f64 = row.iter().sum();
        table.extend(row.iter().map(|weight| (weight / sum) as f32));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, channels: usize, rate: u32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let value = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin() * 0.5;
            for _ in 0..channels {
                out.push(value);
            }
        }
        out
    }

    #[test]
    fn speed_up_consumes_source_faster_without_pitch_shift() {
        let rate = 48_000;
        let channels = 2;
        let mut tempo = TempoStretcher::new(channels as u16, rate, 90_000);
        let input_frames = rate as usize / 2; // 0.5 s
        let pcm = sine(input_frames, channels, rate);
        tempo.push(90_000, &pcm);
        let mut out = Vec::with_capacity(tempo.hop * channels);
        let mut played = Vec::new();
        let mut last_pts = 0i64;
        while let Some(pts) = tempo.next_chunk(1.5, &mut out) {
            assert!(pts >= last_pts, "anchor timestamps stay monotonic");
            last_pts = pts;
            played.extend(out.iter().step_by(channels).copied());
        }
        let out_frames = played.len();
        // What was emitted at 1.5x takes 1.5 * output time of source, and
        // the lookahead window is the only input left unrendered.
        let consumed = out_frames as f64 * 1.5;
        let expected = (input_frames - tempo.compared) as f64;
        assert!(
            (consumed - expected).abs() <= 2.0 * tempo.search as f64,
            "emitted {out_frames} frames = {consumed} source, expected ~{expected}"
        );
        // Still 440 Hz: resampling to the same length would play 660.
        let crossings = played
            .windows(2)
            .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
            .count();
        let pitch = crossings as f64 * f64::from(rate) / out_frames as f64;
        assert!((pitch - 440.0).abs() < 10.0, "pitch {pitch}");
        // Peak amplitude of the stretched sine stays intact (no gain blowup
        // from the window normalisation).
        let peak = played.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(peak <= 0.75, "peak {peak} stayed bounded");
    }

    #[test]
    fn eight_times_normal_speed_keeps_the_pitch() {
        let pcm = tone(440.0, 24.0);
        let out = played(&pcm, |_| 8.0);
        assert!(out.len().abs_diff(pcm.len() / 8) < 1_000, "{}", out.len());
        assert!((pitch(&out) - 440.0).abs() < 25.0, "{}", pitch(&out));
    }

    #[test]
    fn normal_speed_copies_the_input() {
        let rate = 48_000;
        let channels = 2;
        let mut tempo = TempoStretcher::new(channels as u16, rate, 90_000);
        let input_frames = 4_000;
        let pcm: Vec<f32> = (0..input_frames * channels)
            .map(|i| (i / channels) as f32 / 4_000.0)
            .collect();
        tempo.push(90_000, &pcm);
        let mut out = Vec::with_capacity(tempo.hop * channels);
        let mut out_frames = 0usize;
        let mut first_pts = None;
        while let Some(pts) = tempo.next_chunk(1.0, &mut out) {
            if first_pts.is_none() {
                first_pts = Some(pts);
            }
            let from = out_frames * channels;
            assert_eq!(out, pcm[from..from + out.len()]);
            out_frames += out.len() / channels;
        }
        assert_eq!(first_pts, Some(90_000));
        assert!(out_frames > input_frames - 2 * tempo.hop);
    }

    #[test]
    fn a_backlog_is_kept_until_it_is_played() {
        let rate = 48_000;
        let mut tempo = TempoStretcher::new(1, rate, 90_000);
        let pcm = sine(48_000, 1, rate);
        for second in 0..10 {
            assert!(tempo.follows(second * 90_000));
            tempo.push(second * 90_000, &pcm);
        }
        assert!(!tempo.follows(20 * 90_000));
        let mut out = Vec::new();
        let mut frames = 0;
        while tempo.is_ready() {
            // The speed counts from the next chunk on.
            let speed = if frames < 48_000 { 1.0 } else { 2.0 };
            assert!(tempo.next_chunk(speed, &mut out).is_some());
            frames += out.len();
        }
        assert!(tempo.next_chunk(1.0, &mut out).is_none());
        let expected = 48_000 + 9 * 48_000 / 2;
        assert!(frames.abs_diff(expected) < 2_000, "{frames} of {expected}");
    }

    fn tone(hz: f64, seconds: f64) -> Vec<f32> {
        (0..(48_000.0 * seconds) as usize)
            .map(|i| (std::f64::consts::TAU * hz * i as f64 / 48_000.0).sin() as f32 * 0.5)
            .collect()
    }

    /// `pcm`, mono at 48 kHz, played at the speed that goes with each second.
    fn played(pcm: &[f32], speed: impl Fn(f64) -> f32) -> Vec<f32> {
        let mut tempo = TempoStretcher::new(1, 48_000, 90_000);
        tempo.push(0, pcm);
        let (mut all, mut out) = (Vec::new(), Vec::new());
        while tempo
            .next_chunk(speed(all.len() as f64 / 48_000.0), &mut out)
            .is_some()
        {
            all.extend_from_slice(&out);
        }
        all
    }

    fn pitch(pcm: &[f32]) -> f64 {
        let rises = pcm.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0);
        rises.count() as f64 * 48_000.0 / pcm.len() as f64
    }

    #[test]
    fn a_low_voice_keeps_its_level() {
        // Its period is 12.5 ms. With a narrower search than that, the two
        // sides of a crossfade can be opposite and cancel out.
        let pcm = tone(80.0, 4.0);
        for speed in [0.5, 0.9, 1.1, 1.2, 1.35, 1.5, 3.2, 8.0] {
            let out = played(&pcm, |_| speed);
            for period in out.as_chunks::<600>().0 {
                let peak = period.iter().fold(0.0f32, |peak, v| peak.max(v.abs()));
                assert!(peak > 0.45, "{peak} at {speed}x");
            }
        }
    }

    #[test]
    fn a_little_off_normal_speed_is_only_resampled() {
        let pcm = tone(440.0, 4.0);
        for speed in [0.96f32, 1.04] {
            // The pitch has got there after half a second.
            let out = played(&pcm, |_| speed).split_off(24_000);
            let expected = 440.0 * f64::from(speed);
            assert!((pitch(&out) - expected).abs() < 1.0, "{}", pitch(&out));
        }
        let back = played(&pcm, |at| if at < 1.0 { 1.04 } else { 1.0 }).split_off(96_000);
        assert!((pitch(&back) - 440.0).abs() < 1.0, "{}", pitch(&back));
    }

    #[test]
    fn a_change_of_speed_does_not_click() {
        let pcm = tone(440.0, 8.0);
        let bend = |pcm: &[f32]| {
            pcm.windows(3)
                .map(|w| 2.0f32.mul_add(-w[1], w[0] + w[2]).abs())
                .fold(0.0, f32::max)
        };
        let out = played(&pcm, |at| match (at * 2.0) as usize % 6 {
            0 => 1.0,
            1 => 1.04,
            2 => 1.5,
            3 => 1.06,
            4 => 0.93,
            _ => 1.2,
        });
        // A higher pitch bends more: by its square.
        assert!(bend(&out) < bend(&pcm) * 1.2, "{}", bend(&out));
    }

    #[test]
    fn clear_restarts_the_timeline() {
        let mut tempo = TempoStretcher::new(2, 48_000, 90_000);
        let pcm = sine(1_200, 2, 48_000);
        tempo.push(90_000, &pcm);
        let mut out = Vec::new();
        assert!(tempo.next_chunk(1.0, &mut out).is_some());
        tempo.clear();
        assert!(tempo.next_chunk(1.0, &mut out).is_none());
        tempo.push(180_000, &pcm);
        let pts = tempo.next_chunk(1.0, &mut out).unwrap();
        assert_eq!(pts, 180_000);
    }
}
