//! Which lane number a player takes each track from.
//!
//! A stream that changes its quality for the connection goes on under a new
//! lane number, with a configuration of its own. The packets of both arrive for
//! a moment, so each track stays with the old number until its first packet
//! under the new one: that is where the new quality begins.

use std::collections::VecDeque;

use siphon_shared::riffle::Class;
use siphon_shared::riffle::StreamConfig;

#[derive(Default)]
pub struct Lanes {
    video: Option<u16>,
    audio: Option<u16>,
    /// The configurations of the numbers that come next, oldest first.
    next: VecDeque<(u16, StreamConfig)>,
}

/// What to do with a packet.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// It belongs to what is playing.
    Play,
    /// It is the first of its track in another quality, with this
    /// configuration.
    Change(StreamConfig),
    /// It belongs to what is over, or to nothing.
    Drop,
}

impl Lanes {
    /// Whether anything is bound yet.
    pub const fn is_bound(&self) -> bool {
        self.video.is_some() || self.audio.is_some()
    }

    /// Takes both tracks from `lane` at once: the stream starts over.
    pub fn bind(&mut self, lane: u16) {
        self.video = Some(lane);
        self.audio = Some(lane);
        self.next.clear();
    }

    /// Another quality is about to begin under `lane`.
    pub fn announce(&mut self, lane: u16, config: StreamConfig) {
        self.next.push_back((lane, config));
    }

    /// Forgets what was announced: the player is leaving that place.
    pub fn forget_next(&mut self) {
        self.next.clear();
    }

    /// The configuration of a number whose first packet of some track is still
    /// to come.
    pub fn upcoming(&self, lane: u16) -> Option<&StreamConfig> {
        let next = self.next.iter().find(|(next, _)| *next == lane);
        next.map(|(_, config)| config)
    }

    /// Whether `lane` is the one that `class` is taken from.
    pub fn plays(&self, class: Class, lane: u16) -> bool {
        let bound = match class {
            Class::Video => self.video,
            Class::Audio => self.audio,
            Class::Probe => None,
        };
        bound == Some(lane)
    }

    /// Where a packet of `class` under `lane` goes. Asked in the order the
    /// packets are decoded.
    pub fn route(&mut self, class: Class, lane: u16) -> Route {
        if self.plays(class, lane) {
            return Route::Play;
        }
        let Some(index) = self.next.iter().position(|(next, _)| *next == lane) else {
            return Route::Drop;
        };
        // One that was replaced before it began is over.
        self.next.drain(..index);
        let config = self.next[0].1.clone();
        match class {
            Class::Video => self.video = Some(lane),
            Class::Audio => self.audio = Some(lane),
            Class::Probe => return Route::Drop,
        }
        if self.video == self.audio {
            self.next.pop_front();
        }
        Route::Change(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(sample_rate: u32) -> StreamConfig {
        StreamConfig {
            video: None,
            audio: Some(siphon_shared::riffle::AudioConfig {
                extradata: Vec::new(),
                timescale: 90_000,
                sample_rate,
                channels: 2,
                origin_ms: None,
            }),
        }
    }

    #[test]
    fn each_track_changes_at_its_own_first_packet() {
        let mut lanes = Lanes::default();
        assert_eq!(lanes.route(Class::Video, 0), Route::Drop, "not bound yet");
        lanes.bind(0);
        lanes.announce(4, config(1));
        assert_eq!(lanes.route(Class::Video, 0), Route::Play);
        assert_eq!(lanes.route(Class::Audio, 4), Route::Change(config(1)));
        assert_eq!(lanes.route(Class::Audio, 4), Route::Play);
        assert_eq!(lanes.route(Class::Audio, 0), Route::Drop);
        assert_eq!(lanes.route(Class::Video, 0), Route::Play);
        assert_eq!(lanes.route(Class::Video, 4), Route::Change(config(1)));
        assert_eq!(lanes.route(Class::Video, 0), Route::Drop);
        assert!(lanes.upcoming(4).is_none(), "both tracks are there");
    }

    #[test]
    fn a_change_that_is_overtaken_by_the_next_is_skipped() {
        let mut lanes = Lanes::default();
        lanes.bind(0);
        lanes.announce(1, config(1));
        lanes.announce(2, config(2));
        assert_eq!(lanes.route(Class::Audio, 1), Route::Change(config(1)));
        assert_eq!(lanes.route(Class::Video, 2), Route::Change(config(2)));
        assert_eq!(lanes.route(Class::Video, 1), Route::Drop);
        assert_eq!(lanes.route(Class::Audio, 1), Route::Play);
        assert_eq!(lanes.route(Class::Audio, 2), Route::Change(config(2)));
    }

    #[test]
    fn a_stream_that_starts_over_forgets_what_was_announced() {
        let mut lanes = Lanes::default();
        lanes.bind(0);
        lanes.announce(1, config(1));
        lanes.bind(0);
        assert_eq!(lanes.route(Class::Video, 1), Route::Drop);
    }
}
