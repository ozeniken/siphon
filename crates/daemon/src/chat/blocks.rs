//! The people the signed-in account has blocked on Twitch.
//!
//! Their rows are marked, and the window leaves them out. Twitch tells nobody
//! that the list changed, not even its own page, so it is read again when a
//! chat is opened.

use std::collections::HashSet;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use super::ChatState;
use super::RingRow;
use super::Room;
use crate::app::App;
use crate::app::JobDone;
use crate::persisted::Operation;
use crate::rewards::array;
use crate::utils::Generation;
use crate::watchpoints::num_field;

const BLOCKED: Operation = Operation::new(
    "BlockedUsers",
    "8044e3fd61f8158a39e07b38f5d1a279d1fdb748faa9889fde046feae640f76b",
);
/// How long to wait after Twitch did not say who is blocked.
const RETRY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Blocks {
    users: HashSet<NonZeroU64>,
    /// The newest read. What an older one finds is out of date.
    read: Generation,
}

fn parse(data: &Value) -> Result<HashSet<NonZeroU64>, String> {
    let blocked = &data["currentUser"]["blockedUsers"];
    if !blocked.is_array() {
        return Err("Twitch named no list".to_owned());
    }
    Ok(array(blocked)
        .filter_map(|user| NonZeroU64::new(num_field(user, &["id"])?))
        .collect())
}

/// Whether a row is of one of `users`, or answers one.
fn involves(room: &Room, row: &RingRow, users: &HashSet<NonZeroU64>) -> bool {
    let is = |id: Option<NonZeroU64>| id.is_some_and(|id| users.contains(&id));
    match row {
        RingRow::Message(id) => room.messages.get(id).is_some_and(|msg| {
            is(msg.sender.id) || is(msg.reply.as_ref().and_then(|reply| reply.sender))
        }),
        RingRow::Redemption(redemption) => is(redemption.user.id),
        RingRow::Moderation(moderation) => match &moderation.action {
            ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) => {
                is(Some(user.id))
            }
            ModerationAction::Clear => false,
        },
    }
}

impl ChatState {
    /// Whether the account moderates this chat. Twitch hides nobody there.
    fn moderates(&self, channel: u64) -> bool {
        self.account_id.is_some_and(|id| id.get() == channel)
            || self.rooms.get(&channel).is_some_and(|room| room.own_mod)
    }
}

impl App {
    /// Whether to mark this chatter as blocked in a channel's chat.
    pub(super) fn is_blocked(&self, channel: u64, user: Option<NonZeroU64>) -> bool {
        user.is_some_and(|id| self.chat.blocks.users.contains(&id)) && !self.chat.moderates(channel)
    }

    /// One timeout or ban as the UI draws it.
    pub(super) fn moderation_view(&self, moderation: &ModerationView) -> ModerationView {
        let mut view = moderation.clone();
        if let ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) =
            &mut view.action
        {
            user.blocked = self.is_blocked(view.channel, Some(user.id));
        }
        view
    }

    pub(crate) fn read_blocks(&mut self) {
        let Some(auth) = self.auth() else {
            return;
        };
        let read = self.chat.blocks.read.bump();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let variables = json!({});
            let data = Box::pin(auth.read(&client, "the blocked people", &BLOCKED, &variables));
            JobDone::BlocksRead(read, data.await.and_then(|data| parse(&data)))
        });
    }

    pub(crate) fn on_blocks_read(
        &mut self,
        read: Generation,
        result: Result<HashSet<NonZeroU64>, String>,
    ) {
        if read != self.chat.blocks.read {
            return;
        }
        match result {
            Ok(users) => self.set_blocks(users),
            // The list from before stays.
            Err(error) => {
                tracing::info!(target: "chat", "the blocked people are not known: {error}");
                self.spawn_job(async move {
                    compio::time::sleep(RETRY).await;
                    JobDone::BlocksDue(read)
                });
            }
        }
    }

    pub(crate) fn on_blocks_due(&mut self, read: Generation) {
        if read == self.chat.blocks.read {
            self.read_blocks();
        }
    }

    /// The account is another one, or none.
    pub(crate) fn forget_blocks(&mut self) {
        self.chat.blocks.read.bump();
        self.set_blocks(HashSet::new());
    }

    fn set_blocks(&mut self, users: HashSet<NonZeroU64>) {
        let changed: HashSet<NonZeroU64> = self
            .chat
            .blocks
            .users
            .symmetric_difference(&users)
            .copied()
            .collect();
        self.chat.blocks.users = users;
        if !changed.is_empty() {
            for channel in self.room_ids() {
                self.republish_involving(channel, &changed);
            }
        }
    }

    /// Publishes a room's rows of blocked people again: whether the account
    /// moderates there changed.
    pub(super) fn republish_blocked(&self, channel: u64) {
        self.republish_involving(channel, &self.chat.blocks.users);
    }

    fn republish_involving(&self, channel: u64, users: &HashSet<NonZeroU64>) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        for row in room.ring.iter().filter(|row| involves(room, row, users)) {
            if let Some(view) = self.row_view(channel, room, row) {
                self.bus.publish(Update::ChatRow(Box::new(view)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChatRoomStatus;
    use siphon_shared::riffle::ChatRow;

    use super::*;

    #[test]
    fn a_list_is_told_from_an_answer_without_one() {
        let list = r#"{"currentUser": {"blockedUsers": [{"id": "7"}, null, {"id": "8"}]}}"#;
        let users = parse(&sonic_rs::from_str(list).expect("json")).expect("a list");
        assert_eq!(
            users,
            [7, 8].map(|id| NonZeroU64::new(id).expect("an id")).into()
        );
        let none: Value = sonic_rs::from_str(r#"{"currentUser": null}"#).expect("json");
        assert!(parse(&none).is_err());
    }

    /// Which rows on the bus are marked, by what they say.
    fn marks(app: &App) -> Vec<(String, bool)> {
        app.bus
            .take_pending()
            .into_iter()
            .filter_map(|broadcast| match broadcast.update {
                Update::ChatRow(row) => Some(match *row {
                    ChatRow::Message(msg) => {
                        let answers = msg.reply.is_some_and(|reply| reply.sender_blocked);
                        (msg.text, msg.sender.blocked || answers)
                    }
                    ChatRow::Moderation(row) => match row.action {
                        ModerationAction::Ban(user) => ("ban".to_owned(), user.blocked),
                        _ => return None,
                    },
                    ChatRow::Redemption(_) => return None,
                }),
                _ => None,
            })
            .collect()
    }

    #[cfg(not(miri))]
    #[compio::test]
    async fn blocked_people_are_marked_except_where_the_account_moderates() {
        let mut app = crate::app::tests::app();
        app.config.chat_third_party_emotes = false;
        app.chat.rooms.insert(1, Room::new(ChatRoomStatus::Joined));
        app.handle_chat_text(
            "@id=a;room-id=1;user-id=7;tmi-sent-ts=1 :bob!bob@bob PRIVMSG #nas :one\r\n\
             @id=b;room-id=1;user-id=8;tmi-sent-ts=2 :eve!eve@eve PRIVMSG #nas :two\r\n\
             @id=c;room-id=1;user-id=8;tmi-sent-ts=3;reply-parent-msg-id=a;\
             reply-parent-user-id=7;reply-parent-display-name=Bob;reply-parent-msg-body=one \
             :eve!eve@eve PRIVMSG #nas :three\r\n\
             @room-id=1;target-user-id=7;tmi-sent-ts=4 :tmi.twitch.tv CLEARCHAT #nas :bob",
        )
        .await;
        assert!(marks(&app).iter().all(|(_, marked)| !marked));

        let rows = |marked| ["one", "three", "ban"].map(|row| (row.to_owned(), marked));
        let bob = HashSet::from([NonZeroU64::new(7).expect("an id")]);
        app.on_blocks_read(app.chat.blocks.read, Ok(bob.clone()));
        assert_eq!(marks(&app), rows(true));
        app.on_blocks_read(app.chat.blocks.read, Ok(bob.clone()));
        assert_eq!(marks(&app), []);

        let state = "@room-id=1;mod=1 :tmi.twitch.tv USERSTATE #nas";
        app.handle_chat_text(state).await;
        assert_eq!(marks(&app), rows(false));
        app.handle_chat_text(&state.replace("mod=1", "mod=0")).await;
        assert_eq!(marks(&app), rows(true));

        let old = app.chat.blocks.read;
        app.forget_blocks();
        assert_eq!(marks(&app), rows(false));
        app.on_blocks_read(old, Ok(bob));
        assert_eq!(marks(&app), []);
    }
}
