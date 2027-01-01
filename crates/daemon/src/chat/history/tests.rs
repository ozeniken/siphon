//! Chat is put through the app, and then compared with what the database gives
//! back for each moment of it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::sync::Mutex;

use rand::RngExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use siphon_shared::riffle::BetResult;
use siphon_shared::riffle::Channel;
use siphon_shared::riffle::ChatAuthor;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::FoundMessage;
use siphon_shared::riffle::OutcomeColor;
use siphon_shared::riffle::PollChoiceView;
use siphon_shared::riffle::PollVote;
use siphon_shared::riffle::PredictionOutcomeView;
use siphon_shared::riffle::PredictionStatus;
use siphon_shared::riffle::SendAs;
use siphon_shared::riffle::TopPredictor;
use siphon_shared::riffle::YourBet;

use super::*;
use crate::chat::emote::EmoteDef;
use crate::chat::emote::EmoteSet;
use crate::chat::room::Room;
use crate::chat::sets::SetAnswer;
use crate::chat::sets::SetKey;
use crate::chat::twitch_art::Badge;

/// The pictures that were put back into the cache.
static RESTORED: Mutex<BTreeSet<u128>> = Mutex::new(BTreeSet::new());

/// A cache that has lost every file since it was read for the database.
const FAKE: Pictures = Pictures {
    read: |id| Some(id.to_le_bytes().to_vec()),
    has: |_| false,
    write: |id, bytes| {
        assert_eq!(bytes, id.to_le_bytes());
        RESTORED.lock().expect("no test failed").insert(id);
    },
};

/// A place for a database, gone when this is.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let name = format!("siphon-chat-history-{:016x}", rand::random::<u64>());
        Self(std::env::temp_dir().join(name))
    }

    fn db(&self) -> PathBuf {
        self.0.join("chat.db")
    }

    fn open(&self) -> SqliteConnection {
        open(&self.db()).expect("the database opens")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn json(text: &str) -> sonic_rs::Value {
    sonic_rs::from_str(text).expect("json")
}

fn emote(provider: Provider, code: &str, version: u32) -> (std::sync::Arc<str>, EmoteDef) {
    let def = EmoteDef {
        provider,
        image: format!("https://pictures/{provider:?}/{code}/{version}").into(),
        animated: version.is_multiple_of(2),
        zero_width: version.is_multiple_of(3),
        modifier_flags: 0,
    };
    (code.into(), def)
}

/// A room with random things happening to it.
struct Stage {
    app: App,
    random: StdRng,
    said: Vec<String>,
    /// Whether Twitch's history can bring something.
    past: bool,
    /// What the window would have been sent, by the time.
    seen: BTreeMap<i64, ChatRoomSnapshot>,
}

const ROOM: u64 = 1;
const ME: u64 = 9;

impl Stage {
    fn new(history: Option<History>, seed: u64) -> Self {
        let mut app = crate::app::tests::app();
        app.config.channels.push(Channel {
            login: "nas".to_owned(),
            id: ROOM,
            ..Default::default()
        });
        app.chat.account_login = Some("me".to_owned());
        app.chat.account_id = NonZeroU64::new(ME);
        app.chat_history = history;
        let mut stage = Self {
            app,
            random: StdRng::seed_from_u64(seed),
            said: Vec::new(),
            past: true,
            seen: BTreeMap::new(),
        };
        stage.enter();
        stage
    }

    fn enter(&mut self) {
        // What the database knows of a room's emotes and rewards stays. In the
        // app they are back shortly.
        let before = self.app.chat.rooms.remove(&ROOM);
        let mut room = Room::new(ChatRoomStatus::Joined);
        if let Some(before) = before {
            room.emotes = before.emotes;
            room.redeemed = before.redeemed;
        }
        self.app.chat.rooms.insert(ROOM, room);
        self.app.record(|| Event::Opened(ROOM));
        self.app.publish_room_state(ROOM);
        self.said.clear();
    }

    fn uuid(&mut self) -> String {
        MessageId::Twitch(self.random.random()).to_string()
    }

    fn below(&mut self, end: u64) -> u64 {
        self.random.random_range(0..end)
    }

    fn some_said(&mut self) -> Option<String> {
        let count = u64::try_from(self.said.len()).expect("few");
        let back = self.below(count.clamp(1, 60));
        self.said
            .iter()
            .rev()
            .nth(usize::try_from(back).expect("few"))
            .cloned()
    }

    fn irc(&mut self, line: &str) {
        self.app.handle_chat_text(line);
    }

    /// A chat line with some of everything a message can have.
    fn message(&mut self) {
        const TEXTS: [&str; 6] = [
            "hello there",
            "Kappa one two",
            "one me three",
            "cheer100 four",
            "héé one",
            "my two",
        ];
        const EXTRAS: [&str; 8] = [
            "",
            "",
            "first-msg=1;",
            "bits=100;",
            "msg-id=gigantified-emote-message;",
            "msg-id=animated-message;animation-id=simmer;",
            "custom-reward-id=00000000-0000-4000-8000-000000000002;",
            "source-room-id=8;",
        ];
        let id = self.uuid();
        let who = 20 + self.below(12);
        let look = self.below(3);
        let text = TEXTS[usize::try_from(self.below(6)).expect("few")];
        let mut tags = vec![format!(
            "id={id};room-id=1;user-id={who};display-name=Chatter{who};"
        )];
        tags.push(EXTRAS[usize::try_from(self.below(8)).expect("few")].to_owned());
        tags.push(format!(
            "color=#{:06X};badges=subscriber/{look},vip/1;",
            who * 1000 + look
        ));
        tags.push(format!("tmi-sent-ts={};", crate::time::now_ms() - 40));
        if text.starts_with("Kappa") {
            tags.push("emotes=25:0-4;".to_owned());
        }
        if self.below(6) == 0
            && let Some(parent) = self.some_said()
        {
            tags.push(format!(
                "reply-parent-msg-id={parent};reply-thread-parent-msg-id={parent};"
            ));
            tags.push("reply-parent-user-id=20;reply-parent-display-name=Gone;".to_owned());
            tags.push("reply-parent-msg-body=quoted;".to_owned());
        }
        let tags = tags.concat();
        let from = format!("chatter{who}!c@c.tmi.twitch.tv");
        let line = match self.below(12) {
            0 => format!("@{tags} :{from} PRIVMSG #nas :\u{1}ACTION {text}\u{1}"),
            1 => format!(
                "@{tags}msg-id=resub;login=chatter{who};system-msg=They\\ssubscribed. :tmi.twitch.tv USERNOTICE #nas :{text}"
            ),
            2 => format!(
                "@{tags}msg-id=subgift;login=chatter{who};msg-param-recipient-display-name=Bo;msg-param-recipient-id={who};system-msg=A\\sgift. :tmi.twitch.tv USERNOTICE #nas"
            ),
            3 => format!(
                "@{tags}msg-id=announcement;login=chatter{who};msg-param-color=PURPLE :tmi.twitch.tv USERNOTICE #nas :{text}"
            ),
            _ => format!("@{tags} :{from} PRIVMSG #nas :{text}"),
        };
        self.irc(&line);
        self.said.push(id);
    }

    fn emotes(&mut self, provider: Provider) -> EmoteMap {
        let codes = ["one", "two", "three", "four", "my"];
        let mut emotes = EmoteMap::new();
        for code in codes {
            let version = u32::try_from(self.below(4)).expect("few");
            if version > 0 {
                let (code, def) = emote(provider, code, version);
                emotes.insert(code, def);
            }
        }
        emotes
    }

    fn change_emotes(&mut self) {
        let provider = Provider::ALL[usize::try_from(self.below(3)).expect("few")];
        let key = match self.below(3) {
            0 => SetKey::Global(provider),
            1 => SetKey::Room(ROOM, provider),
            _ => {
                let owner = 20 + self.below(12);
                let set = format!("set{}", self.below(4));
                if self.below(3) == 0 {
                    if self
                        .app
                        .chat
                        .personal
                        .remove_entitlement(owner, &set)
                        .is_some()
                    {
                        self.app.record_personal(owner);
                    }
                    return;
                }
                // One set each: which of two goes first is up to a hash.
                if self.app.chat.personal.by_owner.contains_key(&owner) {
                    return;
                }
                self.app.chat.personal.add_entitlement(owner, &set);
                self.app.record_personal(owner);
                SetKey::Personal(set)
            }
        };
        let emotes = self.emotes(match key {
            SetKey::Personal(_) => Provider::SevenTv,
            _ => provider,
        });
        let set = EmoteSet {
            emotes,
            ..EmoteSet::default()
        };
        self.app.on_emote_set(key, SetAnswer::Fetched(set));
    }

    fn change_art(&mut self) {
        let mut art = TwitchArt::default();
        for version in 0..3 {
            let drawn = self.below(3);
            let badge = Badge {
                image: format!("https://badges/{version}/{drawn}").into(),
                title: (drawn > 0).then(|| format!("{version} months")),
            };
            let subscriber = art.badges.entry("subscriber".to_owned()).or_default();
            subscriber.insert(version.to_string(), badge);
        }
        let tiers = [
            (1, "https://cheer/1".into()),
            (100, "https://cheer/100".into()),
        ];
        art.cheers.insert("cheer".to_owned(), tiers.into());
        let room = (self.below(2) == 0).then_some(ROOM);
        if room.is_some() {
            art.points_icon = Some("https://icon".into());
        }
        self.app.on_chat_art_loaded(room, art);
    }

    fn change_cosmetic(&mut self) {
        let chatter = 20 + self.below(12);
        let worn = (self.below(4) > 0).then(|| Cosmetic {
            badge: Some("https://worn/badge".into()),
            badge_title: Some("Worn".to_owned()),
            paint: chatter
                .is_multiple_of(2)
                .then(|| "linear-gradient(red, blue)".to_owned()),
            picture: (!chatter.is_multiple_of(2)).then(|| "https://worn/paint".into()),
            shadow: None,
        });
        self.app.on_chat_cosmetics(Some(vec![(chatter, worn)]));
    }

    fn redeem(&mut self, with_message: bool) {
        let id = self.uuid();
        let cost = 10 + self.below(3);
        let who = 20 + self.below(12);
        let reward = 3 - u8::from(with_message);
        self.app.on_redemption(
            ROOM,
            &json(&format!(
                r#"{{"type":"reward-redeemed","data":{{"redemption":{{"id":"{id}",
                "user":{{"id":"{who}","login":"someone","display_name":"Someone"}},
                "reward":{{"id":"00000000-0000-4000-8000-00000000000{reward}","title":"Speak",
                "is_user_input_required":{with_message},"cost":{cost}}}}}}}}}"#
            )),
        );
    }

    fn pin(&mut self) {
        let payload = match self.below(3) {
            0 => json(r#"{"type":"unpin-message","data":{}}"#),
            kind => {
                let message = match self.some_said() {
                    Some(said) if kind == 1 => said,
                    _ => self.uuid(),
                };
                let pin = self.uuid();
                json(&format!(
                    r#"{{"type":"pin-message","data":{{"id":"{pin}","pinned_by":{{"id":"77","display_name":"Mod"}},
                    "message":{{"id":"{message}","sender":{{"id":"21","login":"chatter21","display_name":"Chatter21",
                    "badges":[{{"id":"subscriber","version":"1"}}]}},"content":{{"text":"one pinned"}},
                    "sent_at":1798405967,"ends_at":1798406967}}}}}}"#
                ))
            }
        };
        self.app.on_pinned_chat(ROOM, &payload);
    }

    fn share(&mut self) {
        let version = self.below(4);
        let sharer = |id| Sharer {
            id,
            name: format!("There{id}{version}"),
            picture: Some(format!("https://there/{id}/{version}").into()),
        };
        self.app.learn_sharers(vec![sharer(8), sharer(9)]);
        let partners = [&[][..], &[8], &[9, 8], &[8, 9]][usize::try_from(version).expect("few")];
        let sharing = partners.to_vec();
        self.app
            .change_room_state(ROOM, |room| room.shared_with = sharing);
    }

    /// A new prediction, a change to the one there is, or none.
    fn predict(&mut self) {
        let ids: Vec<String> = (0..3).map(|_| self.uuid()).collect();
        let (points, kind) = (self.below(500), self.below(6));
        let room = self.app.chat.rooms.get_mut(&ROOM).expect("open");
        if kind == 0 {
            let outcome = |id: &String, color| PredictionOutcomeView {
                id: id.clone(),
                title: "Yes".to_owned(),
                color,
                points: 0,
                users: 0,
                top_predictors: Vec::new(),
            };
            room.prediction = Some(PredictionView {
                id: ids[0].clone(),
                title: "Will it work?".to_owned(),
                status: PredictionStatus::Active,
                outcomes: vec![
                    outcome(&ids[1], OutcomeColor::Blue),
                    outcome(&ids[2], OutcomeColor::Other),
                ],
                winning_outcome_id: None,
                locks_at_ms: Some(1000),
                your_bet: None,
            });
        } else if let Some(prediction) = &mut room.prediction {
            let side = usize::try_from(points % 2).expect("few");
            let outcome = &mut prediction.outcomes[side];
            match kind {
                1 => {
                    outcome.points += points;
                    outcome.users += 1;
                    outcome.top_predictors = vec![TopPredictor {
                        id: NonZeroU64::new(points),
                        display_name: format!("Better{points}"),
                        points,
                        points_won: None,
                    }];
                }
                2 => {
                    prediction.your_bet = Some(YourBet {
                        outcome_id: outcome.id.clone(),
                        points: points + 1,
                        points_won: None,
                        result: None,
                    });
                }
                3 => prediction.your_bet = None,
                4 => {
                    prediction.status = PredictionStatus::Resolved;
                    prediction.winning_outcome_id = Some(outcome.id.clone());
                    if let Some(bet) = &mut prediction.your_bet {
                        bet.points_won = Some(0);
                        bet.result = Some(BetResult::Lost);
                    }
                }
                _ => room.prediction = None,
            }
        }
        self.app.publish_prediction(ROOM);
    }

    fn poll(&mut self) {
        let ids: Vec<String> = (0..3).map(|_| self.uuid()).collect();
        let kind = self.below(5);
        let room = self.app.chat.rooms.get_mut(&ROOM).expect("open");
        if kind == 0 {
            let choice = |id: &String| PollChoiceView {
                id: id.clone(),
                title: "This".to_owned(),
                votes_total: 0,
            };
            room.poll = Some(PollView {
                id: ids[0].clone(),
                title: "Which?".to_owned(),
                active: true,
                choices: vec![choice(&ids[1]), choice(&ids[2])],
                total_votes: 0,
                ends_at_ms: Some(1000),
                multi_choice: true,
                extra_vote_cost: Some(10),
                your_votes: Vec::new(),
            });
        } else if let Some(poll) = &mut room.poll {
            match kind {
                1 | 2 => {
                    poll.choices[1].votes_total += kind;
                    poll.total_votes += kind;
                }
                3 => {
                    poll.your_votes = vec![PollVote {
                        choice_id: poll.choices[0].id.clone(),
                        votes: 1,
                    }];
                }
                _ => poll.active = false,
            }
        }
        self.app.publish_poll(ROOM);
    }

    fn raid_or_train(&mut self) {
        let raid = self.uuid();
        let (viewers, kind) = (self.below(3), self.below(6));
        if viewers > 0 {
            let train = (kind != 0).then_some(HypeTrainView {
                level: kind,
                progress: viewers,
                goal: 100,
                expires_at_ms: 5,
                golden_kappa: viewers == 1,
            });
            self.app.set_hype_train(ROOM, train);
            return;
        }
        let text = if kind == 0 {
            r#"{"type":"raid_cancel_v2"}"#.to_owned()
        } else {
            format!(
                r#"{{"type":"raid_update_v2","raid":{{"id":"{raid}","target_id":"137",
                "target_login":"target","target_display_name":"Target{kind}",
                "force_raid_now_seconds":90,"viewer_count":{kind},"raid_created_at":1798405967}}}}"#
            )
        };
        self.app.on_raid(ROOM, &json(&text));
    }

    /// What Twitch remembers: something new, and something known.
    fn past(&mut self) {
        let mut history = Vec::new();
        for back in (0..4).rev() {
            let id = match self.some_said() {
                Some(said) if back % 2 == 0 => MessageId::from_twitch(&said),
                _ => MessageId::Twitch(self.random.random()),
            };
            let sender = chatter(20 + back);
            let at = crate::time::now_ms() - i64::try_from(back).expect("few") * 30;
            let text = "one from before".to_owned();
            history.push(ChatMsg::plain(id, sender, at, ChatKind::Normal, text));
        }
        self.app.on_chat_history(ROOM, Ok(history));
    }

    /// Sends a message that Twitch then has something to say about.
    fn send(&mut self) {
        let nonce: u128 = self.random.random();
        let now = Instant::now();
        let room = &self.app.chat.rooms[&ROOM];
        let how = SendAs::Chat { reply_to: None };
        let (kind, shown) = how.shown("one mine");
        let own = self.app.own_message(room, nonce, kind, shown);
        self.app.insert_chat_msg(ROOM, own);
        let room = self.app.chat.rooms.get_mut(&ROOM).expect("open");
        room.expect_answer(nonce, crate::chat::outbox::Via::Irc, now);
        let line = match self.below(3) {
            0 => "@room-id=1;msg-id=msg_slowmode :tmi.twitch.tv NOTICE #nas :Slow.".to_owned(),
            1 => "@room-id=1;msg-id=msg_rejected :tmi.twitch.tv NOTICE #nas :Held.".to_owned(),
            _ => {
                let id = self.uuid();
                format!(
                    "@id={id};room-id=1;user-id={ME};client-nonce={};display-name=Me;badges=vip/1;emotes=25:0-2 :me!m@m.tmi.twitch.tv PRIVMSG #nas :one mine",
                    crate::utils::NanoId::new(nonce)
                )
            }
        };
        self.irc(&line);
    }

    fn step(&mut self) {
        match self.below(44) {
            0 => self.change_emotes(),
            1 => self.change_art(),
            2 => self.change_cosmetic(),
            3 => self.redeem(false),
            4 => self.redeem(true),
            5 => self.pin(),
            6 => self.share(),
            7 if self.past => self.past(),
            8 => self.send(),
            9 => {
                if let Some(said) = self.some_said() {
                    let line = format!(
                        "@room-id=1;target-msg-id={said} :tmi.twitch.tv CLEARMSG #nas :gone"
                    );
                    self.irc(&line);
                }
            }
            10 => {
                let who = 20 + self.below(12);
                let how = ["ban-duration=60;", ""][usize::from(who.is_multiple_of(2))];
                let line = format!(
                    "@{how}room-id=1;target-user-id={who};tmi-sent-ts=1000 :tmi.twitch.tv CLEARCHAT #nas :chatter{who}"
                );
                self.irc(&line);
            }
            11 if self.below(4) == 0 => {
                self.irc("@room-id=1 :tmi.twitch.tv CLEARCHAT #nas");
            }
            12 => {
                let (slow, followers) = (self.below(3), self.below(3));
                let line = format!(
                    "@room-id=1;slow={slow};followers-only=-{followers};emote-only=1 :tmi.twitch.tv ROOMSTATE #nas"
                );
                self.irc(&line);
            }
            13 if self.below(20) == 0 => {
                self.app.record(|| Event::Closed(ROOM));
                wait();
                self.enter();
            }
            14 if self.below(20) == 0 => {
                let account = (
                    self.app.chat.account_login.clone(),
                    self.app.chat.account_id,
                );
                self.app.chat_on_logout();
                (self.app.chat.account_login, self.app.chat.account_id) = account;
                self.said.clear();
            }
            15 => self.app.chat_disconnect("test"),
            16 | 17 => self.predict(),
            18 => self.poll(),
            19 => self.raid_or_train(),
            _ => self.message(),
        }
        self.land();
    }

    /// Every picture arrives at once.
    fn land(&mut self) {
        for id in self.app.pictures.loading() {
            self.app.on_picture_loaded(id, true);
        }
    }

    /// Remembers how the room looks now. What happens next is later.
    fn look(&mut self) {
        let mut room = self.app.chat_snapshot_rooms().remove(0);
        room.view.own_mod = false;
        room.view.own_vip = false;
        room.view.own_standing = siphon_shared::riffle::OwnStanding::default();
        room.view.own_ban = None;
        room.view.followed.clear();
        self.seen.insert(crate::time::now_ms(), room);
        wait();
    }
}

/// What comes after this is at a later time.
fn wait() {
    std::thread::sleep(Duration::from_millis(2));
}

/// A chatter that wears nothing.
fn chatter(id: u64) -> siphon_shared::riffle::ChatUserView {
    siphon_shared::riffle::ChatUserView {
        seven_tv: None,
        id: NonZeroU64::new(id),
        login: format!("chatter{id}"),
        display_name: format!("Chatter{id}"),
        color: None,
        badges: Vec::new(),
        blocked: false,
    }
}

fn in_runtime(test: impl Future<Output = ()>) {
    compio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(test);
}

fn read_back(db: &mut SqliteConnection, at_ms: i64) -> Option<ChatRoomSnapshot> {
    replay::room_at(db, FAKE, ROOM, at_ms, true).expect("the database reads")
}

fn compare(folder: &Folder, seen: &BTreeMap<i64, ChatRoomSnapshot>) {
    let mut db = folder.open();
    for (number, (&at_ms, live)) in seen.iter().enumerate() {
        let mut saved = read_back(&mut db, at_ms).expect("the room was open");
        // The test makes up another message for the pin than was said. The real
        // one is the same, so it does not matter which of the two is drawn once
        // it has left the room.
        if let (Some(saved), Some(live)) = (&mut saved.view.pinned, &live.view.pinned)
            && saved.message.id == live.message.id
            && saved.message.text != live.message.text
        {
            saved.message.clone_from(&live.message);
        }
        for (saved, live) in saved.recent.iter().zip(&live.recent) {
            assert_eq!(saved, live, "a row at look {number}");
        }
        assert_eq!(&saved, live, "the room at look {number}");
    }
}

/// The test is worth nothing if the stage was empty.
fn assert_varied(seen: &BTreeMap<i64, ChatRoomSnapshot>) {
    let rows = || seen.values().flat_map(|room| &room.recent);
    let messages = || rows().filter_map(ChatRow::message);
    let some = |what: &str, there: bool| assert!(there, "no {what} on the stage");
    let cards = |there: fn(&ChatRoomSnapshot) -> bool| seen.values().any(there);
    some("prediction", cards(|room| room.view.prediction.is_some()));
    some("poll", cards(|room| room.view.poll.is_some()));
    some(
        "shared chat",
        cards(|room| room.view.shared_with.len() == 2),
    );
    some("raid", cards(|room| room.view.raid.is_some()));
    some("hype train", cards(|room| room.view.train.is_some()));
    some(
        "full room",
        seen.values().any(|room| room.recent.len() == 100),
    );
    some("pin", seen.values().any(|room| room.view.pinned.is_some()));
    some(
        "points icon",
        seen.values().any(|room| room.view.points_icon.is_some()),
    );
    some(
        "moderation",
        rows().any(|row| matches!(row, ChatRow::Moderation(_))),
    );
    some(
        "redemption",
        rows().any(|row| matches!(row, ChatRow::Redemption(_))),
    );
    some("deletion", messages().any(|msg| msg.deleted));
    some("mention", messages().any(|msg| msg.mention));
    some("reply", messages().any(|msg| msg.reply.is_some()));
    some("shared message", messages().any(|msg| msg.source.is_some()));
    some("paint", messages().any(|msg| msg.sender.seven_tv.is_some()));
    for delivery in [Delivery::Sent, Delivery::Held, Delivery::Refused] {
        some("delivery", messages().any(|msg| msg.delivery == delivery));
    }
    let kinds: HashSet<_> = messages()
        .map(|msg| std::mem::discriminant(&msg.kind))
        .collect();
    assert_eq!(kinds.len(), 9, "every kind of message");
    let emotes = |segment: &ChatSegment| match segment {
        ChatSegment::Text(_) => 0,
        ChatSegment::Emote { .. } => 1,
        ChatSegment::GiantEmote(_) => 2,
        ChatSegment::Cheer { .. } => 3,
        _ => 4,
    };
    let segments: BTreeSet<i32> = messages()
        .flat_map(|msg| msg.segments.iter().map(emotes))
        .collect();
    assert!(segments.is_superset(&(0..4).collect()), "{segments:?}");
}

fn find(folder: &Folder, query: &ChatQuery) -> ChatFound {
    search::find(&mut folder.open(), FAKE, query, true).expect("the database reads")
}

const EVERYTHING: ChatQuery = ChatQuery {
    channel: None,
    from: None,
    text: String::new(),
    before: None,
};

/// Each message is found once, as the window was sent it when it came.
fn compare_found(folder: &Folder, seen: &BTreeMap<i64, ChatRoomSnapshot>) {
    let mut found: Vec<FoundMessage> = Vec::new();
    loop {
        let page = find(
            folder,
            &ChatQuery {
                before: found.last().map(|last| last.at),
                ..EVERYTHING
            },
        );
        found.extend(page.found);
        if !page.more {
            break;
        }
    }
    assert!(found.is_sorted_by(|a, b| a.at > b.at), "the newest first");
    let mut compared = 0;
    for FoundMessage { message, .. } in &found {
        let of_it = |room: &ChatRoomSnapshot| {
            let mut messages = room.recent.iter().filter_map(ChatRow::message);
            messages.find(|msg| msg.id == message.id).cloned()
        };
        let mut views = seen.values().filter_map(of_it);
        let Some(first) = views.next() else {
            continue;
        };
        let last = views.next_back().unwrap_or_else(|| first.clone());
        assert!(message.deleted || !last.deleted, "{message:?}");
        assert_eq!(message.delivery, last.delivery);
        let first = ChatMessageView {
            deleted: message.deleted,
            delivery: message.delivery,
            ..first
        };
        assert_eq!(*message, first);
        compared += 1;
    }
    assert!(compared > 200, "only {compared} messages were found");
    if let Some((_, end)) = seen.last_key_value() {
        for msg in end.recent.iter().filter_map(ChatRow::message) {
            let saved = found.iter().find(|found| found.message.id == msg.id);
            if let Some(saved) = saved {
                assert_eq!(saved.message.deleted, msg.deleted, "{msg:?}");
            }
        }
    }
}

fn play(seed: u64) {
    in_runtime(async {
        let folder = Folder::new();
        let history = History::open_with(folder.db(), FAKE, Thread::default());
        let mut stage = Stage::new(Some(history), seed);
        stage.change_art();
        stage.land();
        for _ in 0..770 {
            stage.step();
            stage.look();
        }
        let before = crate::time::now_ms();
        stage.app.chat_history = None;
        compare(&folder, &stage.seen);
        assert_varied(&stage.seen);
        compare_found(&folder, &stage.seen);
        let mut db = folder.open();
        // No window is told who pinned it, only their name.
        let pinners = schema::pin::table.select(schema::pin::pinner).distinct();
        assert_eq!(pinners.load(&mut db), Ok(vec![Some(77_i64)]));
        assert!(read_back(&mut db, before + 1000).is_none(), "closed");
        assert!(read_back(&mut db, 1000).is_none(), "before it all");
    });
}

#[test]
fn every_moment_plays_back_as_it_was() {
    std::thread::scope(|scope| {
        for seed in 0..4 {
            scope.spawn(move || play(seed));
        }
    });
    let icon = &ImageKey::from("https://icon").id();
    let restored = RESTORED.lock().expect("no test failed").contains(icon);
    assert!(restored);
}

#[test]
fn saving_can_start_and_stop_at_any_time() {
    in_runtime(async {
        let folder = Folder::new();
        let mut stage = Stage::new(None, 7);
        for _ in 0..3 {
            // Somebody's older message can come after their timeout, and then it
            // is not deleted. Nothing in the room says so any more.
            stage.past = false;
            for _ in 0..350 {
                stage.step();
            }
            stage.past = true;
            stage.app.chat_history = Some(History::open_with(folder.db(), FAKE, Thread::default()));
            stage.app.record_everything();
            for _ in 0..150 {
                stage.look();
                stage.step();
            }
            stage.look();
            stage.app.chat_history = None;
            wait();
        }
        compare(&folder, &stage.seen);
    });
}

/// The loop does not wait for the disk when saving is turned off, and what comes
/// after waits for its turn.
#[test]
fn turning_saving_off_and_on_does_not_wait() {
    let folder = Folder::new();
    let (go, held) = mpsc::channel::<()>();
    let busy = Thread(Some(std::thread::spawn(move || {
        let _ = held.recv();
    })));
    let first = History::open_with(folder.db(), FAKE, busy);
    first.tell(Event::Opened(ROOM));
    let second = History::open_with(folder.db(), FAKE, first.stop());
    second.tell(Event::Closed(ROOM));
    assert!(!folder.db().exists(), "the first is still waiting");
    go.send(()).expect("still waiting");
    drop(second);
    let visits = schema::visit::table.count().get_result(&mut folder.open());
    assert_eq!(visits, Ok(1));
}

/// Writes messages down, each a room, a chatter and what they said.
fn say(folder: &Folder, said: &[(u64, u64, &str)]) {
    let mut writer = Writer::new(folder.open(), FAKE.read).expect("a writer");
    for (ms, &(room, who, text)) in (1_000..).zip(said) {
        let msg = ChatMsg::plain(
            MessageId::Twitch(rand::random()),
            chatter(who),
            ms,
            ChatKind::Normal,
            text.to_owned(),
        );
        let event = Event::Message {
            room,
            msg: Box::new(msg),
            mention: false,
            arrival: Arrival::Live,
        };
        writer.apply_whole(ms, event).expect("it is written");
    }
}

#[test]
fn messages_are_found_by_their_words_and_their_sender() {
    let folder = Folder::new();
    say(
        &folder,
        &[
            (1, 20, "Good game everyone"),
            (1, 21, "a good clean game"),
            (2, 20, "gamers, héllo_there"),
            (2, 20, "nice 😂😂"),
            (1, 22, "???"),
        ],
    );
    let texts = |query: ChatQuery| -> Vec<String> {
        let page = find(&folder, &query);
        assert!(!page.more);
        let found = page.found.into_iter();
        found.map(|found| found.message.text).collect()
    };
    let text = |text: &str| {
        texts(ChatQuery {
            text: text.to_owned(),
            ..EVERYTHING
        })
    };
    assert_eq!(
        text("GAME good"),
        ["a good clean game", "Good game everyone"]
    );
    assert_eq!(text("\"good game\""), ["Good game everyone"]);
    assert_eq!(
        text("\"good game"),
        ["Good game everyone"],
        "not closed yet"
    );
    assert_eq!(text("gam").len(), 3, "the start of a word");
    assert_eq!(text("g"), [""; 0], "one letter is a word");
    assert_eq!(text("a").len(), 1);
    assert_eq!(text("hello"), ["gamers, héllo_there"]);
    assert_eq!(text("hello_the"), ["gamers, héllo_there"]);
    assert_eq!(text("😂"), ["nice 😂😂"]);
    assert_eq!(text("game ???").len(), 3, "a sign is no word");
    for nothing in ["ame", "???", "* OR", "NOT text:", "good -clean"] {
        let found = text(nothing);
        assert!(found.is_empty() || nothing == "good -clean", "{found:?}");
    }
    assert_eq!(text("").len(), 5);

    let from = |from, channel, text: &str| {
        texts(ChatQuery {
            channel,
            from: Some(from),
            text: text.to_owned(),
            before: None,
        })
    };
    let by_id = ChatAuthor::Id(NonZeroU64::new(20).expect("an id"));
    let by_name = ChatAuthor::Name("CHATTER20".to_owned());
    for author in [by_id, by_name] {
        assert_eq!(from(author.clone(), None, "").len(), 3);
        assert_eq!(from(author.clone(), Some(1), ""), ["Good game everyone"]);
        assert_eq!(from(author, None, "gamer"), ["gamers, héllo_there"]);
    }
    let name = |name: &str| ChatAuthor::Name(name.to_owned());
    let several = from(name("Chatter2"), Some(1), "game");
    assert_eq!(several, ["a good clean game", "Good game everyone"]);
    for nobody in ["nobody", "hatter20", "c", "chatter_"] {
        assert_eq!(from(name(nobody), None, ""), [""; 0], "{nobody}");
    }
}

/// Chat that was saved in another form is neither read nor changed.
#[test]
fn another_version_is_left_alone() {
    #[derive(QueryableByName)]
    struct Left {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        tables: i64,
    }

    let folder = Folder::new();
    std::fs::create_dir_all(&folder.0).expect("a folder");
    let path = folder.db();
    let name = path.to_str().expect("text").to_owned();
    let mut old = SqliteConnection::establish(&name).expect("it opens");
    old.batch_execute("PRAGMA user_version = 4; CREATE TABLE message (id);")
        .expect("the old form");
    drop(old);
    let history = History::open_with(path, FAKE, Thread::default());
    history.tell(Event::Opened(ROOM));
    drop(history);
    let mut old = SqliteConnection::establish(&name).expect("it opens");
    let left: Left = diesel::sql_query("SELECT count(*) AS tables FROM sqlite_schema")
        .get_result(&mut old)
        .expect("a count");
    assert_eq!(left.tables, 1);
}

/// What is written twice, or was there before a crash, is not saved again.
#[test]
fn the_same_again_takes_no_room() {
    let folder = Folder::new();
    let emotes: EmoteMap = [emote(Provider::Ffz, "one", 1)].into();
    let art = TwitchArt {
        badges: [(
            "vip".to_owned(),
            [(
                "1".to_owned(),
                Badge {
                    image: "https://badge".into(),
                    title: None,
                },
            )]
            .into(),
        )]
        .into(),
        ..TwitchArt::default()
    };
    let worn = Cosmetic {
        paint: Some("red".to_owned()),
        ..Cosmetic::default()
    };
    let msg = |text: &str| {
        let mut sender = chatter(20);
        sender.badges.push(siphon_shared::riffle::ChatBadge {
            set: "vip".to_owned(),
            version: "1".to_owned(),
            title: None,
            image: None,
        });
        let id = MessageId::Twitch(rand::random());
        Box::new(ChatMsg::plain(
            id,
            sender,
            5,
            ChatKind::Normal,
            text.to_owned(),
        ))
    };
    for _ in 0..3 {
        // Never closed, as when the daemon is killed.
        let mut writer = Writer::new(folder.open(), FAKE.read).expect("a writer");
        let events = [
            Event::Opened(ROOM),
            Event::Room(ROOM, RoomLook::default()),
            Event::Room(ROOM, RoomLook::default()),
            Event::Emotes(Scope::Room(ROOM), Provider::Ffz, emotes.clone()),
            Event::Art(Scope::Room(ROOM), Box::new(art.clone())),
            Event::Cosmetic(20, Some(worn.clone())),
            Event::Message {
                room: ROOM,
                msg: msg("hi"),
                mention: false,
                arrival: Arrival::Live,
            },
        ];
        for event in events {
            writer.apply_whole(1000, event).expect("it is written");
        }
    }
    let mut db = folder.open();
    let mut count = |table: &str| -> i64 {
        #[derive(QueryableByName)]
        struct Rows {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            rows: i64,
        }
        let count = format!("SELECT count(*) AS rows FROM {table}");
        let found: Rows = diesel::sql_query(count)
            .get_result(&mut db)
            .expect("a count");
        found.rows
    };
    for table in [
        "look",
        "look_badge",
        "scope_emote",
        "scope_badge",
        "cosmetic",
        "paint",
    ] {
        assert_eq!(count(table), 1, "{table}");
    }
    for table in ["message", "visit", "room_state"] {
        assert_eq!(count(table), 3, "{table}");
    }
    assert_eq!(
        count("visit WHERE closed IS NULL"),
        1,
        "only the last can be open"
    );
}

#[test]
fn the_query_builder_knows_the_schema() {
    #[derive(QueryableByName)]
    struct Column {
        #[diesel(sql_type = diesel::sql_types::Text)]
        text: String,
    }
    let folder = Folder::new();
    let made: Vec<Column> = diesel::sql_query(
        "SELECT t.name || '.' || c.name || ' ' || CASE WHEN c.\"notnull\" OR c.pk > 0
            THEN '' ELSE 'maybe ' END || c.type AS text
         FROM pragma_table_list t JOIN pragma_table_info(t.name) c
         WHERE t.type = 'table' AND t.name NOT LIKE 'sqlite%'",
    )
    .load(&mut folder.open())
    .expect("the schema reads");
    let made: BTreeSet<String> = made.into_iter().map(|column| column.text).collect();

    let mut known = BTreeSet::new();
    let mut table = "";
    for line in include_str!("schema.rs").lines().map(str::trim) {
        if let Some((name, _)) = line.split_once(" (").filter(|_| line.ends_with(") {")) {
            table = name;
        } else if let Some((name, kind)) = line.split_once(" -> ")
            && !line.starts_with("joinable!")
        {
            let kind = kind.trim_end_matches(',');
            let inner = kind.strip_prefix("Nullable<");
            let maybe = if inner.is_some() { "maybe " } else { "" };
            let kind = match inner.unwrap_or(kind).trim_end_matches('>') {
                "BigInt" => "INTEGER",
                "Binary" => "BLOB",
                "Text" => "TEXT",
                other => panic!("no {other} in the database"),
            };
            known.insert(format!("{table}.{name} {maybe}{kind}"));
        }
    }
    assert_eq!(known, made);
}
