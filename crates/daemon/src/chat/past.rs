//! The chat of a past broadcast, as it was at one moment of it: what Siphon saved
//! then (`history`), and what Twitch kept with the VOD. A message has the same id
//! in both, so they are one list, and Siphon's own copy says more.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use futures_util::future::join;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RoomModes;
use siphon_shared::riffle::RpcError;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;
use tracing::debug;

use super::image::ImageKey;
use super::irc;
use super::message::ChatMsg;
use super::room::Room;
use super::value::iso_ms;
use crate::app::App;
use crate::app::Asker;
use crate::app::JobDone;
use crate::constants::CHAT_SNAPSHOT_RECENT;
use crate::http::Client;
use crate::query;
use crate::query::GqlError;
use crate::query::Operation;

/// One page of a VOD's chat: the 60 or so messages around an offset. Going on by
/// the page's cursor is refused without the browser's integrity token.
const COMMENTS: Operation = Operation::new(
    "VideoCommentsByOffsetOrCursor",
    "b70a3591ff0f4e0313d126c6a1502d79a1c02baebb288227c582044aa76adf6a",
);

/// How far ahead of the moment asked for the chat is read.
const AHEAD_MS: u64 = 10_000;
/// How far before a moment it is read after a seek, so that it is not empty.
const BEFORE_MS: u64 = 8_000;
/// A moment this far past what was read is a seek.
const SEEK_MS: u64 = 30_000;
/// What is asked for at once: a page of a very busy chat is about 2 s.
const PAGES: usize = 6;
/// How late a message can still show up in the chat of a broadcast that goes on.
const LATE_MS: u64 = 20_000;
/// How long nothing is asked for after the last message there is. A broadcast
/// that is still going on gets more.
const REST: Duration = Duration::from_secs(3);
/// The messages kept of a VOD's chat before the moment that is watched.
const KEPT: usize = 1_000;

/// The chat Twitch keeps with one VOD, around the moment that is watched.
pub struct Comments {
    client: Rc<Client>,
    video: String,
    /// When the VOD starts, since the Unix epoch.
    started_at_ms: i64,
    window: RefCell<Window>,
    fetching: Cell<bool>,
}

/// A stretch of a chat with nothing missing in it.
#[derive(Default)]
struct Window {
    /// Counts the seeks, so that an answer from before one is thrown away.
    epoch: u32,
    from_ms: u64,
    to_ms: u64,
    /// When `to_ms` was found to be the end of what there is.
    ended: Option<Instant>,
    /// By where in the VOD they are.
    messages: VecDeque<(u64, ChatMsg)>,
}

struct Page {
    messages: Vec<(u64, ChatMsg)>,
    more: bool,
}

impl Window {
    /// Starts over for a moment that is not in it.
    fn seek(&mut self, position_ms: u64) {
        let from_ms = position_ms.saturating_sub(BEFORE_MS);
        *self = Self {
            epoch: self.epoch.wrapping_add(1),
            from_ms,
            to_ms: from_ms,
            ended: None,
            messages: VecDeque::new(),
        };
    }

    fn reaches(&self, position_ms: u64) -> bool {
        // At the end it is asked for less often, and playing goes on.
        let ahead_ms = if self.ended.is_some() {
            2 * SEEK_MS
        } else {
            SEEK_MS
        };
        let to_ms = self.to_ms.saturating_add(ahead_ms);
        self.epoch > 0 && (self.from_ms..=to_ms).contains(&position_ms)
    }

    /// Adds the page around the end of the window, for a stream at `position_ms`.
    fn add(&mut self, page: Page, position_ms: u64) {
        let asked_ms = self.to_ms;
        for (at_ms, msg) in page.messages {
            if !self.messages.iter().any(|(_, known)| known.id == msg.id) {
                let place = self.messages.partition_point(|(known, _)| *known <= at_ms);
                self.messages.insert(place, (at_ms, msg));
            }
        }
        let last_ms = self.messages.back().map_or(0, |(at_ms, _)| *at_ms);
        // The rest of that second may be on the next page.
        self.to_ms = last_ms.max(asked_ms + u64::from(page.more) * 1_000);
        self.ended = (!page.more).then(Instant::now);
        if !page.more {
            // What is this old and not there will not come any more.
            self.to_ms = self.to_ms.max(position_ms.saturating_sub(LATE_MS));
        }
        if let Some((first_ms, _)) = self.messages.front() {
            self.from_ms = self.from_ms.min(*first_ms);
        }
    }

    /// The newest messages at a moment. Forgets what is long past.
    fn at(&mut self, position_ms: u64) -> Vec<ChatMsg> {
        let shown = self
            .messages
            .partition_point(|(at_ms, _)| *at_ms <= position_ms);
        let old = shown.saturating_sub(KEPT);
        if old > 0 {
            self.messages.drain(..old);
            self.from_ms = self.messages[0].0;
        }
        let shown = shown - old;
        self.messages
            .range(shown.saturating_sub(CHAT_SNAPSHOT_RECENT)..shown)
            .map(|(_, msg)| msg.clone())
            .collect()
    }
}

impl Comments {
    #[must_use]
    pub fn new(client: Rc<Client>, video: String, started_at_ms: i64) -> Rc<Self> {
        Rc::new(Self {
            client,
            video,
            started_at_ms,
            window: RefCell::default(),
            fetching: Cell::new(false),
        })
    }

    /// The newest messages at this moment since the Unix epoch.
    async fn at_time(self: &Rc<Self>, at_ms: i64) -> Vec<ChatMsg> {
        let position_ms = u64::try_from(at_ms - self.started_at_ms).unwrap_or(0);
        self.at(position_ms).await
    }

    /// The newest messages at this moment of the VOD.
    pub async fn at(self: &Rc<Self>, position_ms: u64) -> Vec<ChatMsg> {
        let to_ms = {
            let mut window = self.window.borrow_mut();
            if !window.reaches(position_ms) {
                window.seek(position_ms);
            }
            window.to_ms
        };
        if to_ms < position_ms {
            self.read_to(position_ms, position_ms).await;
        }
        if self.window.borrow().to_ms < position_ms.saturating_add(AHEAD_MS) {
            let comments = Rc::clone(self);
            compio::runtime::spawn(async move {
                comments
                    .read_to(position_ms.saturating_add(AHEAD_MS), position_ms)
                    .await;
            })
            .detach();
        }
        self.window.borrow_mut().at(position_ms)
    }

    /// Reads on until the window holds `until_ms`, unless that already goes on.
    async fn read_to(&self, until_ms: u64, position_ms: u64) {
        if self.fetching.replace(true) {
            return;
        }
        let epoch = self.window.borrow().epoch;
        for _ in 0..PAGES {
            let (next_ms, ended) = {
                let window = self.window.borrow();
                (window.to_ms, window.ended)
            };
            if next_ms >= until_ms || ended.is_some_and(|at| at.elapsed() < REST) {
                break;
            }
            let page = self.page(next_ms.div_ceil(1_000)).await;
            let mut window = self.window.borrow_mut();
            if window.epoch != epoch {
                break;
            }
            match page {
                Ok(page) => window.add(page, position_ms),
                Err(error) => {
                    debug!(%error, "chat: a page of a VOD's chat did not come");
                    break;
                }
            }
        }
        self.fetching.set(false);
    }

    async fn page(&self, offset_secs: u64) -> Result<Page, GqlError> {
        let body = COMMENTS.body(&json!({
            "videoID": self.video,
            "contentOffsetSeconds": offset_secs,
        }));
        let data = query::answer_data(&query::ask(&self.client, None, &body).await?)?;
        Ok(read_page(&data["video"]["comments"]))
    }
}

/// Reads one page. It is null past the end of the VOD.
fn read_page(comments: &Value) -> Page {
    let edges = comments["edges"].as_array();
    Page {
        messages: edges
            .into_iter()
            .flatten()
            .filter_map(|edge| read_comment(&edge["node"]))
            .collect(),
        more: comments["pageInfo"]["hasNextPage"].as_bool() == Some(true),
    }
}

/// One message, and where in the VOD it is.
fn read_comment(node: &Value) -> Option<(u64, ChatMsg)> {
    let message = &node["message"];
    let mut text = String::new();
    let mut twitch = Vec::new();
    for fragment in message["fragments"].as_array()? {
        let start = text.len();
        text.push_str(fragment["text"].as_str().unwrap_or_default());
        if let Some(emote) = fragment["emote"]["emoteID"].as_str() {
            twitch.push((start, text.len(), emote.into()));
        }
    }
    let badges = message["userBadges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|badge| {
            Some(ChatBadge {
                set: badge["setID"]
                    .as_str()
                    .filter(|set| !set.is_empty())?
                    .to_owned(),
                version: badge["version"].as_str().unwrap_or_default().to_owned(),
                title: None,
                image: None,
            })
        })
        .collect();
    // Nobody, when the account was deleted.
    let commenter = &node["commenter"];
    let login = commenter["login"].as_str().unwrap_or_default().to_owned();
    let sender = ChatUserView {
        id: commenter["id"].as_str().and_then(|id| id.parse().ok()),
        display_name: commenter["displayName"]
            .as_str()
            .unwrap_or(&login)
            .to_owned(),
        login,
        color: message["userColor"].as_str().and_then(irc::parse_color),
        badges,
        seven_tv: None,
        blocked: false,
    };
    let msg = ChatMsg {
        twitch,
        ..ChatMsg::plain(
            MessageId::from_twitch(node["id"].as_str()?),
            sender,
            iso_ms(&node["createdAt"])?,
            ChatKind::Normal,
            text,
        )
    };
    let at_ms = node["contentOffsetSeconds"].as_u64()? * 1_000;
    Some((at_ms, msg))
}

const fn row_at_ms(row: &ChatRow) -> i64 {
    match row {
        ChatRow::Message(message) => message.sent_at_ms,
        ChatRow::Moderation(moderation) => moderation.at_ms,
        ChatRow::Redemption(redemption) => redemption.at_ms,
    }
}

/// The messages that Siphon has not saved itself.
fn unsaved(saved: &[ChatRow], comments: Vec<ChatMsg>) -> Vec<ChatMsg> {
    let saved: Vec<_> = saved
        .iter()
        .filter_map(|row| match row {
            ChatRow::Message(message) => Some(message),
            ChatRow::Moderation(_) | ChatRow::Redemption(_) => None,
        })
        .collect();
    let ids: HashSet<&MessageId> = saved.iter().map(|message| &message.id).collect();
    comments
        .into_iter()
        .filter(|msg| {
            // The account's own messages were saved without Twitch's id.
            let own = saved.iter().any(|message| {
                message.id.is_local()
                    && message.sender.id == msg.sender.id
                    && message.text == msg.text
                    && message.sent_at_ms.abs_diff(msg.sent_at_ms) < 30_000
            });
            !own && !ids.contains(&msg.id)
        })
        .collect()
}

impl App {
    /// Reads the chat of a past broadcast at one moment, from everywhere.
    pub(crate) fn get_past_chat(
        &mut self,
        asker: Asker,
        channel: u64,
        stream_id: NonZeroU64,
        position_ms: Option<u64>,
        at_ms: i64,
    ) -> Result<(), RpcError> {
        let (login, auth) = self.vod_channel(channel)?;
        let vods = Rc::clone(&self.vods);
        // Refused while chat is not being saved.
        let saved = self.chat_at(channel, at_ms).ok();
        self.spawn_job(async move {
            let saved = async {
                match saved?.await {
                    Ok(Response::ChatAt(room)) => room,
                    Ok(_) => None,
                    Err(error) => {
                        debug!(%error, "chat: the saved chat could not be read");
                        None
                    }
                }
            };
            let comments = async {
                let comments = vods
                    .comments(channel, &login, auth.as_ref(), stream_id)
                    .await?;
                Some(match position_ms {
                    Some(position_ms) => comments.at(position_ms).await,
                    None => comments.at_time(at_ms).await,
                })
            };
            let (saved, comments) = join(saved, comments).await;
            JobDone::PastChat(asker, channel, at_ms, saved, comments)
        });
        Ok(())
    }

    /// Draws what was found with the emotes and badges the channel has now.
    pub(crate) fn past_chat(
        &mut self,
        channel: u64,
        at_ms: i64,
        saved: Option<Box<ChatRoomSnapshot>>,
        comments: Option<Vec<ChatMsg>>,
    ) -> Response {
        let saved = saved.or_else(|| self.still_open(channel, at_ms).map(Box::new));
        if saved.is_none() && comments.is_none() {
            return Response::PastChat(None);
        }
        let mut past = saved.unwrap_or_else(|| Box::new(empty(channel)));
        let comments = unsaved(&past.recent, comments.unwrap_or_default());
        for sender in comments.iter().filter_map(|msg| msg.sender.id) {
            self.want_cosmetic(sender);
        }
        let closed = Room::new(ChatRoomStatus::Joining);
        let mut images: HashSet<ImageKey> = HashSet::new();
        {
            let room = self.chat.rooms.get(&channel).unwrap_or(&closed);
            let viewer = self.viewer();
            for msg in &comments {
                images.extend(viewer.draws(room, msg));
                let message = viewer.view_of(channel, room, msg);
                past.recent.push(ChatRow::Message(message));
            }
        }
        for image in &images {
            self.know_picture(image);
        }
        past.recent.sort_by_key(row_at_ms);
        let old = past.recent.len().saturating_sub(CHAT_SNAPSHOT_RECENT);
        past.recent.drain(..old);
        Response::PastChat(Some(past))
    }
}

impl App {
    /// The chat at a moment that the open room still reaches back to, for when chat
    /// is not saved.
    fn still_open(&self, channel: u64, at_ms: i64) -> Option<ChatRoomSnapshot> {
        let room = self.chat.rooms.get(&channel)?;
        let viewer = self.viewer();
        let mut recent: Vec<ChatRow> = room
            .ring
            .iter()
            .filter_map(|row| viewer.row_view(channel, room, row))
            .take_while(|row| row_at_ms(row) <= at_ms)
            .collect();
        if recent.is_empty() {
            return None;
        }
        let old = recent.len().saturating_sub(CHAT_SNAPSHOT_RECENT);
        recent.drain(..old);
        Some(ChatRoomSnapshot {
            recent,
            ..empty(channel)
        })
    }
}

/// A room with nothing in it.
fn empty(channel: u64) -> ChatRoomSnapshot {
    let view = ChatRoomView {
        channel,
        status: ChatRoomStatus::Joined,
        room_state: RoomModes::default(),
        own_mod: false,
        own_vip: false,
        own_standing: OwnStanding::default(),
        own_ban: None,
        shared_with: Vec::new(),
        followed: Vec::new(),
        points_icon: None,
        pinned: None,
        prediction: None,
        poll: None,
        raid: None,
        train: None,
    };
    ChatRoomSnapshot {
        view,
        recent: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: u128, at_secs: u64) -> (u64, ChatMsg) {
        let sender = ChatUserView {
            id: NonZeroU64::new(7),
            login: "someone".to_owned(),
            display_name: "Someone".to_owned(),
            color: None,
            badges: Vec::new(),
            seven_tv: None,
            blocked: false,
        };
        let at_ms = at_secs * 1_000;
        let msg = ChatMsg::plain(
            MessageId::Twitch(id),
            sender,
            at_ms.cast_signed(),
            ChatKind::Normal,
            format!("message {id}"),
        );
        (at_ms, msg)
    }

    fn page(messages: impl IntoIterator<Item = (u128, u64)>, more: bool) -> Page {
        Page {
            messages: messages
                .into_iter()
                .map(|(id, at_secs)| message(id, at_secs))
                .collect(),
            more,
        }
    }

    fn ids(messages: &[ChatMsg]) -> Vec<MessageId> {
        messages.iter().map(|msg| msg.id.clone()).collect()
    }

    #[test]
    fn a_comment_is_a_message_with_its_emotes_and_badges() {
        let node = sonic_rs::from_str(
            r##"{"id":"3b14ff05-47e3-40af-8280-a83060bacd01","contentOffsetSeconds":998,
            "commenter":{"id":"7","login":"someone","displayName":"Someone"},
            "createdAt":"2026-12-29T03:16:46.709Z",
            "message":{"userColor":"#FF0000",
              "userBadges":[{"setID":"","version":""},{"setID":"subscriber","version":"3"}],
              "fragments":[{"emote":null,"text":"hé "},
                {"emote":{"id":"25;3;7","emoteID":"25","from":3},"text":"Kappa"}]}}"##,
        )
        .expect("json");
        let (at_ms, msg) = read_comment(&node).expect("a message");
        assert_eq!(at_ms, 998_000);
        assert_eq!(msg.text, "hé Kappa");
        assert_eq!(msg.twitch, [(4, 9, "25".into())]);
        assert_eq!(msg.sender.badges.len(), 1);
        assert_eq!(msg.sender.id, NonZeroU64::new(7));
    }

    #[test]
    fn pages_that_overlap_are_one_chat() {
        let mut window = Window::default();
        window.seek(100_000);
        assert_eq!((window.from_ms, window.to_ms), (92_000, 92_000));
        window.add(page([(1, 90), (2, 95)], true), 100_000);
        window.add(page([(2, 95), (3, 96), (4, 101)], true), 100_000);
        assert!(window.reaches(100_000));
        let shown = window.at(100_000);
        let expected = [1, 2, 3].map(MessageId::Twitch);
        assert_eq!(ids(&shown), expected);
    }

    /// Everything on a page can be of the second that was asked for.
    #[test]
    fn a_page_with_nothing_new_is_passed() {
        let mut window = Window::default();
        window.seek(20_000);
        window.add(page([(1, 12)], true), 20_000);
        window.add(page([(1, 12)], true), 20_000);
        assert_eq!(window.to_ms, 14_000);
    }

    #[test]
    fn the_end_of_the_chat_is_not_asked_for_again_and_again() {
        let mut window = Window::default();
        window.seek(20_000);
        window.add(page([(1, 15)], false), 20_000);
        assert_eq!(window.to_ms, 15_000);
        assert!(window.ended.is_some());
        assert!(!window.reaches(200_000), "a seek");
        assert!(!window.reaches(1_000), "a seek back");
    }

    #[test]
    fn a_broadcast_that_goes_on_gets_more_and_a_quiet_one_keeps_what_it_has() {
        let mut window = Window::default();
        window.seek(100_000);
        window.add(page([(1, 95), (3, 99)], false), 100_000);
        window.add(page([(2, 97), (4, 101)], false), 104_000);
        let expected = [1, 2, 3, 4].map(MessageId::Twitch);
        assert_eq!(
            ids(&window.at(104_000)),
            expected,
            "a late one goes between"
        );
        window.add(page([], false), 160_000);
        assert_eq!(window.to_ms, 140_000);
        assert!(window.reaches(190_000));
        assert_eq!(ids(&window.at(190_000)), expected);
    }

    #[test]
    fn a_saved_message_is_not_shown_twice() {
        let app = crate::app::tests::app();
        let room = Room::new(ChatRoomStatus::Joined);
        let (_, mut own) = message(3, 10);
        own.id = MessageId::Local(5);
        let saved: Vec<ChatRow> = [message(1, 9).1, own]
            .iter()
            .map(|msg| ChatRow::Message(app.viewer().view_of(1, &room, msg)))
            .collect();
        let comments = vec![message(1, 9).1, message(2, 9).1, message(3, 11).1];
        assert_eq!(ids(&unsaved(&saved, comments)), [MessageId::Twitch(2)]);
    }
}
