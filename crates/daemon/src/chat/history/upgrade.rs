//! Brings a database from an older Siphon up to [`VERSION`].

use std::error::Error;

use diesel::connection::SimpleConnection as _;
use diesel::prelude::*;
use diesel::sqlite::SqliteConnection;

use super::VERSION;

/// What Siphon 1.0 makes. No release made an older one.
const FIRST: i32 = 5;

/// Takes a database from one version to the next. It runs in a transaction, with
/// foreign keys off until the end, so it can replace a table.
pub(super) type Step = fn(&mut SqliteConnection) -> QueryResult<()>;

/// The step from `FIRST`, then the one after it, and so on. A higher [`VERSION`]
/// does not compile without its step. Never change one that was released.
const STEPS: [Step; VERSION.abs_diff(FIRST) as usize] = [];

/// Upgrades a database of version `from`. When that fails, it stays as it was.
pub(super) fn upgrade(db: &mut SqliteConnection, from: i32) -> Result<(), Box<dyn Error>> {
    upgrade_with(db, from, &STEPS)
}

pub(super) fn upgrade_with(
    db: &mut SqliteConnection,
    from: i32,
    steps: &[Step],
) -> Result<(), Box<dyn Error>> {
    let Ok(done) = usize::try_from(from - FIRST) else {
        return Err(format!("the file is from before Siphon 1.0 (format {from})").into());
    };
    let Some(steps) = steps.get(done..) else {
        return Err(format!(
            "the file is from a newer Siphon (format {from}). Update Siphon to save chat again"
        )
        .into());
    };
    if steps.is_empty() {
        return Ok(());
    }
    tracing::info!(target: "chat", "upgrading the saved chat from format {from}");
    db.transaction(|db| {
        for (version, step) in (from + 1..).zip(steps) {
            step(db).map_err(|error| format!("the upgrade to format {version} failed: {error}"))?;
            db.batch_execute(&format!("PRAGMA user_version = {version}"))?;
        }
        check_references(db)
    })?;
    tracing::info!(target: "chat", "upgraded the saved chat");
    Ok(())
}

/// Fails when a row names one that is not there.
fn check_references(db: &mut SqliteConnection) -> Result<(), Box<dyn Error>> {
    #[derive(QueryableByName)]
    struct Broken {
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
    }

    let broken: Option<Broken> =
        diesel::sql_query("SELECT \"table\" AS name FROM pragma_foreign_key_check LIMIT 1")
            .get_result(db)
            .optional()?;
    match broken {
        Some(Broken { name }) => Err(format!("the upgrade broke the table {name}").into()),
        None => Ok(()),
    }
}
