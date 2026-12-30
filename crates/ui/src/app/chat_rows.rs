//! Which of a room's rows the chat shows: timeouts of one person fold
//! into one line, and what somebody sends over and over is left out, like
//! everything from the people the account has blocked.

use std::num::NonZeroU64;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::settings::ChatClientPrefs;

use crate::chat_rooms::ChatRows;

/// How many rows up a timeout is looked for that the next one folds into.
const FOLD_ROWS: usize = 20;
/// How long after it the next one still does.
const FOLD_MS: i64 = 60_000;

/// How many of a chatter's messages a new one is compared with, and how old
/// they may be. Chatterino's defaults.
const REPEAT_LOOKBACK: usize = 3;
const REPEAT_MS: i64 = 5_000;
/// The share of two texts, in tenths, that has to be the same.
const REPEAT_TENTHS: usize = 9;

/// One row to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown {
    /// Where it is in the room's list.
    pub at: usize,
    /// How many timeouts it stands for; one for everything else.
    pub times: u32,
}

/// The rows to show, in order.
pub(super) fn shown(recent: &ChatRows, prefs: ChatClientPrefs, account: Option<u64>) -> Vec<Shown> {
    let mut rows: Vec<Shown> = Vec::with_capacity(recent.len());
    for (at, row) in recent.iter().enumerate() {
        let changes_emotes = row
            .message()
            .is_some_and(|msg| matches!(msg.kind, ChatKind::EmoteChange { .. }));
        if changes_emotes && !prefs.emote_changes || prefs.hide_blocked && by_blocked(row) {
            continue;
        }
        if prefs.collapse_timeouts
            && let Some(user) = timed_out(row)
            && let Some(first) = rows.iter_mut().rev().take(FOLD_ROWS).find(|shown| {
                let before = &recent[shown.at];
                timed_out(before) == Some(user) && row.at_ms() - before.at_ms() <= FOLD_MS
            })
        {
            // The newest stands where the first was, so that nothing jumps.
            first.at = at;
            first.times += 1;
            continue;
        }
        if prefs.hide_repeats && is_repeat(recent, at, account) {
            continue;
        }
        rows.push(Shown { at, times: 1 });
    }
    rows
}

/// Whether a row is of somebody the account has blocked.
pub(super) const fn by_blocked(row: &ChatRow) -> bool {
    match row {
        ChatRow::Message(row) => row.sender.blocked,
        ChatRow::Redemption(row) => row.user.blocked,
        ChatRow::Moderation(row) => match &row.action {
            ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) => user.blocked,
            ModerationAction::Clear => false,
        },
    }
}

/// Whose timeout or ban a row tells of. A cleared chat has nobody.
const fn timed_out(row: &ChatRow) -> Option<NonZeroU64> {
    match row {
        ChatRow::Moderation(row) => match &row.action {
            ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) => Some(user.id),
            ModerationAction::Clear => None,
        },
        ChatRow::Message(_) | ChatRow::Redemption(_) => None,
    }
}

/// Whether a message says nearly what its sender just said. Mentions, the
/// account's own messages and the ones of moderators always stay.
fn is_repeat(recent: &ChatRows, at: usize, account: Option<u64>) -> bool {
    let Some(msg) = recent[at].message() else {
        return false;
    };
    let plain = matches!(msg.kind, ChatKind::Normal | ChatKind::Action);
    let trusted = msg
        .sender
        .badges
        .iter()
        .any(|badge| matches!(badge.set.as_str(), "broadcaster" | "moderator"));
    if !plain
        || msg.mention
        || trusted
        || account.is_some() && account == msg.sender.id.map(NonZeroU64::get)
    {
        return false;
    }
    recent[..at]
        .iter()
        .rev()
        .filter_map(|row| row.message())
        .take_while(|before| msg.sent_at_ms - before.sent_at_ms <= REPEAT_MS)
        .filter(|before| before.sender.id == msg.sender.id)
        .take(REPEAT_LOOKBACK)
        .any(|before| similar(&before.text, &msg.text))
}

/// Whether two texts are the same but for one stretch in them.
fn similar(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let longest = left.len().max(right.len());
    let shortest = left.len().min(right.len());
    let same = |pairs: &mut dyn Iterator<Item = (&u8, &u8)>| {
        pairs
            .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
            .count()
    };
    let start = same(&mut left.iter().zip(right));
    let end = same(&mut left.iter().rev().zip(right.iter().rev())).min(shortest - start);
    (start + end) * 10 >= longest * REPEAT_TENTHS
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChatMessageView;
    use siphon_shared::riffle::ChatUserView;
    use siphon_shared::riffle::MessageId;
    use siphon_shared::riffle::ModeratedUser;
    use siphon_shared::riffle::ModerationView;

    use super::*;
    use crate::shared::Shared;

    fn message(user: u64, sent_at_ms: i64, text: &str) -> ChatRow {
        ChatRow::Message(ChatMessageView {
            channel: 1,
            id: MessageId::Twitch(sent_at_ms.unsigned_abs().into()),
            sender: ChatUserView {
                seven_tv: None,
                id: NonZeroU64::new(user),
                login: user.to_string(),
                display_name: user.to_string(),
                color: None,
                badges: Vec::new(),
                blocked: false,
            },
            sent_at_ms,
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
        })
    }

    /// A ban of this user, or a cleared chat.
    fn cleared(user: u64, at_ms: i64) -> ChatRow {
        let user = NonZeroU64::new(user).map(|id| ModeratedUser {
            id,
            display_name: String::new(),
            blocked: false,
        });
        ChatRow::Moderation(ModerationView {
            channel: 1,
            at_ms,
            action: user.map_or(ModerationAction::Clear, ModerationAction::Ban),
        })
    }

    fn places(recent: &[ChatRow], prefs: ChatClientPrefs) -> Vec<(usize, u32)> {
        let recent: Vec<_> = recent.iter().cloned().map(Shared::new).collect();
        shown(&recent, prefs, Some(9))
            .into_iter()
            .map(|row| (row.at, row.times))
            .collect()
    }

    #[test]
    fn timeouts_of_one_person_fold_where_the_first_was() {
        let recent = [
            cleared(5, 0),
            message(1, 10, "wow"),
            cleared(5, 20),
            cleared(6, 30),
            cleared(5, 40),
            cleared(5, 90_000),
            cleared(0, 90_001),
            cleared(0, 90_002),
        ];
        let mut prefs = ChatClientPrefs::default();
        assert_eq!(
            places(&recent, prefs),
            [(4, 3), (1, 1), (3, 1), (5, 1), (6, 1), (7, 1)]
        );
        prefs.collapse_timeouts = false;
        assert_eq!(places(&recent, prefs).len(), recent.len());
    }

    #[test]
    fn a_near_repeat_is_left_out_but_not_ones_own() {
        let spam = "buy followers at this place right now";
        let ChatRow::Message(mut named) = message(1, 400, spam) else {
            unreachable!("a message");
        };
        named.mention = true;
        let recent = [
            message(1, 0, spam),
            message(1, 100, &format!("{spam} 1")),
            message(2, 200, spam),
            message(1, 300, "something else"),
            ChatRow::Message(named),
            message(9, 500, spam),
            message(9, 600, spam),
            message(2, 9_000, spam),
        ];
        let mut prefs = ChatClientPrefs::default();
        let kept: Vec<usize> = places(&recent, prefs).iter().map(|row| row.0).collect();
        assert_eq!(kept, [0, 2, 3, 4, 5, 6, 7]);
        prefs.hide_repeats = false;
        assert_eq!(places(&recent, prefs).len(), recent.len());
    }

    #[test]
    fn blocked_people_are_left_out_with_their_bans() {
        let ChatRow::Message(mut msg) = message(5, 0, "hi") else {
            unreachable!("a message");
        };
        msg.sender.blocked = true;
        let ban = ChatRow::Moderation(ModerationView {
            channel: 1,
            at_ms: 10,
            action: ModerationAction::Ban(ModeratedUser {
                id: NonZeroU64::MIN,
                display_name: String::new(),
                blocked: true,
            }),
        });
        let recent = [ChatRow::Message(msg), ban, message(6, 20, "hi")];
        let mut prefs = ChatClientPrefs::default();
        assert_eq!(places(&recent, prefs), [(2, 1)]);
        prefs.hide_blocked = false;
        assert_eq!(places(&recent, prefs).len(), recent.len());
    }

    #[test]
    fn similar_means_nine_tenths_the_same() {
        assert!(similar("HELLO", "hello"));
        assert!(similar("", ""));
        assert!(!similar("LUL", "LULW"));
        assert!(similar("aaaaaaaaaa", "aaaaabaaaa"));
        assert!(!similar("aaaaaaaaaa", "aaabbbaaaa"));
        assert!(!similar("aaaa", "aaaaaaaa"));
    }
}
