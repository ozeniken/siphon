//! Live-audio lag estimation for sync groups.
//!
//! Given mono ~8 kHz capture buffers taken over the same wall window, find
//! the integer sample lag `d` with `other[n + d] ~= reference[n]` (positive
//! means `other` is late).
//!
//! The lag comes from GCC-PHAT: the cross-spectrum is whitened before the
//! inverse FFT, so every frequency votes on the delay with equal weight. Two
//! rooms' echoes and two streamers' own voices colour the feeds differently,
//! and that is what drags the peak of a plain correlation off the true lag.
//!
//! PHAT always has a peak, so two checks decide whether it means anything:
//! it must stand clear of what unrelated audio produces, and the waveforms
//! must actually correlate at that lag. Anything else is rejected rather than
//! applied as a bogus shift.

use std::ops::Range;

use realfft::RealFftPlanner;
use realfft::RealToComplex;
use realfft::num_complex::Complex;

/// Maximum lag searched, in seconds. Two streams opened at different moments
/// are easily a segment or two of 2 s apart.
pub const MAX_LAG_SECS: f64 = 4.0;
/// Capture duration for a pass that searches all of [`MAX_LAG_SECS`], in
/// seconds: the lag may take up to half of it (see [`max_lag`]).
pub const CAPTURE_SECS: f64 = 8.5;
/// Capture duration for streams that were lined up before. It finds lags of
/// up to 2.25 s.
pub const CHECK_SECS: f64 = 5.0;
/// Minimum waveform correlation at the lag to treat two feeds as shared audio.
pub const MIN_CORR: f64 = 0.15;
/// Minimum whitened peak, as the fraction of the band that agrees on the lag.
const MIN_PEAK: f64 = 0.04;
/// Band that votes, in hertz: above mains hum and below the capture's Nyquist,
/// where the tap's decimation leaves mostly aliases.
const BAND_HZ: (f64, f64) = (100.0, 3_800.0);
/// Overlap energy under which a capture counts as silent.
const SILENCE: f64 = 1e-12;

/// Finds the waveform lag of each of `others` relative to `reference`, as
/// `(lag in samples, correlation there)`. `None` when a capture is too short
/// or silent, or when it shares no recognisable audio with the reference.
#[must_use]
pub fn find_lags(
    reference: &[f32],
    others: &[&[f32]],
    sample_rate: u32,
) -> Vec<Option<(i64, f64)>> {
    let longest = others
        .iter()
        .map(|other| other.len())
        .fold(reference.len(), usize::max);
    // Room for the largest lag past the longest capture: the correlation is
    // circular, and a searched lag must not wrap onto the other end.
    let wanted = (MAX_LAG_SECS * f64::from(sample_rate)).round() as usize;
    let wanted = max_lag(longest, wanted, sample_rate).unwrap_or(0);
    let size = (longest + wanted).next_power_of_two().max(2);
    let mut planner = RealFftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(size);
    let inverse = planner.plan_fft_inverse(size);
    let band = band_bins(size, sample_rate);
    let reference_spectrum = spectrum(&*forward, reference);
    let mut correlation = inverse.make_output_vec();
    let mut scratch = inverse.make_scratch_vec();
    others
        .iter()
        .map(|other| {
            let max_lag = max_lag(reference.len().min(other.len()), wanted, sample_rate)?;
            let mut cross = spectrum(&*forward, other);
            whiten(&reference_spectrum, &mut cross, &band);
            inverse
                .process_with_scratch(&mut cross, &mut correlation, &mut scratch)
                .ok()?;
            let (lag, peak) = peak(&correlation, max_lag);
            if peak < MIN_PEAK {
                return None;
            }
            let corr = waveform_corr(reference, other, lag)?;
            (corr >= MIN_CORR).then_some((lag, corr))
        })
        .collect()
}

/// Lags to search either side of zero: `wanted`, less when a capture is short
/// (an underrun during the pass), so the two always overlap by more than half.
fn max_lag(len: usize, wanted: usize, sample_rate: u32) -> Option<usize> {
    let min_overlap = (sample_rate / 2) as usize;
    let max_lag = (len.checked_sub(min_overlap)? / 2).min(wanted);
    (max_lag > 0).then_some(max_lag)
}

/// Spectrum bins inside [`BAND_HZ`] for a transform of `size` samples. DC and
/// Nyquist stay outside, which the inverse transform relies on.
fn band_bins(size: usize, sample_rate: u32) -> Range<usize> {
    let bin = |hz: f64| (hz * size as f64 / f64::from(sample_rate.max(1))).ceil() as usize;
    let end = bin(BAND_HZ.1).min(size / 2);
    bin(BAND_HZ.0).clamp(1, end.max(1))..end.max(1)
}

/// Half spectrum of `samples`, zero-padded to the transform's size.
fn spectrum(forward: &dyn RealToComplex<f64>, samples: &[f32]) -> Vec<Complex<f64>> {
    let mut padded = forward.make_input_vec();
    for (slot, sample) in padded.iter_mut().zip(samples) {
        *slot = f64::from(*sample);
    }
    let mut out = forward.make_output_vec();
    forward
        .process(&mut padded, &mut out)
        .expect("the buffers are sized from the plan");
    out
}

/// Turns `other`'s spectrum into the whitened cross-spectrum with `reference`:
/// phase only inside `band`, zero outside. Scaled so that feeds agreeing on
/// one lag at every frequency peak at 1.
fn whiten(reference: &[Complex<f64>], other: &mut [Complex<f64>], band: &Range<usize>) {
    let scale = 0.5 / band.len().max(1) as f64;
    for (bin, (slot, reference)) in other.iter_mut().zip(reference).enumerate() {
        let cross = reference.conj() * *slot;
        let magnitude = cross.norm_sqr().sqrt();
        *slot = if band.contains(&bin) && magnitude > 0.0 {
            cross * (scale / magnitude)
        } else {
            Complex::default()
        };
    }
}

/// Highest value of a circular correlation within `max_lag` of zero, and its
/// signed lag: negative lags sit at the tail.
fn peak(correlation: &[f64], max_lag: usize) -> (i64, f64) {
    let negative = correlation[correlation.len() - max_lag..].iter();
    let positive = correlation[..=max_lag].iter();
    let mut best = (0, f64::NEG_INFINITY);
    for (lag, &value) in (-(max_lag as i64)..).zip(negative.chain(positive)) {
        if value > best.1 {
            best = (lag, value);
        }
    }
    best
}

/// Normalized correlation of the whole overlap of `a` and `b` shifted by
/// `lag`. `None` when either side of it is silent.
fn waveform_corr(a: &[f32], b: &[f32], lag: i64) -> Option<f64> {
    let shift = usize::try_from(lag.unsigned_abs()).ok()?;
    let (a, b) = if lag < 0 {
        (a.get(shift..)?, b)
    } else {
        (a, b.get(shift..)?)
    };
    let (mut dot, mut energy_a, mut energy_b) = (0.0f64, 0.0f64, 0.0f64);
    for (a, b) in a.iter().zip(b) {
        let (a, b) = (f64::from(*a), f64::from(*b));
        dot = a.mul_add(b, dot);
        energy_a = a.mul_add(a, energy_a);
        energy_b = b.mul_add(b, energy_b);
    }
    (energy_a > SILENCE && energy_b > SILENCE).then(|| dot / (energy_a * energy_b).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 8_000;
    const LEN: usize = 68_000;

    /// Deterministic noise under a slow speech-like envelope.
    fn voice(len: usize, seed: u32) -> Vec<f32> {
        let mut state = seed;
        (0..len)
            .map(|index| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = (state >> 8) as f32 / 8_388_608.0 - 1.0;
                let t = index as f32 / RATE as f32;
                noise * 0.25 * 0.8f32.mul_add((t * 2.3).sin().abs(), 0.2)
            })
            .collect()
    }

    /// `signal` moved `lag` samples later, silence where it runs out.
    fn shifted(signal: &[f32], lag: i64) -> Vec<f32> {
        (0..signal.len() as i64)
            .map(|index| {
                usize::try_from(index - lag)
                    .ok()
                    .and_then(|at| signal.get(at))
                    .copied()
                    .unwrap_or(0.0)
            })
            .collect()
    }

    fn mix(a: &[f32], b: &[f32], gain: f32) -> Vec<f32> {
        a.iter().zip(b).map(|(a, b)| b.mul_add(gain, *a)).collect()
    }

    fn lag_of(reference: &[f32], other: &[f32]) -> Option<i64> {
        find_lags(reference, &[other], RATE)[0].map(|(lag, _)| lag)
    }

    #[test]
    fn finds_every_lag_from_one_reference() {
        let reference = voice(LEN, 7);
        let lags = [1234, -1234, 0, 32_000, -32_000];
        let others = lags.map(|lag| shifted(&reference, lag));
        let found = find_lags(&reference, &others.each_ref().map(Vec::as_slice), RATE);
        for (lag, found) in lags.iter().zip(found) {
            let (got, corr) = found.expect("shared signal");
            assert_eq!(got, *lag);
            assert!(corr > 0.99, "corr {corr}");
        }
    }

    #[test]
    fn finds_shared_audio_under_each_streamers_own_voice() {
        let shared = voice(LEN, 7);
        let reference = mix(&shared, &voice(LEN, 21), 1.2);
        let other = mix(&shifted(&shared, -2500), &voice(LEN, 22), 1.2);
        assert_eq!(lag_of(&reference, &other), Some(-2500));
    }

    /// Hum both feeds carry at another lag must not pull it off the shared
    /// audio's.
    #[test]
    fn hum_does_not_move_the_lag() {
        let hum: Vec<f32> = (0..LEN)
            .map(|index| (index as f32 * 60.0 * std::f32::consts::TAU / RATE as f32).sin())
            .collect();
        let shared = voice(LEN, 7);
        let reference = mix(&shared, &hum, 0.1);
        let other = mix(&shifted(&shared, 777), &hum, 0.1);
        assert_eq!(lag_of(&reference, &other), Some(777));
    }

    #[test]
    fn a_short_capture_shrinks_the_search() {
        let reference = voice(LEN, 7);
        let other = shifted(&reference, 5000);
        assert_eq!(lag_of(&reference, &other[..28_000]), Some(5000));
        // 5000 samples leave (5000 - 4000) / 2 = 500 lags to search.
        assert_eq!(lag_of(&reference, &reference[..5000]), Some(0));
        assert_eq!(lag_of(&reference, &reference[..4000]), None);
        assert_eq!(lag_of(&reference, &[]), None);
    }

    #[test]
    fn rejects_unrelated_and_silent_captures() {
        let reference = voice(LEN, 7);
        for seed in 100..120 {
            assert_eq!(lag_of(&reference, &voice(LEN, seed)), None, "seed {seed}");
        }
        let silence = vec![0.0; LEN];
        assert_eq!(lag_of(&reference, &silence), None);
        assert_eq!(lag_of(&silence, &reference), None);
        assert_eq!(
            find_lags(&reference, &[&reference], 0),
            [None],
            "no sample rate"
        );
    }
}
