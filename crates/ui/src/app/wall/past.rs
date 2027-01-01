//! The past broadcast that plays in place of the live streams.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::places::Places;
use siphon_shared::riffle::APP_ID;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::app::save_part::Picked;
use crate::app::vods::PastBroadcast;

/// How often the place in a past broadcast is written to disk while it plays.
const PLACE_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(in crate::app) struct PastPlay {
    /// The one that plays. The live streams come back once it is closed.
    pub(in crate::app) playing: RwSignal<Option<PastBroadcast>, LocalStorage>,
    /// Where it is, in broadcast milliseconds: a new connection plays on from
    /// there.
    pub(in crate::app) at: Rc<Cell<u64>>,
    /// The part of it to save as a file.
    pub(in crate::app) part: Picked,
    /// Where each past broadcast goes on.
    pub(in crate::app) places: RwSignal<Places, LocalStorage>,
    /// When that was last written down.
    noted: Rc<Cell<Option<Instant>>>,
}

impl PastPlay {
    pub(super) fn new() -> Self {
        Self {
            playing: RwSignal::new_local(None),
            at: Rc::default(),
            part: Picked::new(),
            places: RwSignal::new_local(siphon_shared::places::load(APP_ID)),
            noted: Rc::default(),
        }
    }

    /// The channel of the one that plays. Read without subscribing.
    pub(super) fn channel(&self) -> Option<u64> {
        self.playing
            .with_untracked(|past| past.as_ref().map(PastBroadcast::channel))
    }

    /// Writes down where the past broadcast is.
    pub(in crate::app) fn note(&self) {
        let of = self.playing.with_untracked(|past| {
            let past = past.as_ref()?;
            Some((past.stream_id(), past.start_ms))
        });
        let Some((broadcast, start_ms)) = of else {
            return;
        };
        self.noted.set(Some(Instant::now()));
        let mut places = self.places.get_untracked();
        if places.note(broadcast, start_ms, self.at.get()) {
            if let Err(error) = siphon_shared::places::save(APP_ID, &places) {
                tracing::warn!(target: "settings", "could not save the place: {error}");
            }
            self.places.set(places);
        }
    }

    /// The same every [`PLACE_EVERY`]: nothing says that Siphon will be closed
    /// properly.
    pub(in crate::app) fn keep(&self) {
        let noted = self.noted.get();
        if noted.is_none_or(|at| at.elapsed() >= PLACE_EVERY) {
            self.note();
        }
    }
}
