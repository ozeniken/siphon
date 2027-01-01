//! The sound of a player, from its packets to the ring.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::Duration;

use cpal::traits::DeviceTrait;
use siphon_shared::riffle::AudioConfig;
use siphon_shared::settings::SoundOutput;

use super::clock::ticks_to_ms;
use super::ffmpeg::AudioDecoder;
use super::output;
use super::shared::Shared;
use super::tempo::TempoStretcher;
use crate::media::Packet;

/// The shape of the sound: the channels and the rate the resampler targets.
#[derive(Clone, Copy)]
pub struct AudioSpec {
    pub channels: u16,
    pub sample_rate: u32,
}

impl AudioSpec {
    /// The shape of `output`, or of the system's default device without it.
    pub fn of(output: Option<&SoundOutput>) -> Self {
        let device = output
            .and_then(output::find)
            .or_else(output::system_default);
        let config = device.and_then(|device| device.default_output_config().ok());
        config.map_or(
            Self {
                channels: 2,
                sample_rate: 48_000,
            },
            |config| Self {
                channels: config.channels(),
                sample_rate: config.sample_rate(),
            },
        )
    }

    /// Interleaved samples per second.
    pub fn per_second(self) -> u64 {
        u64::from(self.sample_rate) * u64::from(self.channels)
    }
}

/// Sound on its way into the ring.
struct Stretched {
    pts_ms: i64,
    speed: f32,
    samples: Vec<f32>,
}

/// How long the ring is, at least. Its memory is all in use once it has gone round,
/// for every stream, so only what an output may ask for at once goes in.
pub const RING_SECONDS: usize = 5;

/// How much stretched audio waits in the ring, at least. The rest of a backlog waits
/// before the stretcher, so that a new speed is heard this soon and not once the
/// whole backlog has played at the old one.
const RING_AHEAD: Duration = Duration::from_millis(300);

/// How many samples to keep in the ring: [`RING_AHEAD`], or two of the largest
/// buffers the output `asked` for. Some outputs take seconds at once, and would
/// get silence for what is not there.
fn ring_ahead(per_second: u64, asked: u64) -> u64 {
    let least = per_second * RING_AHEAD.as_millis() as u64 / 1000;
    // The ring has room for this and a chunk more.
    let most = per_second * (RING_SECONDS as u64 - 1);
    least.max(asked.saturating_mul(2)).min(most)
}

/// The decoder, and the stretcher for what it gives.
struct Track {
    decoder: AudioDecoder,
    tempo: TempoStretcher,
}

pub struct Sound {
    pub spec: AudioSpec,
    /// `None` without an audio track or a decoder. Video is then paced by wall
    /// time.
    track: Option<Track>,
    /// Whether the last packet failed.
    pub broken: bool,
    /// What was left of a timeline when it ended, already stretched. It goes into
    /// the ring before anything the stretcher makes of the next one.
    stretched: VecDeque<Stretched>,
    /// The samples of one chunk, reused.
    scratch: Vec<f32>,
}

impl Sound {
    pub fn new(spec: AudioSpec) -> Self {
        Self {
            spec,
            track: None,
            broken: false,
            stretched: VecDeque::new(),
            scratch: Vec::with_capacity(8192),
        }
    }

    pub const fn is_open(&self) -> bool {
        self.track.is_some()
    }

    /// Decodes what is described by `config` from now on, or nothing.
    pub fn open(&mut self, config: Option<&AudioConfig>) -> eros::Result<()> {
        self.track = None;
        self.broken = false;
        let Some(config) = config else {
            return Ok(());
        };
        let AudioSpec {
            channels,
            sample_rate,
        } = self.spec;
        let mut decoder = AudioDecoder::open(config)?;
        decoder.configure_output(channels, sample_rate);
        let tempo = TempoStretcher::new(channels, sample_rate, decoder.timescale);
        self.track = Some(Track { decoder, tempo });
        Ok(())
    }

    /// Lets go of all that was decoded, for a seek.
    pub fn flush(&mut self) {
        self.stretched.clear();
        if let Some(track) = &mut self.track {
            track.decoder.flush();
            track.tempo.clear();
        }
    }

    /// Lets go of what was stretched already.
    pub fn forget_stretched(&mut self) {
        self.stretched.clear();
    }

    /// Moves what was stretched already along with the clock.
    pub fn shift(&mut self, by_ms: i64) {
        for chunk in &mut self.stretched {
            chunk.pts_ms = chunk.pts_ms.saturating_add(by_ms);
        }
    }

    /// How many seconds of sound are decoded and not stretched.
    pub fn waiting(&self) -> f64 {
        self.track
            .as_ref()
            .map_or(0.0, |track| track.tempo.waiting())
    }

    /// Whether [`Self::fill_ring`] has something to put there.
    pub fn has_more(&self) -> bool {
        !self.stretched.is_empty()
            || self
                .track
                .as_ref()
                .is_some_and(|track| track.tempo.is_ready())
    }

    /// Decodes one packet, for [`Self::fill_ring`]. `None` when nothing is open.
    pub fn decode(
        &mut self,
        packet: &Packet,
        shared: &Shared,
        speed: f32,
    ) -> Option<eros::Result<()>> {
        let Track { decoder, tempo } = self.track.as_mut()?;
        let (spec, stretched, scratch) = (self.spec, &mut self.stretched, &mut self.scratch);
        Some(decoder.push(packet, &mut |pts, samples: &[f32]| {
            if samples.is_empty() {
                return;
            }
            if !tempo.follows(pts) {
                // The stretcher forgets what is before a gap: play it first.
                while let Some(chunk) = next_stretched(tempo, scratch, spec, shared, speed) {
                    stretched.push_back(chunk);
                }
            }
            tempo.push(pts, samples);
        }))
    }

    /// Stretches decoded audio into the ring, up to [`ring_ahead`]. `true` when
    /// there was some.
    pub fn fill_ring(&mut self, shared: &Shared, speed: f32) -> bool {
        let per_second = self.spec.per_second();
        let rate = f64::from(self.spec.sample_rate) * f64::from(self.spec.channels);
        let counters = &shared.counters;
        let ahead = ring_ahead(per_second, counters.asked.load(Ordering::Relaxed));
        let mut produced = false;
        loop {
            let before = shared.ring.pushed_total();
            if before.saturating_sub(shared.ring.popped_total()) >= ahead {
                break;
            }
            let chunk = self.stretched.pop_front();
            let Some(chunk) = chunk.or_else(|| self.next_stretched(shared, speed)) else {
                break;
            };
            let written = shared.ring.push(&chunk.samples);
            if written < chunk.samples.len() {
                counters.audio_samples_dropped.fetch_add(
                    u64::try_from(chunk.samples.len() - written).unwrap_or(0),
                    Ordering::Relaxed,
                );
            }
            if written > 0 {
                produced = true;
                shared
                    .clock
                    .push_audio_anchor(chunk.pts_ms, before, rate, chunk.speed);
            }
            self.scratch = chunk.samples;
        }
        produced
    }

    fn next_stretched(&mut self, shared: &Shared, speed: f32) -> Option<Stretched> {
        let tempo = &mut self.track.as_mut()?.tempo;
        next_stretched(tempo, &mut self.scratch, self.spec, shared, speed)
    }

    /// Stretches all that is left of the decoded audio, whose timeline is over.
    pub fn stretch_rest(&mut self, shared: &Shared, speed: f32) {
        while let Some(chunk) = self.next_stretched(shared, speed) {
            self.stretched.push_back(chunk);
        }
    }
}

/// The next of the decoded audio, at `speed`.
fn next_stretched(
    tempo: &mut TempoStretcher,
    scratch: &mut Vec<f32>,
    spec: AudioSpec,
    shared: &Shared,
    speed: f32,
) -> Option<Stretched> {
    let mut samples = std::mem::take(scratch);
    // A small delay of its sync group.
    let glide = shared.tap.glide();
    let speed = speed * glide;
    let Some(pts) = tempo.next_chunk(speed, &mut samples) else {
        *scratch = samples;
        return None;
    };
    if glide < 1.0 {
        let rate = f64::from(spec.sample_rate);
        let frames = samples.len() / usize::from(spec.channels).max(1);
        shared.tap.glided(frames as f64 / rate);
    }
    let offset_ms = shared.clock.offset_ms().unwrap_or(0);
    Some(Stretched {
        pts_ms: ticks_to_ms(pts, tempo.timescale()).saturating_add(offset_ms),
        speed,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_holds_two_of_the_largest_buffers_asked_for() {
        assert_eq!(ring_ahead(96_000, 0), 28_800);
        assert_eq!(ring_ahead(96_000, 960), 28_800);
        assert_eq!(ring_ahead(96_000, 192_000), 384_000);
    }

    #[test]
    fn the_end_of_a_timeline_plays_whole_before_the_next_one() {
        let spec = AudioSpec {
            channels: 1,
            sample_rate: 1_000,
        };
        let shared = Shared::new(spec.channels, spec.sample_rate, RING_SECONDS);
        let mut sound = Sound::new(spec);
        let config = AudioConfig {
            extradata: Vec::new(),
            timescale: 1_000,
            sample_rate: 1_000,
            channels: 1,
            origin_ms: None,
        };
        sound.open(Some(&config)).expect("a decoder");
        let push = |sound: &mut Sound, pts, samples| {
            let track = sound.track.as_mut().expect("open");
            track.tempo.push(pts, &vec![0.5; samples]);
        };
        push(&mut sound, 0, 20_000);
        sound.stretch_rest(&shared, 1.0);
        push(&mut sound, 60_000, 1_000);
        let mut heard = Vec::new();
        while sound.has_more() {
            sound.fill_ring(&shared, 1.0);
            shared.ring.skip(100);
            heard.extend(shared.now_ms());
        }
        let old = heard.iter().take_while(|&&ms| ms < 60_000).count();
        let expected: Vec<i64> = (1..=old as i64).map(|step| step * 100).collect();
        assert_eq!(heard[..old], expected);
        assert!(old >= 199, "{old} steps of 100 ms out of 20 s");
        assert!(heard[old..].is_sorted() && heard.len() > old + 5);
        let dropped = &shared.counters.audio_samples_dropped;
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }
}
