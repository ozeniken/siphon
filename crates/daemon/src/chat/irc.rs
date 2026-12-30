//! The IRC line parser and tag decoding: pure functions over one text frame,
//! unit-tested with recorded lines. Nothing here knows about sockets or app
//! state; `lines.rs` interprets the commands.
//!
//! Format per line: `@tags :prefix COMMAND params :trailing`. Tags take
//! `IRCv3` escaping (`\:` for `;`, `\s` for a space, `\\` `\r` `\n`). Unknown tags and commands
//! are ignored by the caller, never errors here.

use std::borrow::Cow;

use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatColor;

use crate::chat::image::TwitchEmoteId;

/// One parsed IRC line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrcLine<'a> {
    /// Only a value with an escape in it is copied.
    tags: Vec<(&'a str, Cow<'a, str>)>,
    prefix: Option<&'a str>,
    pub command: &'a str,
    pub params: Vec<&'a str>,
    pub trailing: Option<&'a str>,
}

impl IrcLine<'_> {
    /// The (unescaped) value of one tag.
    #[must_use]
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| &**value)
    }

    /// The nick of the prefix (`alice!alice@alice.tmi.twitch.tv` -> `alice`).
    #[must_use]
    pub fn nick(&self) -> Option<&str> {
        self.prefix
            .map(|prefix| prefix.split('!').next().unwrap_or(prefix))
    }
}

/// Splits one text frame into lines. Twitch brackets each line with CRLF; a
/// bare LF is tolerated because mocks and proxies are loose about it.
pub fn split_frames(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.trim().is_empty())
}

/// Undo `IRCv3` tag escaping.
fn unescape(value: &str) -> Cow<'_, str> {
    if !value.contains('\\') {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            // A lone backslash at the end is dropped.
            None => {}
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
        }
    }
    Cow::Owned(out)
}

/// Parses one line. `None` only for a line with no command at all.
#[must_use]
pub fn parse_line(line: &str) -> Option<IrcLine<'_>> {
    let (tags, rest) = if let Some(after) = line.strip_prefix('@') {
        let (head, rest) = after.split_once(' ')?;
        let tags = head
            .split(';')
            .filter_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                Some((key, unescape(value)))
            })
            .collect();
        (tags, rest.trim_start())
    } else {
        (Vec::new(), line)
    };
    let (prefix, rest) = if let Some(after) = rest.strip_prefix(':') {
        let (head, rest) = after.split_once(' ')?;
        (Some(head), rest.trim_start())
    } else {
        (None, rest)
    };
    let (command, params, trailing) = match rest.split_once(' ') {
        Some((command, tail)) => {
            let mut params = Vec::new();
            let mut trailing = None;
            let mut rest = tail;
            while !rest.is_empty() {
                if let Some(text) = rest.strip_prefix(':') {
                    trailing = Some(text);
                    break;
                }
                if let Some((token, after)) = rest.split_once(' ') {
                    if !token.is_empty() {
                        params.push(token);
                    }
                    rest = after.trim_start();
                } else {
                    params.push(rest);
                    break;
                }
            }
            (command, params, trailing)
        }
        None => (rest, Vec::new(), None),
    };
    if command.is_empty() {
        return None;
    }
    Some(IrcLine {
        tags,
        prefix,
        command,
        params,
        trailing,
    })
}

/// Parses the `badges` tag: `subscriber/12,moderator/1`. A pair without a
/// version keeps an empty version; anything malformed is skipped.
#[must_use]
pub fn parse_badges(tag: &str) -> Vec<ChatBadge> {
    tag.split(',')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('/') {
            Some((set, version)) => ChatBadge {
                image: None,
                title: None,
                set: set.to_owned(),
                version: version.to_owned(),
            },
            None => ChatBadge {
                image: None,
                title: None,
                set: pair.to_owned(),
                version: String::new(),
            },
        })
        .collect()
}

/// Parses a `#RRGGBB` chat color into the packed form the protocol carries.
#[must_use]
pub fn parse_color(tag: &str) -> Option<ChatColor> {
    let hex = tag.trim().strip_prefix('#')?;
    u32::from_str_radix(hex, 16).ok().map(ChatColor::Twitch)
}

/// One Twitch emote occurrence: the emote's id and its range in characters
/// (Unicode code points), the last one included. [`byte_range`] turns it into
/// a range of the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwitchEmote {
    pub id: TwitchEmoteId,
    pub start: usize,
    pub end: usize,
}

/// Parses the `emotes` tag: `25:0-4,1902:7-12/303:14-18`.
#[must_use]
pub fn parse_emotes(tag: &str) -> Vec<TwitchEmote> {
    let mut out = Vec::new();
    for group in tag.split('/') {
        let Some((id, ranges)) = group.split_once(':') else {
            continue;
        };
        for range in ranges.split(',') {
            let Some((start, end)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end)) = (start.parse::<usize>(), end.parse::<usize>()) else {
                continue;
            };
            out.push(TwitchEmote {
                id: id.into(),
                start,
                end,
            });
        }
    }
    out
}

/// The byte range that the characters `start..=end` take in `text`, or `None`
/// when it falls outside.
#[must_use]
pub fn byte_range(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let mut chars = text.char_indices().skip(start);
    let (from, first) = chars.next()?;
    let (last_at, last) = match end.checked_sub(start)? {
        0 => (from, first),
        more => chars.nth(more - 1)?,
    };
    Some((from, last_at + last.len_utf8()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_privmsg_line() {
        let line = parse_line(
            "@badges=subscriber/12,moderator/1;color=#FF0000;display-name=Alice;id=abc-123;emotes=25:6-10 \
             :alice!alice@alice.tmi.twitch.tv PRIVMSG #pokimane :hello Kappa world",
        )
        .expect("line");
        assert_eq!(line.tag("id"), Some("abc-123"));
        assert_eq!(line.nick(), Some("alice"));
        assert_eq!(line.command, "PRIVMSG");
        assert_eq!(line.params, ["#pokimane"]);
        assert_eq!(line.trailing, Some("hello Kappa world"));
        assert_eq!(
            parse_badges(line.tag("badges").expect("badges")),
            [
                ChatBadge {
                    image: None,
                    title: None,
                    set: "subscriber".to_owned(),
                    version: "12".to_owned()
                },
                ChatBadge {
                    image: None,
                    title: None,
                    set: "moderator".to_owned(),
                    version: "1".to_owned()
                },
            ]
        );
        assert_eq!(
            parse_color(line.tag("color").expect("color")),
            Some(ChatColor::Twitch(0xFF_0000))
        );
    }

    #[test]
    fn tags_unescape_per_ircv3() {
        let line = parse_line("@system-msg=a\\sb\\:\\sc:\\\\\\n\\ PRIVMSG #x :hi").expect("line");
        assert_eq!(line.tag("system-msg"), Some("a b; c:\\\n"));
    }

    #[test]
    fn a_reply_line_reads_both_levels() {
        let line = parse_line(
            "@reply-parent-msg-id=parent-1;reply-parent-display-name=Bob;\
             reply-thread-parent-msg-id=root-1;id=child-1 \
             :carol!carol@carol.tmi.twitch.tv PRIVMSG #room :@Bob hi",
        )
        .expect("line");
        assert_eq!(line.tag("reply-parent-msg-id"), Some("parent-1"));
        assert_eq!(line.tag("reply-thread-parent-msg-id"), Some("root-1"));
        assert_eq!(line.trailing, Some("@Bob hi"));
    }

    #[test]
    fn ping_and_numerics_parse_without_tags() {
        let ping = parse_line("PING :tmi.twitch.tv").expect("ping");
        assert_eq!(ping.command, "PING");
        assert_eq!(ping.trailing, Some("tmi.twitch.tv"));
        let welcome = parse_line(":tmi.twitch.tv 001 alice :Welcome, GLHF!").expect("welcome");
        assert_eq!(welcome.command, "001");
        assert_eq!(welcome.params, ["alice"]);
    }

    #[test]
    fn emote_ranges_count_characters() {
        // An emoji before an emote counts one, as Twitch counts it.
        let text = "\u{1f600} Kappa!";
        assert_eq!(byte_range(text, 2, 6), Some((5, 10)));
        assert_eq!(&text[5..10], "Kappa");
        assert_eq!(byte_range(text, 0, 0), Some((0, 4)));
        assert_eq!(byte_range(text, 7, 7), Some((10, 11)));
        assert_eq!(byte_range(text, 2, 99), None);
        assert_eq!(byte_range(text, 6, 2), None);
        assert_eq!(
            parse_emotes("25:2-6"),
            [TwitchEmote {
                id: TwitchEmoteId::Number(25),
                start: 2,
                end: 6
            }]
        );
    }

    #[test]
    fn frames_split_on_crlf_and_bare_lf() {
        let frames: Vec<&str> = split_frames("PING :a\r\nPING :b\n\nPING :c\r\n").collect();
        assert_eq!(frames, ["PING :a", "PING :b", "PING :c"]);
    }
}
