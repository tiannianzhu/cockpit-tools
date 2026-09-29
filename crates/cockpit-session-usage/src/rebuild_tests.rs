#[test]
fn rebuild_keeps_previous_report_until_every_source_is_readable() {
    let dir = make_temp_dir("usage-rebuild-sources");
    let profile = dir.join("profile");
    let sessions = profile.join("sessions");
    let old_rollout = rollout_path(&sessions, PARENT_ID);
    let records = [
        session_meta(PARENT_ID),
        token_count_total(11, 0, 3, "2026-07-10T03:00:02Z"),
        token_count_total(21, 0, 4, "2026-07-10T03:00:03Z"),
    ];
    write_jsonl(&old_rollout, &records);
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "instance".into(),
        name: "Instance".into(),
        data_dir: profile.clone(),
    }];
    let totals = || {
        let report = store.query(&Default::default(), &instances).unwrap();
        (report.event_count, report.totals.total_tokens)
    };
    store.sync(false, &instances).unwrap();
    assert_eq!(totals(), (2, 25));

    fs::remove_dir_all(&profile).unwrap();
    assert!(store.sync(true, &instances).is_err());
    assert_eq!(totals(), (2, 25));
    fs::create_dir(&profile).unwrap();
    fs::write(&sessions, b"not a directory").unwrap();
    assert!(store.sync(true, &instances).is_err());
    assert_eq!(totals(), (2, 25));
    assert_eq!(store.sync(false, &instances).unwrap().errors.len(), 1);

    fs::remove_file(&sessions).unwrap();
    write_jsonl(&old_rollout, &records[..2]);
    let archive = profile.join("archived_sessions");
    fs::write(&archive, b"not a directory").unwrap();
    assert!(store.sync(true, &instances).is_err());
    assert_eq!(totals(), (2, 25));
    let partial = store.sync(false, &instances).unwrap();
    assert_eq!((partial.imported, partial.errors.len()), (1, 1));
    fs::remove_file(archive).unwrap();

    store.sync(true, &instances).unwrap();
    assert_eq!(totals(), (1, 14));
    assert_eq!(store.sync(false, &instances).unwrap().imported, 0);
    let valid = fs::read_to_string(&old_rollout).unwrap();
    fs::write(&old_rollout, format!("{valid}{{\"timestamp\":")).unwrap();
    store.sync(true, &instances).unwrap();
    assert_eq!(totals(), (1, 14));
    fs::write(&old_rollout, &valid[..valid.len() - 5]).unwrap();
    assert!(store.sync(true, &instances).is_err());
    assert_eq!(totals(), (1, 14));

    fs::write(&old_rollout, &valid).unwrap();
    let missing_metadata = valid.lines().nth(1).unwrap().to_owned() + "\n";
    let orphan = rollout_path(&sessions, CHILD_ID);
    fs::write(orphan, &missing_metadata).unwrap();
    assert_eq!(store.sync(true, &instances).unwrap().deferred_files, 1);
    assert_eq!(totals(), (1, 14));
    fs::write(old_rollout, missing_metadata).unwrap();
    assert!(store.sync(true, &instances).is_err());
    assert_eq!(totals(), (1, 14));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cancelled_rebuild_after_staging_keeps_existing_publication() {
    let dir = make_temp_dir("usage-cancel-staged-rebuild");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let old_usage = [
        session_meta(PARENT_ID),
        token_count_total(100, 0, 10, "2026-07-10T03:00:02Z"),
    ];
    write_jsonl(&file, &old_usage);
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "instance".into(),
        name: "Instance".into(),
        data_dir: dir.clone(),
    }];
    store.sync(false, &instances).unwrap();
    let totals = || {
        let report = store.query(&Default::default(), &instances).unwrap();
        report.totals.total_tokens
    };

    write_jsonl(
        &file,
        &[
            session_meta(PARENT_ID),
            token_count_total(125, 0, 10, "2026-07-10T03:00:02Z"),
        ],
    );
    let mut acquisitions = 0;
    let result = store.sync_with_batch_control(true, &instances, || {
        assert_eq!(totals(), 110);
        acquisitions += 1;
        // Setup and the single parser batch may finish before cancellation.
        (acquisitions <= 2).then_some(())
    });
    assert_eq!(acquisitions, 3);
    assert_eq!(result.unwrap_err(), REBUILD_INCOMPLETE);
    assert_eq!(totals(), 110);
    store.sync(true, &instances).unwrap();
    assert_eq!(totals(), 135);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn incomplete_segmented_group_cannot_replace_its_published_usage() {
    const SEGMENT: &str = "10000000-0000-4000-8000-000000000004";
    let dir = make_temp_dir("usage-rebuild-segments");
    let sessions = dir.join("sessions");
    let base = sessions.join(format!("rollout-2026-07-10T03-00-00-{PARENT_ID}.jsonl"));
    let segment = sessions.join(format!(
        "rollout-2026-07-10T03-10-00-{PARENT_ID}_{SEGMENT}.jsonl"
    ));
    write_jsonl(
        &base,
        &[
            session_meta(PARENT_ID),
            token_count_total(100, 0, 10, "2026-07-10T03:00:02Z"),
        ],
    );
    write_jsonl(
        &segment,
        &[
            session_meta_at(PARENT_ID, None, "2026-07-10T03:10:00Z"),
            token_count_total(150, 0, 15, "2026-07-10T03:10:02Z"),
        ],
    );
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "instance".into(),
        name: "Instance".into(),
        data_dir: dir.clone(),
    }];
    store.sync(false, &instances).unwrap();
    let totals = || {
        let report = store.query(&Default::default(), &instances).unwrap();
        report.totals.total_tokens
    };
    assert_eq!(totals(), 165);

    let valid = fs::read_to_string(&segment).unwrap();
    fs::write(&segment, &valid[..valid.len() - 5]).unwrap();
    assert_eq!(store.sync(true, &instances).unwrap_err(), REBUILD_INCOMPLETE);
    assert_eq!(totals(), 165);

    fs::write(&segment, valid).unwrap();
    compress_fixture(&segment);
    assert!(store.sync(true, &instances).unwrap().rebuilt);
    assert_eq!(totals(), 165);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn refresh_imports_appends_with_unchanged_mtime_once() {
    use std::io::Write;

    let first = token_count_total(11, 0, 3, "2026-01-01T00:00:00Z");
    let next = token_count_total(17, 0, 4, "2026-01-01T00:01:00Z");
    for count in [1, 2] {
        let dir = make_temp_dir("usage-unchanged-mtime");
        let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
        let sessions = dir.join("sessions");
        let instances = [UsageInstance {
            id: "instance".into(),
            name: "Instance".into(),
            data_dir: dir.clone(),
        }];
        let totals = || {
            let report = store.query(&Default::default(), &instances).unwrap();
            (report.event_count, report.totals.total_tokens)
        };
        let mut files = Vec::new();
        for i in 0..count {
            let id = format!("0195a10e-1b23-7c45-8d67-{i:012}");
            let file = sessions.join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
            write_jsonl(&file, &[session_meta(&id), first.clone()]);
            files.push(file);
        }
        store.sync(true, &instances).unwrap();
        assert_eq!(totals(), (count, 14 * count));

        for file in files {
            let modified = fs::metadata(&file).unwrap().modified().unwrap();
            let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(writer, "{next}").unwrap();
            writer.set_modified(modified).unwrap();
            drop(writer);
            assert_eq!(fs::metadata(file).unwrap().modified().unwrap(), modified);
        }
        let refresh = store.sync(false, &instances).unwrap();
        assert!(refresh.errors.is_empty());
        assert_eq!(refresh.deferred_files, 0);
        assert_eq!(refresh.imported, count as u32);
        assert_eq!(totals(), (2 * count, 21 * count));
        assert_eq!(store.sync(false, &instances).unwrap().imported, 0);
        assert_eq!(totals(), (2 * count, 21 * count));
        store.sync(true, &instances).unwrap();
        assert_eq!(totals(), (2 * count, 21 * count));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn missing_ancestor_keeps_new_continuation_usage_without_recounting_history() {
    use std::io::Write;
    let temp = make_temp_dir("usage-missing-ancestor");
    let store = SessionUsageStore::open_path(temp.join("usage.sqlite"));
    let profile = temp.join("profile");
    let sessions = profile.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let instances = [UsageInstance {
        id: "instance".into(),
        name: "Instance".into(),
        data_dir: profile,
    }];
    let root = "019ff99d-0000-7000-8000-000000000001";
    // UUIDv7 for 2026-12-15 15:05:47.776 UTC. The first two records are
    // historical context copied from a previous machine.
    let leaf = "01a27a3d-0000-7000-8000-000000000002";
    let file = sessions.join(format!("rollout-2026-12-15T23-06-00-{root}_{leaf}.jsonl"));
    let event = |timestamp: &str, input: i64| {
        serde_json::json!({"timestamp":timestamp,"type":"event_msg","payload":{
            "type":"token_count","info":{"total_token_usage":{
                "input_tokens":input,"output_tokens":3,"total_tokens":input+3
            }}
        }}).to_string() + "\n"
    };
    let mut content = serde_json::json!({
        "timestamp":"2026-10-01T00:00:00Z", "type":"session_meta",
        "payload":{"id":root, "forked_from_id":"019e8e4d-0000-7000-8000-000000000003"}
    }).to_string() + "\n";
    content.push_str(&event("2026-10-01T00:05:00Z", 8100));
    content.push_str(&event("2026-12-15T15:05:47.750Z", 8200));
    content.push_str("{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6.3-astra\"}}\n");
    content.push_str(&event("2026-12-15T15:05:48Z", 8230));
    content.push_str(&event("2026-12-15T15:05:49Z", 8230));
    std::fs::write(&file, content).unwrap();
    let totals = || {
        let report = store.query(&Default::default(), &instances).unwrap();
        (report.event_count, report.totals.total_tokens)
    };
    let first = store.sync(true, &instances).unwrap();
    assert_eq!(first.deferred_files, 0);
    assert_eq!(totals(), (1, 30));
    assert_eq!(store.sync(false, &instances).unwrap().imported, 0);
    let mut writer = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
    writer.write_all(event("2026-12-18T19:41:42Z", 8240).as_bytes()).unwrap();
    assert_eq!(store.sync(false, &instances).unwrap().imported, 1);
    assert_eq!(totals(), (2, 40));
    store.sync(true, &instances).unwrap();
    assert_eq!(totals(), (2, 40));
    fs::remove_dir_all(temp).unwrap();
}
