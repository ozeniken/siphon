//! The Watch page in a window without a screen, as somebody using it finds it.

use std::cell::RefCell;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::sync::Arc;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::RecordedChannel;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Snapshot;
use siphon_shared::riffle::Update;
use siphon_shared::settings::ClientSettings;
use zgui::reactive::RwSignal;
use zgui::reactive::UnsyncCallback;
use zgui::runtime::use_window;
use zgui_ui::prelude::*;
use zgui_ui_tokens::prelude::*;

use super::*;
use crate::app::Mode;
use crate::app::RailTab;
use crate::app::UiState;
use crate::app::headless::Screen;
use crate::app::settings_page::SettingsView;
use crate::app::vods::PastBroadcast;
use crate::presets::Library;
use crate::riffle::Intent;
use crate::riffle::UiEvent;
use crate::riffle::intent_channel;

/// What the page asked the rest of the window to do.
type Asked = Rc<RefCell<Vec<String>>>;

#[derive(Clone)]
struct Handles {
    state: UiState,
    view: ViewState,
}

thread_local! {
    static HANDLES: RefCell<Option<Handles>> = const { RefCell::new(None) };
}

const NOW_MS: i64 = 1_800_000_000_000;

fn channel(id: u64, live: bool) -> ChannelView {
    ChannelView {
        id,
        followed: true,
        login: format!("channel{id}"),
        display_name: format!("Channel {id}"),
        chat_color: ChatColor::Twitch(0x0044_88cc),
        avatar: None,
        live,
        title: Some(format!("Title {id}")),
        game: Some("Chess".to_owned()),
        viewers: live.then_some(1_234),
        collaboration_viewers: None,
        stream_start_ms: live.then_some(NOW_MS - 3_600_000),
        last_live_ms: Some(NOW_MS - 7_200_000),
        stream_id: NonZeroU64::new(id + 100).filter(|_| live),
        error: None,
        missing: false,
        record: false,
        points: None,
    }
}

fn message(channel: u64, number: u32) -> ChatRow {
    ChatRow::Message(ChatMessageView {
        channel,
        id: MessageId::Twitch(u128::from(channel) * 1_000 + u128::from(number)),
        sender: ChatUserView {
            seven_tv: None,
            id: NonZeroU64::new(7),
            login: "alice".to_owned(),
            display_name: "Alice".to_owned(),
            color: None,
            badges: Vec::new(),
            blocked: false,
        },
        sent_at_ms: NOW_MS + i64::from(number),
        kind: ChatKind::Normal,
        text: format!("Message {number} in {channel}"),
        segments: Vec::new(),
        reply: None,
        bits: None,
        first_msg: false,
        deleted: false,
        delivery: Delivery::Sent,
        source: None,
        mention: false,
    })
}

/// A view that notes what it is asked instead of doing it.
fn view_state(state: &UiState, intents: crate::riffle::IntentSender, asked: &Asked) -> ViewState {
    fn note<T: std::fmt::Debug + 'static>(asked: &Asked, what: &'static str) -> UnsyncCallback<T> {
        let asked = Rc::clone(asked);
        UnsyncCallback::new(move |value: T| asked.borrow_mut().push(format!("{what} {value:?}")))
    }
    let text = || RwSignal::new_local(String::new());
    ViewState {
        intents: Rc::new(intents),
        mode: RwSignal::new_local(Mode::Watch),
        rail_tab: RwSignal::new_local(RailTab::Recordings),
        settings: SettingsView::new(),
        narrow: Signal::stored_local(false),
        now: RwSignal::new_local(NOW_MS),
        filter: text(),
        draft: text(),
        word_draft: text(),
        once_login: text(),
        once_quality: text(),
        pair_endpoint: text(),
        pair_key: text(),
        pair_code: text(),
        record_dir_edit: RwSignal::new_local(false),
        restore: RwSignal::new_local(Vec::new()),
        record_dir_draft: text(),
        start_watch: note(asked, "start"),
        open_chat: note::<ChannelRef>(asked, "open chat"),
        open_channel: note::<ChannelRef>(asked, "open channel"),
        open_draft: text(),
        play_recording: note(asked, "play recording"),
        deleting: RwSignal::new_local(None),
        play_vod: note(asked, "play VOD"),
        jump_to: note(asked, "jump"),
        wall: Wall::new(state.settings, Arc::default()),
        remove_stream: note(asked, "remove"),
        seek_live: note(asked, "seek to live"),
        seek_by: note(asked, "seek by"),
        seek_to: note(asked, "seek to"),
    }
}

struct Page {
    screen: Screen,
    handles: Handles,
    asked: Asked,
    intents: kanal::Receiver<Intent>,
}

impl Page {
    /// Opens the page with channels 1 to 6, of which the last is offline, and a chat
    /// for each of the first two. `setup` is called before it is drawn.
    fn open(size: (f32, f32), setup: impl Fn(&UiState, &Wall) + 'static) -> Self {
        let (sender, intents) = {
            let (sender, intents, _) = intent_channel();
            (sender, intents)
        };
        let asked = Asked::default();
        let noted = Rc::clone(&asked);
        let window = app()
            .with_stylesheet(crate::css::SHEET)
            .with_fonts(crate::app::fonts().expect("the shipped fonts load"))
            .with_decorations(Decorations::None);
        let screen = Screen::open(window, size, move || {
            let settings = RwSignal::new_local(ClientSettings::default());
            let state = UiState::new(settings, Rc::new(Library::empty()), sender.clone());
            let chat = |id: u64| {
                let mut view = crate::chat_rooms::empty_chat_room(id);
                view.status = ChatRoomStatus::Joined;
                ChatRoomSnapshot {
                    view,
                    recent: (0..3).map(|number| message(id, number)).collect(),
                }
            };
            state.apply_event(UiEvent::Snapshot(Box::new(Snapshot {
                channels: (1..=6).map(|id| channel(id, id != 6)).collect(),
                chat_rooms: vec![chat(1), chat(2)],
                ..Snapshot::default()
            })));
            let view = view_state(&state, sender.clone(), &noted);
            setup(&state, &view.wall);
            let window = use_window();
            HANDLES.set(Some(Handles {
                state: state.clone(),
                view: view.clone(),
            }));
            root(state, view, window)
        });
        let handles = HANDLES.take().expect("the page was built");
        Self {
            screen,
            handles,
            asked,
            intents,
        }
    }

    fn wall(&self) -> &Wall {
        &self.handles.view.wall
    }

    fn muted(&self, id: u64) -> bool {
        let muted = self.wall().sound.muted.get_untracked();
        muted.get(&id).copied().unwrap_or_default()
    }

    /// The middle of each tile, in the order of the page.
    fn centers(&self) -> Vec<(f32, f32)> {
        let mut tiles = self.wall().tiles.surfaces();
        tiles.sort_by_key(|(id, _)| *id);
        let middle = |node: NodeRef| {
            let area = node.window_bounds()?;
            Some((
                area.size.width.0.mul_add(0.5, area.origin.x.0),
                area.size.height.0.mul_add(0.5, area.origin.y.0),
            ))
        };
        // A tile that is not shown has no place.
        tiles
            .into_iter()
            .map(|(_, node)| middle(node).unwrap_or_default())
            .collect()
    }

    /// Clicks what a screen reader calls `label`.
    fn click(&mut self, label: &str) {
        self.screen.click(label);
    }

    /// Drags from the middle of a tile to that of another.
    fn drag(&mut self, button: PointerButton, from: (f32, f32), to: (f32, f32)) {
        self.screen.point(from);
        self.screen.press(button);
        self.screen.point(to);
        self.screen.release(button);
    }

    fn key(&mut self, key: &str) {
        self.screen.key(&Key::character(key));
    }

    /// What was asked since the last call.
    fn asked(&self) -> Vec<String> {
        self.asked.take()
    }

    /// What was sent to the daemon since the last call.
    fn sent(&self) -> Vec<Request> {
        let mut sent = Vec::new();
        while let Ok(Some(intent)) = self.intents.try_recv() {
            if let Intent::Rpc(request) = intent {
                sent.push(request);
            }
        }
        sent
    }
}

/// The page, inside what it stands in in the window.
fn root(state: UiState, view: ViewState, window: WindowHandle) -> impl IntoView {
    let wall = view.wall.clone();
    let mini = wall.screen.mini.on();
    let (key_window, key_state, key_view) = (window.clone(), state.clone(), view.clone());
    // The page takes keys wherever the focus is, as it does in the window.
    let page = wall.controls.page;
    let shortcut = RenderEffect::new(move |previous: Option<Option<WindowShortcut>>| {
        drop(previous);
        page.get();
        page.window_shortcut()
    });
    on_cleanup_local(move || drop(shortcut));
    let css = Theme::dark().with_css(crate::css::THEME_CSS);
    view! {
        TooltipProvider {
            ThemeProvider(scheme = ColorScheme::Dark, dark = Signal::stored_local(css.clone())) {
                column(
                    class = "app",
                    class:immersive = {
                        let window = window.clone();
                        move || window.fullscreen().get().is_some()
                    },
                    class:mini = move || mini.get(),
                    class:chat-open = move || wall.chat.open.get(),
                    class:chat-closed = move || wall.chat.closed.get(),
                    class:controls-idle = move || wall.controls.idle.get(),
                    node_ref = page,
                    on:key_down = move |ev: &mut EventCx<'_, events::KeyDown>| {
                        player_key(ev, &key_window, &key_state, &key_view, None);
                    }
                ) {
                    row(class = "topbar") {
                        ChannelsButton(state = state.clone(), view = view.clone())
                        WallActions(state = state.clone(), view = view.clone())
                    }
                    WatchView(state = state.clone(), view = view)
                }
            }
        }
    }
}

/// A stream that has shown a picture, this far behind live.
fn playing(wall: &Wall, streams: &[(u64, u64)]) {
    let edge_ms = 600_000;
    let mut playback = FewMap::new();
    let mut readouts = FewMap::new();
    for (id, lag_ms) in streams {
        let (at, edge, lag) = (Some(edge_ms - lag_ms), Some(edge_ms), Some(*lag_ms));
        playback.insert(*id, Playback::new(true, at, edge, lag, None));
        readouts.insert(*id, Readout::new(lag, 1.0, at, edge, None));
    }
    wall.tiles.playback.set(Rc::new(playback));
    wall.tiles.readouts.set(readouts);
}

fn recording() -> PastBroadcast {
    PastBroadcast::recording(Rc::new(RecordingView {
        stream_id: NonZeroU64::new(900).expect("not zero"),
        variant: "source".into(),
        source: Some(RecordedChannel {
            id: 1,
            login: "channel1".to_owned(),
            title: "An old one".to_owned(),
        }),
        recorded_at_ms: NOW_MS - 86_400_000,
        start_ms: 0,
        end_ms: 600_000,
        bytes: 1,
    }))
}

fn four(wall: &Wall) {
    wall.order.set(vec![1, 2, 3, 4]);
    wall.primary.set(vec![1]);
    playing(wall, &[(1, 2_000), (2, 90_000), (3, 3_000)]);
}

const WIDE: (f32, f32) = (1600.0, 900.0);

#[test]
fn nothing_plays_until_a_channel_is_picked() {
    let mut page = Page::open(WIDE, |_, _| {});
    assert_eq!(page.centers().len(), 0);
    page.click("Watch Channel 2");
    assert_eq!(page.asked().len(), 1);
}

#[test]
fn the_buttons_of_a_tile_act_on_its_stream() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let first = page.centers()[0];
    page.screen.point(first);
    page.click("Mute");
    assert!(page.muted(1));
    page.click("Pause");
    assert_eq!(page.wall().paused.get_untracked(), [1]);
    page.click("Make Channel 1 the same size as the others");
    assert_eq!(page.wall().primary.get_untracked().len(), 0);
    assert_eq!(page.asked().len(), 0);
    page.click("Stop watching Channel 3");
    assert_eq!(page.asked(), ["remove 3"]);
    page.click("Skip to live");
    assert_eq!(page.asked(), ["seek to live 1"]);
}

#[test]
fn the_page_joins_the_chat_of_every_stream() {
    let page = Page::open(WIDE, |_, wall| four(wall));
    let joined = |request: &Request| matches!(request, Request::ChatSetRooms(rooms) if *rooms == [1, 2, 3, 4]);
    assert!(page.sent().iter().any(joined));
}

#[test]
fn a_message_in_a_chat_that_is_not_shown_is_unread() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let unread = |page: &Page, id| {
        let unread = page.wall().chat.unread.get_untracked();
        unread.get(&id).copied().unwrap_or_default()
    };
    let before = unread(&page, 2);
    for channel in [1, 2] {
        let update = Update::ChatRow(Box::new(message(channel, 9)));
        let update = UiEvent::Update(Box::new(update));
        page.handles.state.apply_event(update);
    }
    page.screen.settle();
    assert_eq!(unread(&page, 1), 0);
    assert_eq!(unread(&page, 2), before + 1);
}

#[test]
fn a_key_acts_on_the_stream_under_the_pointer() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let places = page.centers();
    page.screen.point(places[2]);
    page.key("m");
    assert!(page.muted(3));
    page.key("j");
    assert_eq!(page.asked(), ["seek by (3, -10000)"]);
}

#[test]
fn a_tile_dragged_onto_another_trades_places_with_it() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let places = page.centers();
    page.drag(PointerButton::Primary, places[0], places[1]);
    assert_eq!(page.wall().order.get_untracked(), [2, 1, 3, 4]);
    assert_eq!(page.wall().primary.get_untracked(), [2]);
}

#[test]
fn the_right_button_syncs_two_streams() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let places = page.centers();
    page.drag(PointerButton::Secondary, places[0], places[1]);
    let groups = page.wall().sync.groups.get_untracked();
    assert!(groups.iter().any(|group| group.members() == [1, 2]));
    assert_eq!(page.wall().order.get_untracked(), [1, 2, 3, 4]);
}

#[test]
fn a_double_click_makes_a_stream_large() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    page.screen.point(page.centers()[2]);
    for _ in 0..2 {
        page.screen.press(PointerButton::Primary);
        page.screen.release(PointerButton::Primary);
    }
    assert_eq!(page.wall().primary.get_untracked(), [3]);
}

#[test]
fn full_screen_starts_without_the_chat() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let search = "Search saved chat";
    assert!(page.screen.find(search).is_some());
    page.click("Full screen with every stream");
    assert!(page.screen.find(search).is_none());
    page.wall().chat.open.set(true);
    page.screen.settle();
    assert!(page.screen.find(search).is_some());
    page.key("F");
    assert!(page.screen.find("Show chat").is_none());
    assert_eq!(page.centers().len(), 4);
}

#[test]
fn one_video_fills_the_screen_and_gives_it_back() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    page.click("Full screen with every stream");
    page.screen.point(page.centers()[1]);
    page.key("f");
    assert_eq!(page.wall().screen.filled.get_untracked(), Some(2));
    page.key("f");
    assert_eq!(page.wall().screen.filled.get_untracked(), None);
}

#[test]
fn controls_hide_while_the_pointer_rests() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    page.screen.point(page.centers()[1]);
    assert!(!page.wall().controls.idle.get_untracked());
    page.screen.rest();
    assert!(page.wall().controls.idle.get_untracked());
}

/// Every panic ends the program, and the pointer can still act on a tile in the frame
/// that takes it away.
#[test]
fn a_stream_can_close_while_it_is_dragged() {
    let mut page = Page::open(WIDE, |_, wall| four(wall));
    let places = page.centers();
    page.screen.point(places[0]);
    page.screen.press(PointerButton::Primary);
    page.screen.point(places[1]);
    page.wall().order.set(vec![2, 3, 4]);
    page.screen.move_to(places[2]);
    page.screen.release(PointerButton::Primary);
    assert_eq!(page.wall().order.get_untracked(), [2, 3, 4]);
}

#[test]
fn a_recording_stands_in_for_the_live_streams() {
    let mut page = Page::open(WIDE, |_, wall| {
        four(wall);
        wall.past.playing.set(Some(recording()));
    });
    assert_eq!(page.wall().tiles.surfaces().len(), 1);
    page.click("Close this past broadcast");
    assert_eq!(page.asked(), ["remove 1"]);
}
