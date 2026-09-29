// The parser checkpoint contains per-source signatures and can be much larger
// than the fields required to decide whether a rollout needs opening.
const CURSOR_INDEX_CURSOR: &str = "checkpoint_index_v2_rowid";
const CURSOR_INDEX_DONE: &str = "checkpoint_index_v2_complete";
const CURSOR_INDEX_BYTES: usize = 2 * 1024 * 1024;

fn ensure_checkpoint_index(conn: &Connection) -> Result<(), String> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS session_checkpoint_index_v2 (
        file_path TEXT PRIMARY KEY REFERENCES session_parser_checkpoints(file_path) ON DELETE CASCADE,
        complete INTEGER NOT NULL, anchor TEXT NOT NULL, version INTEGER NOT NULL,
        byte_offset INTEGER NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS invalidate_session_checkpoint_v2
    AFTER UPDATE OF state ON session_parser_checkpoints BEGIN
        DELETE FROM session_checkpoint_index_v2 WHERE file_path=OLD.file_path;
    END;").map_err(|e|e.to_string())
}

fn save_checkpoint_fields(
    conn: &Connection,
    path: &str,
    checkpoint: &ParserCheckpoint,
) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO session_checkpoint_index_v2(file_path,complete,anchor,version,byte_offset)
         VALUES (?1,?2,?3,?4,?5)",
        params![path, checkpoint.complete && (checkpoint.guardian_prefix_end.is_none() || checkpoint.guardian_repair_complete),
                checkpoint.anchor, checkpoint.version, checkpoint.byte_offset],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

// The shared parser also checks the content anchor. A size and mtime match
// alone cannot distinguish a rewritten rollout or a representation change.
fn indexed_checkpoint_matches(
    conn: &Connection,
    path: &Path,
    logical: &str,
    size: u64,
) -> Result<bool, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT byte_offset,anchor FROM session_checkpoint_index_v2
         WHERE file_path=?1 AND complete=1 AND version=?2",
        )
        .map_err(|e| e.to_string())?;
    let row = stmt
        .query_row(params![logical, PARSER_CHECKPOINT_VERSION], |r| {
            Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?))
        })
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(row.is_some_and(|(offset, anchor)| {
        let compressed = rollout::is_compressed(path);
        (compressed || offset <= size)
            && compressed == anchor.starts_with("zst:")
            && checkpoint_anchor(path, offset).is_ok_and(|actual| actual == anchor)
    }))
}

fn backfill_checkpoint_index(conn: &Connection) -> Result<bool, String> {
    if get_meta_i64(conn, CURSOR_INDEX_DONE) == Some(1) {
        return Ok(true);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let cursor = get_meta_i64(conn, CURSOR_INDEX_CURSOR).unwrap_or(0);
    let mut after = cursor;
    let mut bytes = 0;
    let started = std::time::Instant::now();
    let mut updates = Vec::new();
    {
        let mut stmt=conn.prepare(
            "SELECT c.rowid, c.file_path, i.file_path IS NULL, length(CAST(c.state AS BLOB))
             FROM session_parser_checkpoints c LEFT JOIN session_checkpoint_index_v2 i USING(file_path)
             WHERE c.rowid>?1 ORDER BY c.rowid LIMIT 32"
        ).map_err(|e|e.to_string())?;
        let mut rows = stmt.query([cursor]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            if after > cursor && started.elapsed() >= std::time::Duration::from_millis(24) {
                break;
            }
            let rowid: i64 = row.get(0).map_err(|e| e.to_string())?;
            let missing: bool = row.get(2).map_err(|e| e.to_string())?;
            if missing {
                let size: usize = row.get(3).map_err(|e| e.to_string())?;
                if size <= CURSOR_INDEX_BYTES && bytes + size > CURSOR_INDEX_BYTES {
                    break;
                }
                bytes += size.min(CURSOR_INDEX_BYTES);
                let path: String = row.get(1).map_err(|e| e.to_string())?;
                let state = if size <= CURSOR_INDEX_BYTES {
                    let json: String = conn
                        .query_row(
                            "SELECT state FROM session_parser_checkpoints WHERE rowid=?1",
                            [rowid],
                            |row| row.get(0),
                        )
                        .map_err(|e| e.to_string())?;
                    serde_json::from_str::<ParserCheckpoint>(&json).ok()
                } else {
                    None
                };
                // An unusable checkpoint is explicitly invalid, not a completed
                // zero-offset scan. The normal rewrite path keeps prior events.
                let fields = state.unwrap_or_else(|| ParserCheckpoint {
                    version: 0,
                    ..Default::default()
                });
                updates.push((path, fields));
            }
            after = rowid;
        }
    }
    for (path, state) in updates {
        save_checkpoint_fields(&tx, &path, &state)?;
    }
    if after == cursor {
        set_meta(&tx, CURSOR_INDEX_DONE, "1")?;
    } else {
        set_meta(&tx, CURSOR_INDEX_CURSOR, &after.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(after == cursor)
}
