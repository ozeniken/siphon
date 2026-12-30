//! The chat rooms as the window has them.
//!
//! A room's messages are apart from everything else it says about itself, so
//! a new message wakes only what lists messages. Each row is shared and never
//! changed: a message that changes is a new row in the old one's place. So
//! nothing copies or compares a whole room.

use std::rc::Rc;

use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::RoomModes;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::shared::Shared;

/// The most rows a room keeps.
const ROWS: usize = 200;

/// A room's rows, oldest first.
pub type ChatRows = [Shared<ChatRow>];

/// One room.
#[derive(Clone, Copy)]
pub struct ChatRoom {
    pub channel: u64,
    /// Everything but the rows.
    pub view: RwSignal<ChatRoomView, LocalStorage>,
    pub rows: RwSignal<Vec<Shared<ChatRow>>, LocalStorage>,
}

impl ChatRoom {
    fn new(view: ChatRoomView) -> Self {
        Self {
            channel: view.channel,
            view: RwSignal::new_local(view),
            rows: RwSignal::new_local(Vec::new()),
        }
    }

    fn change(self, change: impl FnOnce(&mut ChatRoomView)) {
        let mut view = self.view.get_untracked();
        change(&mut view);
        if self.view.with_untracked(|current| *current != view) {
            self.view.set(view);
        }
    }

    pub fn has(self, id: &ChatRowId) -> bool {
        self.rows
            .with_untracked(|rows| place_of(rows, id).is_some())
    }

    /// Puts a row in the place of the one called `id`, or among the others by
    /// its time when there is none. The same row again changes nothing.
    fn put(self, id: &ChatRowId, row: ChatRow) {
        let at = self.rows.with_untracked(|rows| place_of(rows, id));
        if let Some(at) = at {
            if self.rows.with_untracked(|rows| *rows[at] != row) {
                self.rows.update(|rows| rows[at] = Shared::new(row));
            }
            return;
        }
        self.rows.update(|rows| {
            let at = rows.partition_point(|known| known.at_ms() <= row.at_ms());
            rows.insert(at, Shared::new(row));
            if rows.len() > ROWS {
                rows.drain(..rows.len() - ROWS);
            }
        });
    }

    /// Takes the rows of a snapshot. The ones that are here already stay the
    /// same, so that they are not drawn again.
    fn replace(self, incoming: Vec<ChatRow>) {
        let rows: Vec<_> = self.rows.with_untracked(|rows| {
            let kept = |row: ChatRow| {
                place_of(rows, &row.id())
                    .map(|at| &rows[at])
                    .filter(|known| ***known == row)
                    .cloned()
                    .unwrap_or_else(|| Shared::new(row))
            };
            incoming.into_iter().map(kept).collect()
        });
        if self.rows.with_untracked(|current| *current != rows) {
            self.rows.set(rows);
        }
    }
}

/// Where a row is. Changes are mostly of new rows.
fn place_of(rows: &ChatRows, id: &ChatRowId) -> Option<usize> {
    rows.iter().rposition(|row| row.id() == *id)
}

/// Every room, in the order they came.
#[derive(Clone, Copy)]
pub struct ChatRooms(RwSignal<Rc<Vec<ChatRoom>>, LocalStorage>);

impl ChatRooms {
    pub fn new() -> Self {
        Self(RwSignal::new_local(Rc::new(Vec::new())))
    }

    /// The rooms there are. Tracks the list, not what the rooms hold.
    pub fn all(self) -> Rc<Vec<ChatRoom>> {
        self.0.get()
    }

    /// One room. Tracks the list, not what the room holds.
    pub fn get(self, channel: u64) -> Option<ChatRoom> {
        self.0.with(|rooms| find(rooms, channel))
    }

    pub fn get_untracked(self, channel: u64) -> Option<ChatRoom> {
        self.0.with_untracked(|rooms| find(rooms, channel))
    }

    /// The room, which is made when the daemon's first word about it comes
    /// before any snapshot has it.
    fn obtain(self, channel: u64) -> ChatRoom {
        self.get_untracked(channel).unwrap_or_else(|| {
            let room = ChatRoom::new(empty_chat_room(channel));
            let mut rooms = (*self.0.get_untracked()).clone();
            rooms.push(room);
            self.0.set(Rc::new(rooms));
            room
        })
    }

    pub fn change(self, channel: u64, change: impl FnOnce(&mut ChatRoomView)) {
        self.obtain(channel).change(change);
    }

    /// Adds a row to its room, or changes the one with its id.
    pub fn put(self, row: ChatRow) {
        self.obtain(row.channel()).put(&row.id(), row);
    }

    /// Gives a row another name, in the place it has. Without the old one, it
    /// is added.
    pub fn rename(self, old: &ChatRowId, row: ChatRow) {
        let room = self.obtain(row.channel());
        let id = row.id();
        room.put(if room.has(old) { old } else { &id }, row);
    }

    /// Takes the rooms of a snapshot. What it does not have is gone.
    pub fn reset(self, incoming: Vec<ChatRoomSnapshot>) {
        let rooms = incoming
            .into_iter()
            .map(|ChatRoomSnapshot { view, recent }| {
                let room = match self.get_untracked(view.channel) {
                    Some(room) => {
                        room.change(|current| *current = view);
                        room
                    }
                    None => ChatRoom::new(view),
                };
                room.replace(recent);
                room
            })
            .collect();
        self.0.set(Rc::new(rooms));
    }

    pub fn clear(self) {
        if self.0.with_untracked(|rooms| !rooms.is_empty()) {
            self.0.set(Rc::default());
        }
    }

    pub fn remove(self, channel: u64) {
        if self.get_untracked(channel).is_some() {
            let mut rooms = (*self.0.get_untracked()).clone();
            rooms.retain(|room| room.channel != channel);
            self.0.set(Rc::new(rooms));
        }
    }
}

fn find(rooms: &[ChatRoom], channel: u64) -> Option<ChatRoom> {
    rooms.iter().find(|room| room.channel == channel).copied()
}

/// A room nothing is known about yet.
pub fn empty_chat_room(channel: u64) -> ChatRoomView {
    ChatRoomView {
        channel,
        status: ChatRoomStatus::Joining,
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
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ModerationAction;
    use siphon_shared::riffle::ModerationView;
    use zgui::reactive::Mounted;
    use zgui::reactive::install;

    use super::*;

    fn mounted(test: impl FnOnce()) {
        install().ok();
        let scope = Mounted::new();
        scope.with(test);
        scope.unmount();
    }

    fn row(channel: u64, at_ms: i64) -> ChatRow {
        ChatRow::Moderation(ModerationView {
            channel,
            at_ms,
            action: ModerationAction::Clear,
        })
    }

    fn times(rooms: ChatRooms, channel: u64) -> Vec<i64> {
        let room = rooms.get_untracked(channel).expect("a room");
        let at = |rows: &Vec<Shared<ChatRow>>| rows.iter().map(|row| row.at_ms()).collect();
        room.rows.with_untracked(at)
    }

    #[test]
    fn a_full_room_loses_its_oldest_rows() {
        mounted(|| {
            let rooms = ChatRooms::new();
            for at in (0..205).rev() {
                rooms.put(row(7, at));
            }
            rooms.put(row(8, 1));
            // The last five came late and were the oldest.
            assert_eq!(times(rooms, 7), (5..205).collect::<Vec<_>>());
            assert_eq!(times(rooms, 8), [1]);
        });
    }

    #[test]
    fn a_snapshot_keeps_the_rows_it_repeats() {
        mounted(|| {
            let rooms = ChatRooms::new();
            for channel in [7, 8] {
                rooms.put(row(channel, 1));
            }
            let room = rooms.get_untracked(7).expect("a room");
            let before = room.rows.get_untracked();
            rooms.reset(vec![ChatRoomSnapshot {
                view: empty_chat_room(7),
                recent: vec![row(7, 1), row(7, 2)],
            }]);
            let after = room.rows.get_untracked();
            assert_eq!(after.len(), 2);
            assert!(after[0] == before[0], "the row was made again");
            assert!(rooms.get_untracked(8).is_none());
        });
    }
}
