//! Where somebody stopped watching past broadcasts, to go on from there.
//!
//! It belongs to the person at a window, like its settings, but changes with every
//! VOD that plays, so it has a file of its own.

use std::num::NonZeroU64;
use std::path::Path;

use sonic_rs::Deserialize;
use sonic_rs::Serialize;

use crate::store;

/// The file under the app id's configuration directory.
const FILE: &str = "places.json";

/// How many broadcasts are remembered. Twitch deletes most VODs within two months.
const MOST: usize = 500;

/// Less than this from the start is no place to go on from.
const BEGUN_MS: u64 = 15_000;

/// With less than this left, all of it was watched.
const LEFT_MS: u64 = 30_000;

/// How much of a VOD or recording was watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watched {
    /// Up to this many milliseconds after its start.
    Part(u64),
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    broadcast: NonZeroU64,
    /// In milliseconds since the broadcast began, which its VOD and every
    /// recording of it count alike.
    at_ms: u64,
}

/// The place in each broadcast, the one noted last at the end.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Places {
    places: Vec<Place>,
}

impl Places {
    /// How much was watched of what plays from `start_ms` to `end_ms` of a
    /// broadcast. `None` when nothing was.
    #[must_use]
    pub fn watched(&self, broadcast: NonZeroU64, start_ms: u64, end_ms: u64) -> Option<Watched> {
        let place = self.places.iter().find(|at| at.broadcast == broadcast)?;
        let after_ms = place.at_ms.checked_sub(start_ms)?;
        if after_ms < BEGUN_MS {
            None
        } else if place.at_ms.saturating_add(LEFT_MS) > end_ms {
            Some(Watched::All)
        } else {
            Some(Watched::Part(after_ms))
        }
    }

    /// Notes the place in what plays from `start_ms`, and says whether that changed
    /// anything. Its first moments change nothing, so that a look at a broadcast
    /// does not lose the place in it.
    pub fn note(&mut self, broadcast: NonZeroU64, start_ms: u64, at_ms: u64) -> bool {
        let place = Place { broadcast, at_ms };
        if at_ms < start_ms.saturating_add(BEGUN_MS) || self.places.last() == Some(&place) {
            return false;
        }
        self.places.retain(|other| other.broadcast != broadcast);
        self.places.push(place);
        let over = self.places.len().saturating_sub(MOST);
        self.places.drain(..over);
        true
    }
}

/// Reads the places of one app id. A file that cannot be read is as good as none.
#[must_use]
pub fn load(app_id: &str) -> Places {
    load_from(&store::path(app_id, FILE))
}

fn load_from(path: &Path) -> Places {
    match store::read(path) {
        Ok(places) => places.unwrap_or_default(),
        Err(error) => {
            tracing::warn!(target: "settings", "{path:?} was not used: {error}");
            Places::default()
        }
    }
}

/// Writes the places of one app id, replacing the file.
pub fn save(app_id: &str, places: &Places) -> Result<(), store::StoreError> {
    store::write(&store::path(app_id, FILE), places)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    fn id(id: u64) -> NonZeroU64 {
        NonZeroU64::new(id).expect("an id")
    }

    #[test]
    fn a_broadcast_goes_on_where_it_was_left() {
        let mut places = Places::default();
        assert_eq!(places.watched(id(1), 0, 3 * HOUR), None);
        assert!(places.note(id(1), 0, HOUR));
        assert_eq!(
            places.watched(id(1), 0, 3 * HOUR),
            Some(Watched::Part(HOUR))
        );
        assert_eq!(places.watched(id(2), 0, 3 * HOUR), None);
        assert!(!places.note(id(1), 0, HOUR), "nothing new");
    }

    #[test]
    fn a_short_look_keeps_the_place() {
        let mut places = Places::default();
        places.note(id(1), 0, HOUR);
        assert!(!places.note(id(1), 0, 5_000));
        assert_eq!(
            places.watched(id(1), 0, 3 * HOUR),
            Some(Watched::Part(HOUR))
        );
    }

    #[test]
    fn what_was_watched_to_its_end_starts_over() {
        let mut places = Places::default();
        places.note(id(1), 0, HOUR - 10_000);
        assert_eq!(places.watched(id(1), 0, HOUR), Some(Watched::All));
        // A broadcast that went on since has more to watch.
        assert_eq!(
            places.watched(id(1), 0, 2 * HOUR),
            Some(Watched::Part(HOUR - 10_000))
        );
    }

    #[test]
    fn a_recording_shares_the_place_of_its_broadcast() {
        let mut places = Places::default();
        places.note(id(1), 0, 2 * HOUR);
        let recording = |start, end| places.watched(id(1), start, end);
        assert_eq!(recording(HOUR, 3 * HOUR), Some(Watched::Part(HOUR)));
        assert_eq!(recording(0, HOUR), Some(Watched::All));
        assert_eq!(recording(2 * HOUR + 1, 3 * HOUR), None, "it starts later");
    }

    #[test]
    fn the_oldest_places_are_forgotten() {
        let mut places = Places::default();
        let most = MOST as u64;
        for broadcast in 1..=most {
            places.note(id(broadcast), 0, HOUR);
        }
        places.note(id(1), 0, 2 * HOUR);
        places.note(id(most + 1), 0, HOUR);
        assert_eq!(places.places.len(), MOST);
        assert!(places.watched(id(1), 0, 3 * HOUR).is_some(), "used since");
        assert!(places.watched(id(2), 0, 3 * HOUR).is_none());
    }

    #[test]
    fn places_outlive_the_program() {
        let path = std::env::temp_dir().join(format!("siphon-places-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_from(&path), Places::default());
        let mut places = Places::default();
        places.note(id(u64::MAX), 0, HOUR);
        store::write(&path, &places).expect("write");
        assert_eq!(load_from(&path), places);
        std::fs::write(&path, "{ not json").expect("write");
        assert_eq!(load_from(&path), Places::default());
        std::fs::remove_file(&path).expect("cleanup");
    }
}
