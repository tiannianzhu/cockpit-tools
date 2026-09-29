//! Best-effort timing enrichment from the desktop gateway's display projection.
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use cockpit_session_usage::CodexSessionUsageRequest;
use rusqlite::{Connection, OpenFlags};

const MATCH_WINDOW_MS: u64 = 120_000;

struct GatewayPerformanceCandidate {
    timestamp_ms: i64,
    output_tokens: u64,
    first_response_ms: Option<u64>,
    output_generation_ms: Option<u64>,
    used: bool,
}

pub(super) fn attach_gateway_request_performance(rows: &mut [CodexSessionUsageRequest]) {
    if rows.is_empty() {
        return;
    }
    let Ok(data_dir) = crate::modules::account::get_data_dir() else {
        return;
    };
    let database = data_dir.join("codex_local_access_logs.sqlite");
    let Ok(conn) = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_millis(50));
    attach_gateway_request_performance_from_conn(&conn, rows);
}

fn attach_gateway_request_performance_from_conn(
    conn: &Connection,
    rows: &mut [CodexSessionUsageRequest],
) {
    let mut session_ids = HashSet::new();
    let (mut earliest, mut latest) = (i64::MAX, 0);
    for row in rows.iter().filter(|row| row.timestamp > 0) {
        let session_id = row.session_id.trim();
        if !session_id.is_empty() {
            session_ids.insert(session_id.to_ascii_lowercase());
            let timestamp_ms = row.timestamp.saturating_mul(1000);
            earliest = earliest.min(timestamp_ms);
            latest = latest.max(timestamp_ms);
        }
    }
    if session_ids.is_empty() {
        return;
    }

    let placeholders = (3..session_ids.len() + 3)
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(",");
    let lookup_ready = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
             WHERE type='table' AND name='request_session_lookup')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);

    // A populated lookup identity is authoritative. During backfill and in
    // older databases, recover the identity from the summary's thread column.
    let (indexed_matches, fallback_join, fallback_filter) = if lookup_ready {
        (
            format!(
                "SELECT l.effective_session_id AS session_id,s.timestamp,s.data_json,s.dispatched,s.log_id
                 FROM request_session_lookup l
                 JOIN request_display_summaries s ON s.request_id=l.request_id
                 WHERE l.effective_session_id COLLATE NOCASE IN ({placeholders})
                 UNION ALL"
            ),
            "LEFT JOIN request_session_lookup l ON l.request_id=s.request_id",
            "AND NULLIF(l.effective_session_id,'') IS NULL",
        )
    } else {
        (String::new(), "", "")
    };
    let sql = format!(
        "SELECT session_id, timestamp,
                COALESCE(json_extract(data_json,'$.outputTokens'), 0),
                json_extract(data_json,'$.firstResponseMs'),
                json_extract(data_json,'$.outputGenerationMs'),
                json_extract(data_json,'$.accountId'),
                json_extract(data_json,'$.acpGenerationMs')
         FROM (
            {indexed_matches}
            SELECT s.client_thread_id AS session_id,s.timestamp,s.data_json,s.dispatched,s.log_id
            FROM request_display_summaries s {fallback_join}
            WHERE s.client_thread_id COLLATE NOCASE IN ({placeholders}) {fallback_filter}
         )
         WHERE timestamp BETWEEN ?1 AND ?2
           AND dispatched = 1
           AND CASE WHEN json_valid(data_json)
                    THEN COALESCE(json_extract(data_json,'$.success'), 0) = 1 END
         ORDER BY timestamp DESC, log_id DESC LIMIT 1024"
    );
    let params = [
        earliest.saturating_sub(MATCH_WINDOW_MS as i64).into(),
        latest.saturating_add(MATCH_WINDOW_MS as i64).into(),
    ]
    .into_iter()
    .chain(session_ids.into_iter().map(rusqlite::types::Value::from));

    let Ok(mut statement) = conn.prepare(&sql) else {
        return;
    };
    let Ok(mapped) = statement.query_map(rusqlite::params_from_iter(params), |row| {
        let positive_ms = |column| {
            row.get::<_, i64>(column)
                .ok()
                .filter(|&v| v > 0)
                .map(|v| v as u64)
        };
        Ok((
            row.get::<_, String>(0)?.to_ascii_lowercase(),
            GatewayPerformanceCandidate {
                timestamp_ms: row.get(1)?,
                output_tokens: row.get::<_, i64>(2).unwrap_or(0).max(0) as u64,
                first_response_ms: positive_ms(3usize),
                output_generation_ms: crate::modules::codex_request_summary::paired_generation_ms(
                    row.get::<_, Option<String>>(5)?.as_deref(),
                    positive_ms(4usize),
                    positive_ms(6usize),
                ),
                used: false,
            },
        ))
    }) else {
        return;
    };
    let mut candidates_by_session = HashMap::<String, Vec<GatewayPerformanceCandidate>>::new();
    for (id, candidate) in mapped.flatten() {
        if candidate.first_response_ms.is_some() || candidate.output_generation_ms.is_some() {
            candidates_by_session.entry(id).or_default().push(candidate);
        }
    }

    for row in rows.iter_mut().filter(|row| row.timestamp > 0) {
        let key = row.session_id.trim().to_ascii_lowercase();
        let Some(candidates) = candidates_by_session.get_mut(&key) else {
            continue;
        };
        let timestamp_ms = row.timestamp.saturating_mul(1000);
        let Some(candidate) = candidates
            .iter_mut()
            .filter(|candidate| {
                !candidate.used && candidate.timestamp_ms.abs_diff(timestamp_ms) <= MATCH_WINDOW_MS
            })
            .min_by_key(|candidate| {
                (
                    candidate.output_tokens.abs_diff(row.output_tokens),
                    candidate.timestamp_ms.abs_diff(timestamp_ms),
                )
            })
        else {
            continue;
        };
        candidate.used = true;
        row.first_response_ms = candidate.first_response_ms;
        // A rollout can cover only the last inference of a whole ACP prompt.
        if candidate.output_tokens == row.output_tokens {
            row.output_generation_ms = candidate.output_generation_ms;
            row.tokens_per_second = candidate
                .output_generation_ms
                .filter(|&duration| row.output_tokens >= 100 && duration >= 100)
                .map(|duration| row.output_tokens as f64 * 1000.0 / duration as f64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cockpit_session_usage::{CodexSessionUsageQuery, SessionUsageStore};
    use rusqlite::params;
    use serde_json::{json, Value};

    #[test]
    fn page_matches_gateway_rows_by_session_tokens_and_time_without_reusing_them() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("usage.sqlite");
        let store = SessionUsageStore::open_path(database.clone());
        let query = CodexSessionUsageQuery::default();
        store.query(&query, &[]).unwrap();

        let usage = Connection::open(database).unwrap();
        let base = 1_780_002_000_i64;
        for (id, session, offset, output) in [
            ("later", "session-1", 30, 250),
            ("earlier", "session-1", 10, 250),
            ("distant", "session-1", 3700, 250),
            ("short", "session-2", 3600, 120),
            ("few-tokens", "session-3", 850, 90),
            ("acp", "session-4", 900, 200),
        ] {
            usage
                .execute(
                    "INSERT INTO session_usage_events
                   (request_id,instance_id,instance_name,session_id,model,timestamp,
                    input_tokens,cached_input_tokens,output_tokens,file_path)
                 VALUES (?1,'i','Instance',?2,'gpt-5.4',?3,1000,10,?4,'f')",
                    params![id, session, base + offset, output],
                )
                .unwrap();
        }

        let gateway = Connection::open_in_memory().unwrap();
        gateway
            .execute_batch(
                "CREATE TABLE request_display_summaries (
                log_id INTEGER PRIMARY KEY, client_thread_id TEXT, timestamp INTEGER,
                dispatched INTEGER, data_json TEXT
            )",
            )
            .unwrap();
        for (session, offset, dispatched, data) in [
            (
                "session-1",
                100,
                true,
                json!({
                    "success": true, "outputTokens": 250,
                    "firstResponseMs": 640, "outputGenerationMs": 2500
                }),
            ),
            (
                "session-1",
                30,
                true,
                json!({
                    "success": true, "outputTokens": 120, "firstResponseMs": 701,
                    "outputGenerationMs": 1000
                }),
            ),
            (
                "session-1",
                30,
                false,
                json!({
                    "success": true, "outputTokens": 250, "firstResponseMs": 900
                }),
            ),
            (
                "session-1",
                30,
                true,
                json!({
                    "success": false, "outputTokens": 250, "firstResponseMs": 900
                }),
            ),
            (
                "session-2",
                3601,
                true,
                json!({
                    "success": true, "outputTokens": 120,
                    "firstResponseMs": 320, "outputGenerationMs": 90
                }),
            ),
            (
                "session-3",
                850,
                true,
                json!({
                    "success": true, "outputTokens": 90, "outputGenerationMs": 500
                }),
            ),
            (
                "session-4",
                900,
                true,
                json!({
                    "success": true, "outputTokens": 200, "accountId": "workbuddy-oauth:abc",
                    "outputGenerationMs": 1000, "acpGenerationMs": 4000
                }),
            ),
        ] {
            gateway
                .execute(
                    "INSERT INTO request_display_summaries
                 (client_thread_id,timestamp,dispatched,data_json) VALUES (?1,?2,?3,?4)",
                    params![
                        session,
                        (base + offset) * 1000,
                        dispatched,
                        data.to_string()
                    ],
                )
                .unwrap();
        }
        gateway
            .execute(
                "INSERT INTO request_display_summaries
             (client_thread_id,timestamp,dispatched,data_json) VALUES ('session-1',?1,1,'{bad')",
                [(base + 31) * 1000],
            )
            .unwrap();

        let mut page = store.query_requests(&query, None, &[]).unwrap();
        attach_gateway_request_performance_from_conn(&gateway, &mut page.rows);
        let serialized = serde_json::to_value(page).unwrap();
        let rows = serialized["rows"].as_array().unwrap();
        let row = |id| -> &Value { rows.iter().find(|row| row["requestId"] == id).unwrap() };
        assert_eq!(row("later")["firstResponseMs"], 640);
        assert_eq!(row("later")["outputGenerationMs"], 2500);
        assert_eq!(row("later")["tokensPerSecond"], 100.0);
        assert_eq!(row("earlier")["firstResponseMs"], 701);
        assert!(row("earlier").get("outputGenerationMs").is_none());
        assert!(row("earlier").get("tokensPerSecond").is_none());
        assert!(row("distant").get("firstResponseMs").is_none());
        assert_eq!(row("short")["firstResponseMs"], 320);
        assert_eq!(row("short")["outputGenerationMs"], 90);
        assert!(row("short").get("tokensPerSecond").is_none());
        assert_eq!(row("few-tokens")["outputGenerationMs"], 500);
        assert!(row("few-tokens").get("tokensPerSecond").is_none());
        assert_eq!(row("acp")["outputGenerationMs"], 4000);
        assert_eq!(row("acp")["tokensPerSecond"], 50.0);
    }

    #[test]
    fn uses_effective_session_lookup_with_case_insensitive_legacy_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("usage.sqlite");
        let store = SessionUsageStore::open_path(database.clone());
        let query = CodexSessionUsageQuery::default();
        store.query(&query, &[]).unwrap();
        let usage = Connection::open(database).unwrap();
        let gateway = Connection::open_in_memory().unwrap();
        gateway
            .execute_batch(
                "CREATE TABLE request_display_summaries (
                log_id INTEGER PRIMARY KEY, request_id TEXT NOT NULL, timestamp INTEGER,
                client_thread_id TEXT, dispatched INTEGER, data_json TEXT
             );
             CREATE TABLE request_session_lookup (
                request_id TEXT PRIMARY KEY, effective_session_id TEXT COLLATE NOCASE NOT NULL
             );
             CREATE INDEX idx_request_session_lookup
                ON request_session_lookup(effective_session_id COLLATE NOCASE,request_id);",
            )
            .unwrap();

        let cases = [
            (
                "indexed",
                "indexed-session",
                None,
                Some("INDEXED-SESSION"),
                Some(500),
            ),
            (
                "legacy",
                "legacy-session",
                Some("LEGACY-SESSION"),
                None,
                Some(600),
            ),
            (
                "empty",
                "empty-lookup",
                Some("empty-lookup"),
                Some(""),
                Some(700),
            ),
            (
                "conflict",
                "stale-thread",
                Some("stale-thread"),
                Some("indexed-session"),
                None,
            ),
        ];
        for (request, session, client_thread, effective_session, latency) in cases {
            usage
                .execute(
                    "INSERT INTO session_usage_events
                   (request_id,instance_id,instance_name,session_id,model,timestamp,
                    input_tokens,cached_input_tokens,output_tokens,file_path)
                 VALUES (?1,'i','Instance',?2,'gpt-5.4',1000,500,0,200,'f')",
                    params![request, session],
                )
                .unwrap();
            let latency = latency.unwrap_or(900);
            gateway.execute(
                "INSERT INTO request_display_summaries
                 (request_id,timestamp,client_thread_id,dispatched,data_json) VALUES (?1,1000500,?2,1,?3)",
                params![request, client_thread, json!({
                    "success":true, "outputTokens":200,
                    "firstResponseMs":latency, "outputGenerationMs":1000
                }).to_string()],
            ).unwrap();
            if let Some(effective_session) = effective_session {
                gateway
                    .execute(
                        "INSERT INTO request_session_lookup VALUES (?1,?2)",
                        params![request, effective_session],
                    )
                    .unwrap();
            }
        }

        // Let the indexed row beat the stale summary for the true effective session.
        gateway.execute(
            "UPDATE request_display_summaries SET timestamp=1000800 WHERE request_id='conflict'",
            [],
        ).unwrap();
        let mut page = store.query_requests(&query, None, &[]).unwrap();
        attach_gateway_request_performance_from_conn(&gateway, &mut page.rows);
        for (_, session, _, _, latency) in cases {
            let row = page
                .rows
                .iter()
                .find(|row| row.session_id == session)
                .unwrap();
            assert_eq!(row.first_response_ms, latency, "{session}");
            assert_eq!(row.tokens_per_second, latency.map(|_| 200.0), "{session}");
        }
    }
}
