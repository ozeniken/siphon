//! Full screen and the mini player.

use std::cell::Cell;
use std::rc::Rc;

use siphon_shared::settings::ClientSettings;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::app::mini::MiniPlayer;

#[derive(Clone)]
pub(in crate::app) struct ScreenUse {
    /// The stream whose video fills the screen.
    pub(in crate::app) filled: RwSignal<Option<u64>, LocalStorage>,
    /// Whether all of them did before it.
    pub(in crate::app) back_to_all: Rc<Cell<bool>>,
    /// Whether leaving full screen should maximize the window again.
    pub(in crate::app) restore_maximized: Rc<Cell<bool>>,
    /// The window as a small player above all others.
    pub(in crate::app) mini: MiniPlayer,
    /// The stream it shows.
    pub(in crate::app) mini_stream: RwSignal<Option<u64>, LocalStorage>,
}

impl ScreenUse {
    pub(super) fn new(settings: RwSignal<ClientSettings, LocalStorage>) -> Self {
        Self {
            filled: RwSignal::new_local(None),
            back_to_all: Rc::default(),
            restore_maximized: Rc::default(),
            mini: MiniPlayer::new(settings),
            mini_stream: RwSignal::new_local(None),
        }
    }

    /// Gives what `from` has to itself to `to`.
    pub(super) fn hand_over(&self, from: u64, to: u64) {
        for shown in [self.filled, self.mini_stream] {
            if shown.get_untracked() == Some(from) {
                shown.set(Some(to));
            }
        }
    }
}
