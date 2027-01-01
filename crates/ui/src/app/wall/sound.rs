//! How loud each stream is, and which ones are heard.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::few::FewMap;
use siphon_shared::settings::ClientSettings;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::app::sound::Outputs;

/// How long a volume has to stay the same before it is written to disk.
const VOLUME_REST: Duration = Duration::from_millis(400);

/// The sound of the streams, by channel id.
#[derive(Clone)]
pub(in crate::app) struct Mixer {
    pub(in crate::app) muted: RwSignal<FewMap<u64, bool>, LocalStorage>,
    pub(in crate::app) solo: RwSignal<FewMap<u64, bool>, LocalStorage>,
    /// The volume of each stream that is or was on the wall.
    pub(in crate::app) gain: RwSignal<FewMap<u64, f32>, LocalStorage>,
    pub(in crate::app) pan: RwSignal<FewMap<u64, f32>, LocalStorage>,
    /// The volumes set by hand that are not in the settings file yet, in the
    /// order they were set, and when the last one was.
    unsaved: Rc<RefCell<(Vec<u64>, Option<Instant>)>>,
    /// The devices sound can go to.
    pub(in crate::app) outputs: Outputs,
    settings: RwSignal<ClientSettings, LocalStorage>,
}

impl Mixer {
    pub(super) fn new(settings: RwSignal<ClientSettings, LocalStorage>) -> Self {
        Self {
            muted: RwSignal::new_local(FewMap::new()),
            solo: RwSignal::new_local(FewMap::new()),
            gain: RwSignal::new_local(FewMap::new()),
            pan: RwSignal::new_local(FewMap::new()),
            unsaved: Rc::new(RefCell::new((Vec::new(), None))),
            outputs: Outputs::new(),
            settings,
        }
    }

    pub(in crate::app) fn toggle_mute(&self, id: u64) {
        self.muted
            .update(|map| *map.get_or_insert_with(id, || false) ^= true);
    }

    pub(super) fn is_muted(&self, id: u64) -> bool {
        self.muted
            .with_untracked(|map| map.get(&id).copied().unwrap_or(false))
    }

    /// Sets a stream's volume by hand, which also unmutes it.
    pub(in crate::app) fn set_volume(&self, id: u64, gain: f32) {
        if self.is_muted(id) {
            self.toggle_mute(id);
        }
        self.set_gain(id, gain);
        let mut unsaved = self.unsaved.borrow_mut();
        unsaved.0.retain(|other| *other != id);
        unsaved.0.push(id);
        unsaved.1 = Some(Instant::now());
    }

    /// Writes the volumes set by hand to the settings file.
    pub(in crate::app) fn save_volumes(&self) {
        let (ids, _) = std::mem::take(&mut *self.unsaved.borrow_mut());
        if ids.is_empty() {
            return;
        }
        crate::settings::update(self.settings, |settings| {
            for id in ids {
                settings.remember_volume(id, (self.gain_for(id) * 100.0).round() as u16);
            }
        });
    }

    /// The same once the slider has rested, so that a drag writes the file once.
    pub(in crate::app) fn save_rested_volumes(&self) {
        let changed = self.unsaved.borrow().1;
        if changed.is_some_and(|at| at.elapsed() >= VOLUME_REST) {
            self.save_volumes();
        }
    }

    /// Gives a stream the volume its channel had last. It keeps that one from
    /// then on, whatever is set on another stream.
    pub(in crate::app) fn recall_volume(&self, id: u64) {
        if self.gain.with_untracked(|map| map.contains_key(&id)) {
            return;
        }
        let percent = self.settings.with_untracked(|settings| settings.volume(id));
        self.set_gain(id, f32::from(percent) / 100.0);
    }

    pub(in crate::app) fn toggle_solo(&self, id: u64) {
        let soloed = self.solo.get_untracked().get(&id).copied().unwrap_or(false);
        self.solo.update(|map| {
            if soloed {
                map.remove(&id);
            } else {
                map.insert(id, true);
            }
        });
    }

    fn set_gain(&self, id: u64, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 4.0)
        } else {
            1.0
        };
        self.gain.update(|map| {
            map.insert(id, gain);
        });
    }

    pub(in crate::app) fn set_pan(&self, id: u64, pan: f32) {
        let pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.pan.update(|map| {
            map.insert(id, pan);
        });
    }

    pub(in crate::app) fn gain_for(&self, id: u64) -> f32 {
        self.gain.get_untracked().get(&id).copied().unwrap_or(1.0)
    }

    pub(in crate::app) fn pan_for(&self, id: u64) -> f32 {
        self.pan.get_untracked().get(&id).copied().unwrap_or(0.0)
    }

    /// Makes `to` as silent, and as much the only one heard, as `from` is.
    pub(super) fn hand_over(&self, from: u64, to: u64) {
        for map in [self.muted, self.solo] {
            if map.with_untracked(|map| map.get(&from).copied().unwrap_or(false)) {
                map.update(|map| *map.get_or_insert_with(to, || true) = true);
            }
        }
    }

    /// Gives the solo of a primary stream to the one of the `pair` that takes its
    /// place.
    pub(super) fn pass_solo(&self, primary: &[u64], pair: (u64, u64)) {
        let heir = self
            .solo
            .with_untracked(|solo| solo_heir(primary, |id| solo.contains_key(&id), pair));
        if let Some((from, to)) = heir {
            self.solo.update(|solo| {
                solo.remove(&from);
                solo.insert(to, true);
            });
        }
    }

    /// Drops what was set for a stream that has left the wall.
    pub(super) fn forget(&self, id: u64) {
        for map in [self.muted, self.solo] {
            map.update(|map| {
                map.remove(&id);
            });
        }
        self.save_volumes();
        for map in [self.gain, self.pan] {
            map.update(|map| {
                map.remove(&id);
            });
        }
    }

    /// The ones of `members` that are heard: unmuted, and the soloed ones alone
    /// while there are any (DAW mixer routing).
    pub(super) fn audible(&self, members: &[u64]) -> Vec<u64> {
        let muted = self.muted.get_untracked();
        let solo = self.solo.get_untracked();
        let any_solo = members
            .iter()
            .any(|member| solo.get(member).copied().unwrap_or(false));
        members
            .iter()
            .copied()
            .filter(|member| {
                !muted.get(member).copied().unwrap_or(false)
                    && (!any_solo || solo.get(member).copied().unwrap_or(false))
            })
            .collect()
    }
}

/// Which stream of a `pair` that trades places gives its solo to which: a primary
/// one to the one that takes its place.
fn solo_heir(
    primary: &[u64],
    soloed: impl Fn(u64) -> bool,
    (a, b): (u64, u64),
) -> Option<(u64, u64)> {
    let (from, to) = if primary.contains(&a) { (a, b) } else { (b, a) };
    let takes_place = primary.contains(&from) && !primary.contains(&to);
    (takes_place && soloed(from) && !soloed(to)).then_some((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_solo_goes_to_the_stream_that_takes_the_primary_place() {
        let heir = |soloed: &[u64], pair| solo_heir(&[1, 2], |id| soloed.contains(&id), pair);
        assert_eq!(heir(&[1], (5, 1)), Some((1, 5)));
        assert_eq!(heir(&[1], (1, 5)), Some((1, 5)));
        assert_eq!(heir(&[2], (5, 1)), None, "another one is heard");
        assert_eq!(heir(&[5], (5, 1)), None, "it has it already");
        assert_eq!(heir(&[1, 5], (5, 1)), None);
        assert_eq!(heir(&[1], (1, 2)), None, "both stay primary");
    }
}
