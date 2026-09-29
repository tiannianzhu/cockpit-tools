use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

include!("codex_session_transfer_isolated_tests.rs");
include!("codex_session_restore_tests.rs");
include!("codex_session_compressed_tests.rs");

#[test]
fn preview_rollout_uses_the_indexed_head_and_checks_metadata_without_writing() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path();
    let active = home.join("sessions/rollout-active.jsonl");
    write_rollout(&active, "active", "current");
    let archived = home.join("archived_sessions/rollout-child.jsonl");
    let compressed = archived.with_extension("jsonl.zst");
    fs::create_dir_all(compressed.parent().unwrap()).unwrap();
    let meta = json!({"type":"session_meta","payload":{"id":"child","parent_thread_id":"active"}});
    let encoded = zstd::stream::encode_all(format!("{meta}\n").as_bytes(), 0).unwrap();
    fs::write(&compressed, &encoded).unwrap();
    write_rollout(&home.join("sessions/rollout-old.jsonl"), "child", "old");
    let index = home.join("state_1.sqlite");
    let db = rusqlite::Connection::open(&index).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, rollout_path TEXT,
            updated_at INTEGER, source TEXT, archived INTEGER);
         INSERT INTO threads VALUES
            ('active','','','sessions/rollout-active.jsonl',1,'cli',0),
            ('child','','','archived_sessions/rollout-child.jsonl',1,'cli',1),
            ('wrong','','','sessions/rollout-active.jsonl',1,'cli',0);",
    )
    .unwrap();
    drop(db);
    let before = fs::read(&index).unwrap();
    assert_eq!(
        preview_indexed_rollout_path(home, "active").unwrap(),
        active.canonicalize().unwrap()
    );
    assert_eq!(
        preview_indexed_rollout_path(home, "child").unwrap(),
        compressed.canonicalize().unwrap()
    );
    assert!(preview_indexed_rollout_path(home, "wrong").is_err());
    assert!(preview_indexed_rollout_path(home, "missing").is_err());
    assert_eq!(fs::read(index).unwrap(), before);
    assert_eq!(fs::read(compressed).unwrap(), encoded);
    assert!(!archived.exists());
}

#[test]
fn preview_rollout_rejects_escaped_paths_and_missing_identity() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().join("profile");
    let outside = fixture.path().join("other/sessions/rollout-same.jsonl");
    write_rollout(&outside, "same", "other instance");
    let file = home.join("sessions/rollout-same.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let root = home.canonicalize().unwrap();
    assert!(verified_preview_rollout(&root, &outside, "same").is_err());
    #[cfg(unix)]
    {
        let link = home.join("sessions/rollout-link.jsonl");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(verified_preview_rollout(&root, &link, "same").is_err());
    }
    fs::write(&file, r#"{"type":"event_msg","payload":{"id":"same"}}"#).unwrap();
    assert!(verified_preview_rollout(&root, &file, "same").is_err());
}

#[test]
fn preview_rollout_uses_latest_confirmed_trash_child_in_selected_instance() {
    let fixture = tempfile::tempdir().unwrap();
    let roots = [TrashRoot {
        path: fixture.path().join("trash"),
        optional: false,
    }];
    let relative = "sessions/rollout-child.jsonl";
    for (day, id, pending) in [
        (1, "a", false),
        (2, "a", false),
        (3, "b", false),
        (4, "a", true),
    ] {
        let entry = roots[0].path.join(format!("{day}/entry"));
        write_rollout(&entry.join("files").join(relative), "child", "backup");
        let manifest = json!({
            "sessionId": "child", "parentThreadId": "parent", "sessionKind": "subagent",
            "title": "Child", "cwd": "", "instanceId": id, "instanceName": id,
            "instanceRoot": fixture.path(), "originalRolloutPath": fixture.path().join(relative),
            "relativeRolloutPath": relative, "sessionIndexEntry": {},
            "deletedAt": format!("2026-10-0{day}T00:00:00Z"), "deletionPending": pending,
        });
        fs::write(entry.join("manifest.json"), manifest.to_string()).unwrap();
    }
    let expected = roots[0].path.join("2/entry/files").join(relative);
    assert_eq!(
        preview_trashed_rollout_path(&roots, "child", "a").unwrap(),
        expected.canonicalize().unwrap()
    );
    assert!(preview_trashed_rollout_path(&roots, "child", "missing").is_err());
    #[cfg(unix)]
    {
        let link = fixture.path().join("linked-trash");
        std::os::unix::fs::symlink(&roots[0].path, &link).unwrap();
        let linked = [TrashRoot {
            path: link,
            optional: false,
        }];
        assert!(preview_trashed_rollout_path(&linked, "child", "a").is_err());
    }
    write_rollout(&expected, "parent", "wrong backup");
    assert!(preview_trashed_rollout_path(&roots, "child", "a").is_err());
}

#[test]
fn compressed_rollout_inventory_preserves_parent_and_survives_unavailable_metadata() {
    let home = make_temp_dir("compressed-rollout-inventory");
    let plain = home.join("sessions/rollout-child.jsonl");
    let compressed = plain.with_extension("jsonl.zst");
    fs::create_dir_all(plain.parent().unwrap()).unwrap();
    let metadata =
        json!({"type":"session_meta","payload":{"id":"child","parent_thread_id":"parent"}});
    let content = format!("{metadata}\ncompressed search needle\n");
    let bytes = zstd::stream::encode_all(content.as_bytes(), 0).unwrap();
    fs::write(&compressed, &bytes).unwrap();
    let healthy = home.join("sessions/rollout-parent.jsonl");
    write_rollout(&healthy, "parent", "healthy conversation");
    let missing = home.join("sessions/rollout-missing.jsonl");
    let corrupt = home.join("sessions/rollout-corrupt.jsonl");
    fs::write(corrupt.with_extension("jsonl.zst"), "invalid zstd").unwrap();
    let database = home.join("state_1.sqlite");
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, rollout_path TEXT, updated_at INTEGER, source TEXT, archived INTEGER);").unwrap();
    for (id, path, source) in [
        ("child", &plain, r#"{"subagent":{"other":"guardian"}}"#),
        ("parent", &healthy, "cli"),
        ("missing", &missing, r#"{"subagent":"review"}"#),
        ("corrupt", &corrupt, r#"{"subagent":"review"}"#),
    ] {
        db.execute(
            "INSERT INTO threads VALUES (?1,?1,'/project',?2,1,?3,0)",
            rusqlite::params![id, path.to_str().unwrap(), source],
        )
        .unwrap();
    }
    db.execute_batch("ALTER TABLE threads ADD COLUMN attached_thread_parent_id TEXT;
        INSERT INTO threads VALUES ('side','Side','','sessions/side.jsonl',2,'vscode',0,'parent');
        UPDATE threads SET archived=1 WHERE id='parent';").unwrap();
    drop(db);
    let index_before = fs::read(&database).unwrap();
    let index_entry = json!({"id":"parent", "thread_name":"Project notes", "pinned":true});
    fs::write(home.join(SESSION_INDEX_FILE), index_entry.to_string()).unwrap();
    let instance = CodexSyncInstance {
        id: "fixture".into(),
        name: "Fixture".into(),
        data_dir: home.clone(),
        last_pid: None,
    };
    let snapshots = load_thread_snapshots(&instance).unwrap();
    assert_eq!(snapshots.len(), 5);
    let side = snapshots.iter().find(|s| s.id == "side").unwrap();
    assert_eq!(side.session_kind, "attached");
    assert_eq!(side.parent_thread_id.as_deref(), Some("parent"));
    assert!(!side.archived);
    let child = snapshots
        .iter()
        .find(|snapshot| snapshot.id == "child")
        .unwrap();
    assert_eq!(child.session_kind, "subagent");
    assert_eq!(child.parent_thread_id.as_deref(), Some("parent"));
    let parent = snapshots
        .iter()
        .find(|snapshot| snapshot.id == "parent")
        .unwrap();
    assert!(parent.archived);
    assert_eq!(parent.title, "Project notes");
    assert_eq!(parent.session_index_entry, index_entry);
    assert!(
        rollout_conversation_contains_query_uncached(&plain, "compressed search needle").unwrap()
    );
    assert!(!rollout_conversation_contains_query_uncached(&compressed, "absent needle").unwrap());
    assert!(read_rollout_session_meta(&corrupt).is_err());
    assert!(!plain.exists());
    assert_eq!(fs::read(&compressed).unwrap(), bytes);
    assert_eq!(fs::read(&database).unwrap(), index_before);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn compressed_rollout_reads_prefer_plain_and_refresh_search_results() {
    let home = make_temp_dir("compressed-rollout-precedence");
    let plain = home.join("rollout-fixture.jsonl");
    let compressed = plain.with_extension("jsonl.zst");
    write_rollout(&plain, "plain", "current");
    let metadata = json!({"type":"session_meta","payload":{"id":"compressed"}});
    fs::write(
        &compressed,
        zstd::stream::encode_all(format!("{metadata}\n").as_bytes(), 0).unwrap(),
    )
    .unwrap();
    for path in [&plain, &compressed] {
        assert_eq!(
            session_meta_id(&read_rollout_session_meta(path).unwrap().unwrap()).as_deref(),
            Some("plain")
        );
    }
    assert!(!rollout_conversation_contains_query(&compressed, "changed needle").unwrap());
    write_rollout(&plain, "plain", "changed needle");
    assert!(rollout_conversation_contains_query(&compressed, "changed needle").unwrap());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn token_stats_cache_tracks_compressed_and_plain_representations() {
    let home = make_temp_dir("compressed-token-stats-cache");
    let plain = home.join("rollout-fixture.jsonl");
    let compressed = plain.with_extension("jsonl.zst");
    let token_count = |input, output| {
        json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": {
                    "input_tokens": input,
                    "output_tokens": output,
                    "total_tokens": input + output
                }}
            }
        })
        .to_string()
            + "\n"
    };
    fs::write(
        &compressed,
        zstd::stream::encode_all(token_count(10, 3).as_bytes(), 0).unwrap(),
    )
    .unwrap();
    assert_eq!(read_token_stats_from_rollout(&plain), Some((10, 3, 13)));
    assert_eq!(
        read_token_stats_from_rollout(&compressed),
        Some((10, 3, 13))
    );
    fs::write(&plain, token_count(20, 5)).unwrap();
    assert_eq!(
        read_token_stats_from_rollout(&compressed),
        Some((20, 5, 25))
    );
    fs::remove_file(&plain).unwrap();
    assert_eq!(read_token_stats_from_rollout(&plain), Some((10, 3, 13)));
    assert!(!plain.exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn delete_backup_tracks_confirmed_outcome() {
    for outcome in ["rejected", "uncertain", "deleted"] {
        let base = make_temp_dir("delete-backup-outcome");
        let entry = base.join("entry");
        let original = base.join("original.jsonl");
        fs::create_dir_all(entry.join("files")).unwrap();
        fs::write(&original, "original").unwrap();
        fs::write(entry.join("files/rollout.jsonl"), "original").unwrap();
        fs::write(
            entry.join("manifest.json"),
            json!({
                "originalRolloutPath": original,
                "relativeRolloutPath": "rollout.jsonl",
                "deletionPending": true,
            })
            .to_string(),
        )
        .unwrap();
        if outcome == "uncertain" {
            fs::write(&original, "changed").unwrap();
        }
        let result = finish_delete_backup(&entry, outcome == "deleted");
        if outcome == "rejected" {
            assert!(result.is_ok());
            assert!(!entry.exists());
            assert_eq!(fs::read_to_string(&original).unwrap(), "original");
        } else {
            let manifest: JsonValue =
                serde_json::from_str(&fs::read_to_string(entry.join("manifest.json")).unwrap())
                    .unwrap();
            assert_eq!(manifest["deletionPending"], outcome == "uncertain");
            assert_eq!(result.is_err(), outcome == "uncertain");
        }
        fs::remove_dir_all(base).unwrap();
    }
}

#[test]
fn failed_official_restore_keeps_backup_and_does_not_rewrite_index() {
    let base = make_temp_dir("official-restore-failure");
    let target = base.join("codex-home/sessions/rollout-fixture.jsonl");
    let entry = make_trash_entry(&base, "fixture", target.clone());
    fs::create_dir_all(&entry.manifest.instance_root).unwrap();
    let index = entry.manifest.instance_root.join(SESSION_INDEX_FILE);
    fs::write(&index, "untouched\n").unwrap();
    let error = restore_trashed_session_entry_with_registration(&entry, |_, _, _, _, _| {
        Err("official request rejected".into())
    })
    .unwrap_err();
    assert!(error.contains("official request rejected"));
    assert!(entry.trashed_rollout_path.exists());
    assert_eq!(fs::read_to_string(index).unwrap(), "untouched\n");
    // A retry can register the copied file without discarding the backup on failure.
    restore_trashed_session_entry_with_registration(&entry, |_, _, _, _, _| Ok(())).unwrap();
    assert!(target.exists());
    assert!(!entry.entry_dir.exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn session_kind_uses_metadata_for_agents_and_internal_reviews() {
    for source in [
        json!({"subagent": {"other": "guardian"}}),
        json!({"subagent": {"thread_spawn": {"parent_thread_id": "parent"}}}),
        json!({"subagent": "review"}),
        json!("subagent"),
    ] {
        assert_eq!(
            classify_session_kind(&json!({"payload": {"source": source}})),
            "subagent"
        );
    }
    assert_eq!(
        classify_session_kind(&json!({"payload": {"source": "exec"}})),
        "external"
    );
}

#[test]
fn parent_relation_uses_only_official_metadata() {
    let side = json!({"payload":{"attached_thread":true,"forked_from_id":"root","source":"vscode"}});
    assert_eq!(classify_session_kind(&side), "attached");
    assert_eq!(parent_thread_id(&side).as_deref(), Some("root"));
    let fork = json!({"attached_thread":false,"forked_from_id":"root","history_base":{"thread_id":"root"}});
    assert_eq!(classify_session_kind(&fork), "conversation");
    assert_eq!(parent_thread_id(&fork), None);
    assert_eq!(
        parent_thread_id(
            &json!({"source":{"subagent":{"other":"guardian"}},"parent_thread_id":"root"})
        ),
        Some("root".to_string())
    );
    assert_eq!(
        parent_thread_id(&json!({"parentThreadId":"root"})),
        Some("root".to_string())
    );
    assert_eq!(
        parent_thread_id(
            &json!({"source":{"subAgent":{"thread_spawn":{"parent_thread_id":"root"}}}})
        ),
        Some("root".to_string())
    );
    assert_eq!(
        parent_thread_id(
            &json!({"payload":{"source":{"subagent":{"threadSpawn":{"parentThreadId":"root"}}}}})
        ),
        Some("root".to_string())
    );
    assert_eq!(
        parent_thread_id(&json!({"title":"root subagent", "forked_from_id":"root"})),
        None
    );
}

#[test]
fn trash_family_expands_only_explicit_links_in_same_batch_and_instance() {
    let base = make_temp_dir("trash-family");
    let root = make_trash_entry(
        &base,
        "root",
        base.join("codex-home/sessions/rollout-root.jsonl"),
    );
    let mut child = make_trash_entry(
        &base,
        "child",
        base.join("codex-home/sessions/rollout-child.jsonl"),
    );
    child.manifest.parent_thread_id = Some("root".into());
    child.manifest.session_kind = Some("subagent".into());
    let mut grandchild = make_trash_entry(
        &base,
        "grandchild",
        base.join("codex-home/sessions/rollout-grandchild.jsonl"),
    );
    grandchild.manifest.parent_thread_id = Some("child".into());
    let mut other_batch = make_trash_entry(
        &base,
        "unrelated",
        base.join("codex-home/sessions/rollout-unrelated.jsonl"),
    );
    other_batch.manifest.parent_thread_id = Some("root".into());
    other_batch.entry_dir = base.join("other-batch/unrelated");
    let entries = vec![root, child, grandchild, other_batch];
    let selected = HashSet::from(["root".to_string()]);
    let family = select_trash_family_entries(&entries, &selected);
    assert_eq!(
        family
            .iter()
            .map(|entry| entry.manifest.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["root", "child", "grandchild"]
    );
    assert!(
        reject_selected_trashed_children(&entries, &HashSet::from(["child".to_string()])).is_err()
    );
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn legacy_trash_relation_comes_from_backed_up_rollout() {
    let base = make_temp_dir("legacy-trash-relation");
    let target = base.join("codex-home/sessions/rollout-child.jsonl");
    let mut entry = make_trash_entry(&base, "child", target);
    fs::write(
        &entry.trashed_rollout_path,
        json!({"type": "session_meta", "payload": {"id": "child", "source": {
            "subagent": {"thread_spawn": {"parent_thread_id": "root"}}
        }}})
        .to_string()
            + "\n",
    )
    .unwrap();
    hydrate_trash_relation(&mut entry.manifest, &entry.trashed_rollout_path).unwrap();
    assert_eq!(entry.manifest.parent_thread_id.as_deref(), Some("root"));
    assert_eq!(entry.manifest.session_kind.as_deref(), Some("subagent"));
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn conversation_titles_paths_and_forks_do_not_make_them_subagents() {
    for source in [
        json!("vscode"),
        json!("cli"),
        json!("app-server"),
        JsonValue::Null,
    ] {
        assert_eq!(
            classify_session_kind(&json!({"payload": {
                "source": source, "title": "Approval review subagent imported",
                "cwd": "/project/subagent/external", "forked_from_id": "parent"
            }})),
            "conversation"
        );
    }
    assert_eq!(
        classify_session_kind(&json!({"payload": {}})),
        "conversation"
    );
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_nanos();
    let base_dir =
        std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), unique));
    if base_dir.exists() {
        fs::remove_dir_all(&base_dir).expect("cleanup old temp dir");
    }
    fs::create_dir_all(&base_dir).expect("create temp dir");
    base_dir
}

fn write_rollout(path: &Path, session_id: &str, marker: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create rollout parent");
    }
    fs::write(
        path,
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/tmp/project\",\"model_provider\":\"relay\"}}}}\n{{\"type\":\"event\",\"timestamp\":\"2026-06-02T01:02:03Z\",\"payload\":{{\"marker\":\"{}\"}}}}\n",
            session_id, marker
        ),
    )
    .expect("write rollout");
}

#[test]
fn conversation_search_matches_raw_keyword_anywhere_in_rollout() {
    let base_dir = make_temp_dir("codex-session-keyword-search-test");
    let rollout_path = base_dir.join("rollout-keyword.jsonl");
    fs::write(
        &rollout_path,
        concat!(
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"output\":\"needle only appears in command output\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"中文关键字\"}}\n",
        ),
    )
    .expect("write rollout");

    assert!(
        rollout_conversation_contains_query_uncached(&rollout_path, "NEEDLE ONLY")
            .expect("search ascii keyword")
    );
    assert!(
        rollout_conversation_contains_query_uncached(&rollout_path, "中文关键字")
            .expect("search unicode keyword")
    );
    assert!(
        !rollout_conversation_contains_query_uncached(&rollout_path, "missing")
            .expect("search missing keyword")
    );

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

#[test]
fn conversation_search_matches_keyword_across_read_chunks() {
    let base_dir = make_temp_dir("codex-session-keyword-chunk-test");
    let rollout_path = base_dir.join("rollout-keyword.jsonl");
    let mut content = vec![b'a'; CONTENT_SEARCH_READ_CHUNK_BYTES - 3];
    content.extend_from_slice(b"Sea");
    content.extend_from_slice(b"rchable");
    fs::write(&rollout_path, content).expect("write rollout");

    assert!(
        rollout_conversation_contains_query_uncached(&rollout_path, "searchable")
            .expect("search chunked keyword")
    );

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

#[test]
fn load_trash_entries_skips_unreadable_optional_legacy_root() {
    let base_dir = make_temp_dir("codex-session-trash-roots-test");
    let primary_root = base_dir.join("primary-trash");
    let session_id = "session-1";
    let relative_rollout_path =
        PathBuf::from("sessions/2026/06/02").join(format!("rollout-{}.jsonl", session_id));
    let entry_dir = primary_root
        .join("20260613-000000")
        .join(format!("default--{}", session_id));
    let trashed_rollout_path = entry_dir.join("files").join(&relative_rollout_path);
    write_rollout(&trashed_rollout_path, session_id, "trashed");
    let instance_root = base_dir.join("codex-home");
    fs::write(
        entry_dir.join("manifest.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({
                "sessionId": session_id,
                "title": "Restored title",
                "cwd": "/tmp/project",
                "instanceId": DEFAULT_INSTANCE_ID,
                "instanceName": DEFAULT_INSTANCE_NAME,
                "instanceRoot": instance_root,
                "originalRolloutPath": instance_root.join(&relative_rollout_path),
                "relativeRolloutPath": relative_rollout_path.to_string_lossy(),
                "sessionIndexEntry": {
                    "id": session_id,
                    "thread_name": "Restored title",
                },
                "deletedAt": "2026-06-13T00:00:00Z",
            }))
            .expect("serialize manifest")
        ),
    )
    .expect("write manifest");
    let legacy_root_file = base_dir.join("legacy-trash-file");
    fs::write(&legacy_root_file, "not a directory").expect("write legacy root file");

    let entries = load_trash_entries_from_roots(&[
        TrashRoot {
            path: primary_root,
            optional: false,
        },
        TrashRoot {
            path: legacy_root_file,
            optional: true,
        },
    ])
    .expect("load primary trash entries");

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].manifest.session_id, session_id);

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

#[test]
fn import_checks_original_hash_before_remapping_and_preserves_unmapped_bytes() {
    let base = make_temp_dir("codex-import-mapping");
    let package_path = base.join("package.zip");
    let content = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-1\",\"cwd\":\"/a/project\"}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_settings_applied\",\"thread_settings\":{\"cwd\":\"/a/project\"}}}\n",
        "{ \"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"/a/project\"}}\n"
    );
    let mut package = ZipWriter::new(File::create(&package_path).unwrap());
    package
        .start_file("files/rollout.jsonl", SimpleFileOptions::default())
        .unwrap();
    package.write_all(content.as_bytes()).unwrap();
    package.finish().unwrap();
    let package_hash = sha256_file(&package_path).unwrap();
    let mut archive = ZipArchive::new(File::open(&package_path).unwrap()).unwrap();
    let mut item = SessionExportManifestItem {
        session_id: "session-1".into(),
        title: "chat".into(),
        cwd: "/a/project".into(),
        updated_at: Some(1_780_362_123),
        relative_rollout_path: "sessions/rollout-test.jsonl".into(),
        file_entry: "files/rollout.jsonl".into(),
        size_bytes: content.len() as u64,
        sha256: hex_lower(Sha256::digest(content.as_bytes()).as_slice()),
        session_index_entry: json!({"id":"session-1","cwd":"/a/project","pinned":true}),
        source_instance: SessionExportInstance {
            id: "source".into(),
            name: "source".into(),
        },
    };
    let unchanged = base.join("unmapped/rollout.jsonl");
    write_imported_rollout_from_archive(&mut archive, &item, &unchanged, None).unwrap();
    assert_eq!(fs::read(&unchanged).unwrap(), content.as_bytes());
    let mapped = base.join("mapped/rollout.jsonl");
    let cwd = base.join("project-b").to_string_lossy().into_owned();
    write_imported_rollout_from_archive(&mut archive, &item, &mapped, Some(&cwd)).unwrap();
    let records = fs::read_to_string(&mapped)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<JsonValue>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records[0]["payload"]["cwd"], cwd);
    assert_eq!(records[1]["payload"]["thread_settings"]["cwd"], cwd);
    assert_eq!(records[2]["payload"]["message"], "/a/project");
    let mut entry = build_imported_session_index_entry(&item, &mapped);
    set_session_index_entry_cwd(&mut entry, &cwd);
    assert_eq!(entry["cwd"], cwd);
    assert_eq!(entry["pinned"], true);
    assert_eq!(item.session_index_entry["cwd"], "/a/project");
    assert_eq!(sha256_file(&package_path).unwrap(), package_hash);
    let restored_time = rollout_file_modified_seconds(&mapped).unwrap();
    assert!((restored_time - item.updated_at.unwrap()).abs() <= 1);
    item.sha256 = "0".repeat(64);
    let invalid = base.join("invalid/rollout.jsonl");
    assert!(
        write_imported_rollout_from_archive(&mut archive, &item, &invalid, Some(&cwd))
            .unwrap_err()
            .contains("校验失败")
    );
    assert!(!invalid.exists());
    assert_eq!(fs::read_dir(invalid.parent().unwrap()).unwrap().count(), 0);
    drop(archive);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn import_package_path_validation_rejects_unsafe_entries() {
    assert_eq!(
        normalize_package_entry_path("files/0001-session/rollout.jsonl").as_deref(),
        Some("files/0001-session/rollout.jsonl")
    );
    assert!(normalize_package_entry_path("../rollout.jsonl").is_none());
    assert!(normalize_package_entry_path("/tmp/rollout.jsonl").is_none());
    assert!(normalize_package_entry_path("files/../rollout.jsonl").is_none());
    assert!(normalize_package_entry_path("C:/tmp/rollout.jsonl").is_none());
    assert!(is_safe_rollout_relative_path(
        "sessions/2026/06/02/rollout-session-1.jsonl"
    ));
    assert!(!is_safe_rollout_relative_path(
        "config/2026/06/02/rollout-session-1.jsonl"
    ));
}

#[test]
fn imported_session_index_entry_preserves_existing_fields_and_sets_id() {
    let base_dir = make_temp_dir("codex-session-import-index-entry-test");
    let rollout_path = base_dir.join("rollout-session-1.jsonl");
    write_rollout(&rollout_path, "session-1", "imported");
    let item = SessionExportManifestItem {
        session_id: "session-1".to_string(),
        title: "Imported title".to_string(),
        cwd: "/tmp/project".to_string(),
        updated_at: Some(1_780_362_123),
        relative_rollout_path: "sessions/2026/06/02/rollout-session-1.jsonl".to_string(),
        file_entry: "files/0001-session-1/rollout.jsonl".to_string(),
        size_bytes: 10,
        sha256: "0".repeat(64),
        session_index_entry: json!({
            "thread_name": "Original package title",
            "pinned": true,
        }),
        source_instance: SessionExportInstance {
            id: DEFAULT_INSTANCE_ID.to_string(),
            name: DEFAULT_INSTANCE_NAME.to_string(),
        },
    };

    let entry = build_imported_session_index_entry(&item, &rollout_path);

    assert_eq!(
        entry.get("id").and_then(JsonValue::as_str),
        Some("session-1")
    );
    assert_eq!(
        entry.get("thread_name").and_then(JsonValue::as_str),
        Some("Original package title")
    );
    assert_eq!(entry.get("pinned").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        entry
            .get("updated_at")
            .and_then(parse_json_timestamp_seconds),
        Some(1_780_362_123)
    );

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

fn make_trash_entry(
    base_dir: &Path,
    session_id: &str,
    target_rollout_path: PathBuf,
) -> TrashedSessionEntry {
    let entry_dir = base_dir
        .join(".Trash")
        .join(SESSION_TRASH_ROOT_DIR)
        .join("20260613-000000")
        .join(format!("default--{}", session_id));
    let relative_rollout_path =
        PathBuf::from("sessions/2026/06/02").join(format!("rollout-{}.jsonl", session_id));
    let trashed_rollout_path = entry_dir.join("files").join(&relative_rollout_path);
    write_rollout(&trashed_rollout_path, session_id, "trashed");
    TrashedSessionEntry {
        entry_dir,
        manifest: TrashedSessionManifest {
            session_id: session_id.to_string(),
            title: "Restored title".to_string(),
            cwd: "/tmp/project".to_string(),
            instance_id: DEFAULT_INSTANCE_ID.to_string(),
            instance_name: DEFAULT_INSTANCE_NAME.to_string(),
            instance_root: target_rollout_path
                .ancestors()
                .find(|path| path.parent() == Some(base_dir))
                .expect("rollout must belong to an instance inside the test directory")
                .to_path_buf(),
            original_rollout_path: target_rollout_path,
            relative_rollout_path: relative_rollout_path.to_string_lossy().to_string(),
            session_index_entry: json!({
                "id": session_id,
                "thread_name": "Restored title",
                "source": "trash",
            }),
            deleted_at: Some("2026-06-13T00:00:00Z".to_string()),
            parent_thread_id: None,
            session_kind: None,
            segments: None,
        },
        trashed_rollout_path,
    }
}

#[test]
fn delete_trash_entries_removes_only_selected_entries() {
    let base_dir = make_temp_dir("codex-session-trash-delete-test");
    let instance_root = base_dir.join("codex-home");
    let first_entry = make_trash_entry(
        &base_dir,
        "session-1",
        instance_root
            .join("sessions")
            .join("2026")
            .join("06")
            .join("02")
            .join("rollout-session-1.jsonl"),
    );
    let second_entry = make_trash_entry(
        &base_dir,
        "session-2",
        instance_root
            .join("sessions")
            .join("2026")
            .join("06")
            .join("02")
            .join("rollout-session-2.jsonl"),
    );

    let (deleted_session_ids, deleted_entry_count, freed_size_bytes) =
        delete_trash_entries(std::slice::from_ref(&first_entry)).expect("delete trash entry");

    assert_eq!(deleted_entry_count, 1);
    assert!(deleted_session_ids.contains("session-1"));
    assert!(!deleted_session_ids.contains("session-2"));
    assert!(freed_size_bytes > 0);
    assert!(!first_entry.entry_dir.exists());
    assert!(second_entry.entry_dir.exists());

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

#[test]
fn restore_allows_existing_same_rollout_and_registers_officially() {
    let base_dir = make_temp_dir("codex-session-restore-idempotent-test");
    let instance_root = base_dir.join("codex-home");
    let session_id = "session-1";
    let target_rollout_path = instance_root
        .join("sessions")
        .join("2026")
        .join("06")
        .join("02")
        .join(format!("rollout-{}.jsonl", session_id));
    write_rollout(&target_rollout_path, session_id, "existing");
    let original_target_content =
        fs::read_to_string(&target_rollout_path).expect("read target rollout");
    fs::write(
        instance_root.join(SESSION_INDEX_FILE),
        format!(
            "{{\"id\":\"{}\",\"thread_name\":\"Old title\",\"updated_at\":\"2024-01-01T00:00:00.000000Z\",\"pinned\":true}}\n",
            session_id
        ),
    )
    .expect("write session index");
    let entry = make_trash_entry(&base_dir, session_id, target_rollout_path.clone());

    restore_trashed_session_entry_with_registration(&entry, |root, id, path, archived, title| {
        assert_eq!(root, instance_root);
        assert_eq!(id, session_id);
        assert_eq!(path, target_rollout_path);
        assert!(!archived);
        assert_eq!(title, "Restored title");
        Ok(())
    })
    .expect("restore idempotently");
    assert_eq!(
        fs::read_to_string(&target_rollout_path).expect("read target rollout after restore"),
        original_target_content
    );
    let index_map = read_session_index_map(&instance_root).expect("read index map");
    // Append the restored entry after official confirmation, preserving unrelated fields.
    let restored = index_map.get(session_id).unwrap();
    assert_eq!(
        restored.get("thread_name").and_then(JsonValue::as_str),
        Some("Restored title")
    );
    assert_eq!(restored["pinned"], true);
    assert!(!entry.entry_dir.exists());

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

#[test]
fn restore_rejects_existing_different_rollout() {
    let base_dir = make_temp_dir("codex-session-restore-conflict-test");
    let instance_root = base_dir.join("codex-home");
    let session_id = "session-1";
    let target_rollout_path = instance_root
        .join("sessions")
        .join("2026")
        .join("06")
        .join("02")
        .join(format!("rollout-{}.jsonl", session_id));
    write_rollout(&target_rollout_path, "other-session", "existing");
    let entry = make_trash_entry(&base_dir, session_id, target_rollout_path.clone());

    let error = restore_trashed_session_entry_with_registration(&entry, |_, _, _, _, _| {
        panic!("must not register conflicting file")
    })
    .expect_err("different existing rollout should be rejected");

    assert!(error.contains("不同会话文件"));
    assert!(target_rollout_path.exists());
    assert!(entry.entry_dir.exists());

    fs::remove_dir_all(&base_dir).expect("cleanup temp dir");
}

#[test]
fn package_core_accepts_external_rollout_source_and_verifies_entry() {
    let base = make_temp_dir("codex-package-source-test");
    let session_id = Uuid::new_v4().to_string();
    let rollout = base.join(format!("rollout-{}.jsonl", session_id));
    let content = format!(
        "{}\n",
        json!({"type":"session_meta","payload":{"id":session_id,"cwd":"/remote"}})
    );
    fs::write(&rollout, content.as_bytes()).unwrap();
    let archive = base.join("export.zip");
    let source = SessionPackageSource {
        session_id: session_id.clone(),
        title: "Remote title".into(),
        cwd: "/remote".into(),
        updated_at: Some(100),
        relative_rollout_path: format!("sessions/2026/09/28/rollout-{}.jsonl", session_id),
        rollout_path: rollout,
        session_index_entry: json!({"id":session_id}),
        source_instance_id: "remote-host".into(),
        source_instance_name: "Remote host".into(),
        source_root: None,
    };
    let summary = export_session_package(
        vec![source],
        1,
        archive.to_string_lossy().to_string(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(summary.exported_session_count, 1);
    let manifest = read_session_export_manifest_from_path(&archive).unwrap();
    assert_eq!(manifest.sessions[0].source_instance.id, "remote-host");
    assert_eq!(
        read_session_export_entry_bytes(&archive, &manifest.sessions[0]).unwrap(),
        content.as_bytes()
    );
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn attached_tree_reuses_spawn_cascade_and_restores_parent_segments_before_children() {
    use modules::codex_official_app_server::ThreadDeleteResult;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let instance = CodexSyncInstance {
        id: "fixture".into(),
        name: "Fixture".into(),
        data_dir: root.clone(),
        last_pid: None,
    };
    let parent = "01900000-0000-7000-8000-000000000001";
    let segment = root.join(format!("sessions/rollout-2026-11-01T00-00-00-{parent}.jsonl.zst"));
    let meta = json!({"type":"session_meta","payload":{"id":parent}});
    let bytes = zstd::stream::encode_all(format!("{meta}\n").as_bytes(), 0).unwrap();
    fs::create_dir_all(segment.parent().unwrap()).unwrap();
    fs::write(&segment, &bytes).unwrap();
    let snapshot = |id: &str, kind: &str, owner: Option<&str>, archived: bool| {
        let directory = if archived { "archived_sessions" } else { "sessions" };
        let path = root.join(format!(
            "{directory}/rollout-2026-11-02T00-00-00-{id}_01900000-0000-7000-8000-000000000002.jsonl"
        ));
        write_rollout(&path, id, "history");
        ThreadSnapshot {
            archived,
            id: id.into(),
            session_kind: kind.into(),
            parent_thread_id: owner.map(String::from),
            title: id.into(),
            cwd: "/work".into(),
            project_name: None,
            updated_at: None,
            rollout_path: path,
            session_index_entry: json!({"id":id}),
            source_root: root.clone(),
        }
    };
    let tree = vec![
        snapshot(parent, "conversation", None, false),
        snapshot("side", "attached", Some(parent), true),
        snapshot("agent", "subagent", Some("side"), false),
        snapshot("nested", "attached", Some("agent"), false),
    ];
    let trees = [tree];
    let trash = root.join("trash");
    let batch = trash.join("batch");
    backup_session_trees(&instance, &batch, &trees).unwrap();
    let mut calls = Vec::new();
    let rejected = delete_session_trees(&trees, |ids| {
        calls.extend_from_slice(ids);
        Err("still referenced".into())
    });
    assert_eq!(calls, ["nested"]);
    assert!(rejected.deleted.is_empty());
    assert!(!rejected.failures.is_empty());

    calls.clear();
    let result = delete_session_trees(&trees, |ids| {
        calls.extend_from_slice(ids);
        for s in &trees[0] {
            if ids.contains(&s.id) || (ids[0] == "side" && s.id == "agent") {
                fs::remove_file(&s.rollout_path).unwrap();
            }
        }
        Ok(ThreadDeleteResult {
            deleted: ids.to_vec(),
            failures: vec![],
        })
    });
    assert_eq!(calls, ["nested", "side", parent]);
    assert_eq!(result.deleted, [parent]);
    fs::remove_file(&segment).unwrap();
    let roots = [TrashRoot {
        path: trash,
        optional: false,
    }];
    assert!(load_trash_entries_from_roots(&roots).unwrap().is_empty());
    for s in &trees[0] {
        finish_delete_backup(&batch.join(format!("fixture--{}", s.id)), true).unwrap();
    }
    let mut entries = load_trash_entries_from_roots(&roots).unwrap();
    entries.sort_by_key(|e| e.manifest.session_id == parent);
    assert!(reject_selected_trashed_children(&entries, &HashSet::from(["side".into()])).is_err());
    let family = select_trash_family_entries(&entries, &HashSet::from([parent.into()]));
    assert_eq!(
        family
            .iter()
            .map(|e| e.manifest.session_id.as_str())
            .collect::<Vec<_>>(),
        [parent, "side", "agent", "nested"]
    );
    write_rollout(&segment.with_extension(""), parent, "newer");
    assert!(restore_trashed_session_entry_with_registration(&family[0], |_, _, _, _, _| panic!()).is_err());
    fs::remove_file(segment.with_extension("")).unwrap();
    for entry in &family {
        restore_trashed_session_entry_with_registration(entry, |_, id, _, archived, _| {
            assert_eq!(fs::read(&segment).unwrap(), bytes);
            assert_eq!(archived, id == "side");
            Ok(())
        })
        .unwrap();
        assert!(
            entry.entry_dir.exists(),
            "retain parent until the tree is complete"
        );
    }
}
