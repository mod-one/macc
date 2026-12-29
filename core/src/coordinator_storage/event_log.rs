//! The database owns delivery order. Producer sequences and event IDs are
//! independent, and replay may retain holes after heartbeat compaction.
use super::*;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    // Check under the writer lock: another process may just have migrated.
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(sql_err)?;
    let legacy: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='events')
         AND NOT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='ingest_cursor')",
            [],
            |row| row.get(0),
        )
        .map_err(sql_err)?;
    if legacy {
        tx.execute_batch("ALTER TABLE events RENAME TO events_before_cursor;")
            .map_err(sql_err)?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS events (
            ingest_cursor INTEGER PRIMARY KEY AUTOINCREMENT,
            event_id TEXT NOT NULL UNIQUE,
            seq INTEGER, ts TEXT, source TEXT, task_id TEXT, event_type TEXT,
            phase TEXT, status TEXT, payload_json TEXT NOT NULL, raw_json TEXT NOT NULL
         );",
    )
    .map_err(sql_err)?;
    if legacy {
        // Preserve the same insertion order and positions used by native replay.
        tx.execute_batch(
            "INSERT INTO events (ingest_cursor,event_id,seq,ts,source,task_id,event_type,phase,status,payload_json,raw_json)
             SELECT rowid,event_id,seq,ts,source,task_id,event_type,phase,status,payload_json,raw_json
             FROM events_before_cursor ORDER BY rowid;
             DROP TABLE events_before_cursor;"
        ).map_err(sql_err)?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_events_task_type ON events (task_id,event_type);
         CREATE INDEX IF NOT EXISTS idx_events_seq ON events (seq,event_id);
         CREATE INDEX IF NOT EXISTS idx_events_type_cursor ON events (event_type,ingest_cursor);
         CREATE TRIGGER IF NOT EXISTS events_immutable_cursor
         BEFORE UPDATE ON events WHEN NEW.ingest_cursor != OLD.ingest_cursor
         BEGIN SELECT RAISE(ABORT, 'immutable event cursor'); END;",
    )
    .map_err(sql_err)?;
    tx.commit().map_err(sql_err)
}

// rowid aliases the explicit INTEGER PRIMARY KEY. Read-only clients can also
// inspect older databases before the first writer upgrades them.
pub(super) fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<CoordinatorEventRecord>> {
    let raw: String = row.get(1)?;
    let Ok(mut event) = serde_json::from_str::<CoordinatorEventRecord>(&raw) else {
        return Ok(None);
    };
    event.ingest_cursor = Some(row.get(0)?);
    event.extra.remove("ingest_cursor");
    Ok(Some(event))
}

impl SqliteStorage {
    /// Up to limit records strictly after the last delivered ingestion cursor.
    pub fn load_events_after(
        &self,
        cursor: i64,
        limit: usize,
    ) -> Result<Vec<CoordinatorEventRecord>> {
        let conn = self.open()?;
        self.init_schema(&conn)?;
        let mut stmt = conn
            .prepare("SELECT rowid,raw_json FROM events WHERE rowid > ?1 ORDER BY rowid")
            .map_err(sql_err)?;
        // SQLite steps lazily. Malformed legacy rows must not exhaust the page
        // before any valid record can advance the consumer.
        let rows = stmt.query_map([cursor], decode).map_err(sql_err)?;
        rows.filter_map(|row| row.transpose())
            .take(limit)
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql_err)
    }

    pub fn event_cursor(&self, event_id: &str) -> Result<Option<i64>> {
        use rusqlite::OptionalExtension;
        let conn = self.open()?;
        self.init_schema(&conn)?;
        conn.query_row(
            "SELECT rowid FROM events WHERE event_id=?1",
            [event_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)
    }

    pub fn latest_event_cursor(&self) -> Result<i64> {
        let conn = self.open()?;
        self.init_schema(&conn)?;
        conn.query_row("SELECT COALESCE(MAX(rowid),0) FROM events", [], |r| {
            r.get(0)
        })
        .map_err(sql_err)
    }
}

#[cfg(test)]
mod tests;
