//! The settings a client keeps for itself.
//!
//! These are per-client, not per-daemon: a display setting belongs to the
//! screen the window is on, and a notification switch belongs to the person
//! looking at it, so two UIs attached to one daemon must be able to differ.
//! That is why they live in their own file instead of the daemon's config,
//! which travels with the broadcast setup rather than with a display.
//!
//! Notification policy lives here too. The daemon publishes transitions
//! (`StreamEvent`); the switches, the word filter and the mute window that
//! decide whether a transition becomes a toast are the client's.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::Path;
use std::path::PathBuf;

use sonic_rs::Deserialize;
use sonic_rs::Serialize;

use crate::riffle::protocol::QualityRef;
use crate::riffle::protocol::QualityView;
use crate::riffle::quic::Pin;
use crate::store;

/// The file under the app id's configuration directory.
pub const FILE: &str = "ui.json";

/// How a chain asks the display for high dynamic range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HdrMode {
    /// Leave the display in SDR. The switch in Preferences writes this when it
    /// is turned off, for a display left in HDR that something cannot capture
    /// from.
    Off,
    /// Use PQ/Rec.2020 when the display already reports HDR for this output.
    /// The default: the interface is then graded to the display instead of being
    /// handed to the compositor's SDR-in-HDR mapping.
    #[default]
    Auto,
    /// Use PQ/Rec.2020 regardless. Windows maps it to SDR on a display that is
    /// not in HDR. Only on Windows, like the other two.
    On,
}

impl HdrMode {
    /// Every mode with the label the settings select shows, in display
    /// order.
    pub const OPTIONS: [(Self, &'static str); 3] =
        [(Self::Off, "Off"), (Self::Auto, "Auto"), (Self::On, "On")];

    /// The label the settings select shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Auto => "Auto",
            Self::On => "On",
        }
    }

    /// The mode a select label names, or `None` for a label this build
    /// never offered (never a silent fallback to a default).
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        Self::OPTIONS
            .iter()
            .find(|(_, text)| *text == label)
            .map(|(mode, _)| *mode)
    }
}

/// The recording/watch quality this client asks for by default.
///
/// A human-facing height, not a Twitch variant id: `Source` asks for no
/// preference (the daemon's default variant), and a height sends the
/// `<height>p` token the daemon's `choose_variant` resolves to the best
/// variant at or below that height. Persisted per client, unlike the
/// daemon's recording directory, which is a path on the daemon machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PreferredQuality {
    /// Best available.
    #[default]
    Source,
    P1440,
    P1080,
    P720,
    P480,
}

impl PreferredQuality {
    /// Every quality with the label the settings select shows, in display
    /// order.
    pub const OPTIONS: [(Self, &'static str); 5] = [
        (Self::Source, "Source"),
        (Self::P1440, "1440p"),
        (Self::P1080, "1080p"),
        (Self::P720, "720p"),
        (Self::P480, "480p"),
    ];

    /// The label the settings select shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Source => "Source",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
        }
    }

    /// The quality a select label names, or `None` for a label this build
    /// never offered (never a silent fallback to a default).
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        Self::OPTIONS
            .iter()
            .find(|(_, text)| *text == label)
            .map(|(quality, _)| *quality)
    }

    /// The height cap in pixels, or `None` for source.
    #[must_use]
    pub const fn height(self) -> Option<NonZeroU16> {
        match self {
            Self::Source => None,
            Self::P1440 => NonZeroU16::new(1440),
            Self::P1080 => NonZeroU16::new(1080),
            Self::P720 => NonZeroU16::new(720),
            Self::P480 => NonZeroU16::new(480),
        }
    }

    /// The quality a request asks for: the height cap, or `None` for source
    /// (the daemon's own default).
    #[must_use]
    pub fn quality_ref(self) -> Option<QualityRef> {
        self.height().map(QualityRef::Height)
    }

    /// The one of a broadcast's `offered` qualities the daemon chooses for
    /// [`quality_ref`](Self::quality_ref): the best at or below the cap, or the
    /// smallest when all are above it.
    #[must_use]
    pub fn choose(self, offered: &[QualityView]) -> Option<&QualityView> {
        let Some(cap) = self.height() else {
            return offered.first();
        };
        // The first of equals: `offered` is best first.
        let tallest = offered
            .iter()
            .rev()
            .filter(|quality| quality.height <= cap)
            .max_by_key(|quality| quality.height);
        tallest.or_else(|| offered.iter().min_by_key(|quality| quality.height))
    }
}

/// The video preset a picture is drawn with: one built into this program, or
/// one of the person's own `presets/<name>.conf` files.
///
/// Written as one word. The built-in names are mpv's profile names, so a file
/// cannot take one of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum PresetRef {
    Fast,
    Default,
    HighQuality,
    /// The file's name, without `.conf`.
    File(String),
}

impl PresetRef {
    /// The presets every installation has.
    pub const BUILT_IN: [Self; 3] = [Self::Fast, Self::Default, Self::HighQuality];

    /// The name in `ui.json` and after `profile=`.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Fast => "fast",
            Self::Default => "default",
            Self::HighQuality => "high-quality",
            Self::File(name) => name,
        }
    }

    /// The name a menu shows.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Fast => "Fast",
            Self::Default => "Default",
            Self::HighQuality => "High quality",
            Self::File(name) => name,
        }
    }
}

impl From<String> for PresetRef {
    fn from(name: String) -> Self {
        Self::BUILT_IN
            .into_iter()
            .find(|preset| preset.name() == name)
            .unwrap_or(Self::File(name))
    }
}

impl From<PresetRef> for String {
    fn from(preset: PresetRef) -> Self {
        preset.name().to_owned()
    }
}

/// The part of the settings the renderer reads, by value.
///
/// Kept `Copy` so the window can hand it to the renderer without lending the
/// whole document, which is the reason the old settings type was `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderSettings {
    pub hdr: HdrMode,
    pub tearing: bool,
}

/// Where a click on a notification opens the channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OpenIn {
    /// Its page on twitch.tv, in the default browser.
    #[default]
    Twitch,
    /// This program's window.
    Siphon,
}

impl OpenIn {
    /// Every choice with the label the settings select shows, in display order.
    pub const OPTIONS: [(Self, &'static str); 2] =
        [(Self::Twitch, "Twitch"), (Self::Siphon, "Siphon")];

    /// The label the settings select shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::Siphon => "Siphon",
        }
    }

    /// The choice a select label names.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        Self::OPTIONS
            .iter()
            .find(|(_, text)| *text == label)
            .map(|(choice, _)| *choice)
    }
}

/// Notification policy: the global switches, the word filter and the mute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Notifications {
    /// Play a sound with a toast.
    pub sound: bool,
    /// Notify when a followed channel changes its title or game.
    pub title_changes: bool,
    /// Notify when somebody in chat names the account or answers it.
    pub mentions: bool,
    /// Where a click on a notification goes.
    pub open_in: OpenIn,
    /// A title containing one of these is not notified.
    pub filtered_words: Vec<String>,
    /// How long after a stream ends its title/game notices stay muted: the
    /// churn around the end of a broadcast is noise, going live again is not.
    pub mute_after_stream_down_secs: u64,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            sound: true,
            title_changes: true,
            mentions: true,
            open_in: OpenIn::default(),
            filtered_words: vec!["offline".to_owned()],
            mute_after_stream_down_secs: 600,
        }
    }
}

/// What this client remembers about one followed channel.
///
/// Keyed by Twitch's channel id, so it survives a rename and means the same
/// thing on every connection. Only a deviation from the defaults is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ChannelPrefs {
    /// Notify when this channel goes live.
    pub notify_live: bool,
    /// Notify when its title or game changes.
    pub notify_titles: bool,
    /// Play a sound with this channel's toasts, unless all are silent.
    pub sound: bool,
    /// Keep it above the sort, whatever the sort says.
    pub pinned: bool,
    /// How loud its stream plays, in percent, once somebody has set it.
    pub volume: Option<u16>,
    /// How many seconds behind live its stream is kept. Without one it is as
    /// close as it gets.
    pub live_target: Option<u8>,
}

impl Default for ChannelPrefs {
    fn default() -> Self {
        Self {
            notify_live: true,
            notify_titles: true,
            sound: true,
            pinned: false,
            volume: None,
            live_target: None,
        }
    }
}

/// The id of one [`Connection`]: built in, or derived from a remote
/// endpoint's text so it survives restarts and re-pairs. Serializes to
/// the exact strings older files carry (`local`, `remote-<8 hex>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ConnectionId {
    Local,
    /// FNV-1a (truncated to 32 bits) over the endpoint text.
    Remote(u32),
}

impl ConnectionId {
    /// A short, stable id for one remote endpoint: FNV-1a over its text,
    /// so the id in `activeConnection` survives a restart and a re-pair.
    #[must_use]
    pub fn remote_for(endpoint: &str) -> Self {
        Self::Remote((crate::fnv1a(endpoint.as_bytes()) & 0xffff_ffff) as u32)
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => formatter.write_str("local"),
            Self::Remote(hash) => write!(formatter, "remote-{hash:08x}"),
        }
    }
}

impl From<ConnectionId> for String {
    fn from(id: ConnectionId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for ConnectionId {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text == "local" {
            return Ok(Self::Local);
        }
        let hash = text
            .strip_prefix("remote-")
            .ok_or("a connection id is `local` or `remote-<8 hex>`")?;
        u32::from_str_radix(hash, 16)
            .map(Self::Remote)
            .map_err(|_| "a connection id's hash is 8 hex characters")
    }
}

/// One daemon this client can talk to.
///
/// `Local` is this install's pipe or socket. `Remote` is a network daemon;
/// `fingerprint` is the key remembered from enrollment, and the connection is
/// refused when it does not match. `id` is stable across renames and is what
/// `active_connection` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Connection {
    Local {
        id: ConnectionId,
        label: String,
    },
    Remote {
        id: ConnectionId,
        /// `host:port`.
        endpoint: String,
        /// Pinned server key, as printed by the daemon at enrollment.
        fingerprint: Pin,
        label: String,
    },
}

impl Connection {
    #[must_use]
    pub const fn id(&self) -> &ConnectionId {
        match self {
            Self::Local { id, .. } | Self::Remote { id, .. } => id,
        }
    }

    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Local { label, .. } | Self::Remote { label, .. } => label,
        }
    }

    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }
}

impl Default for Connection {
    fn default() -> Self {
        Self::Local {
            id: ConnectionId::Local,
            label: "this machine".to_owned(),
        }
    }
}

/// This client's chat display preferences: presentational only, so they
/// live here rather than in the daemon's config (which owns what the daemon
/// resolves, like third-party emotes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ChatClientPrefs {
    /// Show a timestamp on each chat message.
    pub show_timestamps: bool,
    pub seven_tv_badges: bool,
    pub seven_tv_paints: bool,
    /// Show repeated timeouts of one person as one line.
    pub collapse_timeouts: bool,
    /// Leave out a message that says nearly what its sender just said.
    pub hide_repeats: bool,
    /// Leave out the people the account has blocked on Twitch.
    pub hide_blocked: bool,
    /// Say which emotes a channel adds and removes.
    pub emote_changes: bool,
    /// The bar above the chat shows only its one line.
    pub bar_collapsed: bool,
}

impl Default for ChatClientPrefs {
    fn default() -> Self {
        Self {
            show_timestamps: true,
            seven_tv_badges: true,
            seven_tv_paints: true,
            collapse_timeouts: true,
            hide_repeats: true,
            hide_blocked: true,
            emote_changes: true,
            bar_collapsed: false,
        }
    }
}

/// Where the mini player was put, and how large it was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MiniFrame {
    /// In physical pixels of the desktop. `None` where the desktop places
    /// windows itself.
    pub position: Option<(i32, i32)>,
    /// In CSS pixels, like `height`.
    pub width: u16,
    pub height: u16,
}

/// How fast a stream plays, in hundredths of normal speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "u16", into = "u16")]
pub struct Speed(u16);

impl Speed {
    pub const FASTEST: Self = Self(800);
    pub const NORMAL: Self = Self(100);
    pub const SLOWEST: Self = Self(50);

    /// The nearest speed there is to `factor` times normal.
    #[must_use]
    // The cast saturates, and what is out of range is brought into it.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn of(factor: f64) -> Self {
        Self::from((factor * 100.0).round() as u16)
    }

    /// Media seconds per second.
    #[must_use]
    pub fn factor(self) -> f64 {
        f64::from(self.0) / 100.0
    }
}

impl From<u16> for Speed {
    fn from(hundredths: u16) -> Self {
        Self(hundredths.clamp(Self::SLOWEST.0, Self::FASTEST.0))
    }
}

impl From<Speed> for u16 {
    fn from(speed: Speed) -> Self {
        speed.0
    }
}

impl std::fmt::Display for Speed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}×", self.factor())
    }
}

/// How large the window's text is, in percent of its normal size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "u16", into = "u16")]
pub struct TextSize(u16);

impl TextSize {
    pub const NORMAL: Self = Self(100);
    /// Every size there is, smallest first.
    pub const STEPS: [Self; 8] = [
        Self(80),
        Self(90),
        Self::NORMAL,
        Self(110),
        Self(125),
        Self(150),
        Self(175),
        Self(200),
    ];

    /// The next size up, or `None` at the largest.
    #[must_use]
    pub fn larger(self) -> Option<Self> {
        Self::STEPS.into_iter().find(|step| *step > self)
    }

    /// The next size down, or `None` at the smallest.
    #[must_use]
    pub fn smaller(self) -> Option<Self> {
        Self::STEPS.into_iter().rev().find(|step| *step < self)
    }

    /// What a length of text is multiplied by.
    #[must_use]
    pub fn factor(self) -> f32 {
        f32::from(self.0) / 100.0
    }
}

impl From<u16> for TextSize {
    /// The nearest size there is.
    fn from(percent: u16) -> Self {
        Self::STEPS
            .into_iter()
            .min_by_key(|step| step.0.abs_diff(percent))
            .unwrap_or(Self::NORMAL)
    }
}

impl From<TextSize> for u16 {
    fn from(size: TextSize) -> Self {
        size.0
    }
}

impl std::fmt::Display for TextSize {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}%", self.0)
    }
}

/// A device that plays sound.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SoundOutput {
    /// What the system calls it, also after it was unplugged.
    pub id: String,
    /// What people call it, kept to name it while it is not connected.
    pub name: String,
}

/// What a client persists for itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClientSettings {
    pub version: u64,
    /// How large the text of the window is.
    pub text_size: TextSize,
    /// The display mode the chain asks for.
    pub hdr: HdrMode,
    /// Present without waiting for a vertical blank.
    ///
    /// The newest frame then wins instead of a queue of older ones being shown
    /// in order, and the display is free to vary its refresh rate. On a
    /// fixed-rate display it may tear; the frame the compositor is showing is
    /// the one that is torn, never a stale one.
    pub tearing: bool,
    /// The quality the Record button and the Record once form ask for.
    pub preferred_quality: PreferredQuality,
    /// The quality a stream plays in until another is picked on its player.
    /// Never the quality of a recording.
    pub watch_quality: PreferredQuality,
    /// Smaller streams on Auto may use Twitch's transcodes, which are a little
    /// further behind live than what the broadcaster encoded.
    pub small_transcodes: bool,
    /// How loud a channel plays that has no volume of its own, in percent: the
    /// volume last set on any stream, at most 100.
    pub volume: u16,
    /// Where streams are heard. `None` is wherever the system plays sound.
    pub sound_output: Option<SoundOutput>,
    /// The fastest a stream far behind live plays by itself to catch up.
    pub catch_up_speed: Speed,
    /// Go along with the raids of the streams being watched.
    pub join_raids: bool,
    /// How a stream is drawn that is not an auxiliary one.
    pub video_preset: PresetRef,
    /// How the streams beside a primary one are drawn. A cheap one by default:
    /// there can be many of them, each too small to show the difference.
    pub tile_preset: PresetRef,
    pub notifications: Notifications,
    pub chat: ChatClientPrefs,
    /// The cheermote the cheer menu offers, by its prefix. `None` is Twitch's
    /// own.
    pub cheermote: Option<String>,
    /// `None` until the mini player was used.
    pub mini: Option<MiniFrame>,
    /// Per-channel preferences, by channel id. Sparse: an entry exists only
    /// where this client deviates from [`ChannelPrefs::default`].
    pub channels: BTreeMap<u64, ChannelPrefs>,
    pub connections: Vec<Connection>,
    /// The `id` of the connection in use.
    pub active_connection: ConnectionId,
}

impl ClientSettings {
    /// Current on-disk schema.
    pub const VERSION: u64 = 2;

    /// The preset of the auxiliary streams, or of all others.
    #[must_use]
    pub const fn preset(&self, main: bool) -> &PresetRef {
        if main {
            &self.video_preset
        } else {
            &self.tile_preset
        }
    }

    /// Replaces what [`preset`](Self::preset) returns.
    pub fn set_preset(&mut self, main: bool, preset: PresetRef) {
        if main {
            self.video_preset = preset;
        } else {
            self.tile_preset = preset;
        }
    }

    /// The values the renderer needs, without the rest of the document.
    #[must_use]
    pub const fn render(&self) -> RenderSettings {
        RenderSettings {
            hdr: self.hdr,
            tearing: self.tearing,
        }
    }

    /// This client's preferences for one channel, or the defaults.
    #[must_use]
    pub fn channel(&self, id: u64) -> ChannelPrefs {
        self.channels.get(&id).copied().unwrap_or_default()
    }

    /// Writes one channel's preferences, dropping the entry when it has become
    /// the default again so the file does not accumulate no-op rows.
    pub fn set_channel(&mut self, id: u64, prefs: ChannelPrefs) {
        if prefs == ChannelPrefs::default() {
            self.channels.remove(&id);
        } else {
            self.channels.insert(id, prefs);
        }
    }

    /// How loud one channel's stream starts, in percent.
    #[must_use]
    pub fn volume(&self, id: u64) -> u16 {
        self.channel(id).volume.unwrap_or(self.volume)
    }

    /// Remembers a volume set by hand. A channel without one of its own starts
    /// at the last of them, but never louder than normal. Silence is not
    /// remembered: a stream that starts without sound looks broken.
    pub fn remember_volume(&mut self, id: u64, percent: u16) {
        if percent == 0 {
            return;
        }
        let mut prefs = self.channel(id);
        prefs.volume = Some(percent);
        self.set_channel(id, prefs);
        self.volume = percent.min(100);
    }

    #[must_use]
    pub fn pinned(&self, id: u64) -> bool {
        self.channel(id).pinned
    }

    /// Flips one channel's pin and returns the new state.
    pub fn toggle_pin(&mut self, id: u64) -> bool {
        let mut prefs = self.channel(id);
        prefs.pinned = !prefs.pinned;
        self.set_channel(id, prefs);
        prefs.pinned
    }

    /// The connection in use, falling back to the local one when the id in the
    /// file no longer names anything.
    #[must_use]
    pub fn active(&self) -> &Connection {
        self.connections
            .iter()
            .find(|connection| *connection.id() == self.active_connection)
            .or_else(|| self.connections.first())
            // `connections` is never empty in a default document, but a
            // hand-edited file can be: the local daemon is always there.
            .unwrap_or_else(unreachable_local)
    }

    /// Makes this machine's own daemon the active connection.
    pub fn use_local(&mut self) {
        if !self.connections.iter().any(Connection::is_local) {
            self.connections.insert(0, Connection::default());
        }
        self.active_connection = ConnectionId::Local;
    }

    /// Records a daemon this client has paired with, and makes it the active
    /// connection. Returns its id.
    ///
    /// Keyed by endpoint: pairing the same daemon again — after its key
    /// changed, or to retry — refreshes the fingerprint and the label rather
    /// than adding a second row that names the same machine twice.
    pub fn remember_remote(
        &mut self,
        endpoint: &str,
        fingerprint: &Pin,
        label: &str,
    ) -> ConnectionId {
        let id = ConnectionId::remote_for(endpoint);
        let connection = Connection::Remote {
            id,
            endpoint: endpoint.to_owned(),
            fingerprint: *fingerprint,
            label: label.to_owned(),
        };
        match self.connections.iter_mut().find(|existing| {
            matches!(existing, Connection::Remote { endpoint: seen, .. } if seen == endpoint)
        }) {
            Some(existing) => *existing = connection,
            None => self.connections.push(connection),
        }
        self.active_connection = id;
        id
    }
}

/// A `Connection::Local` for the one case a document cannot supply: an empty
/// `connections` array. Returned by reference, so it has to outlive the call.
fn unreachable_local<'a>() -> &'a Connection {
    static LOCAL: std::sync::OnceLock<Connection> = std::sync::OnceLock::new();
    LOCAL.get_or_init(Connection::default)
}

impl Default for ClientSettings {
    fn default() -> Self {
        let local = Connection::default();
        Self {
            version: Self::VERSION,
            text_size: TextSize::NORMAL,
            hdr: HdrMode::default(),
            tearing: false,
            preferred_quality: PreferredQuality::default(),
            watch_quality: PreferredQuality::default(),
            small_transcodes: false,
            volume: 100,
            sound_output: None,
            catch_up_speed: Speed(150),
            join_raids: true,
            video_preset: PresetRef::Default,
            tile_preset: PresetRef::Fast,
            notifications: Notifications::default(),
            chat: ChatClientPrefs::default(),
            cheermote: None,
            mini: None,
            channels: BTreeMap::new(),
            active_connection: *local.id(),
            connections: vec![local],
        }
    }
}

/// One client's settings file.
#[must_use]
pub fn path(app_id: &str) -> PathBuf {
    store::path(app_id, FILE)
}

/// Reads a client's settings.
///
/// A file that cannot be read, or one written by a newer build, is a fresh
/// default: display settings must never be the reason a window does not open.
/// Such a file is moved aside first. The next change writes the whole document,
/// and the pairings and switches in the old one are worth a manual repair.
#[must_use]
pub fn load(app_id: &str) -> ClientSettings {
    load_from(&path(app_id))
}

fn load_from(path: &Path) -> ClientSettings {
    let problem = match store::read::<ClientSettings>(path) {
        Ok(Some(settings)) if settings.version <= ClientSettings::VERSION => return settings,
        Ok(None) => return ClientSettings::default(),
        Ok(Some(settings)) => format!("version {} is newer than this build", settings.version),
        Err(error) => error.to_string(),
    };
    let aside = path.with_extension("json.bad");
    let moved = std::fs::rename(path, &aside);
    tracing::warn!(
        target: "settings",
        "starting with default settings, {path:?} was not used: {problem}; moved to {aside:?}: {moved:?}"
    );
    ClientSettings::default()
}

/// Writes a client's settings, replacing the file.
pub fn save(app_id: &str, settings: &ClientSettings) -> Result<(), store::StoreError> {
    store::write(&path(app_id), settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_sizes_step_up_and_down_and_stop_at_the_ends() {
        let normal = TextSize::NORMAL;
        assert_eq!(normal.larger().and_then(TextSize::smaller), Some(normal));
        assert_eq!(TextSize::from(0).smaller(), None);
        assert_eq!(TextSize::from(u16::MAX).larger(), None);
        assert_eq!(TextSize::from(123).to_string(), "125%");
    }

    #[test]
    fn select_labels_round_trip_through_their_tables() {
        for (mode, label) in HdrMode::OPTIONS {
            assert_eq!(mode.label(), label);
            assert_eq!(HdrMode::from_label(label), Some(mode));
        }
        assert_eq!(HdrMode::from_label("hdr"), None);
        for (quality, label) in PreferredQuality::OPTIONS {
            assert_eq!(quality.label(), label);
            assert_eq!(PreferredQuality::from_label(label), Some(quality));
        }
        assert_eq!(PreferredQuality::from_label("2160p"), None);
    }

    #[test]
    fn a_default_quality_is_the_best_one_offered_below_it() {
        let offered: Vec<QualityView> = [("chunked", 1080), ("720p60", 720), ("720p30", 720)]
            .into_iter()
            .map(|(id, height)| QualityView {
                id: id.into(),
                height: NonZeroU16::new(height).expect("height"),
                bandwidth: None,
                source: id == "chunked",
            })
            .collect();
        let chosen = |quality: PreferredQuality| quality.choose(&offered).map(|view| &*view.id);
        assert_eq!(chosen(PreferredQuality::Source), Some("chunked"));
        assert_eq!(chosen(PreferredQuality::P1440), Some("chunked"));
        assert_eq!(chosen(PreferredQuality::P720), Some("720p60"));
        assert_eq!(chosen(PreferredQuality::P480), Some("720p60"));
        assert_eq!(PreferredQuality::P480.choose(&[]), None);
    }

    #[test]
    fn a_preset_is_one_word_in_the_file() {
        let settings: ClientSettings =
            sonic_rs::from_slice(br#"{"videoPreset":"high-quality","tilePreset":"sharp"}"#)
                .expect("parse");
        assert_eq!(settings.video_preset, PresetRef::HighQuality);
        assert_eq!(settings.tile_preset, PresetRef::File("sharp".to_owned()));
        for preset in PresetRef::BUILT_IN {
            assert_eq!(PresetRef::from(String::from(preset.clone())), preset);
        }
    }

    #[test]
    fn a_file_without_the_newer_fields_keeps_the_defaults() {
        let settings: ClientSettings = sonic_rs::from_slice(br#"{"tearing":true}"#).expect("parse");
        assert_eq!(settings.version, ClientSettings::VERSION);
        assert_eq!(settings.hdr, HdrMode::Auto);
        assert_eq!(settings.preferred_quality, PreferredQuality::Source);
        assert_eq!(settings.preferred_quality.height(), None);
        assert_eq!(settings.watch_quality, PreferredQuality::Source);
        assert!(!settings.chat.bar_collapsed);
        assert!(settings.join_raids);
        assert_eq!(settings.video_preset, PresetRef::Default);
        assert_eq!(settings.tile_preset, PresetRef::Fast);
        assert!(settings.tearing);
        assert!(settings.notifications.sound);
        assert_eq!(settings.notifications.open_in, OpenIn::Twitch);
        assert_eq!(settings.connections.len(), 1);
        assert!(settings.active().is_local());
    }

    #[test]
    fn a_speed_stays_within_what_players_can_do() {
        assert_eq!(Speed::of(3.2).to_string(), "3.2×");
        assert_eq!(Speed::of(1.0), Speed::NORMAL);
        assert_eq!(Speed::of(100.0), Speed::FASTEST);
        assert_eq!(Speed::of(f64::NAN), Speed::SLOWEST);
        let read: Speed = sonic_rs::from_str("9000").expect("parse");
        assert_eq!(read, Speed::FASTEST);
    }

    #[test]
    fn a_round_trip_keeps_every_field() {
        let mut written = ClientSettings {
            tearing: true,
            preferred_quality: PreferredQuality::P720,
            watch_quality: PreferredQuality::P480,
            small_transcodes: true,
            video_preset: PresetRef::File("sharp".to_owned()),
            tile_preset: PresetRef::HighQuality,
            sound_output: Some(SoundOutput {
                id: "wasapi:{0.0.0.00000000}.{5a3c}".to_owned(),
                name: "Headphones (USB)".to_owned(),
            }),
            catch_up_speed: Speed::of(3.2),
            join_raids: false,
            ..ClientSettings::default()
        };
        written.chat.bar_collapsed = true;
        written.notifications.open_in = OpenIn::Siphon;
        written.notifications.filtered_words = vec!["offline".to_owned(), "brb".to_owned()];
        written.set_channel(
            42,
            ChannelPrefs {
                notify_titles: false,
                pinned: true,
                ..ChannelPrefs::default()
            },
        );
        written.connections.push(Connection::Remote {
            id: ConnectionId::Remote(0xc41f_0b2e),
            endpoint: "home.example.net:7418".to_owned(),
            fingerprint: Pin::parse(&format!("sha256:{}", "4f9c".repeat(16))).expect("pin"),
            label: "media box".to_owned(),
        });
        written.active_connection = ConnectionId::Remote(0xc41f_0b2e);
        let json = sonic_rs::to_string(&written).expect("serialize");
        let read_back: ClientSettings = sonic_rs::from_slice(json.as_bytes()).expect("parse");
        assert_eq!(read_back, written);
        assert!(!read_back.active().is_local());
    }

    #[test]
    fn only_a_deviation_is_written() {
        let mut settings = ClientSettings::default();
        settings.set_channel(
            7,
            ChannelPrefs {
                pinned: true,
                ..ChannelPrefs::default()
            },
        );
        assert!(settings.pinned(7));
        assert_eq!(settings.channels.len(), 1);
        assert!(!settings.toggle_pin(7));
        assert!(!settings.pinned(7));
        assert!(settings.channels.is_empty());
    }

    #[test]
    fn a_channel_keeps_its_volume_and_others_start_at_the_last_one() {
        let mut settings = ClientSettings::default();
        assert_eq!(settings.volume(1), 100);
        settings.remember_volume(1, 40);
        settings.remember_volume(2, 150);
        assert_eq!(settings.volume(1), 40);
        assert_eq!(settings.volume(2), 150);
        assert_eq!(settings.volume(3), 100, "a boost stays with its channel");
        settings.remember_volume(2, 30);
        settings.remember_volume(2, 0);
        assert_eq!(settings.volume(2), 30, "silence is not remembered");
        assert_eq!(settings.volume(3), 30);
    }

    #[test]
    fn a_sparse_channel_entry_takes_the_defaults() {
        let settings: ClientSettings =
            sonic_rs::from_slice(br#"{"channels":{"42":{"pinned":true}}}"#).expect("parse");
        let prefs = settings.channel(42);
        assert!(prefs.pinned);
        assert!(prefs.notify_live);
        assert!(prefs.notify_titles);
        assert!(!settings.pinned(43));
    }

    /// The next change writes the defaults, so the rejected document has to be
    /// somewhere else by then.
    #[test]
    fn a_rejected_file_is_kept_aside() {
        let path =
            std::env::temp_dir().join(format!("siphon-settings-{}.json", std::process::id()));
        let aside = path.with_extension("json.bad");
        for rejected in ["{ not json", r#"{"version":999}"#] {
            std::fs::write(&path, rejected).expect("write");
            assert_eq!(load_from(&path), ClientSettings::default());
            assert!(!path.exists());
            assert_eq!(std::fs::read_to_string(&aside).expect("kept"), rejected);
        }
        let _ = std::fs::remove_file(aside);
    }

    #[test]
    fn re_pairing_one_endpoint_updates_its_row_and_activates_it() {
        let mut settings = ClientSettings::default();
        let pin_a = Pin::parse(&"aa".repeat(32)).expect("pin");
        let pin_b = Pin::parse(&"bb".repeat(32)).expect("pin");
        let id = settings.remember_remote("home.example.net:7418", &pin_a, "media box");
        assert_eq!(*settings.active().id(), id);
        assert!(matches!(
            settings.active(),
            Connection::Remote { endpoint, fingerprint, .. }
                if endpoint == "home.example.net:7418" && *fingerprint == pin_a
        ));

        // A second pairing of the same daemon is a refresh, not a second row.
        settings.remember_remote("home.example.net:7418", &pin_b, "media box 2");
        assert_eq!(settings.connections.len(), 2, "local plus one remote");
        assert!(matches!(
            settings.active(),
            Connection::Remote { fingerprint, label, .. }
                if *fingerprint == pin_b && label == "media box 2"
        ));

        // A different daemon is its own row.
        let pin_c = Pin::parse(&"cc".repeat(32)).expect("pin");
        let other = settings.remember_remote("10.0.0.2:7418", &pin_c, "attic");
        assert_ne!(other, id);
        assert_eq!(settings.connections.len(), 3);
        assert_eq!(settings.active_connection, other);
    }
}
