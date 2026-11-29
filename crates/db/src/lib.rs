//! Postgres access (doc 05). Compile-time checked queries (`sqlx::query!`);
//! offline data lives in `.sqlx/` (run `cargo sqlx prepare --workspace` after
//! changing a query). All tables live in schema `platform`.

pub mod agents;
pub mod audit;
pub mod conversation;
pub mod evaluations;
pub mod housekeeping;
pub mod idempotency;
pub mod identities;
pub mod outbox;
pub mod runs;
pub mod tool_audit;
pub mod tools;
pub mod versions;

use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sqlx::{PgPool, postgres::PgPoolOptions};

pub use sqlx::{PgConnection, Postgres, Transaction};

/// Embedded migrations (`crates/db/migrations`).
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error("row changed concurrently")]
    Conflict,
    #[error("invalid cursor")]
    BadCursor,
}

impl DbError {
    /// True for a unique-constraint violation (e.g. duplicate slug or name).
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        matches!(self, Self::Sqlx(sqlx::Error::Database(e)) if e.is_unique_violation())
    }
}

/// Lazy pool (connections are opened on first use, so startup never blocks on the DB).
///
/// # Errors
/// Invalid URL.
pub fn lazy_pool(url: &str, max: u32) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(max)
        .acquire_timeout(Duration::from_secs(3))
        .connect_lazy(url)
}

/// Opaque cursor for newest-first lists ordered by TypeID (doc 04 §1.1).
#[must_use]
pub fn encode_cursor(last_id: &str) -> String {
    URL_SAFE_NO_PAD.encode(last_id)
}

/// # Errors
/// [`DbError::BadCursor`] if the cursor is not one we issued.
pub fn decode_cursor(cursor: &str) -> Result<String, DbError> {
    URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|s| s.len() < 64 && s.is_ascii())
        .ok_or(DbError::BadCursor)
}

/// Clamp `limit` to 1..=100 (default 25).
#[must_use]
pub fn clamp_limit(limit: Option<u32>) -> i64 {
    i64::from(limit.unwrap_or(25).clamp(1, 100))
}

/// Build a page: `rows` were fetched with `limit + 1` to detect a next page.
pub fn page<T>(mut rows: Vec<T>, limit: i64, id: impl Fn(&T) -> &str) -> (Vec<T>, Option<String>) {
    let limit = usize::try_from(limit).unwrap_or(25);
    if rows.len() > limit {
        rows.truncate(limit);
        let next = rows.last().map(|r| encode_cursor(id(r)));
        (rows, next)
    } else {
        (rows, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip() {
        let c = encode_cursor("agt_01h455vb4pex5vsknk084sn02q");
        assert_eq!(decode_cursor(&c).unwrap(), "agt_01h455vb4pex5vsknk084sn02q");
        assert!(decode_cursor("!!!").is_err());
    }

    #[test]
    fn page_detects_more() {
        let (rows, next) = page(vec!["c", "b", "a"], 2, |s| s);
        assert_eq!(rows, ["c", "b"]);
        assert_eq!(decode_cursor(&next.unwrap()).unwrap(), "b");
        let (rows, next) = page(vec!["c"], 2, |s| s);
        assert_eq!(rows, ["c"]);
        assert!(next.is_none());
        assert_eq!(clamp_limit(Some(0)), 1);
        assert_eq!(clamp_limit(Some(500)), 100);
        assert_eq!(clamp_limit(None), 25);
    }
}
