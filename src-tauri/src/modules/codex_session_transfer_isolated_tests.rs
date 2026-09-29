// Real ZIP/file/index round trips. Only the external official app-server RPC
// is replaced, so no installed client or real instance is started.
fn isolated_export_fixture(
    base: &Path,
    session_id: &str,
) -> (SessionPackageSource, SessionExportManifest) {
    let root = base.join("source");
    let rollout = root.join(format!("sessions/2026/10/11/rollout-{session_id}.jsonl"));
    write_rollout(&rollout, session_id, "中文🙂 round trip");
    let index = json!({"id": session_id, "thread_name": "QA export", "pinned": true, "cwd": "/tmp/project"});
    fs::write(root.join(SESSION_INDEX_FILE), format!("{index}\n")).unwrap();
    let source = SessionPackageSource {
        session_id: session_id.into(),
        title: "QA export".into(),
        cwd: "/tmp/project".into(),
        updated_at: Some(1_780_362_123),
        relative_rollout_path: path_to_package_path(rollout.strip_prefix(&root).unwrap()).unwrap(),
        rollout_path: rollout.clone(),
        session_index_entry: index.clone(),
        source_instance_id: "qa-source".into(),
        source_instance_name: "QA source".into(),
        source_root: Some(root.clone()),
    };
    let (size_bytes, sha256) = sha256_file(&rollout).unwrap();
    let manifest = SessionExportManifest {
        kind: SESSION_EXPORT_KIND.into(),
        package_version: SESSION_EXPORT_VERSION,
        exported_at: "2026-10-11T00:00:00Z".into(),
        sessions: vec![SessionExportManifestItem {
            session_id: session_id.into(),
            title: "QA export".into(),
            cwd: "/tmp/project".into(),
            updated_at: source.updated_at,
            relative_rollout_path: "sessions/2026/10/11/rollout-imported.jsonl".into(),
            file_entry: format!("files/{session_id}.jsonl"),
            size_bytes,
            sha256,
            session_index_entry: index,
            source_instance: SessionExportInstance {
                id: source.source_instance_id.clone(),
                name: source.source_instance_name.clone(),
            },
        }],
    };
    (source, manifest)
}

#[test]
fn compressed_trash_backup_roundtrip_preserves_original_and_recovery() {
    let base = make_temp_dir("codex-compressed-trash-roundtrip");
    for directory in ["sessions", "archived_sessions"] {
        let root = base.join(directory);
        let logical = root.join(directory).join("rollout-compressed.jsonl");
        write_rollout(&logical, "compressed", "recoverable");
        let content = fs::read(&logical).unwrap();
        let compressed = logical.with_extension("jsonl.zst");
        let encoded = zstd::stream::encode_all(content.as_slice(), 0).unwrap();
        fs::write(&compressed, &encoded).unwrap();
        fs::remove_file(&logical).unwrap();
        let instance = CodexSyncInstance {
            id: "fixture".into(), name: "Fixture".into(), data_dir: root.clone(), last_pid: None,
        };
        let snapshot = ThreadSnapshot {
            archived: directory == "archived_sessions", id: "compressed".into(),
            session_kind: default_session_kind(), parent_thread_id: None,
            title: "Compressed".into(), cwd: "/project".into(), project_name: None,
            updated_at: None, rollout_path: logical.clone(),
            session_index_entry: json!({"id":"compressed"}), source_root: root.clone(),
        };
        let trash = root.join("trash");
        let batch = trash.join("batch");
        let entry_dir = batch.join("fixture--compressed");
        copy_snapshot_rollout_to_trash(&instance, &batch, &snapshot, None).unwrap();
        // A rejected official deletion must leave the original and remove only its temporary backup.
        finish_delete_backup(&entry_dir, false).unwrap();
        assert_eq!(fs::read(&compressed).unwrap(), encoded);
        assert!(!logical.exists());
        assert!(!entry_dir.exists());
        copy_snapshot_rollout_to_trash(&instance, &batch, &snapshot, None).unwrap();
        assert!(load_trash_entries_from_roots(&[TrashRoot { path: trash.clone(), optional: false }]).unwrap().is_empty());
        fs::remove_file(&compressed).unwrap(); // Official thread/delete filesystem effect.
        finish_delete_backup(&entry_dir, true).unwrap();
        let entries = load_trash_entries_from_roots(&[TrashRoot { path: trash, optional: false }]).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(fs::read(&entries[0].trashed_rollout_path).unwrap(), encoded);
        restore_trashed_session_entry_with_registration(&entries[0], |_, id, path, archived, _| {
            assert_eq!(id, "compressed");
            assert_eq!(archived, directory == "archived_sessions");
            assert_eq!(rollout_session_id(path).unwrap().as_deref(), Some("compressed"));
            let mut restored = Vec::new();
            rollout::open_reader(path).unwrap().read_to_end(&mut restored).unwrap();
            assert_eq!(restored, content);
            Ok(())
        }).unwrap();
        assert_eq!(fs::read(&compressed).unwrap(), encoded);
        assert!(!entry_dir.exists());
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn rollout_deletion_requires_both_representations_to_be_absent() {
    let base = make_temp_dir("codex-compressed-delete-confirmation");
    let plain = base.join("rollout-fixture.jsonl");
    let compressed = plain.with_extension("jsonl.zst");
    fs::write(&plain, "plain").unwrap();
    fs::write(&compressed, "compressed").unwrap();
    assert!(!rollout_is_missing(&plain));
    fs::remove_file(&plain).unwrap();
    assert!(!rollout_is_missing(&plain));
    fs::remove_file(&compressed).unwrap();
    assert!(rollout_is_missing(&plain));
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn compressed_trash_restore_checks_existing_plain_sibling() {
    for existing_id in ["fixture", "other-session"] {
        let base = make_temp_dir("codex-compressed-restore-conflict");
        let compressed = base.join("codex-home/sessions/2026/06/02/rollout-fixture.jsonl.zst");
        let mut entry = make_trash_entry(&base, "fixture", compressed.clone());
        let encoded = zstd::stream::encode_all(fs::read(&entry.trashed_rollout_path).unwrap().as_slice(), 0).unwrap();
        fs::remove_file(&entry.trashed_rollout_path).unwrap();
        entry.trashed_rollout_path = entry.trashed_rollout_path.with_extension("jsonl.zst");
        fs::write(&entry.trashed_rollout_path, encoded).unwrap();
        let plain = compressed.with_extension("");
        write_rollout(&plain, existing_id, "newer live content");
        let original = fs::read(&plain).unwrap();
        let result = restore_trashed_session_entry_with_registration(&entry, |_, _, path, _, _| {
            assert_eq!(existing_id, "fixture", "must not register a conflicting sibling");
            assert_eq!(path, plain);
            Ok(())
        });
        assert_eq!(result.is_ok(), existing_id == "fixture");
        assert_eq!(fs::read(&plain).unwrap(), original);
        assert!(!compressed.exists());
        assert_eq!(entry.entry_dir.exists(), existing_id != "fixture");
        fs::remove_dir_all(base).unwrap();
    }
}

#[test]
fn isolated_export_import_trash_restore_roundtrip_keeps_bytes_index_and_package() {
    let base = make_temp_dir("codex-session-transfer-roundtrip");
    let (source, manifest) = isolated_export_fixture(&base, "qa-roundtrip");
    let original_bytes = fs::read(&source.rollout_path).unwrap();
    let package = base.join("sessions.zip");
    write_session_export_package(&package, &manifest, &[source], None, None).unwrap();
    let original_package_hash = sha256_file(&package).unwrap();
    let disk_manifest = read_session_export_manifest_from_path(&package).unwrap();
    assert_eq!(disk_manifest.sessions[0].session_id, "qa-roundtrip");
    validate_manifest_item(&disk_manifest.sessions[0]).unwrap();
    let target_root = base.join("target");
    let target_path = resolve_import_target_rollout_path(&target_root, &disk_manifest.sessions[0]);
    let mut archive = ZipArchive::new(File::open(&package).unwrap()).unwrap();
    write_imported_rollout_from_archive(
        &mut archive,
        &disk_manifest.sessions[0],
        &target_path,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(&target_path).unwrap(), original_bytes);
    let index = build_imported_session_index_entry(&disk_manifest.sessions[0], &target_path);
    upsert_session_index_with_entry(&target_root, "qa-roundtrip", &index).unwrap();
    let target = CodexSyncInstance {
        id: "qa-target".into(),
        name: "QA target".into(),
        data_dir: target_root.clone(),
        last_pid: None,
    };
    let imported = ThreadSnapshot {
        archived: false,
        id: "qa-roundtrip".into(),
        session_kind: default_session_kind(),
        parent_thread_id: None,
        title: "QA export".into(),
        cwd: "/tmp/project".into(),
        project_name: None,
        updated_at: Some(1_780_362_123),
        rollout_path: target_path.clone(),
        session_index_entry: index,
        source_root: target_root.clone(),
    };
    let trash_root = base.join("trash");
    let batch = trash_root.join("20261011-000000");
    copy_snapshot_rollout_to_trash(&target, &batch, &imported, None).unwrap();
    // Simulate the official thread/delete RPC's filesystem effects. Cockpit
    // only finalizes the recoverable backup after deletion is confirmed.
    fs::remove_file(&target_path).unwrap();
    fs::write(target_root.join(SESSION_INDEX_FILE), "").unwrap();
    finish_delete_backup(&batch.join("qa-target--qa-roundtrip"), true).unwrap();
    assert!(!target_path.exists());
    assert!(!read_session_index_map(&target_root)
        .unwrap()
        .contains_key("qa-roundtrip"));
    let entries = load_trash_entries_from_roots(&[TrashRoot {
        path: trash_root,
        optional: false,
    }])
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        fs::read(&entries[0].trashed_rollout_path).unwrap(),
        original_bytes
    );
    restore_trashed_session_entry_with_registration(
        &entries[0],
        |root, id, path, archived, title| {
            assert_eq!(root, target_root);
            assert_eq!(id, "qa-roundtrip");
            assert_eq!(path, target_path);
            assert!(!archived);
            assert_eq!(title, "QA export");
            assert_eq!(fs::read(path).unwrap(), original_bytes);
            // The official registration RPC owns index updates on restore.
            upsert_session_index_with_entry(
                root,
                id,
                &entries[0].manifest.session_index_entry,
            )
        },
    )
    .unwrap();
    assert_eq!(fs::read(&target_path).unwrap(), original_bytes);
    assert_eq!(
        read_session_index_map(&target_root).unwrap()["qa-roundtrip"]["pinned"],
        true
    );
    assert!(!entries[0].entry_dir.exists());
    assert_eq!(sha256_file(&package).unwrap(), original_package_hash);
    drop(archive);
    fs::remove_dir_all(base).unwrap();
}

fn offline_session_profile() -> (PathBuf, PathBuf) {
    assert_eq!(
        std::env::var("COCKPIT_CODEX_OFFLINE_INTEGRATION").as_deref(),
        Ok("1")
    );
    let root = PathBuf::from(std::env::var_os("COCKPIT_CODEX_OFFLINE_ROOT").unwrap());
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let target = modules::codex_instance::get_default_codex_home().unwrap();
    assert!(root.is_absolute() && home.starts_with(&root) && target.starts_with(&root));
    assert!(modules::account::get_data_dir().unwrap().starts_with(&root));
    let denied = std::net::TcpStream::connect_timeout(
        &"127.0.0.1:9".parse().unwrap(),
        std::time::Duration::from_millis(100),
    )
    .unwrap_err();
    assert!(matches!(denied.raw_os_error(), Some(1 | 13)), "{denied}");

    (root, target)
}

#[test]
#[ignore = "requires disposable HOME, official app-server and OS-denied networking"]
fn offline_attached_trash_roundtrip_preserves_mixed_archive_state() {
    let (_, home) = offline_session_profile();
    let parent = Uuid::new_v4().to_string();
    let side = Uuid::new_v4().to_string();
    let stamp = "2026-10-11T03:00:00Z";
    for (id, dir) in [(&parent, "archived_sessions"), (&side, "sessions/2026/10/11")] {
        let folder = home.join(dir);
        fs::create_dir_all(&folder).unwrap();
        let mut meta = json!({"id":id, "timestamp":stamp, "cwd":home, "originator":"codex_cli_rs",
            "cli_version":"0.180.0", "source":"vscode", "model_provider":"openai"});
        if id == &side {
            meta["attached_thread"] = json!(true);
            meta["forked_from_id"] = json!(parent);
        }
        let line = json!({"type":"session_meta","timestamp":stamp,"payload":meta});
        let path = folder.join(format!("rollout-2026-10-11T03-00-00-{id}.jsonl"));
        if id == &side {
            fs::write(
                path.with_extension("jsonl.zst"),
                zstd::stream::encode_all(format!("{line}\n").as_bytes(), 0).unwrap(),
            )
            .unwrap();
        } else {
            let event = json!({"type":"event_msg","timestamp":stamp,"payload":{"type":"user_message",
                "message":"Synthetic parent","images":[],"local_images":[],"text_elements":[]}});
            fs::write(path, format!("{line}\n{event}\n")).unwrap();
        }
    }
    modules::codex_official_app_server::rebuild_thread_metadata(&home).unwrap();
    let check = || {
        let rows = modules::codex_session_index::read_sessions(&home).unwrap();
        assert!(rows.iter().any(|r| r.id == parent && r.archived));
        assert!(rows
            .iter()
            .any(|r| r.id == side && !r.archived && r.attached_thread_parent_id.as_ref() == Some(&parent)));
    };
    check();
    assert!(move_sessions_to_trash_across_instances(vec![side.clone()]).is_err());
    let moved = move_sessions_to_trash_across_instances(vec![parent.clone()]).unwrap();
    assert!(moved.failures.is_empty(), "{:?}", moved.failures);
    assert_eq!(moved.trashed_session_count, 2);
    let restored = restore_sessions_from_trash_across_instances(vec![parent.clone()]).unwrap();
    assert_eq!(restored.restored_session_count, 2);
    check();
    assert!(load_trash_entries()
        .unwrap()
        .iter()
        .all(|e| e.manifest.session_id != parent && e.manifest.session_id != side));
}

#[test]
#[ignore = "requires disposable HOME, official app-server and OS-denied networking"]
fn offline_zip_import_is_visible_to_official_client_in_clean_profile() {
    let (root, target) = offline_session_profile();
    let source = root.join("previous-install");
    let project = source.join("original-project");
    fs::create_dir_all(&project).unwrap();
    let session_id = uuid::Uuid::new_v4().to_string();
    let relative = format!("sessions/2026/10/11/rollout-2026-10-11T03-00-00-{session_id}.jsonl");
    let rollout = source.join(&relative);
    fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    let original = [
        json!({"timestamp":"2026-10-11T03:00:00Z","type":"session_meta","payload":{
            "id":session_id,"timestamp":"2026-10-11T03:00:00Z","cwd":project,
            "originator":"codex_cli_rs","cli_version":"0.162.0-alpha.17.2","source":"cli","model_provider":"openai"
        }}),
        json!({"timestamp":"2026-10-11T03:00:01Z","type":"event_msg","payload":{
            "type":"user_message","message":"Synthetic restored session","images":[],"local_images":[],"text_elements":[]
        }}),
    ].map(|row| format!("{row}\n")).concat();
    fs::write(&rollout, &original).unwrap();
    fs::write(source.join(SESSION_INDEX_FILE), format!("{}\n", json!({
        "id":session_id,"thread_name":"Synthetic restored session","updated_at":"2026-10-11T03:00:01Z"
    }))).unwrap();
    // An installed source lists sessions from the official database. Only the
    // destination should start without an index in this clean-install test.
    modules::codex_official_app_server::rebuild_thread_metadata(&source).unwrap();
    assert_eq!(fs::read_to_string(&rollout).unwrap(), original);

    let mut store = modules::codex_instance::load_instance_store().unwrap();
    store.instances.push(crate::models::InstanceProfile {
        id: "previous-install".into(),
        name: "Previous install".into(),
        user_data_dir: source.to_string_lossy().into_owned(),
        working_dir: None,
        extra_args: String::new(),
        bind_account_id: None,
        model_routing: None,
        launch_mode: crate::models::InstanceLaunchMode::App,
        app_speed: crate::models::codex::CodexAppSpeed::Standard,
        created_at: 1,
        last_launched_at: None,
        last_pid: None,
    });
    modules::codex_instance::save_instance_store(&store).unwrap();
    let package = root
        .join("previous-sessions.zip")
        .to_string_lossy()
        .into_owned();
    let selected = vec![session_id.clone()];
    let export = export_sessions(selected.clone(), package.clone(), None, None).unwrap();
    assert_eq!(export.exported_session_count, 1);

    let mut store = modules::codex_instance::load_instance_store().unwrap();
    store.instances.clear();
    modules::codex_instance::save_instance_store(&store).unwrap();
    fs::remove_dir_all(source).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("config.toml"), "cli_auth_credentials_store = 'file'\n[analytics]\nenabled = false\n[feedback]\nenabled = false\n").unwrap();
    assert!(modules::codex_session_index::index_path(&target).unwrap().is_none());
    let imported = import_sessions(package, None, selected, HashMap::new(), None, None).unwrap();
    assert_eq!(imported.target_instance_id, DEFAULT_INSTANCE_ID);
    assert_eq!(imported.imported_session_count, 1, "{}", imported.message);
    assert!(
        !imported.message.contains("索引或项目归属更新未完成"),
        "{}",
        imported.message
    );
    modules::codex_session_visibility::repair_session_visibility_for_instance(
        DEFAULT_INSTANCE_ID,
        "Clean install",
        &target,
        true,
        modules::config::CodexAutomaticSessionRepair::Quick,
    )
    .unwrap();
    assert_eq!(fs::read_to_string(target.join(relative)).unwrap(), original);
    assert!(!target.join("auth.json").exists());
    let index = modules::codex_session_index::index_path(&target)
        .unwrap().expect("official import must create a state database");
    let db = rusqlite::Connection::open_with_flags(index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE id=?1",
            [&session_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    println!("IMPORTED_FIXTURE_THREAD_ID={session_id}");
}

#[test]
fn isolated_package_read_rejects_paginated_history_before_remote_staging() {
    let base = make_temp_dir("codex-session-import-paginated");
    let (source, mut manifest) = isolated_export_fixture(&base, "qa-paginated");
    let content = fs::read_to_string(&source.rollout_path).unwrap();
    let mut records = content
        .lines()
        .map(|line| serde_json::from_str::<JsonValue>(line).unwrap())
        .collect::<Vec<_>>();
    records[0]["payload"]["history_base"] = json!({"session_id": "ancestor", "byte_offset": 128});
    let content = records
        .iter()
        .map(|record| format!("{record}\n"))
        .collect::<String>();
    fs::write(&source.rollout_path, content).unwrap();
    let (size_bytes, sha256) = sha256_file(&source.rollout_path).unwrap();
    manifest.sessions[0].size_bytes = size_bytes;
    manifest.sessions[0].sha256 = sha256;
    let package = base.join("sessions.zip");
    write_session_export_package(&package, &manifest, &[source], None, None).unwrap();
    let error = read_session_export_entry_bytes(&package, &manifest.sessions[0]).unwrap_err();
    assert!(error.contains("分页会话"));
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn isolated_import_rejects_manifest_id_mismatch_without_publishing_file() {
    let base = make_temp_dir("codex-session-import-id-mismatch");
    let (source, mut manifest) = isolated_export_fixture(&base, "actual-id");
    manifest.sessions[0].session_id = "wrong-manifest-id".into();
    let package = base.join("sessions.zip");
    write_session_export_package(&package, &manifest, &[source], None, None).unwrap();
    let target = base.join("target/rollout.jsonl");
    let mut archive = ZipArchive::new(File::open(&package).unwrap()).unwrap();
    assert!(
        write_imported_rollout_from_archive(&mut archive, &manifest.sessions[0], &target, None)
            .is_err(),
        "matching hash must not allow manifest/rollout identity mismatch"
    );
    assert!(!target.exists());
    assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 0);
    drop(archive);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn isolated_import_disk_parent_failure_preserves_existing_file_and_package() {
    let base = make_temp_dir("codex-session-import-parent-failure");
    let (source, manifest) = isolated_export_fixture(&base, "qa-disk-failure");
    let package = base.join("sessions.zip");
    write_session_export_package(&package, &manifest, &[source], None, None).unwrap();
    let hash = sha256_file(&package).unwrap();
    let blocker = base.join("target-file");
    fs::write(&blocker, b"keep existing data").unwrap();
    let mut archive = ZipArchive::new(File::open(&package).unwrap()).unwrap();
    assert!(write_imported_rollout_from_archive(
        &mut archive,
        &manifest.sessions[0],
        &blocker.join("rollout.jsonl"),
        None
    )
    .is_err());
    assert_eq!(fs::read(&blocker).unwrap(), b"keep existing data");
    assert_eq!(sha256_file(&package).unwrap(), hash);
    drop(archive);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn isolated_import_index_failure_preserves_published_history_and_concurrent_index_entries() {
    let base = make_temp_dir("codex-session-import-checkpoint");
    let first = base.join("sessions/first.jsonl");
    let second = base.join("sessions/second.jsonl");
    write_rollout(&first, "first", "first successful import");
    let index_path = base.join(SESSION_INDEX_FILE);
    fs::write(&index_path, "{\"id\":\"existing\",\"pinned\":true}\n").unwrap();
    commit_imported_session_index_with(|| {
        upsert_session_index_with_entry(&base, "first", &json!({"id":"first", "thread_name":"First import"}))
    }).unwrap();
    write_rollout(&second, "second", "second published import");
    let held_index = base.join("held-index");
    let mut after_failure = String::new();
    let error = commit_imported_session_index_with(|| {
        // A real filesystem publication failure overlaps another writer's update.
        fs::rename(&index_path, &held_index).unwrap();
        fs::create_dir(&index_path).unwrap();
        let result = upsert_session_index_with_entry(&base, "second", &json!({"id":"second"}));
        assert!(result.is_err());
        fs::remove_dir(&index_path).unwrap();
        fs::rename(&held_index, &index_path).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&index_path).unwrap();
        file.write_all(b"{\"id\":\"concurrent\",\"thread_name\":\"Newer client record\"}\n").unwrap();
        after_failure = fs::read_to_string(&index_path).unwrap();
        result
    }).unwrap_err();
    assert!(error.contains("session_index"));
    assert_eq!(fs::read_to_string(&index_path).unwrap(), after_failure);
    let index = read_session_index_map(&base).unwrap();
    assert!(index.contains_key("existing"));
    assert!(index.contains_key("first"));
    assert!(index.contains_key("concurrent"));
    assert!(!index.contains_key("second"));
    assert!(first.exists());
    assert!(second.exists(), "published history must remain recoverable after index failure");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn isolated_import_retry_repairs_only_identical_unindexed_history() {
    let base = make_temp_dir("codex-session-import-index-retry");
    let (snapshot, manifest) = isolated_export_fixture(&base, "retry-index");
    let package = base.join("package.zip");
    write_session_export_package(&package, &manifest, &[snapshot.clone()], None, None).unwrap();
    let mut archive = ZipArchive::new(File::open(&package).unwrap()).unwrap();
    let item = &manifest.sessions[0];
    let root = base.join("target");
    fs::create_dir_all(&root).unwrap();
    let rollout = root.join("rollout-retry-index.jsonl");
    fs::copy(&snapshot.rollout_path, &rollout).unwrap();
    let before = fs::read(&rollout).unwrap();
    assert!(repair_imported_session_index(&root, &mut archive, item, &rollout, None).unwrap());
    assert_eq!(fs::read(&rollout).unwrap(), before);
    assert_eq!(read_session_index_map(&root).unwrap()["retry-index"]["thread_name"], "QA export");
    assert!(!repair_imported_session_index(&root, &mut archive, item, &rollout, None).unwrap());
    fs::remove_file(root.join(SESSION_INDEX_FILE)).unwrap();
    fs::OpenOptions::new().append(true).open(&rollout).unwrap().write_all(b"new client history\n").unwrap();
    assert!(!repair_imported_session_index(&root, &mut archive, item, &rollout, None).unwrap());
    assert!(!root.join(SESSION_INDEX_FILE).exists());
    let mapped = root.join("mapped.jsonl");
    modules::codex_session_import_paths::rewrite_rollout_workspace_paths(&snapshot.rollout_path, &mapped, &item.cwd, "/mapped/project").unwrap();
    assert!(repair_imported_session_index(&root, &mut archive, item, &mapped, Some("/mapped/project")).unwrap());
    assert_eq!(read_session_index_map(&root).unwrap()["retry-index"]["cwd"], "/mapped/project");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn paginated_session_transfer_keeps_only_the_selected_branch_history() {
    check_paginated_session_transfer(false);
}

#[test]
fn copied_subagent_session_transfer_preserves_inherited_messages_once() {
    check_paginated_session_transfer(true);
}

fn check_paginated_session_transfer(copied: bool) {
    let base = tempfile::tempdir().unwrap();
    let session_id = "3a2cfad6-6e2c-4637-9570-8022128b3c03";
    let source_id = "3a2cfad6-6e2c-4637-9570-8022128b3c01";
    let physical_id = "3a2cfad6-6e2c-4637-9570-8022128b3c02";
    let child_physical = "3a2cfad6-6e2c-4637-9570-8022128b3c04";
    let (mut snapshot, mut manifest) = isolated_export_fixture(base.path(), session_id);
    let source_root = snapshot.source_root.clone().unwrap();
    let source_path = source_root.join(format!(
        "archived_sessions/rollout-2026-10-11T00-00-00-{source_id}_{physical_id}.jsonl.zst"
    ));
    fs::create_dir_all(source_path.parent().unwrap()).unwrap();
    let line = |ordinal: u64, kind: &str, payload: JsonValue| {
        format!(
            "{}\n",
            json!({
                "timestamp": "2026-10-11T00:00:00Z", "ordinal": ordinal, "type": kind, "payload": payload,
            })
        )
    };
    let message = |ordinal, text: &str| {
        line(
            ordinal,
            "event_msg",
            json!({
                "type": "item_completed", "item": {"type":"UserMessage", "id": "message",
                    "content": [{"type": "text", "text": text}]},
            }),
        )
    };
    let prefix = line(
        0,
        "session_meta",
        json!({"id": source_id, "history_mode": "paginated"}),
    ) + &message(1, "ancestor included 中文🙂");
    let source = prefix.clone() + &message(2, "unselected ancestor tail");
    let compressed = zstd::stream::encode_all(source.as_bytes(), 0).unwrap();
    fs::write(&source_path, &compressed).unwrap();

    fs::remove_file(&snapshot.rollout_path).unwrap();
    let extension = if copied { "jsonl.zst" } else { "jsonl" };
    snapshot.rollout_path.set_file_name(format!(
        "rollout-2026-10-11T00-01-00-{session_id}_{child_physical}.{extension}"
    ));
    let cutoff = json!({"thread_id": physical_id, "end_byte_offset": prefix.len(), "end_ordinal_exclusive": 2});
    let child = if copied {
        line(0, "session_meta", json!({
            "id": session_id, "cwd": "/tmp/project", "history_mode": "paginated",
            "forked_from_id": source_id, "subagent_history_start_ordinal": 3,
        })) + &line(1, "session_meta", json!({
            "id": source_id, "history_mode": "paginated", "history_base": cutoff,
        })) + &message(2, "ancestor included 中文🙂")
    } else {
        line(
            2,
            "session_meta",
            json!({
                "id": session_id, "cwd": "/tmp/project", "history_mode": "paginated",
                "history_base": cutoff,
            }),
        )
    } + &message(3, "selected branch");
    let child_bytes = if copied {
        zstd::stream::encode_all(child.as_bytes(), 0).unwrap()
    } else {
        child.into_bytes()
    };
    fs::write(&snapshot.rollout_path, &child_bytes).unwrap();
    let original_child = snapshot.rollout_path.clone();

    snapshot.relative_rollout_path = path_to_package_path(snapshot.rollout_path.strip_prefix(&source_root).unwrap()).unwrap();
    let (_staging, prepared) = prepare_export_session_sources(vec![snapshot]).unwrap();
    let item = &mut manifest.sessions[0];
    let staged = &prepared[0];
    (item.size_bytes, item.sha256) = sha256_file(&staged.rollout_path).unwrap();
    item.relative_rollout_path = staged.relative_rollout_path.clone();
    assert!(item
        .relative_rollout_path
        .ends_with(&format!("-{session_id}.jsonl")));
    let package = base.path().join("portable.zip");
    write_session_export_package(&package, &manifest, &prepared, None, None).unwrap();

    let target = base.path().join("different-computer");
    let item = &manifest.sessions[0];
    let destination = resolve_import_target_rollout_path(&target, item);
    let mut archive = ZipArchive::new(File::open(package).unwrap()).unwrap();
    write_imported_rollout_from_archive(&mut archive, item, &destination, Some("/tmp/new-project"))
        .unwrap();
    let imported = fs::read_to_string(destination).unwrap();
    let records = imported
        .lines()
        .map(|line| serde_json::from_str::<JsonValue>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records[0]["payload"]["cwd"], "/tmp/new-project");
    assert_eq!(records[0]["payload"]["history_mode"], "legacy");
    assert!(records[0]["payload"].get("history_base").is_none());
    assert!(records.iter().all(|record| {
        record["type"] != "session_meta" || record["payload"]["history_base"].is_null()
    }));
    if copied {
        assert_eq!(records[1]["payload"]["id"], source_id);
        assert_eq!(records[1]["payload"]["history_mode"], "legacy");
    }
    let messages = records
        .iter()
        .filter(|record| record["payload"]["type"] == "user_message")
        .map(|record| record["payload"]["message"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(messages, ["ancestor included 中文🙂", "selected branch"]);
    assert!(!imported.contains("unselected ancestor tail"));
    assert_eq!(fs::read(source_path).unwrap(), compressed);
    assert_eq!(fs::read(original_child).unwrap(), child_bytes);
}

#[test]
fn isolated_import_retry_matches_compressed_sibling_and_rejects_appended_history() {
    let base = make_temp_dir("codex-session-import-compressed-retry");
    let (source, manifest) = isolated_export_fixture(&base, "compressed-retry");
    let package = base.join("package.zip");
    write_session_export_package(&package, &manifest, &[source.clone()], None, None).unwrap();
    let mut archive = ZipArchive::new(File::open(&package).unwrap()).unwrap();
    let item = &manifest.sessions[0];
    let root = base.join("target");
    fs::create_dir_all(&root).unwrap();
    let logical = root.join("rollout-compressed-retry.jsonl");
    let compressed = logical.with_extension("jsonl.zst");
    let original = fs::read(&source.rollout_path).unwrap();
    let encoded = zstd::stream::encode_all(original.as_slice(), 0).unwrap();
    fs::write(&compressed, &encoded).unwrap();

    assert!(repair_imported_session_index(&root, &mut archive, item, &logical, None).unwrap());
    assert_eq!(read_session_index_map(&root).unwrap()["compressed-retry"]["thread_name"], "QA export");
    assert!(!logical.exists());
    assert_eq!(fs::read(&compressed).unwrap(), encoded);

    fs::remove_file(root.join(SESSION_INDEX_FILE)).unwrap();
    let appended = zstd::stream::encode_all(&b"new concurrent client history\n"[..], 0).unwrap();
    fs::OpenOptions::new().append(true).open(&compressed).unwrap()
        .write_all(&appended).unwrap();
    let mut changed_encoded = encoded;
    changed_encoded.extend_from_slice(&appended);
    assert!(!repair_imported_session_index(&root, &mut archive, item, &logical, None).unwrap());
    assert!(!root.join(SESSION_INDEX_FILE).exists());
    assert!(!logical.exists());
    assert_eq!(fs::read(&compressed).unwrap(), changed_encoded);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn isolated_import_target_discovery_recovers_collision_without_an_official_db_record() {
    let base = make_temp_dir("codex-session-import-discovery-retry");
    let (source, manifest) = isolated_export_fixture(&base, "discovery-retry");
    let package = base.join("package.zip");
    write_session_export_package(&package, &manifest, &[source.clone()], None, None).unwrap();
    let mut archive = ZipArchive::new(File::open(&package).unwrap()).unwrap();
    let item = &manifest.sessions[0];
    let target = CodexSyncInstance {
        id: "target".into(), name: "Target".into(), data_dir: base.join("target"), last_pid: None,
    };
    let destination = resolve_import_target_rollout_path(&target.data_dir, item);
    write_rollout(&destination, "unrelated", "keep this collision");
    let unrelated = fs::read(&destination).unwrap();
    let collision = uniquify_rollout_path(&destination);
    let compressed = collision.with_extension("jsonl.zst");
    let encoded = zstd::stream::encode_all(fs::read(&source.rollout_path).unwrap().as_slice(), 0).unwrap();
    fs::write(&compressed, &encoded).unwrap();
    assert!(load_thread_snapshots(&target).unwrap().is_empty());

    let discovered = load_import_target_snapshots(&target, &manifest, &mut archive, &HashMap::new()).unwrap();
    let recovered = &discovered[&item.session_id];
    assert_eq!(recovered.rollout_path, collision);
    assert!(repair_imported_session_index(&target.data_dir, &mut archive, item, &recovered.rollout_path, None).unwrap());
    assert_eq!(read_session_index_map(&target.data_dir).unwrap()[&item.session_id]["thread_name"], "QA export");
    assert_eq!(fs::read(&destination).unwrap(), unrelated);
    assert_eq!(fs::read(&compressed).unwrap(), encoded);
    assert!(!collision.exists());

    fs::remove_file(target.data_dir.join(SESSION_INDEX_FILE)).unwrap();
    let appended = zstd::stream::encode_all(&b"new concurrent client history\n"[..], 0).unwrap();
    fs::OpenOptions::new().append(true).open(&compressed).unwrap().write_all(&appended).unwrap();
    let mut changed = encoded;
    changed.extend_from_slice(&appended);
    let discovered = load_import_target_snapshots(&target, &manifest, &mut archive, &HashMap::new()).unwrap();
    let conflict = &discovered[&item.session_id];
    assert!(!repair_imported_session_index(&target.data_dir, &mut archive, item, &conflict.rollout_path, None).unwrap());
    assert!(!target.data_dir.join(SESSION_INDEX_FILE).exists());
    assert_eq!(fs::read(&compressed).unwrap(), changed);
    assert_eq!(fs::read(&destination).unwrap(), unrelated);
    assert!(!collision.exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn shared_export_staging_rejects_paths_outside_its_private_root() {
    let base = tempfile::tempdir().unwrap();
    let (mut source, _) = isolated_export_fixture(base.path(), "unsafe-relative");
    let original = fs::read(&source.rollout_path).unwrap();
    source.relative_rollout_path = "../outside.jsonl".into();
    let error = prepare_export_session_source(
        &mut source, base.path().join("staging"), &mut portable_history::Catalog::default(),
    ).unwrap_err();
    assert!(error.contains("invalid rollout path"));
    assert!(!base.path().join("outside.jsonl").exists());
    assert_eq!(fs::read(source.rollout_path).unwrap(), original);
}

#[test]
fn remote_preview_checks_package_contents_and_duplicate_ids_before_upload() {
    use crate::modules::remote_codex_sessions::preview_remote_import;
    let base = tempfile::tempdir().unwrap();
    let id = "00000000-0000-4000-8000-000000000001";
    let (source, manifest) = isolated_export_fixture(base.path(), id);
    let package = base.path().join("sessions.zip");
    let preview = |manifest: &SessionExportManifest, existing: HashSet<String>| {
        write_session_export_package(
            &package,
            manifest,
            std::slice::from_ref(&source),
            None,
            None,
        )
        .unwrap();
        preview_remote_import(
            package.to_string_lossy().into_owned(),
            "ssh".into(),
            "Remote".into(),
            existing,
        )
        .unwrap()
    };
    let ready = preview(&manifest, HashSet::new());
    assert_eq!(ready.importable_session_count, 1);
    assert_eq!(ready.items[0].status, "ready");
    assert_eq!(
        preview(&manifest, HashSet::from([id.to_string()])).items[0].status,
        "conflict"
    );

    let mut broken = manifest.clone();
    broken.sessions[0].sha256 = "0".repeat(64);
    let mut duplicate = manifest.clone();
    duplicate.sessions.push(manifest.sessions[0].clone());
    let mut mismatch = manifest.clone();
    mismatch.sessions[0].session_id = "00000000-0000-4000-8000-000000000002".into();
    let mut missing = manifest.clone();
    missing.sessions.push(mismatch.sessions[0].clone());
    missing.sessions[1].file_entry = "files/missing.jsonl".into();
    for invalid in [broken, duplicate, mismatch] {
        let result = preview(&invalid, HashSet::new());
        assert_eq!(result.importable_session_count, 0, "{:?}", result.items);
        assert!(result
            .items
            .iter()
            .all(|item| item.status == "invalid" && item.reason.is_some()));
    }
    let partial = preview(&missing, HashSet::new());
    assert_eq!(partial.importable_session_count, 1);
    assert_eq!(partial.items[1].status, "invalid");
}
