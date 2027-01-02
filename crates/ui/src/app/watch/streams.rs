//! What the Watch page shows now: its streams, where each one is, and its chats.

use std::rc::Rc;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;

use crate::app::channels::find_channel;
use crate::app::engine::subject;
use crate::app::layout::CHAT_WIDTH;
use crate::app::layout::Place;
use crate::app::layout::Room;
use crate::app::layout::Stream;
use crate::app::layout::WIDE;
use crate::app::layout::arrange;
use crate::app::layout::drawn_height;
use crate::app::text_size::room;
use crate::app::vods::PastBroadcast;
use crate::app::wall::Browse;
use crate::app::wall::Wall;
use crate::app::wall::shown_tiles;
use crate::app::wall::wall_order;
use crate::app::wall::with_chats;

type Rows = RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>;

/// The wall's channels in display order, for a view to follow.
pub(super) fn members_of(channels: Rows, wall: &Wall) -> Signal<Vec<u64>, LocalStorage> {
    let order = wall.order;
    Signal::derive_local(move || {
        let known: Vec<u64> = channels
            .get()
            .iter()
            .map(|row| row.with_untracked(|channel| channel.id))
            .collect();
        wall_order(&known, &order.get())
    })
}

/// The streams on the page, each one read from the wall and the channels.
#[derive(Clone, Copy)]
pub(super) struct Streams {
    /// The wall's channels in display order.
    pub(super) members: Signal<Vec<u64>, LocalStorage>,
    /// Those, then the channels with only their chat open.
    pub(super) rooms: Signal<Vec<u64>, LocalStorage>,
    /// The channel whose chat is open. The chats of the wall's channels stay open
    /// behind a past broadcast.
    pub(super) chat: Signal<Option<u64>, LocalStorage>,
    /// The ones with a tile.
    pub(super) tiles: Signal<Vec<u64>, LocalStorage>,
    /// Whether there is nothing to play.
    pub(super) empty: Signal<bool, LocalStorage>,
    /// The page that is open in their place.
    pub(super) browsing: Signal<Option<Browse>, LocalStorage>,
    /// The one the keys are for.
    pub(super) focus: Signal<Option<u64>, LocalStorage>,
}

impl Streams {
    pub(super) fn of(channels: Rows, wall: &Wall) -> Self {
        let past = wall.past.playing;
        let primary = wall.primary;
        let members = members_of(channels, wall);
        let chats = wall.chat.only;
        let rooms = Signal::derive_local(move || {
            let known = channels.get();
            let mut rooms = with_chats(members.get(), &chats.get());
            rooms.retain(|id| known.iter().any(|row| row.with_untracked(|c| c.id == *id)));
            rooms
        });
        let picked = wall.chat.active;
        let live = Signal::derive_local(move || {
            let members: Vec<(u64, bool)> = members
                .get()
                .into_iter()
                .map(|id| {
                    let row = find_channel(channels, id);
                    (id, row.is_some_and(|row| row.with(|channel| channel.live)))
                })
                .collect();
            shown_tiles(&members, picked.get())
        });
        let all = Signal::derive_local(move || {
            past.with(|past| {
                past.as_ref()
                    .map_or_else(|| live.get(), |past| vec![past.channel()])
            })
        });
        let chat = Signal::derive_local(move || {
            let rooms = rooms.get();
            picked
                .get()
                .filter(|id| rooms.contains(id))
                .or_else(|| primary.with(|primary| subject(&live.get(), None, primary)))
                .or_else(|| rooms.first().copied())
        });
        let empty = Signal::derive_local(move || all.get().is_empty());
        let browse = wall.browse;
        let mini_on = wall.screen.mini.on();
        // The mini player has no room for a page.
        let browsing = Signal::derive_local(move || {
            let page = browse.get().filter(|_| !mini_on.get());
            page.or_else(|| empty.get().then_some(Browse::Channels))
        });
        let mini_stream = wall.screen.mini_stream;
        let filled = wall.screen.filled;
        // The mini player has room for one alone.
        let tiles = Signal::derive_local(move || {
            let all = all.get();
            if mini_on.get() {
                primary
                    .with(|primary| subject(&all, mini_stream.get(), primary))
                    .into_iter()
                    .collect()
            } else if let Some(filled) = filled.get().filter(|id| all.contains(id)) {
                vec![filled]
            } else {
                all
            }
        });
        let pointed = wall.controls.pointed;
        let focus = Signal::derive_local(move || {
            primary.with(|primary| subject(&tiles.get(), pointed.get(), primary))
        });
        Self {
            members,
            rooms,
            chat,
            tiles,
            empty,
            browsing,
            focus,
        }
    }
}

/// Where each stream is on the page, and how wide the chat is beside them.
#[derive(Clone, Copy)]
pub(super) struct Arrangement {
    pub(super) places: RwSignal<FewMap<u64, Place>, LocalStorage>,
    pub(super) chat_width: RwSignal<f32, LocalStorage>,
}

impl Arrangement {
    /// Keeps the streams arranged in `page`, for as long as the caller is mounted.
    pub(super) fn follow(
        wall: &Wall,
        streams: Streams,
        page: NodeRef,
        window: &WindowHandle,
    ) -> Self {
        let places = RwSignal::new_local(FewMap::<u64, Place>::new());
        let chat_width = RwSignal::new_local(CHAT_WIDTH);
        let scale = {
            let window = window.clone();
            Signal::derive_local(move || window.scale().get())
        };
        let room = room_for(wall, page, window);
        let shapes = wall.tiles.shapes;
        let effect = RenderEffect::new({
            let wall = wall.clone();
            move |_previous: Option<()>| {
                let ids = streams.tiles.get();
                let primary = wall.primary.get();
                let wanted: Vec<Stream> = shapes.with(|shapes| {
                    ids.iter()
                        .map(|id| Stream {
                            primary: primary.contains(id),
                            shape: shapes.get(id).copied().unwrap_or(WIDE),
                        })
                        .collect()
                });
                let room = room.get();
                let (arranged, used) = arrange(&wanted, room);
                let arranged: FewMap<u64, Place> = ids.iter().copied().zip(arranged).collect();
                let chat = if room.chat && !arranged.is_empty() && streams.browsing.get().is_none()
                {
                    room.width - used
                } else {
                    CHAT_WIDTH
                };
                if chat_width.get_untracked().to_bits() != chat.to_bits() {
                    chat_width.set(chat);
                }
                let scale = scale.get();
                let drawn = |place: &Place| drawn_height(place.height * scale);
                wall.tiles
                    .note_heights(arranged.iter().map(|(id, place)| (*id, drawn(place))));
                wall.tiles.several.set(arranged.len() > 1);
                if places.with_untracked(|shown| *shown != arranged) {
                    places.set(arranged);
                }
            }
        });
        let _effect = StoredValue::new_local(effect);
        Self { places, chat_width }
    }

    /// The middle of the tallest stream at the right edge, where the strip of
    /// buttons stands clear of that one's own.
    pub(super) fn strip_middle(self) -> Option<f32> {
        self.places.with(|places| {
            let edge = places
                .values()
                .map(|place| place.x + place.width)
                .fold(0.0, f32::max);
            places
                .values()
                .filter(|place| place.x + place.width > edge - 30.0)
                .max_by(|a, b| a.height.total_cmp(&b.height).then(b.y.total_cmp(&a.y)))
                .map(|place| place.height.mul_add(0.5, place.y))
        })
    }
}

/// The room there is for the streams and the chat.
fn room_for(wall: &Wall, page: NodeRef, window: &WindowHandle) -> Signal<Room, LocalStorage> {
    let settings = wall.settings;
    let measured = page.observe_border_size();
    let window_size = {
        let window = window.clone();
        Signal::derive_local(move || window.size().get())
    };
    let chat_here = {
        let (open, closed) = (wall.chat.open, wall.chat.closed);
        let mini_on = wall.screen.mini.on();
        let window = window.clone();
        Signal::derive_local(move || {
            let immersive = window.fullscreen().get().is_some();
            !mini_on.get() && if immersive { open.get() } else { !closed.get() }
        })
    };
    Signal::derive_local(move || {
        let measured = measured.get().map(|size| {
            let scale = page.scale();
            let scale = if scale > 0.0 { scale } else { 1.0 };
            (size.width.0 / scale, size.height.0 / scale)
        });
        // A freshly remounted Watch view has not received its border size
        // yet (and may not until the next resize); fall back to the window
        // size minus the top bar instead of collapsing every tile.
        let (width, height) = match measured {
            Some((width, height)) if width > 1.0 && height > 1.0 => (width, height),
            _ => {
                let size = window_size.get();
                let bar = 44.0 + room(settings.with(|settings| settings.text_size));
                (size.width.0, (size.height.0 - bar).max(0.0))
            }
        };
        Room {
            width,
            height,
            chat: chat_here.get(),
        }
    })
}

/// The channels whose chats the page needs: a past chat is drawn with the emotes the
/// channel has.
pub(super) fn needed_chats(
    channels: Rows,
    wall: &Wall,
    rooms: Signal<Vec<u64>, LocalStorage>,
) -> Signal<Vec<u64>, LocalStorage> {
    let past = wall.past.playing;
    Signal::derive_local(move || {
        let mut needed = rooms.get();
        let past = past.with(|past| past.as_ref().map(PastBroadcast::channel));
        needed.extend(past.filter(|id| {
            *id != 0 && !needed.contains(id) && find_channel(channels, *id).is_some()
        }));
        needed
    })
}
