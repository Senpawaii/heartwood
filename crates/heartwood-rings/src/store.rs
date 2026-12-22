use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use thiserror::Error;

use crate::Event;

#[derive(Debug, Error)]
pub enum RingError {
    #[error("the run record could not be used: {0}")]
    Store(#[from] rusqlite::Error),
    #[error("the run record holds an event this version cannot read (number {seq}): {source}")]
    Unreadable { seq: i64, source: serde_json::Error },
    #[error("an event could not be written: {0}")]
    Encode(serde_json::Error),
}

/// One recorded event.
#[derive(Debug, Clone, PartialEq)]
pub struct Ring {
    pub seq: i64,
    pub run: String,
    pub at_ms: i64,
    pub event: Event,
}

/// Where a run reports what happens to it.
pub trait Recorder {
    fn record(&self, run: &str, event: &Event) -> Result<(), RingError>;
}

/// The `SQLite` file. Rows are only ever added: the database refuses to change or delete one, so
/// no code path can rewrite history by mistake.
pub struct RingStore {
    db: Mutex<Connection>,
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS rings (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        run TEXT NOT NULL,
        at_ms INTEGER NOT NULL,
        event TEXT NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS rings_run ON rings (run, seq);
    CREATE TRIGGER IF NOT EXISTS rings_no_update BEFORE UPDATE ON rings
        BEGIN SELECT RAISE(ABORT, 'the run record is append-only'); END;
    CREATE TRIGGER IF NOT EXISTS rings_no_delete BEFORE DELETE ON rings
        BEGIN SELECT RAISE(ABORT, 'the run record is append-only'); END;
";

impl RingStore {
    pub fn open(path: &Path) -> Result<Self, RingError> {
        Self::prepare(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self, RingError> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(db: Connection) -> Result<Self, RingError> {
        // Several runs may write at once: wait for each other instead of failing.
        db.busy_timeout(Duration::from_secs(10))?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db: Mutex::new(db) })
    }

    /// Every ring, oldest first.
    pub fn all(&self) -> Result<Vec<Ring>, RingError> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        let mut query = db.prepare("SELECT seq, run, at_ms, event FROM rings ORDER BY seq")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut rings = Vec::new();
        for row in rows {
            let (seq, run, at_ms, event) = row?;
            let event = serde_json::from_str(&event)
                .map_err(|source| RingError::Unreadable { seq, source })?;
            rings.push(Ring {
                seq,
                run,
                at_ms,
                event,
            });
        }
        Ok(rings)
    }
}

impl Recorder for RingStore {
    fn record(&self, run: &str, event: &Event) -> Result<(), RingError> {
        let text = serde_json::to_string(event).map_err(RingError::Encode)?;
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.execute(
            "INSERT INTO rings (run, at_ms, event) VALUES (?1, ?2, ?3)",
            (run, now_ms(), text),
        )?;
        Ok(())
    }
}

/// Milliseconds since 1970.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished(outcome: &str) -> Event {
        Event::Finished {
            outcome: outcome.into(),
            detail: String::new(),
        }
    }

    #[test]
    fn rings_come_back_in_order_and_survive_reopening() {
        let path = std::env::temp_dir().join(format!("heartwood-rings-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let store = RingStore::open(&path).unwrap();
            store.record("a", &finished("one")).unwrap();
            store.record("b", &finished("two")).unwrap();
        }
        let store = RingStore::open(&path).unwrap();
        store.record("a", &finished("three")).unwrap();
        let rings = store.all().unwrap();
        let seen: Vec<_> = rings.iter().map(|r| (r.run.as_str(), &r.event)).collect();
        assert_eq!(
            seen,
            [
                ("a", &finished("one")),
                ("b", &finished("two")),
                ("a", &finished("three"))
            ]
        );
        assert!(rings[0].at_ms > 1_700_000_000_000);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn runs_that_start_together_wait_for_each_other() {
        let path =
            std::env::temp_dir().join(format!("heartwood-rings-many-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    let store = RingStore::open(path).unwrap();
                    for _ in 0..5 {
                        store.record(&n.to_string(), &finished("x")).unwrap();
                    }
                });
            }
        });
        assert_eq!(RingStore::open(&path).unwrap().all().unwrap().len(), 40);
        std::fs::remove_file(&path).unwrap();
    }

    /// One line per event as an earlier version wrote it. Add lines; never change one: a record
    /// that cannot be read any more is lost history.
    #[test]
    fn rings_from_earlier_versions_can_still_be_read() {
        for old in [
            r#"{"kind":"planted","seed":{"id":"a","goal":"g","done_when":[{"name":"t","argv":["true"],"before":"fails"}],"constraints":[],"repo":{"url":"https://github.com/o/r","base_ref":"main"},"autonomy":"verified-pr","budget":{"max_cost_usd":1.0,"max_turns":9},"agent":{"model":"opus","effort":"medium"},"pr_title":null}}"#,
            r#"{"kind":"tried","checks":[{"name":"t","before":"fails","passed":false,"outcome":"FAILED","duration_ms":1,"output":""}],"problem":null}"#,
            r#"{"kind":"started","attempt":1,"adapter":"claude-code","agent":{"model":"opus","effort":"medium"}}"#,
            r#"{"kind":"attempted","attempt":1,"usage":{"input_tokens":1,"output_tokens":1,"cache_creation_tokens":1,"cache_read_tokens":1,"cost_usd":0.1,"duration_ms":1},"stopped":null,"notes":""}"#,
            r#"{"kind":"checked","attempt":1,"checks":[],"files":["a"]}"#,
            r#"{"kind":"committed","branch":"heartwood/a","commit":"c"}"#,
            r#"{"kind":"verified","adapter":"claude-code","agent":{"model":"opus","effort":"medium"},"verdict":"fail","reason":"","findings":[{"file":"a","line":1,"summary":"s","scenario":"x"}],"usage":null}"#,
            r#"{"kind":"opened","pr":"https://github.com/o/r/pull/1"}"#,
            r#"{"kind":"finished","outcome":"pull request opened","detail":""}"#,
            r#"{"kind":"merged","at_ms":1,"commit":"c"}"#,
            r#"{"kind":"closed","at_ms":1}"#,
            r#"{"kind":"reopened"}"#,
            r#"{"kind":"reverted","at_ms":1,"commit":"c"}"#,
        ] {
            serde_json::from_str::<Event>(old).unwrap_or_else(|e| panic!("{e}: {old}"));
        }
    }

    #[test]
    fn the_database_itself_refuses_to_change_or_delete_a_ring() {
        let store = RingStore::in_memory().unwrap();
        store.record("a", &finished("one")).unwrap();
        for statement in ["UPDATE rings SET run = 'b'", "DELETE FROM rings"] {
            let error = store.db.lock().unwrap().execute(statement, []).unwrap_err();
            assert!(error.to_string().contains("append-only"), "{error}");
        }
        assert_eq!(store.all().unwrap().len(), 1);
    }
}
