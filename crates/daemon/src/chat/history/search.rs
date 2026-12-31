//! Finds saved messages, by what they say, by who wrote them, or both.

use diesel::prelude::*;
use diesel::sql_types::Text;
use diesel::sqlite::Sqlite;
use diesel::sqlite::SqliteConnection;
use siphon_shared::riffle::ChatAuthor;
use siphon_shared::riffle::ChatFound;
use siphon_shared::riffle::ChatQuery;
use siphon_shared::riffle::FoundMessage;

use super::Pictures;
use super::code;
use super::code::Moment;
use super::replay::Reader;
use super::replay::id;
use super::schema::look;
use super::schema::message;
use super::write::int;

/// How many messages one answer has.
const PAGE: usize = 50;

diesel::table! {
    /// The full-text index, whose column of its own name is what is searched.
    message_text (rowid) {
        rowid -> BigInt,
        #[sql_name = "message_text"]
        words -> Text,
    }
}
diesel::allow_tables_to_appear_in_same_query!(message_text, message);
diesel::infix_operator!(Match, " MATCH ", backend: Sqlite);
#[diesel::declare_sql_function]
extern "SQL" {
    fn lower(text: Text) -> Text;
}

/// What is typed, in the language of the index: every word has to be there, if
/// only as the start of one, and what is in quotes as it stands. `None` when that is
/// nothing.
fn words(text: &str) -> Option<String> {
    let mut words = Vec::new();
    for (part, quoted) in text.split('"').zip([false, true].into_iter().cycle()) {
        if quoted {
            words.extend((!part.trim().is_empty()).then(|| format!("\"{part}\"")));
        } else {
            words.extend(part.split_whitespace().map(|word| {
                // One letter starts too many words to go through them all.
                let start = if word.len() > 1 { "*" } else { "" };
                format!("\"{word}\"{start}")
            }));
        }
    }
    (!words.is_empty()).then(|| words.join(" "))
}

/// Everybody who had a name from `first` to `last`, both in lower case.
fn named(db: &mut SqliteConnection, first: &str, last: &str) -> QueryResult<Vec<i64>> {
    let login = look::login.between(first, last);
    let name = look::name.between(first, last);
    let lower_name = lower(look::name).between(first, last);
    look::table
        .filter(login.or(name).or(look::login.is_null().and(lower_name)))
        .filter(look::chatter.is_not_null())
        .select(look::chatter.assume_not_null())
        .distinct()
        .load(db)
}

/// Every look of whoever is meant, in every room.
fn looks(db: &mut SqliteConnection, of: &ChatAuthor) -> QueryResult<Vec<i64>> {
    let chatters: Vec<i64> = match of {
        ChatAuthor::Id(chatter) => vec![int(chatter.get())],
        ChatAuthor::Name(name) => {
            let name = name.to_lowercase();
            let exact = named(db, &name, &name)?;
            // One letter starts too many names, as with words.
            if exact.is_empty() && name.chars().nth(1).is_some() {
                named(db, &name, &format!("{name}{}", char::MAX))?
            } else {
                exact
            }
        }
    };
    look::table
        .filter(look::chatter.eq_any(chatters))
        .select(look::id)
        .load(db)
}

/// The newest messages that fit, each as it was drawn when it came.
pub fn find(
    db: &mut SqliteConnection,
    pictures: Pictures,
    query: &ChatQuery,
    third_party: bool,
) -> QueryResult<ChatFound> {
    let looks = match &query.from {
        Some(from) => Some(looks(db, from)?),
        None => None,
    };
    let limit = i64::try_from(PAGE + 1).unwrap_or(i64::MAX);
    let before = query.before.unwrap_or(i64::MAX);
    // Neither a line nobody wrote, nor a message that is only pinned.
    let said = message::look
        .is_not_null()
        .and(message::flags.lt(code::ASIDE));
    let mut rows: Vec<(i64, i64)> = if let Some(words) = words(&query.text) {
        let mut found = message_text::table
            .inner_join(message::table.on(message::id.eq(message_text::rowid)))
            .filter(Match::new(message_text::words, words.into_sql::<Text>()))
            .filter(message_text::rowid.lt(before))
            .filter(said)
            .order(message_text::rowid.desc())
            .select((message::id, message::room))
            .limit(limit)
            .into_boxed();
        if let Some(room) = query.channel {
            found = found.filter(message::room.eq(int(room)));
        }
        if let Some(looks) = looks {
            found = found.filter(message::look.eq_any(looks));
        }
        found.load(db)?
    } else {
        let mut found = message::table
            .filter(message::id.lt(before))
            .filter(said)
            .order(message::id.desc())
            .select((message::id, message::room))
            .limit(limit)
            .into_boxed();
        if let Some(room) = query.channel {
            found = found.filter(message::room.eq(int(room)));
        }
        if let Some(looks) = looks {
            found = found.filter(message::look.eq_any(looks));
        }
        found.load(db)?
    };
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let found = rows
        .into_iter()
        .map(|(row, room)| {
            let mut reader = Reader::new(db, Moment(row), id(room));
            Ok(FoundMessage {
                at: row,
                message: reader.alone(row, pictures, third_party)?,
            })
        })
        .collect::<QueryResult<_>>()?;
    Ok(ChatFound { found, more })
}
