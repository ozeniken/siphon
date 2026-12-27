//! Which of a room's messages the chat shows: timeouts of one person fold
//! into one line, and what somebody sends over and over is left out.

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::settings::ChatClientPrefs;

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

/// One message to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown {
    /// Where it is in the room's list.
    pub at: usize,
    /// How many timeouts it stands for; one for everything else.
    pub times: u32,
}

/// The messages to show, in order.
pub(super) fn shown(
    recent: &[ChatMessageView],
    prefs: ChatClientPrefs,
    account: Option<u64>,
) -> Vec<Shown> {
    let mut rows: Vec<Shown> = Vec::with_capacity(recent.len());
    for (at, msg) in recent.iter().enumerate() {
        if matches!(msg.kind, ChatKind::EmoteChange { .. }) && !prefs.emote_changes {
            continue;
        }
        if prefs.collapse_timeouts
            && let Some(user) = timed_out(msg)
            && let Some(row) = rows.iter_mut().rev().take(FOLD_ROWS).find(|row| {
                let before = &recent[row.at];
                timed_out(before) == Some(user) && msg.sent_at_ms - before.sent_at_ms <= FOLD_MS
            })
        {
            // The newest stands where the first was, so that nothing jumps.
            row.at = at;
            row.times += 1;
            continue;
        }
        if prefs.hide_repeats && is_repeat(recent, at, account) {
            continue;
        }
        rows.push(Shown { at, times: 1 });
    }
    rows
}

/// Whose timeout or ban a line tells of, from its id (`clear:<time>:<user>`).
/// A cleared chat has nobody.
fn timed_out(msg: &ChatMessageView) -> Option<&str> {
    let (_, user) = msg.id.strip_prefix("clear:")?.split_once(':')?;
    (user != "0").then_some(user)
}

/// Whether a message says nearly what its sender just said. Mentions, the
/// account's own messages and the ones of moderators always stay.
fn is_repeat(recent: &[ChatMessageView], at: usize, account: Option<u64>) -> bool {
    let msg = &recent[at];
    let plain = matches!(msg.kind, ChatKind::Normal | ChatKind::Action);
    let trusted = msg
        .sender
        .badges
        .iter()
        .any(|badge| matches!(badge.set.as_str(), "broadcaster" | "moderator"));
    if !plain || msg.mention || msg.deleted || trusted || account == Some(msg.sender.id) {
        return false;
    }
    recent[..at]
        .iter()
        .rev()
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
    use siphon_shared::riffle::ChatUserView;

    use super::*;

    fn message(id: &str, user: u64, sent_at_ms: i64, text: &str) -> ChatMessageView {
        ChatMessageView {
            channel: 1,
            id: id.to_owned(),
            sender: ChatUserView {
                seven_tv: None,
                id: user,
                login: user.to_string(),
                display_name: user.to_string(),
                color: None,
                badges: Vec::new(),
            },
            sent_at_ms,
            kind: if user == 0 {
                ChatKind::Notice(String::new())
            } else {
                ChatKind::Normal
            },
            text: text.to_owned(),
            segments: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            source: None,
            mention: false,
        }
    }

    fn places(recent: &[ChatMessageView], prefs: ChatClientPrefs) -> Vec<(usize, u32)> {
        shown(recent, prefs, Some(9))
            .into_iter()
            .map(|row| (row.at, row.times))
            .collect()
    }

    #[test]
    fn timeouts_of_one_person_fold_where_the_first_was() {
        let recent = [
            message("clear:0:5", 0, 0, ""),
            message("a", 1, 10, "wow"),
            message("clear:20:5", 0, 20, ""),
            message("clear:30:6", 0, 30, ""),
            message("clear:40:5", 0, 40, ""),
            message("clear:90000:5", 0, 90_000, ""),
            message("clear:90001:0", 0, 90_001, ""),
            message("clear:90002:0", 0, 90_002, ""),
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
        let mut named = message("e", 1, 400, spam);
        named.mention = true;
        let recent = [
            message("a", 1, 0, spam),
            message("b", 1, 100, &format!("{spam} 1")),
            message("c", 2, 200, spam),
            message("d", 1, 300, "something else"),
            named,
            message("f", 9, 500, spam),
            message("g", 9, 600, spam),
            message("h", 2, 9_000, spam),
        ];
        let mut prefs = ChatClientPrefs::default();
        let kept: Vec<usize> = places(&recent, prefs).iter().map(|row| row.0).collect();
        assert_eq!(kept, [0, 2, 3, 4, 5, 6, 7]);
        prefs.hide_repeats = false;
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
