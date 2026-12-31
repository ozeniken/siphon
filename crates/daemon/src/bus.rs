//! Entity-level update bus between the daemon's spawned tasks and its loop.
//!
//! Producers are spawned components (registry, metrics, disk); the only consumer
//! is the daemon loop, which drains the queue and encodes it into each connected
//! UI. There is one queue, not one per connection: a slow connection is detected
//! by its own outbound buffer and dropped, and the UI resyncs from a snapshot.
//!
//! Updates are coalesced by entity on the way in, so a burst of changes to one
//! row costs the loop one frame carrying its latest value.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::task::Poll;

use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::Update;

use crate::constants::LOG_CAP;
use crate::spool::ConsumerWake;

/// One published change with the revision it belongs to.
#[derive(Debug, Clone)]
pub struct Broadcast {
    pub revision: u64,
    pub update: Update,
}

pub struct Bus {
    revision: Cell<u64>,
    /// Coalesced updates waiting for the daemon loop.
    pending: RefCell<Coalescer>,
    logs: RefCell<VecDeque<LogEntry>>,
    next_log: Cell<u64>,
    /// Wakes the loop when an update lands.
    wake: Rc<ConsumerWake>,
}

impl Bus {
    #[must_use]
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            revision: Cell::new(0),
            pending: RefCell::new(Coalescer::default()),
            logs: RefCell::new(VecDeque::with_capacity(LOG_CAP)),
            next_log: Cell::new(1),
            wake: ConsumerWake::new(),
        })
    }

    /// Appends one event with no stream identity.
    pub fn log(&self, level: LogLevel, source: LogSource, message: impl Into<String>) {
        self.log_channel(level, source, message, None, None);
    }

    /// Appends one event and queues it for every connected UI.
    ///
    /// The ring is updated before the publish, so a UI that reconnects between
    /// the two sees the line exactly once.
    pub fn log_channel(
        &self,
        level: LogLevel,
        source: LogSource,
        message: impl Into<String>,
        channel: Option<u64>,
        stream_id: Option<NonZeroU64>,
    ) {
        let seq = self.next_log.get();
        self.next_log.set(seq.wrapping_add(1));
        let entry = LogEntry {
            seq,
            at_ms: crate::time::now_ms(),
            level,
            source,
            message: message.into(),
            channel,
            stream_id,
        };
        {
            let mut logs = self.logs.borrow_mut();
            if logs.len() == LOG_CAP {
                logs.pop_front();
            }
            logs.push_back(entry.clone());
        }
        self.publish(Update::Log(entry));
    }

    /// The event ring, oldest first.
    #[must_use]
    pub fn logs(&self) -> Vec<LogEntry> {
        self.logs.borrow().iter().cloned().collect()
    }

    /// Queues one complete entity update, coalescing it with an earlier value of
    /// the same entity that the loop has not drained yet.
    pub fn publish(&self, update: Update) {
        let revision = self.revision.get().wrapping_add(1);
        self.revision.set(revision);
        self.pending
            .borrow_mut()
            .push(Broadcast { revision, update });
        self.wake.wake();
    }

    /// Takes everything queued since the last drain, oldest revision first.
    #[must_use]
    pub fn take_pending(&self) -> Vec<Broadcast> {
        self.pending.borrow_mut().finish()
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.borrow().entries.is_empty()
    }

    /// Resolves when an update is waiting. The loop re-arms this after draining.
    pub async fn wait(self: &Rc<Self>) {
        poll_fn(|context| {
            if self.has_pending() {
                return Poll::Ready(());
            }
            self.wake.park(context);
            if self.has_pending() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Coalesces updates by entity so one frame carries the latest value of each
/// row instead of every intermediate step.
#[derive(Default)]
struct Coalescer {
    entries: Vec<Broadcast>,
    index: HashMap<Key, usize>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Config,
    Auth,
    Drops,
    Conn,
    Pending,
    Channel(u64),
    Pipeline(StreamKey),
    Error,
    Update,
    ChatRow(u64, ChatRowId),
    ChatPin(u64),
    ChatPrediction(u64),
    ChatPoll(u64),
    ChatRaid(u64),
    ChatHypeTrain(u64),
    ChatRoom(u64),
    ChatEmotes(u64),
    Bits,
    Rewards(u64),
    Identity(u64),
    Follow(u64),
    Cheers(u64),
    OwnEmotes(u64),
    Recordings,
}

impl Key {
    fn of(update: &Update) -> Option<Self> {
        match update {
            Update::Config(_) => Some(Self::Config),
            Update::Auth(_) => Some(Self::Auth),
            Update::Drops(_) => Some(Self::Drops),
            Update::Conn(_) => Some(Self::Conn),
            Update::Pending(_) => Some(Self::Pending),
            Update::ChannelUpsert(channel) => Some(Self::Channel(channel.id)),
            Update::ChannelRemove(id) => Some(Self::Channel(*id)),
            Update::PipelineUpsert(pipeline) => Some(Self::Pipeline(pipeline.key.clone())),
            Update::PipelineRemove(key) => Some(Self::Pipeline(key.clone())),
            Update::Error(_) => Some(Self::Error),
            Update::Update(_) => Some(Self::Update),
            Update::ChatRow(row) => Some(Self::ChatRow(row.channel(), row.id())),
            Update::ChatPin { channel, .. } => Some(Self::ChatPin(*channel)),
            Update::ChatPrediction { channel, .. } => Some(Self::ChatPrediction(*channel)),
            Update::ChatPoll { channel, .. } => Some(Self::ChatPoll(*channel)),
            Update::ChatRaid { channel, .. } => Some(Self::ChatRaid(*channel)),
            Update::ChatHypeTrain { channel, .. } => Some(Self::ChatHypeTrain(*channel)),
            Update::ChatRoomState { channel, .. } => Some(Self::ChatRoom(*channel)),
            Update::ChatEmotesChanged { channel } => Some(Self::ChatEmotes(*channel)),
            Update::Bits(_) => Some(Self::Bits),
            Update::Rewards { channel, .. } => Some(Self::Rewards(*channel)),
            Update::Identity { channel, .. } => Some(Self::Identity(*channel)),
            Update::Follow { channel, .. } => Some(Self::Follow(*channel)),
            Update::Cheers { channel, .. } => Some(Self::Cheers(*channel)),
            Update::OwnEmotes { channel, .. } => Some(Self::OwnEmotes(*channel)),
            Update::RecordingsChanged => Some(Self::Recordings),
            // The event log and stream events are append-only; coalescing would lose
            // entries, and for a stream event the transition *is* the value. Lanes are per
            // connection and written straight to the owning connection's outbound queue,
            // so they never reach the bus at all; naming them here means a future
            // publisher cannot coalesce one connection's row with another's.
            Update::Log(_)
            | Update::StreamEvent(_)
            | Update::Lane(_)
            | Update::ChatNotice { .. }
            | Update::RewardRedeemed { .. }
            | Update::IdentityChanged { .. }
            | Update::FollowChanged { .. }
            | Update::ChatEchoed { .. }
            | Update::LaneRemove(_)
            | Update::StreamConfig { .. } => None,
        }
    }
}

impl Coalescer {
    fn push(&mut self, broadcast: Broadcast) {
        if let Some(key) = Key::of(&broadcast.update) {
            if let Some(&position) = self.index.get(&key) {
                self.entries[position] = broadcast;
                return;
            }
            self.index.insert(key, self.entries.len());
        }
        self.entries.push(broadcast);
    }

    fn finish(&mut self) -> Vec<Broadcast> {
        let mut entries = std::mem::take(&mut self.entries);
        self.index.clear();
        entries.sort_by_key(|broadcast| broadcast.revision);
        entries
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ConnHealth;
    use siphon_shared::riffle::PipelineState;
    use siphon_shared::riffle::PipelineView;

    use super::*;

    #[test]
    fn one_entity_keeps_only_its_latest_value() {
        let bus = Bus::new();
        bus.publish(Update::Conn(ConnHealth::Connected));
        bus.publish(Update::Conn(ConnHealth::Connecting));
        let pending = bus.take_pending();
        assert_eq!(pending.len(), 1);
        assert!(matches!(
            pending[0].update,
            Update::Conn(ConnHealth::Connecting)
        ));
        assert_eq!(pending[0].revision, 2);
    }

    /// A restream reuses the channel and the quality. The old broadcast's
    /// removal must reach the window even when the new one starts before the
    /// loop drains the queue.
    #[test]
    fn two_broadcasts_of_one_channel_are_separate_pipelines() {
        let broadcast =
            |id| StreamKey::new(7, None).with_stream(NonZeroU64::new(id).expect("a broadcast id"));
        let started = |id| {
            Update::PipelineUpsert(PipelineView {
                qualities: Vec::new(),
                audio_only: false,
                key: broadcast(id),
                title: String::new(),
                variant: None,
                state: PipelineState::Live,
                recording: true,
                live_edge_ms: None,
                last_error: None,
                disk: None,
            })
        };
        let bus = Bus::new();
        bus.publish(started(1));
        bus.publish(Update::PipelineRemove(broadcast(1)));
        bus.publish(started(2));

        let pending = bus.take_pending();
        assert_eq!(pending.len(), 2, "{pending:?}");
        assert!(matches!(&pending[0].update, Update::PipelineRemove(key) if *key == broadcast(1)));
        assert!(
            matches!(&pending[1].update, Update::PipelineUpsert(view) if view.key == broadcast(2))
        );
    }

    #[test]
    fn chat_entities_coalesce_by_message_or_room() {
        use siphon_shared::riffle::ChatColor;
        use siphon_shared::riffle::ChatKind;
        use siphon_shared::riffle::ChatMessageView;
        use siphon_shared::riffle::ChatRoomStatus;
        use siphon_shared::riffle::ChatRow;
        use siphon_shared::riffle::ChatUserView;
        use siphon_shared::riffle::MessageId;
        use siphon_shared::riffle::RoomModes;

        let message = |id: &str, text: &str| ChatMessageView {
            channel: 7,
            id: MessageId::from_twitch(id),
            sender: ChatUserView {
                seven_tv: None,
                id: NonZeroU64::new(1),
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: Some(ChatColor::Twitch(0)),
                badges: Vec::new(),
                blocked: false,
            },
            sent_at_ms: 0,
            kind: ChatKind::Normal,
            text: text.to_owned(),
            segments: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            delivery: siphon_shared::riffle::Delivery::Sent,
            source: None,
            mention: false,
        };
        let bus = Bus::new();
        bus.publish(Update::ChatRow(Box::new(ChatRow::Message(message(
            "a", "1",
        )))));
        bus.publish(Update::ChatRow(Box::new(ChatRow::Message(message(
            "a", "2",
        )))));
        bus.publish(Update::ChatRow(Box::new(ChatRow::Message(message(
            "b", "1",
        )))));
        bus.publish(Update::ChatPin {
            channel: 7,
            pinned: None,
        });
        bus.publish(Update::ChatPin {
            channel: 7,
            pinned: None,
        });
        bus.publish(Update::ChatPrediction {
            channel: 7,
            prediction: None,
        });
        bus.publish(Update::ChatPoll {
            channel: 7,
            poll: None,
        });
        bus.publish(Update::ChatRoomState {
            channel: 7,
            status: ChatRoomStatus::Joined,
            room_state: RoomModes::default(),
            own_mod: false,
            own_vip: false,
            own_standing: siphon_shared::riffle::OwnStanding::default(),
            own_ban: None,
            shared_with: Vec::new(),
            followed: Vec::new(),
            points_icon: None,
        });
        bus.publish(Update::ChatNotice {
            channel: 7,
            message: "x".to_owned(),
        });
        bus.publish(Update::ChatNotice {
            channel: 7,
            message: "y".to_owned(),
        });

        let pending = bus.take_pending();
        assert_eq!(pending.len(), 8);
        let messages: Vec<&ChatMessageView> = pending
            .iter()
            .filter_map(|broadcast| match &broadcast.update {
                Update::ChatRow(row) => row.message(),
                _ => None,
            })
            .collect();
        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .any(|message| message.id == MessageId::from_twitch("a") && message.text == "2")
        );
        assert_eq!(
            pending
                .iter()
                .filter(|broadcast| matches!(broadcast.update, Update::ChatNotice { .. }))
                .count(),
            2,
            "notices are append-only"
        );
    }

    #[test]
    fn append_only_updates_are_not_coalesced() {
        let bus = Bus::new();
        bus.log(LogLevel::Info, LogSource::App, "one");
        bus.log(LogLevel::Info, LogSource::App, "two");
        let pending = bus.take_pending();
        assert_eq!(pending.len(), 2);
        assert!(!bus.has_pending());
    }
}
