//! Finding the web address in a word of chat.

/// The endings a bare `name.ending` needs to be taken for an address, so that
/// `wait.what` and `main.rs` are not.
const ENDINGS: [&str; 34] = [
    "app", "ai", "art", "be", "biz", "ca", "cc", "co", "com", "de", "dev", "edu", "eu", "fm", "fr",
    "gg", "gov", "info", "io", "jp", "link", "live", "ly", "me", "net", "nl", "org", "se", "store",
    "to", "tv", "uk", "us", "xyz",
];

/// Punctuation that ends the sentence around an address.
const TRAILING: [char; 11] = ['.', ',', '!', '?', ':', ';', '\'', '"', ']', '}', '>'];

/// Splits a word into what stands before its address, the address as typed, and
/// what stands after it. `None` when it holds no address that is safe to open.
#[must_use]
pub fn split(word: &str) -> Option<(&str, &str, &str)> {
    let start = word.len()
        - word
            .trim_start_matches(['(', '[', '{', '<', '"', '\''])
            .len();
    let (before, rest) = word.split_at(start);
    let mut address = rest;
    loop {
        let trimmed = address.trim_end_matches(TRAILING);
        // A closing bracket belongs to the address if one was opened in it.
        let trimmed = match trimmed.strip_suffix(')') {
            Some(inner) if trimmed.matches(')').count() > trimmed.matches('(').count() => inner,
            _ => trimmed,
        };
        if trimmed.len() == address.len() {
            break;
        }
        address = trimmed;
    }
    is_address(address).then(|| (before, address, &rest[address.len()..]))
}

fn is_address(address: &str) -> bool {
    let scheme = ["https://", "http://"].into_iter().find(|scheme| {
        address
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    let after = &address[scheme.map_or(0, str::len)..];
    let authority = after.split(['/', '?', '#', '\\']).next().unwrap_or(after);
    let (host, port) = authority
        .split_once(':')
        .map_or((authority, None), |(host, port)| (host, Some(port)));
    if port.is_some_and(|port| port.parse::<u16>().is_err()) {
        return false;
    }
    // Anything else in the host could make it read as another one: a user name
    // before an `@`, or characters that turn the text around.
    let named = host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        });
    if !named || address.chars().any(turns_text) {
        return false;
    }
    scheme.is_some()
        || (host.is_ascii()
            && host
                .rsplit('.')
                .next()
                .is_some_and(|ending| ENDINGS.contains(&ending.to_ascii_lowercase().as_str())))
}

/// Characters that show nothing, or show the text around them in another order.
const fn turns_text(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1f}'
            | '\u{7f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_told_from_the_punctuation_around_it() {
        for (word, parts) in [
            ("https://Example.com/x,", ("", "https://Example.com/x", ",")),
            ("(twitch.tv/monra)", ("(", "twitch.tv/monra", ")")),
            (
                "https://en.wikipedia.org/wiki/Foo_(bar)",
                ("", "https://en.wikipedia.org/wiki/Foo_(bar)", ""),
            ),
            (
                "\"www.example.com:8080?a=1\"...",
                ("\"", "www.example.com:8080?a=1", "\"..."),
            ),
            (
                "HTTPS://youtu.be/a?b=c#d",
                ("", "HTTPS://youtu.be/a?b=c#d", ""),
            ),
        ] {
            assert_eq!(split(word), Some(parts), "{word}");
        }
    }

    #[test]
    fn words_and_misleading_addresses_are_not_links() {
        for word in [
            "wait.what",
            "main.rs",
            "3.5",
            "...",
            "https://",
            "https://nodot/x",
            "https://twitch.tv@evil.com/x",
            "https://twitch.tv:pw@evil.com/x",
            "https://twitch.tv\u{202e}moc.live/x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "someone@example.com",
        ] {
            assert_eq!(split(word), None, "{word}");
        }
    }
}
