//! What a player has received, for seeking without the daemon.
//!
//! The packets share their bytes with what waits to be decoded, so only those
//! the playhead has passed cost memory of their own.

use std::collections::VecDeque;

use siphon_shared::riffle::Class;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;

use crate::media::FeedMsg;
use crate::media::Packet;

/// The most bytes kept behind the playhead.
const BEHIND_BYTES: usize = 48 * 1024 * 1024;

/// How much earlier than the target sound is taken along. The player leaves out
/// what it does not need.
const SOUND_LEAD_MS: i64 = 100;

/// How much is kept while nothing plays yet.
const UNHEARD_MS: i64 = 60_000;

struct Entry {
    /// When it plays, in broadcast milliseconds.
    at_ms: i64,
    origin_ms: i64,
    packet: Packet,
}

/// The packets of one quality, in the order they came.
#[derive(Default)]
pub struct Tape {
    lane: u16,
    config: Option<StreamConfig>,
    entries: VecDeque<Entry>,
    /// When the newest picture and the newest sound play.
    newest_ms: [Option<i64>; 2],
}

impl Tape {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.newest_ms = [None; 2];
    }

    /// What arrives under `lane` is in `config` from now on. Packets in another
    /// one are dropped, because they need other decoders.
    pub fn configure(&mut self, lane: u16, config: StreamConfig) {
        let goes_on = self.lane == lane
            && self
                .config
                .as_ref()
                .is_some_and(|old| old.same_media(&config));
        if !goes_on {
            self.clear();
        }
        self.lane = lane;
        self.config = Some(config);
    }

    /// Keeps a packet, and lets go of those that are more than `back_ms` behind
    /// the playhead `now_ms`.
    pub fn push(&mut self, packet: &Packet, now_ms: Option<i64>, back_ms: i64) {
        let Some(config) = self.config.as_ref().filter(|_| packet.lane == self.lane) else {
            return;
        };
        let (index, timescale) = match packet.class {
            Class::Video => (0, config.video.as_ref().map(|video| video.timescale)),
            Class::Audio => (1, config.audio.as_ref().map(|audio| audio.timescale)),
            Class::Probe => return,
        };
        let (Some(origin_ms), Some(timescale)) = (config.origin_ms(), timescale) else {
            return;
        };
        let at_ms = super::player::ticks_to_ms(packet.pts, timescale).saturating_add(origin_ms);
        let newest = &mut self.newest_ms[index];
        *newest = Some(newest.map_or(at_ms, |newest| newest.max(at_ms)));
        let entry = Entry {
            at_ms,
            origin_ms,
            packet: packet.clone(),
        };
        let starts = self.is_start(&entry);
        self.entries.push_back(entry);
        if starts {
            self.trim(now_ms.unwrap_or(at_ms - UNHEARD_MS), back_ms);
        }
    }

    fn has_picture(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.video.is_some())
    }

    fn has_sound(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.audio.is_some())
    }

    /// Whether decoding can start here.
    fn is_start(&self, entry: &Entry) -> bool {
        if self.has_picture() {
            entry.packet.class == Class::Video && entry.packet.keyframe
        } else {
            entry.packet.class == Class::Audio
        }
    }

    /// The last place at or before `at_ms` where decoding can start.
    fn start_before(&self, at_ms: i64) -> Option<usize> {
        self.entries
            .iter()
            .rposition(|entry| entry.at_ms <= at_ms && self.is_start(entry))
    }

    fn trim(&mut self, now_ms: i64, back_ms: i64) {
        let Some(mut first) = self.start_before(now_ms.saturating_sub(back_ms)) else {
            return self.trim_bytes(now_ms, 0);
        };
        // Sound that plays with the first picture can come before it.
        let from_ms = self.entries[first].at_ms;
        while first > 0 && self.entries[first - 1].at_ms >= from_ms {
            first -= 1;
        }
        self.trim_bytes(now_ms, first);
    }

    /// Drops what is before `first`, and more while too much is behind `now_ms`.
    fn trim_bytes(&mut self, now_ms: i64, mut first: usize) {
        if let Some(playing) = self.start_before(now_ms) {
            let mut bytes = 0;
            let behind = self.entries.range(first..playing.max(first));
            let fits = behind
                .rev()
                .take_while(|entry| {
                    bytes += entry.packet.bytes.len();
                    bytes <= BEHIND_BYTES
                })
                .count();
            first = playing.max(first) - fits;
        }
        self.entries.drain(..first);
    }

    /// The first and the last moment that [`Self::play_from`] can go to.
    pub fn reach(&self) -> Option<(i64, i64)> {
        let first = self.entries.iter().find(|entry| self.is_start(entry))?;
        let [video, audio] = self.newest_ms;
        if !self.has_picture() {
            return Some((first.at_ms, audio?));
        }
        if !self.has_sound() {
            return Some((first.at_ms, video?));
        }
        let heard = self
            .entries
            .iter()
            .find(|entry| entry.packet.class == Class::Audio)?;
        Some((first.at_ms.max(heard.at_ms), video?.min(audio?)))
    }

    /// Everything from where decoding has to start for `target_ms`, behind the
    /// configuration it needs. `None` when that moment is not here.
    pub fn play_from(&self, key: &StreamKey, target_ms: i64) -> Option<Vec<FeedMsg>> {
        let (from_ms, to_ms) = self.reach()?;
        if !(from_ms..=to_ms).contains(&target_ms) {
            return None;
        }
        let start = self.start_before(target_ms)?;
        let mut messages = Vec::with_capacity(self.entries.len() - start + 8);
        let mut origin_ms = None;
        for (index, entry) in self.entries.iter().enumerate() {
            let sounds = entry.packet.class == Class::Audio
                && entry.at_ms >= target_ms.saturating_sub(SOUND_LEAD_MS);
            if index < start && !sounds {
                continue;
            }
            if origin_ms != Some(entry.origin_ms) {
                origin_ms = Some(entry.origin_ms);
                let mut config = self.config.clone()?;
                config.set_origin_ms(origin_ms);
                messages.push(FeedMsg::Config {
                    lane: self.lane,
                    key: key.clone(),
                    config,
                    seamless: false,
                });
            }
            messages.push(FeedMsg::Packet(entry.packet.clone()));
        }
        Some(messages)
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::AudioConfig;
    use siphon_shared::riffle::Origin;
    use siphon_shared::riffle::VideoCodec;
    use siphon_shared::riffle::VideoConfig;

    use super::*;

    fn config(height: u32, origin_ms: i64) -> StreamConfig {
        StreamConfig {
            video: Some(VideoConfig {
                codec: VideoCodec::H264,
                extradata: Vec::new(),
                width: height,
                height,
                timescale: 1_000,
                origin_ms: Some(origin_ms),
            }),
            audio: Some(AudioConfig {
                extradata: Vec::new(),
                timescale: 1_000,
                sample_rate: 48_000,
                channels: 2,
                origin_ms: None,
            }),
        }
    }

    fn key() -> StreamKey {
        StreamKey {
            channel: 1,
            stream_id: None,
            quality: None,
            origin: Origin::Live,
        }
    }

    /// Sound and picture every half second, with a keyframe every two.
    fn record(tape: &mut Tape, lane: u16, pts: std::ops::Range<i64>, now_ms: i64, back_ms: i64) {
        for pts in pts.step_by(500) {
            for class in [Class::Video, Class::Audio] {
                let packet = Packet {
                    lane,
                    class,
                    pts,
                    dts: pts,
                    keyframe: pts % 2_000 == 0,
                    bytes: [0; 8].into(),
                };
                tape.push(&packet, Some(now_ms), back_ms);
            }
        }
    }

    /// The origins and the pictures' times that `target_ms` plays from.
    fn played(tape: &Tape, target_ms: i64) -> Option<(Vec<i64>, Vec<i64>)> {
        let (mut origins, mut pictures) = (Vec::new(), Vec::new());
        for message in tape.play_from(&key(), target_ms)? {
            match message {
                FeedMsg::Config { config, .. } => origins.extend(config.origin_ms()),
                FeedMsg::Packet(packet) if packet.class == Class::Video => {
                    pictures.push(packet.pts);
                }
                FeedMsg::Packet(_) => {}
            }
        }
        Some((origins, pictures))
    }

    #[test]
    fn it_plays_from_the_keyframe_before_the_target() {
        let mut tape = Tape::default();
        tape.configure(1, config(720, 100_000));
        record(&mut tape, 1, 0..6_000, 100_000, 30_000);
        assert_eq!(tape.reach(), Some((100_000, 105_500)));
        let (origins, pictures) = played(&tape, 103_100).expect("it is there");
        assert_eq!(origins, [100_000]);
        assert_eq!(pictures, (2_000..6_000).step_by(500).collect::<Vec<_>>());
        assert!(played(&tape, 99_999).is_none());
        assert!(played(&tape, 105_501).is_none());
    }

    #[test]
    fn a_corrected_origin_is_played_where_it_came() {
        let mut tape = Tape::default();
        tape.configure(1, config(720, 0));
        record(&mut tape, 1, 0..2_000, 0, 30_000);
        tape.configure(1, config(720, 10));
        record(&mut tape, 1, 2_000..4_000, 0, 30_000);
        assert_eq!(tape.reach(), Some((0, 3_510)));
        assert_eq!(played(&tape, 1_000).expect("it is there").0, [0, 10]);
        assert_eq!(played(&tape, 2_500).expect("it is there").0, [10]);
    }

    #[test]
    fn another_quality_starts_anew() {
        let mut tape = Tape::default();
        tape.configure(1, config(720, 0));
        record(&mut tape, 1, 0..4_000, 0, 30_000);
        tape.configure(2, config(1080, 0));
        assert_eq!(tape.reach(), None);
        record(&mut tape, 1, 4_000..6_000, 0, 30_000);
        assert_eq!(tape.reach(), None, "the old one is not kept");
        record(&mut tape, 2, 6_000..8_000, 0, 30_000);
        assert_eq!(tape.reach(), Some((6_000, 7_500)));
    }

    #[test]
    fn it_lets_go_of_what_is_too_far_behind() {
        let mut tape = Tape::default();
        tape.configure(1, config(720, 0));
        record(&mut tape, 1, 0..40_000, 0, 10_000);
        assert_eq!(tape.reach(), Some((0, 39_500)), "not played yet");
        record(&mut tape, 1, 40_000..40_500, 35_000, 10_000);
        assert_eq!(tape.reach(), Some((24_000, 40_000)));
        record(&mut tape, 1, 42_000..42_500, 41_000, 0);
        assert_eq!(tape.reach(), Some((40_000, 42_000)));
    }
}
