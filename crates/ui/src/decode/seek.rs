//! How far a player's seek is.

use std::time::Instant;

/// The steps of a seek, in the order they are taken.
///
/// A jump in what the player still has begins with [`Self::Landing`]. Another
/// configuration for the same place goes back to there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Seek {
    /// None is under way.
    #[default]
    Done,
    /// The daemon was asked. What arrives is held until it answers.
    Asked { since: Instant },
    /// It answered. Packets are from the old place until the configuration of the
    /// restarted lane.
    Restarting { start_ms: i64, left: Left },
    /// The clock is to be anchored: the media begins at `start_ms`.
    Landing { start_ms: i64, left: Left },
    /// The clock runs, and what is before the target is left out.
    Reaching(Left),
}

/// The targets, in broadcast milliseconds, that the picture and the sound have
/// not reached. They reach them at different times. Without one of the two in the
/// stream, its target stays, and nothing asks for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Left {
    picture_ms: Option<i64>,
    sound_ms: Option<i64>,
}

impl Seek {
    /// The daemon was asked now.
    pub fn ask() -> Self {
        Self::Asked {
            since: Instant::now(),
        }
    }

    /// The media for `target_ms` begins at `start_ms`.
    pub const fn land(target_ms: i64, start_ms: i64) -> Self {
        let left = Left {
            picture_ms: Some(target_ms),
            sound_ms: Some(target_ms),
        };
        Self::Landing { start_ms, left }
    }

    pub const fn asked_since(self) -> Option<Instant> {
        match self {
            Self::Asked { since } => Some(since),
            _ => None,
        }
    }

    /// Whether what arrives is from the old place.
    pub const fn awaits_config(self) -> bool {
        matches!(self, Self::Restarting { .. })
    }

    /// Whether the clock has to be anchored first.
    pub const fn awaits_anchor(self) -> bool {
        matches!(self, Self::Restarting { .. } | Self::Landing { .. })
    }

    /// The restarted lane's configuration is still to come.
    pub const fn await_config(&mut self) {
        if let Self::Landing { start_ms, left } = *self {
            *self = Self::Restarting { start_ms, left };
        }
    }

    pub const fn config_came(&mut self) {
        if let Self::Restarting { start_ms, left } = *self {
            *self = Self::Landing { start_ms, left };
        }
    }

    /// The clock lost its place on the broadcast's timeline. The targets hold if
    /// it can be anchored again at `start_ms`.
    pub fn lose_clock(&mut self, start_ms: Option<i64>) {
        let left = match *self {
            Self::Done => Left::default(),
            Self::Reaching(left) => left,
            // It is still to be anchored anyway.
            _ => return,
        };
        *self = start_ms.map_or(Self::Done, |start_ms| Self::Landing { start_ms, left });
    }

    /// Where the media begins, for the clock to be anchored now. `None` when it
    /// is already.
    pub const fn anchor(&mut self) -> Option<i64> {
        let Self::Landing { start_ms, left } = *self else {
            return None;
        };
        *self = Self::Reaching(left);
        Some(start_ms)
    }

    /// Whether a picture at `at_ms` is before the target. The first that is not
    /// ends this for the picture.
    pub fn skips_picture(&mut self, at_ms: i64) -> bool {
        self.skips(at_ms, |left| &mut left.picture_ms)
    }

    /// The same for sound that plays up to `end_ms`.
    pub fn skips_sound(&mut self, end_ms: i64) -> bool {
        self.skips(end_ms.saturating_sub(1), |left| &mut left.sound_ms)
    }

    fn skips(&mut self, at_ms: i64, target: impl Fn(&mut Left) -> &mut Option<i64>) -> bool {
        let Self::Reaching(left) = self else {
            return false;
        };
        let target = target(left);
        if target.is_some_and(|target| at_ms < target) {
            return true;
        }
        *target = None;
        if *left == Left::default() {
            *self = Self::Done;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_and_the_sound_reach_the_target_on_their_own() {
        let mut seek = Seek::land(1_500, 1_000);
        assert!(!seek.skips_picture(0), "no time means anything yet");
        assert_eq!(seek.anchor(), Some(1_000));
        assert_eq!(seek.anchor(), None, "once");
        assert!(seek.skips_sound(1_500), "it ends where the target begins");
        assert!(!seek.skips_sound(1_501));
        assert!(!seek.skips_sound(1_000), "only up to the first");
        assert!(seek.skips_picture(1_499));
        assert!(!seek.skips_picture(1_500));
        assert_eq!(seek, Seek::Done);
    }

    #[test]
    fn what_arrives_before_the_configuration_is_from_the_old_place() {
        let mut seek = Seek::land(1_500, 1_000);
        seek.await_config();
        assert!(seek.awaits_config() && seek.awaits_anchor());
        assert_eq!(seek.anchor(), None);
        seek.config_came();
        assert_eq!(seek, Seek::land(1_500, 1_000));
    }

    #[test]
    fn a_lost_clock_keeps_what_is_left_if_it_comes_back() {
        let mut seek = Seek::land(1_500, 1_000);
        seek.lose_clock(None);
        assert_eq!(seek, Seek::land(1_500, 1_000), "it had none yet");
        seek.anchor();
        assert!(!seek.skips_sound(1_600));
        seek.lose_clock(Some(1_200));
        assert_eq!(seek.anchor(), Some(1_200));
        assert!(!seek.skips_sound(1_300), "the sound was there");
        assert!(seek.skips_picture(1_400));
        seek.lose_clock(None);
        assert_eq!(seek, Seek::Done);
        seek.lose_clock(Some(1_200));
        assert_eq!(seek.anchor(), Some(1_200));
        assert!(!seek.skips_picture(0));
        assert_eq!(seek, Seek::Done);
    }
}
