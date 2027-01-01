//! Databases that another Siphon made, and ones that cannot be used.

use super::super::upgrade::Step;
use super::super::upgrade::upgrade_with;
use super::*;

/// A folder with the database of Siphon 1.0.
fn from_1_0() -> Folder {
    let folder = Folder::new();
    std::fs::create_dir_all(&folder.0).expect("a folder");
    raw(&folder)
        .batch_execute(include_str!("version-5.sql"))
        .expect("the old form");
    folder
}

/// The database as it is, with foreign keys off.
fn raw(folder: &Folder) -> SqliteConnection {
    let path = folder.db();
    let mut db = SqliteConnection::establish(path.to_str().expect("text")).expect("it opens");
    db.batch_execute("PRAGMA foreign_keys = OFF")
        .expect("a setting");
    db
}

/// The rows of a query that gives one column, `text`.
fn texts(db: &mut SqliteConnection, query: &str) -> Vec<String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Text)]
        text: String,
    }
    let rows: Vec<Row> = diesel::sql_query(query).load(db).expect("the query runs");
    rows.into_iter().map(|row| row.text).collect()
}

fn about(words: &str) -> ChatQuery {
    ChatQuery {
        channel: None,
        from: None,
        text: words.to_owned(),
        before: None,
    }
}

fn version(db: &mut SqliteConnection) -> i32 {
    let found = texts(
        db,
        "SELECT CAST(user_version AS TEXT) AS text FROM pragma_user_version",
    );
    found[0].parse().expect("a number")
}

/// What a database is made of, whatever order and spacing it was written in.
fn form(db: &mut SqliteConnection) -> BTreeSet<String> {
    let parts = [
        "SELECT 'table ' || name || ' ' || strict || wr AS text
         FROM pragma_table_list WHERE schema = 'main' AND name NOT LIKE 'sqlite%'",
        "SELECT concat_ws(' ', t.name, c.name, c.type, c.\"notnull\", c.dflt_value, c.pk) AS text
         FROM pragma_table_list t JOIN pragma_table_info(t.name) c WHERE t.schema = 'main'",
        "SELECT concat_ws(' ', t.name, 'refers', f.\"from\", f.\"table\", f.\"to\") AS text
         FROM pragma_table_list t JOIN pragma_foreign_key_list(t.name) f WHERE t.schema = 'main'",
        "SELECT concat_ws(' ', t.name, 'unique', group_concat(c.name ORDER BY i.name, c.seqno)) AS text
         FROM pragma_table_list t JOIN pragma_index_list(t.name) i
         JOIN pragma_index_info(i.name) c WHERE t.schema = 'main' AND i.\"unique\"
         GROUP BY t.name, i.name",
        "SELECT sql AS text FROM sqlite_schema
         WHERE sql IS NOT NULL AND (type <> 'table' OR sql LIKE 'CREATE VIRTUAL%')",
    ];
    parts
        .iter()
        .flat_map(|query| texts(db, query))
        .map(|text| {
            let lines = text
                .lines()
                .map(|line| line.split_once("--").map_or(line, |(sql, _)| sql));
            let words: Vec<&str> = lines.flat_map(str::split_whitespace).collect();
            words.join(" ")
        })
        .collect()
}

/// Whoever changes the schema has to raise `VERSION` and write a step for it, or
/// this fails.
#[test]
fn a_database_of_1_0_becomes_what_this_siphon_makes() {
    let folder = from_1_0();
    let mut old = folder.open();
    assert_eq!(version(&mut old), VERSION);
    assert_eq!(form(&mut old), form(&mut Folder::new().open()));
    let keys = "SELECT CAST(foreign_keys AS TEXT) AS text FROM pragma_foreign_keys";
    assert_eq!(texts(&mut old, keys), ["1"]);
}

#[test]
fn chat_of_1_0_plays_back_and_is_found() {
    let folder = from_1_0();
    let mut db = folder.open();
    let moments: Vec<i64> = schema::message::table
        .select(schema::message::id)
        .load(&mut db)
        .expect("the messages");
    assert_eq!(moments.len(), 83);
    let mut drawn = HashSet::new();
    let mut seen = [false; 5];
    for moment in moments {
        let room = read_back(&mut db, moment / 1024 + 1).expect("the room was open");
        drawn.extend(room.recent.iter().filter_map(ChatRow::message).map(|msg| {
            assert!(!msg.sender.display_name.is_empty() || msg.sender.id.is_none());
            msg.id.clone()
        }));
        let view = &room.view;
        seen[0] |= view.prediction.is_some();
        seen[1] |= view.poll.is_some();
        seen[2] |= view.pinned.is_some();
        seen[3] |= view.raid.is_some();
        let mut messages = room.recent.iter().filter_map(ChatRow::message);
        seen[4] |= messages.any(|msg| {
            let reply = msg.reply.as_ref();
            reply.is_some_and(|reply| reply.body == "said elsewhere")
        });
    }
    assert!(drawn.len() > 75, "{}", drawn.len());
    assert_eq!(seen, [true; 5]);

    // New chat goes into the same file.
    drop(db);
    say(&folder, &[(ROOM, 20, "brandnewword")]);
    for (words, found) in [("brandnewword", 1), ("kappa", 2)] {
        assert!(find(&folder, &about(words)).found.len() >= found, "{words}");
    }
}

/// Replaces a table that others refer to, and gives it a column.
fn badges_with_a_note(db: &mut SqliteConnection) -> QueryResult<()> {
    db.batch_execute(
        "CREATE TABLE new_badge (
           id INTEGER PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL, note TEXT NOT NULL,
           UNIQUE (name, version)
         ) STRICT;
         INSERT INTO new_badge SELECT id, name, version, name || version FROM badge;
         DROP TABLE badge;
         ALTER TABLE new_badge RENAME TO badge;",
    )
}

fn louder_notes(db: &mut SqliteConnection) -> QueryResult<()> {
    db.batch_execute("UPDATE badge SET note = upper(note)")
}

fn no_badges(db: &mut SqliteConnection) -> QueryResult<()> {
    db.batch_execute("DELETE FROM badge")
}

fn nonsense(db: &mut SqliteConnection) -> QueryResult<()> {
    db.batch_execute("SELECT * FROM nothing")
}

const BADGES: &str = "SELECT group_concat(name || version ORDER BY id) AS text FROM badge";

#[test]
fn steps_run_in_order_from_the_version_of_the_file() {
    let folder = from_1_0();
    let mut db = raw(&folder);
    let badges = texts(&mut db, BADGES);
    let steps: [Step; 2] = [badges_with_a_note, louder_notes];
    upgrade_with(&mut db, 5, &steps[..1]).expect("the first step");
    assert_eq!(version(&mut db), 6);
    // The first would fail now.
    upgrade_with(&mut db, 6, &steps).expect("the second step");
    assert_eq!(version(&mut db), 7);
    upgrade_with(&mut db, 7, &steps).expect("nothing to do");
    assert_eq!(texts(&mut db, BADGES), badges);
    let notes = texts(
        &mut db,
        "SELECT group_concat(note ORDER BY id) AS text FROM badge",
    );
    assert_eq!(notes, [badges[0].to_uppercase()]);
    let referring = "SELECT DISTINCT \"table\" AS text FROM pragma_foreign_key_list('look_badge')
        WHERE \"from\" = 'badge'";
    assert_eq!(texts(&mut db, referring), ["badge"]);
}

#[test]
fn a_failed_upgrade_changes_nothing() {
    let folder = from_1_0();
    let mut db = raw(&folder);
    let before = (form(&mut db), texts(&mut db, BADGES));
    for (bad, why) in [
        (nonsense as Step, "the upgrade to format 7 failed"),
        (no_badges, "the upgrade broke the table"),
    ] {
        let failed = upgrade_with(&mut db, 5, &[badges_with_a_note, bad]);
        let error = failed.expect_err("a bad step").to_string();
        assert!(error.contains(why), "{error}");
        assert_eq!(version(&mut db), 5);
        assert_eq!((form(&mut db), texts(&mut db, BADGES)), before);
    }
}

/// The app with a file it cannot use says so, and so does a search.
#[test]
fn a_file_of_another_version_is_left_alone_and_reported() {
    for (number, why) in [(4, "before Siphon 1.0"), (VERSION + 1, "a newer Siphon")] {
        let folder = Folder::new();
        std::fs::create_dir_all(&folder.0).expect("a folder");
        let form = format!("PRAGMA user_version = {number}; CREATE TABLE message (id);");
        raw(&folder).batch_execute(&form).expect("the other form");
        in_runtime(async {
            let mut app = crate::app::tests::app();
            app.chat_history_path = Some(folder.db());
            app.sync_chat_history();
            let Ok(done) = app.jobs.recv().await else {
                panic!("the app has the other end");
            };
            let JobDone::ChatNotSaved(problem) = *done else {
                panic!("another job");
            };
            assert!(problem.contains(why), "{problem}");
            let search = app.search_chat(about("")).expect("it is asked");
            let Err(RpcError::Failed(answer)) = search.await else {
                panic!("nothing can be found");
            };
            assert_eq!(answer, problem);
        });
        let mut db = raw(&folder);
        assert_eq!(version(&mut db), number);
        let tables = texts(&mut db, "SELECT name AS text FROM sqlite_schema");
        assert_eq!(tables, ["message"]);
    }
}

#[test]
fn chat_that_cannot_be_written_is_reported_once() {
    let folder = Folder::new();
    folder
        .open()
        .batch_execute(
            "CREATE TRIGGER full BEFORE INSERT ON visit
             BEGIN SELECT RAISE(FAIL, 'the disk is full'); END",
        )
        .expect("a trigger");
    let (history, problems) = start(&folder, Thread::default());
    history.tell(Event::Opened(ROOM));
    history.tell(Event::Opened(ROOM));
    drop(history);
    let problem = problems.recv().expect("a report");
    assert!(problem.contains("the disk is full"), "{problem}");
    assert!(problems.recv().is_err(), "once");
}
