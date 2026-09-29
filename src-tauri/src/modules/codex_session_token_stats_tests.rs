use super::*;
use crate::modules::codex_session_rollout_reader as rollout_reader;
use cockpit_session_usage::{SessionUsageStore, UsageInstance};
use serde_json::json;
use std::process::Command;

#[test]
fn cold_paths_use_persisted_checkpoints_and_backfill_memory() {
    // Set profile and storage paths on the child test process only.
    const FIXTURE_ROOT: &str = "COCKPIT_TOKEN_STATS_TEST_ROOT";
    let Some(root) = std::env::var_os(FIXTURE_ROOT).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::cold_paths_use_persisted_checkpoints_and_backfill_memory",
            module_path!().split_once("::").unwrap().1
        );
        let mut command = Command::new(std::env::current_exe().unwrap());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let output = command
            .args(["--exact", &name, "--nocapture"])
            .env(FIXTURE_ROOT, root.path())
            .env("CODEX_HOME", root.path().join("profile"))
            .env("COCKPIT_TOOLS_TEST_DATA_DIR", root.path().join("app-data"))
            .env_remove("CHATGPT_PLAN_TEST_SERVER")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };

    let profile = root.join("profile");
    let app_data = root.join("app-data");
    fs::create_dir_all(profile.join("sessions")).unwrap();
    fs::create_dir_all(&app_data).unwrap();
    let state_db = profile.join("state_10.sqlite");
    let old_db = profile.join("state_9.sqlite");
    drop(create_threads_table(&old_db));
    let state = create_threads_table(&state_db);
    let usage_db = app_data.join("codex_session_usage.sqlite");
    let fixtures = [
        ("00000000-0000-4000-8000-000000000001", true, (12, 4, 17)),
        ("00000000-0000-4000-8000-000000000002", false, (25, 8, 33)),
    ];
    let mut rollout_paths = Vec::new();
    for (id, compressed, totals) in fixtures {
        let relative = PathBuf::from(format!("sessions/rollout-2026-07-10T03-00-00-{id}.jsonl"));
        let plain = profile.join(&relative);
        let path = if compressed {
            plain.with_extension("jsonl.zst")
        } else {
            plain.clone()
        };
        write_rollout(&path, id, Some(totals));
        let state_path = if compressed { relative } else { plain.clone() };
        insert_thread(&state, id, &state_path);
        rollout_paths.push(path);
    }
    let usage = SessionUsageStore::open_path(usage_db.clone());
    usage
        .sync(
            false,
            &[UsageInstance {
                id: "fixture".into(),
                name: "Fixture".into(),
                data_dir: profile,
            }],
        )
        .unwrap();
    let cached = codex_session_usage::lookup_cached_rollout_token_stats(&rollout_paths);
    for (path, (_, _, totals)) in rollout_paths.iter().zip(fixtures) {
        assert_eq!(cached.get(path), Some(&totals));
    }
    // The deliberately partial schema cannot be used for a full listing.
    drop(state);
    SESSION_ROLLOUT_PATH_CACHE.lock().unwrap().clear();
    TOKEN_STATS_CACHE.lock().unwrap().clear();

    let read = || {
        get_session_token_stats_across_instances(
            fixtures.iter().map(|(id, _, _)| (*id).into()).collect(),
        )
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.session_id,
                (row.input_tokens, row.output_tokens, row.total_tokens),
            )
        })
        .collect::<Vec<_>>()
    };
    let expected = fixtures.map(|(id, _, totals)| (id.to_owned(), totals));
    assert_eq!(read(), expected);
    for (path, (id, _, totals)) in rollout_paths.iter().zip(fixtures) {
        assert_eq!(
            SESSION_ROLLOUT_PATH_CACHE
                .lock()
                .unwrap()
                .get(id)
                .map(|entry| &entry.path),
            Some(path)
        );
        assert_eq!(
            read_cached_token_stats_from_memory(path, &fs::metadata(path).unwrap()),
            Some(Some(totals)),
        );
    }
    fs::remove_file(state_db).unwrap();
    fs::remove_file(usage_db).unwrap();
    assert_eq!(read(), expected);
    verify_snapshot_fallback_order(&root);
}

fn verify_snapshot_fallback_order(root: &Path) {
    let id = "token-stats-duplicate";
    let primary = root.join("first");
    let secondary = root.join("middle");
    let last = root.join("last");
    let first = primary.join("sessions/rollout-first.jsonl");
    let second = secondary.join("sessions/rollout-second.jsonl");
    let third = last.join("sessions/rollout-third.jsonl");
    write_rollout(&first, id, None);
    write_rollout(&second, id, None);
    write_rollout(&third, id, Some((30, 3, 33)));
    for (home, path) in [(&primary, &first), (&secondary, &second), (&last, &third)] {
        let db = Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, title TEXT, cwd TEXT, rollout_path TEXT,
             updated_at INTEGER, source TEXT, archived INTEGER)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?1, '/tmp/project', ?2, 1, 'cli', 0)",
            rusqlite::params![id, path.to_str().unwrap()],
        )
        .unwrap();
    }
    let lookup = || {
        let mut lookup = TokenStatsLookup {
            pending: HashSet::from([id.to_owned()]),
            ..Default::default()
        };
        lookup
            .search_instances(
                [("first", &primary), ("middle", &secondary), ("last", &last)]
                    .map(|(id, path)| CodexSyncInstance {
                        id: id.into(),
                        name: id.into(),
                        data_dir: path.clone(),
                        last_pid: None,
                    })
                    .into(),
            )
            .unwrap();
        assert_eq!(lookup.stats.len(), 1);
        lookup.stats[0].input_tokens
    };
    assert_eq!(lookup(), 30);
    assert!(!SESSION_ROLLOUT_PATH_CACHE.lock().unwrap().contains_key(id));
    write_rollout(&second, id, Some((20, 2, 22)));
    assert_eq!(lookup(), 20);
    write_rollout(&first, id, Some((10, 1, 11)));
    assert_eq!(lookup(), 10);
    assert_eq!(
        SESSION_ROLLOUT_PATH_CACHE
            .lock()
            .unwrap()
            .remove(id)
            .map(|entry| entry.path),
        Some(first)
    );
}

fn create_threads_table(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT)")
        .unwrap();
    conn
}

fn insert_thread(conn: &Connection, id: &str, path: &Path) {
    conn.execute(
        "INSERT INTO threads VALUES (?1, ?2)",
        rusqlite::params![id, path.to_str().unwrap()],
    )
    .unwrap();
}

fn write_rollout(path: &Path, id: &str, totals: Option<TokenTotals>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let meta = json!({"type": "session_meta", "payload": {"id": id, "cwd": "/tmp/project"}});
    let mut text = format!("{meta}\n");
    if let Some((input, output, total)) = totals {
        let event = json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": {
                    "input_tokens": input, "output_tokens": output, "total_tokens": total
                }}
            },
        });
        text.push_str(&format!("{event}\n"));
    }
    let bytes = if rollout_reader::is_compressed(path) {
        zstd::stream::encode_all(text.as_bytes(), 0).unwrap()
    } else {
        text.into_bytes()
    };
    fs::write(path, bytes).unwrap();
}
