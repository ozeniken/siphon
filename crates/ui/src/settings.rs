//! The settings this client keeps for itself.
//!
//! One document (`ui.json`) holds the display preferences, the notification
//! policy and the per-channel switches; the renderer reads a `Copy` projection,
//! the preferences section writes the display part, and the notification
//! decision reads the rest. They describe the person and the screen, not the
//! daemon, so a second UI attached to the same daemon is free to differ.

use std::rc::Rc;

use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::RenderSettings;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::presets::Library;
use crate::service::APP_ID;

/// The settings a window is presented with.
pub struct Display {
    settings: RwSignal<ClientSettings, LocalStorage>,
    presets: Rc<Library>,
}

impl Display {
    /// The settings stored for this client, or the defaults on a first run.
    pub fn load() -> Rc<Self> {
        let settings = siphon_shared::settings::load(APP_ID);
        Rc::new(Self {
            settings: RwSignal::new_local(settings),
            presets: Rc::new(Library::open(siphon_shared::store::config_dir(APP_ID))),
        })
    }

    /// The video presets the settings choose from.
    #[must_use]
    pub const fn presets(&self) -> &Rc<Library> {
        &self.presets
    }

    /// The preset a stream is drawn with now: the main one for the wall's main
    /// stream, the cheap one for the tiles beside it.
    #[cfg(video_backend)]
    #[must_use]
    pub fn preset(&self, main: bool) -> siphon_shared::settings::PresetRef {
        self.settings.with_untracked(|settings| {
            if main {
                settings.video_preset.clone()
            } else {
                settings.tile_preset.clone()
            }
        })
    }

    /// The one handle to the document, shared with the RPC state so both write
    /// the same value and one `save` covers every change.
    #[must_use]
    pub const fn settings(&self) -> RwSignal<ClientSettings, LocalStorage> {
        self.settings
    }

    /// The settings as the renderer reads them.
    ///
    /// Untracked on purpose: the renderer is not a reactive scope, and a read
    /// there must neither subscribe anything nor re-run a frame.
    #[must_use]
    pub fn present(&self) -> RenderSettings {
        self.settings.with_untracked(ClientSettings::render)
    }
}

/// Mutates the client settings, then writes the whole document.
///
/// The document is small and rewritten whole: a field-by-field save would need
/// one path per switch and could still lose a concurrent one.
pub fn update(
    settings: RwSignal<ClientSettings, LocalStorage>,
    change: impl FnOnce(&mut ClientSettings),
) {
    let mut document = settings.get_untracked();
    change(&mut document);
    settings.set(document.clone());
    if let Err(error) = siphon_shared::settings::save(APP_ID, &document) {
        tracing::warn!(target: "settings", "could not save settings: {error}");
    }
}
