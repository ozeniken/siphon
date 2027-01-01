//! Saves chat to an SQLite database, enough of it to show a chat again as it
//! was at any moment. `notes/chat-history.md` explains the design.
//!
//! The app tells what happens as it happens ([`Event`]). A thread of its own
//! writes it down (`write.rs`) and reads moments back (`replay.rs`), so the
//! app's loop never waits for the disk.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use diesel::connection::AnsiTransactionManager;
use diesel::connection::SimpleConnection as _;
use diesel::connection::TransactionManager as _;
use diesel::prelude::*;
use diesel::sqlite::SqliteConnection;
use siphon_shared::riffle::ChatFound;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatQuery;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RoomModes;
use siphon_shared::riffle::RpcError;

use super::Sharer;
use super::cosmetics::Cosmetic;
use super::emote::EmoteMap;
use super::emote::Provider;
use super::image::ImageKey;
use super::message::ChatMsg;
use super::pins::Pin;
use super::room::RingRow;
use super::twitch_art::TwitchArt;
use crate::app::App;
use crate::app::JobDone;
use crate::picture::CACHE;

mod cards;
mod code;
mod replay;
mod schema;
mod search;
mod upgrade;
mod write;

use write::Writer;

/// What makes the database.
const SCHEMA: [&str; 3] = [
    include_str!("history/schema.sql"),
    include_str!("history/cards.sql"),
    include_str!("history/search.sql"),
];

/// `PRAGMA user_version` of what that makes. One higher for every change, with a
/// step in `upgrade.rs`.
const VERSION: i32 = 5;

/// How long events gather before they are written to the disk together. What a
/// crash can lose.
const GATHER: Duration = Duration::from_secs(1);

/// The time between two reports that chat could not be written.
const REPORT_EVERY: Duration = Duration::from_hours(1);

/// Something that happened to a chat.
#[derive(Debug)]
pub enum Event {
    /// A room starts, with nothing in it.
    Opened(u64),
    /// A room is gone, or its rows are.
    Closed(u64),
    Room(u64, RoomLook),
    Message {
        room: u64,
        msg: Box<ChatMsg>,
        mention: bool,
        arrival: Arrival,
    },
    /// Twitch's copy of a message took the place of ours.
    Became {
        room: u64,
        was: MessageId,
        msg: Box<ChatMsg>,
    },
    Delivered(u64, MessageId, Delivery),
    /// A moderator took one message down.
    Deleted(u64, MessageId),
    /// This also takes down the messages it says it does.
    Moderation(ModerationView),
    Redemption(Box<RedemptionView>),
    /// What a reward is called and costs.
    Label {
        room: u64,
        reward: RewardId,
        title: Option<String>,
        cost: Option<u64>,
    },
    Pinned {
        room: u64,
        pin: Option<Box<Pin>>,
        /// Whether what is pinned is for the signed-in account.
        mention: bool,
    },
    Prediction(u64, Option<Box<PredictionView>>),
    Poll(u64, Option<Box<PollView>>),
    Raid(u64, Option<Box<RaidView>>),
    HypeTrain(u64, Option<HypeTrainView>),
    /// All the emotes one provider has there.
    Emotes(Scope, Provider, EmoteMap),
    /// All the badges and cheermotes Twitch has there.
    Art(Scope, Box<TwitchArt>),
    Cosmetic(u64, Option<Cosmetic>),
    Sharer(Sharer),
    /// The channels a room shares its chat with.
    SharedWith(u64, Vec<u64>),
    /// Something drew this picture, and it is in the cache.
    Picture(ImageKey),
}

/// How a message got into a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// At the end of it.
    Live,
    /// From Twitch's history, where its time puts it.
    Past,
    /// Not at all: it is only pinned over it.
    Aside,
}

/// Where emotes and badges hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Everywhere,
    Room(u64),
    Chatter(u64),
}

/// The part of a room that is not in its rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomLook {
    pub joined: bool,
    pub modes: RoomModes,
    pub points_icon: Option<ImageKey>,
}

/// The files that pictures are in while the app draws them.
#[derive(Clone, Copy)]
struct Pictures {
    /// A picture's bytes.
    read: fn(PictureId) -> Option<Vec<u8>>,
    /// Whether there is a file with the picture.
    has: fn(PictureId) -> bool,
    /// Puts back one whose file is gone.
    write: fn(PictureId, &[u8]),
}

const FILES: Pictures = Pictures {
    read: |id| std::fs::read(CACHE.path(id)).ok(),
    has: |id| CACHE.find(id).is_some(),
    write: |id, bytes| {
        if let Err(error) = CACHE.write_blocking(id, bytes) {
            tracing::info!(target: "chat", "could not put back picture {id:032x}: {error}");
        }
    },
};

enum Job {
    Event(i64, Event),
    /// A room as it was at a time, in milliseconds.
    Read {
        room: u64,
        at_ms: i64,
        third_party: bool,
        answer: kanal::Sender<Result<Option<ChatRoomSnapshot>, String>>,
    },
    Search {
        query: ChatQuery,
        third_party: bool,
        answer: kanal::Sender<Result<ChatFound, String>>,
    },
}

impl Job {
    /// Tells whoever asked that there is no answer.
    fn refuse(self, why: &str) {
        match self {
            Self::Event(..) => {}
            Self::Read { answer, .. } => {
                let _ = answer.send(Err(why.to_owned()));
            }
            Self::Search { answer, .. } => {
                let _ = answer.send(Err(why.to_owned()));
            }
        }
    }
}

/// Where the thread says that chat is not being saved, in words for the user.
type Problems = kanal::Sender<String>;

/// The thread that writes, if there is one. Dropping this waits for it to end,
/// so the loop must not, except when the daemon ends.
#[derive(Default)]
pub struct Thread(Option<std::thread::JoinHandle<()>>);

impl Drop for Thread {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

/// The chat that is being saved. Dropping it ends that, once everything told so
/// far is on the disk. [`History::stop`] does not wait for that.
pub struct History {
    /// Before `thread`, which ends when this is gone.
    jobs: mpsc::Sender<Job>,
    thread: Thread,
    /// The pictures already told, so that each is told once.
    told: HashSet<ImageKey>,
    /// The pictures that were drawn before they were downloaded.
    awaited: HashSet<ImageKey>,
}

impl History {
    /// Saves to the database at `path`, which is made when there is none, once
    /// the thread `before` is done with it.
    pub fn open(path: PathBuf, before: Thread, problems: Problems) -> Self {
        Self::open_with(path, FILES, before, problems)
    }

    fn open_with(path: PathBuf, pictures: Pictures, before: Thread, problems: Problems) -> Self {
        let (jobs, todo) = mpsc::channel();
        let no_thread = problems.clone();
        let thread = std::thread::Builder::new()
            .name("chat-history".to_owned())
            .spawn(move || {
                drop(before);
                run(&path, pictures, &todo, &problems);
            })
            .inspect_err(|error| {
                let _ = no_thread.send(format!("Siphon is not saving chat: {error}"));
            })
            .ok();
        Self {
            jobs,
            thread: Thread(thread),
            told: HashSet::new(),
            awaited: HashSet::new(),
        }
    }

    fn send(&self, job: Job) {
        // The thread has said why it is gone.
        let _ = self.jobs.send(job);
    }

    /// Ends the saving. The thread still writes what it was told.
    pub fn stop(self) -> Thread {
        self.thread
    }

    pub fn tell(&self, event: Event) {
        self.send(Job::Event(crate::time::now_ms(), event));
    }
}

/// Opens the database. Makes it when there is none, and upgrades an older one.
fn open(path: &Path) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    #[derive(QueryableByName)]
    struct Made {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        user_version: i32,
    }

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let path = path.to_str().ok_or("its path is not text")?;
    let mut db = SqliteConnection::establish(path)?;
    // A power cut can undo the last transactions with this, but break nothing.
    // An upgrade needs foreign keys off, and a transaction cannot switch them.
    db.batch_execute(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = OFF;",
    )?;
    let made: Made = diesel::sql_query("PRAGMA user_version").get_result(&mut db)?;
    match made.user_version {
        0 => db.transaction(|db| {
            db.batch_execute(&SCHEMA.concat())?;
            db.batch_execute(&format!("PRAGMA user_version = {VERSION}"))
        })?,
        from => upgrade::upgrade(&mut db, from)?,
    }
    db.batch_execute("PRAGMA foreign_keys = ON")?;
    Ok(db)
}

fn run(path: &Path, pictures: Pictures, jobs: &mpsc::Receiver<Job>, problems: &Problems) {
    let opened = open(path).and_then(|db| Ok(Writer::new(db, pictures.read)?));
    let mut writer = match opened {
        Ok(writer) => writer,
        Err(error) => {
            let problem = format!("Siphon is not saving chat: {error} ({})", path.display());
            tracing::error!(target: "chat", "{problem}");
            let _ = problems.send(problem.clone());
            for job in jobs {
                job.refuse(&problem);
            }
            return;
        }
    };
    let mut failing = false;
    let mut reported: Option<Instant> = None;
    while let Ok(first) = jobs.recv() {
        let result = gather(&mut writer, pictures, first, jobs);
        if let Err(error) = &result
            && !failing
        {
            tracing::error!(target: "chat", "cannot save chat: {error}");
            if reported.is_none_or(|at| at.elapsed() >= REPORT_EVERY) {
                reported = Some(Instant::now());
                let _ = problems.send(format!("Siphon could not save some of the chat: {error}"));
            }
        }
        failing = result.is_err();
    }
    let at = writer.last.next(crate::time::now_ms());
    if let Err(error) = writer.close_visits(at) {
        tracing::error!(target: "chat", "cannot finish the chat history: {error}");
    }
}

/// Does `first` and what comes shortly after it, in one transaction. Returns the
/// first failure. One event that fails takes none of the others with it.
fn gather(
    writer: &mut Writer,
    pictures: Pictures,
    first: Job,
    jobs: &mpsc::Receiver<Job>,
) -> QueryResult<()> {
    let until = Instant::now() + GATHER;
    let mut result = Ok(());
    let mut next = Some(first);
    AnsiTransactionManager::begin_transaction(&mut writer.db)?;
    while let Some(job) = next {
        match job {
            Job::Event(ms, event) => {
                let applied = writer.apply_whole(ms, event);
                result = result.and(applied);
            }
            Job::Read {
                room,
                at_ms,
                third_party,
                answer,
            } => {
                let found = replay::room_at(&mut writer.db, pictures, room, at_ms, third_party);
                // Whoever asked may be gone.
                let _ = answer.send(found.map_err(|error| error.to_string()));
            }
            Job::Search {
                query,
                third_party,
                answer,
            } => {
                let found = search::find(&mut writer.db, pictures, &query, third_party);
                let _ = answer.send(found.map_err(|error| error.to_string()));
            }
        }
        // `kanal` has this too, and keeps a core busy for as long as it waits.
        next = jobs
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .ok();
    }
    if let Err(error) = AnsiTransactionManager::commit_transaction(&mut writer.db) {
        // Diesel has rolled it back, unless even that failed.
        return result.and(Err(error));
    }
    result
}

impl App {
    /// Whether chat is being saved.
    const fn saves_chat(&self) -> bool {
        self.chat_history.is_some()
    }

    /// Writes down what happened, when chat is being saved.
    pub(super) fn record(&self, event: impl FnOnce() -> Event) {
        if let Some(history) = &self.chat_history {
            history.tell(event());
        }
    }

    /// Starts or stops saving chat, as the config says.
    pub(crate) fn sync_chat_history(&mut self) {
        let wanted = self.config.save_chat;
        if wanted == self.saves_chat() {
            return;
        }
        if let Some(history) = self.chat_history.take() {
            self.chat_history_ending = history.stop();
        } else if let Some(path) = &self.chat_history_path {
            let before = std::mem::take(&mut self.chat_history_ending);
            let (problems, found) = kanal::unbounded();
            self.chat_history = Some(History::open(path.clone(), before, problems));
            self.report_chat_problems(found.to_async());
        }
        self.record_everything();
    }

    /// Passes on what the thread says, for as long as it runs.
    fn report_chat_problems(&self, found: kanal::AsyncReceiver<String>) {
        let jobs = self.jobs_tx.clone();
        compio::runtime::spawn(async move {
            while let Ok(problem) = found.recv().await {
                let _ = jobs.send(Box::new(JobDone::ChatNotSaved(problem)));
            }
        })
        .detach();
    }

    /// Writes down the chat as it is. Nobody did when it came to be.
    fn record_everything(&mut self) {
        if !self.saves_chat() {
            return;
        }
        for provider in Provider::ALL {
            self.record_global_emotes(provider);
        }
        self.record(|| {
            Event::Art(
                Scope::Everywhere,
                Box::new(self.chat.globals.twitch.clone()),
            )
        });
        for &chatter in self.chat.personal.merged.keys() {
            self.record_personal(chatter);
        }
        for (&chatter, worn) in &self.chat.cosmetics.known {
            self.record(|| Event::Cosmetic(chatter, worn.clone()));
        }
        for sharer in self.chat.sharers.known.values() {
            self.record(|| Event::Sharer(sharer.clone()));
        }
        let mut drawn: HashSet<ImageKey> = HashSet::new();
        for (&channel, room) in &self.chat.rooms {
            self.record(|| Event::Opened(channel));
            self.record_room(channel);
            for provider in Provider::ALL {
                self.record_room_emotes(channel, provider);
            }
            let art = || Box::new(room.emotes.twitch.clone());
            self.record(|| Event::Art(Scope::Room(channel), art()));
            for row in &room.ring {
                match row {
                    RingRow::Message(id) => self.record_message(channel, id, Arrival::Live),
                    RingRow::Moderation(row) => self.record(|| Event::Moderation(row.clone())),
                    RingRow::Redemption(row) => self.record(|| Event::Redemption(row.clone())),
                }
            }
            self.record_around(channel);
            let pin = room.pinned.as_ref().map(|pin| &pin.message);
            for msg in room.ring_messages().chain(pin) {
                drawn.extend(self.viewer().draws(room, msg));
            }
            drawn.extend(room.emotes.twitch.points_icon.clone());
        }
        for worn in self.chat.cosmetics.known.values().flatten() {
            drawn.extend(worn.pictures().cloned());
        }
        for image in &drawn {
            self.record_picture(image);
        }
    }

    pub(super) fn record_global_emotes(&self, provider: Provider) {
        let sets = &self.chat.globals.sets;
        self.record(|| Event::Emotes(Scope::Everywhere, provider, sets.of(provider).clone()));
    }

    pub(super) fn record_room_emotes(&self, channel: u64, provider: Provider) {
        if let Some(room) = self.chat.rooms.get(&channel) {
            let sets = &room.emotes.sets;
            self.record(|| {
                Event::Emotes(Scope::Room(channel), provider, sets.of(provider).clone())
            });
        }
    }

    /// The emotes that only this chatter can use.
    pub(super) fn record_personal(&self, chatter: u64) {
        for provider in Provider::ALL {
            self.record(|| {
                let sets = self.chat.personal.from(chatter, provider);
                let emotes = sets.into_iter().flatten();
                Event::Emotes(
                    Scope::Chatter(chatter),
                    provider,
                    emotes
                        .map(|(code, def)| (code.clone(), def.clone()))
                        .collect(),
                )
            });
        }
    }

    /// A room's modes and icon.
    pub(super) fn record_room(&self, channel: u64) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        self.record(|| {
            Event::Room(
                channel,
                RoomLook {
                    joined: room.status == ChatRoomStatus::Joined,
                    modes: room.modes,
                    points_icon: room.emotes.twitch.points_icon.clone(),
                },
            )
        });
        self.record(|| Event::SharedWith(channel, room.shared_with.clone()));
    }

    pub(super) fn record_prediction(&self, channel: u64) {
        if let Some(room) = self.chat.rooms.get(&channel) {
            let prediction = || self.shown_prediction(room).map(Box::new);
            self.record(|| Event::Prediction(channel, prediction()));
        }
    }

    pub(super) fn record_poll(&self, channel: u64) {
        if let Some(room) = self.chat.rooms.get(&channel) {
            self.record(|| Event::Poll(channel, room.shown_poll().map(Box::new)));
        }
    }

    /// What is over a room.
    pub(super) fn record_around(&self, channel: u64) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        self.record_pin(channel);
        self.record_prediction(channel);
        self.record_poll(channel);
        self.record(|| Event::Raid(channel, room.raid.clone().map(Box::new)));
        self.record(|| Event::HypeTrain(channel, room.train.clone()));
    }

    /// A message that is in the room by now.
    pub(super) fn record_message(&self, channel: u64, id: &MessageId, arrival: Arrival) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let Some(msg) = room.messages.get(id) else {
            return;
        };
        if let ChatKind::Redeemed { reward, .. } = msg.kind {
            self.record_label(channel, reward);
        }
        self.record(|| Event::Message {
            room: channel,
            mention: self.viewer().is_mention(room, msg),
            msg: Box::new(msg.clone()),
            arrival,
        });
    }

    /// What is known of a reward that a message was sent with.
    pub(super) fn record_label(&self, channel: u64, reward: RewardId) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let (title, cost) = self.viewer().reward_label(channel, room, reward);
        if title.is_some() || cost.is_some() {
            self.record(|| Event::Label {
                room: channel,
                reward,
                title,
                cost,
            });
        }
    }

    pub(super) fn record_pin(&self, channel: u64) {
        if let Some(room) = self.chat.rooms.get(&channel) {
            let pin = room.pinned.as_ref();
            self.record(|| Event::Pinned {
                room: channel,
                mention: pin.is_some_and(|pin| self.viewer().is_mention(room, &pin.message)),
                pin: pin.cloned().map(Box::new),
            });
        }
    }

    /// Keeps a picture that is drawn somewhere, now or once it is downloaded.
    pub(super) fn record_picture(&mut self, image: &ImageKey) {
        let Some(history) = &mut self.chat_history else {
            return;
        };
        if history.told.contains(image) {
            return;
        }
        if self.pictures.cached(image) {
            history.awaited.remove(image);
            history.told.insert(image.clone());
            history.tell(Event::Picture(image.clone()));
        } else {
            history.awaited.insert(image.clone());
        }
    }

    /// A picture was downloaded.
    pub(crate) fn record_landed(&mut self, image: &ImageKey) {
        let history = self.chat_history.as_ref();
        if history.is_some_and(|history| history.awaited.contains(image)) {
            self.record_picture(image);
        }
    }

    /// Reads a room as it was at a time.
    pub(crate) fn chat_at(
        &self,
        channel: u64,
        at_ms: i64,
    ) -> Result<impl Future<Output = Result<Response, RpcError>> + use<>, RpcError> {
        let answered = self.ask_history(move |third_party, answer| Job::Read {
            room: channel,
            at_ms,
            third_party,
            answer,
        })?;
        Ok(async move { Ok(Response::ChatAt(answered.await?.map(Box::new))) })
    }

    /// Finds saved messages.
    pub(crate) fn search_chat(
        &self,
        query: ChatQuery,
    ) -> Result<impl Future<Output = Result<Response, RpcError>> + use<>, RpcError> {
        let answered = self.ask_history(move |third_party, answer| Job::Search {
            query,
            third_party,
            answer,
        })?;
        let blocked = self.chat.blocks.users.clone();
        Ok(async move {
            let mut answer = answered.await?;
            for found in &mut answer.found {
                let sender = &mut found.message.sender;
                sender.blocked = sender.id.is_some_and(|id| blocked.contains(&id));
            }
            Ok(Response::ChatFound(answer))
        })
    }

    /// Gives the thread something to read, and returns its answer. `job` is told
    /// whether third-party emotes are drawn.
    fn ask_history<T, F>(
        &self,
        job: F,
    ) -> Result<impl Future<Output = Result<T, RpcError>> + use<T, F>, RpcError>
    where
        F: FnOnce(bool, kanal::Sender<Result<T, String>>) -> Job,
    {
        let history = self
            .chat_history
            .as_ref()
            .ok_or_else(|| RpcError::BadRequest("chat is not being saved".to_owned()))?;
        let (answer, answered) = kanal::bounded(1);
        history.send(job(self.config.chat_third_party_emotes, answer));
        Ok(async move {
            let answer = answered.as_async().recv().await;
            answer
                .unwrap_or_else(|_| Err("there is no chat history".to_owned()))
                .map_err(RpcError::Failed)
        })
    }
}

#[cfg(all(test, not(miri)))]
mod tests;
