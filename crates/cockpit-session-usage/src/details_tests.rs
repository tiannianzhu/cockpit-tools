#[test]
fn request_pages_follow_the_published_snapshot_and_keep_pricing_groups() {
    let dir = make_temp_dir("usage-request-pages");
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let conn = store.open_conn().unwrap();
    conn.execute_batch(
        "INSERT INTO session_log_sync VALUES ('f','i',0,0,0),('other','i',0,0,0);
         INSERT INTO session_usage_projects VALUES
            ('f','session','/work/project','/work/project','Example session'),
            ('other','other','/work/other','/work/other','Other session');
         INSERT INTO session_usage_events
            (request_id,instance_id,instance_name,session_id,model,service_tier,timestamp,
             input_tokens,cached_input_tokens,output_tokens,file_path)
            VALUES
            ('r00','i','Instance','other','model-b',NULL,1780000000,10,0,5,'other'),
            ('future','i','Instance','session','future-model',NULL,1780000001,10,0,5,'f');",
    )
    .unwrap();
    for n in 1..=51 {
        conn.execute(
            "INSERT INTO session_usage_events
                (request_id,instance_id,instance_name,session_id,model,service_tier,timestamp,
                 input_tokens,cached_input_tokens,output_tokens,file_path)
             VALUES (?1,'i','Instance','session','model-a','fast',1780000000,?2,20,10,'f')",
            params![format!("r{n:02}"), if n == 51 { 272_001 } else { 100 }],
        )
        .unwrap();
    }
    let query = CodexSessionUsageQuery {
        from_timestamp: Some(1_780_000_000),
        to_timestamp: Some(1_780_000_000),
        instance_id: Some("i".into()),
        model: Some("model-a".into()),
        project_key: Some("/work/project".into()),
        session_id: Some("session".into()),
        include_projects: true,
        ..Default::default()
    };
    let instances = [UsageInstance {
        id: "i".into(),
        name: "Renamed".into(),
        data_dir: dir.clone(),
    }];
    let mut page = store.query_requests(&query, None, &instances).unwrap();
    page.apply_cost(daily_fixture_price);
    assert_eq!(page.rows.len(), 50);
    assert_eq!(page.rows[0].request_id, "r51");
    assert_eq!(page.rows[0].instance_name, "Renamed");
    let detail = serde_json::to_value(&page.rows[0]).unwrap();
    assert_eq!(detail["sessionTitle"], "Example session");
    assert_eq!(detail["projectPath"], "/work/project");
    assert_eq!(detail["estimatedCostUsd"], 3_264_312.0);

    while !prepare_rewrite_batch(&conn, "f").unwrap() {}
    conn.execute(
        "INSERT INTO session_usage_events
            (request_id,instance_id,instance_name,session_id,model,service_tier,timestamp,
             input_tokens,cached_input_tokens,output_tokens,file_path)
         VALUES ('r51','i','Instance','session','model-a','fast',1780000000,500,20,10,'f')",
        [],
    )
    .unwrap();
    let next = store
        .query_requests(&query, page.next_cursor.as_ref(), &instances)
        .unwrap();
    assert_eq!(next.rows.len(), 1);
    assert_eq!(next.rows[0].request_id, "r01");
    assert!(next.next_cursor.is_none());
    let mut report = store.query(&query, &instances).unwrap();
    assert_eq!(report.totals.request_count, 51);
    assert_eq!(report.by_project[0].key, "/work/project");
    assert_eq!(report.by_project[0].pricing_usage.len(), 2);
    report.by_project[0].apply_cost(daily_fixture_price);
    report.by_instance[0].apply_cost(daily_fixture_price);
    assert_eq!(report.by_project[0].estimated_cost_usd, Some(3_289_312.0));
    assert_eq!(report.by_instance[0].estimated_cost_usd, Some(3_289_312.0));
    assert_eq!(report.by_day[0].request_count, 51);
    assert_eq!(report.by_hour.len(), 1);
    assert_eq!(report.by_hour[0].request_count, 51);
    report.by_hour[0].apply_cost(daily_fixture_price);
    assert_eq!(report.by_hour[0].estimated_cost_usd, Some(3_289_312.0));
    assert_eq!(
        report
            .model_options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        ["model-a", "model-b"]
    );
    assert_eq!(
        report
            .project_options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        ["/work/project", "/work/other"]
    );
    assert_eq!(
        report
            .session_tokens
            .as_ref()
            .unwrap()
            .iter()
            .find(|row| row.session_id == "session")
            .unwrap()
            .input_tokens,
        277_011
    );
    publish_rewrite(&conn, "f", true).unwrap();
    let published = store.query_requests(&query, None, &instances).unwrap();
    assert_eq!(published.rows.len(), 1);
    assert_eq!(published.rows[0].input_tokens, 500);
    assert_eq!(
        store
            .query(&query, &instances)
            .unwrap()
            .totals
            .request_count,
        1
    );
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn old_projects_backfill_resumes_and_preserves_unknown_and_reindexed_rows() {
    let dir = make_temp_dir("usage-project-backfill");
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let conn = store.open_conn().unwrap();
    let path = dir.join("rollout.jsonl");
    let missing = dir.join("removed.jsonl");
    let too_large = dir.join("large.jsonl");
    let unindexed = dir.join("sessions/2026/07/10/unindexed.jsonl");
    let archived = dir.join("archived_sessions/unindexed.jsonl");
    write_jsonl(
        &path,
        &[json!({
            "type": "session_meta", "payload": { "cwd": "/work/one", "title": "First" }
        })],
    );
    compress_fixture(&path);
    write_jsonl(
        &archived,
        &[
            json!({"type": "session_meta", "payload": { "cwd": "/work/older/", "thread_name": "Older" }}),
        ],
    );
    compress_fixture(&archived);
    fs::write(&too_large, vec![b' '; PROJECT_METADATA_LIMIT as usize + 1]).unwrap();
    for (i, file) in [&path, &missing, &too_large, &unindexed]
        .into_iter()
        .enumerate()
    {
        let file = file.to_str().unwrap();
        conn.execute("INSERT INTO session_log_sync VALUES (?1,'i',0,0,0)", [file])
            .unwrap();
        conn.execute(
            "INSERT INTO session_usage_events
                (request_id,instance_id,instance_name,session_id,model,timestamp,
                 input_tokens,cached_input_tokens,output_tokens,file_path)
             VALUES (?1,'i','Instance','session','model-a',1780000000,100,20,10,?2)",
            params![format!("request{i}"), file],
        )
        .unwrap();
    }
    let query = CodexSessionUsageQuery {
        include_projects: true,
        ..Default::default()
    };
    let before = store.query(&query, &[]).unwrap();
    assert_eq!(before.totals.request_count, 4);
    assert!(before.projects_pending);
    assert_eq!(before.by_project[0].key, "");
    assert!(matches!(
        store.project_backfill_batch().unwrap(),
        ProjectBackfillStatus::Pending
    ));

    save_usage_project(
        &conn,
        path.to_str().unwrap(),
        "session",
        Some(&RolloutUsageProject {
            key: "/work/new".into(),
            path: "/work/new".into(),
            title: "New metadata".into(),
        }),
    )
    .unwrap();
    // A parser-version upgrade invalidates positions without clearing published metadata.
    conn.execute(
        "DELETE FROM session_usage_meta WHERE key='usage_parser_version'",
        [],
    )
    .unwrap();
    drop(conn);
    assert!((0..5).any(|_| matches!(
        store.project_backfill_batch().unwrap(),
        ProjectBackfillStatus::Completed
    )));
    assert!(matches!(
        store.project_backfill_batch().unwrap(),
        ProjectBackfillStatus::AlreadyComplete
    ));
    let after = store.query(&query, &[]).unwrap();
    assert_eq!(after.totals.request_count, 4);
    assert!(!after.projects_pending);
    assert_eq!(
        after
            .by_project
            .iter()
            .map(|row| (row.key.as_str(), row.request_count))
            .collect::<Vec<_>>(),
        [("", 2), ("/work/new", 1), ("/work/older", 1)]
    );
    let unknown = CodexSessionUsageQuery {
        project_key: Some(String::new()),
        ..query
    };
    assert_eq!(store.query(&unknown, &[]).unwrap().totals.request_count, 2);
    assert_eq!(
        store
            .query_requests(&unknown, None, &[])
            .unwrap()
            .rows
            .len(),
        2
    );

    let conn = store.open_conn().unwrap();
    conn.execute(
        "DELETE FROM session_log_sync WHERE file_path=?1",
        [path.to_str().unwrap()],
    )
    .unwrap();
    let metadata_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_usage_projects WHERE project_key='/work/new'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(metadata_count, 0);
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn compressed_segments_publish_each_own_project_and_filter_by_canonical_session() {
    let dir = make_temp_dir("usage-project-segments");
    let sessions = dir.join("sessions");
    let root = rollout_path(&sessions, PARENT_ID);
    let segment = sessions.join(format!(
        "rollout-2026-07-10T03-05-00-{PARENT_ID}_{CHILD_ID}.jsonl"
    ));
    let mut root_meta = session_meta(PARENT_ID);
    root_meta["payload"]["cwd"] = json!(" /work/one/ ");
    root_meta["payload"]["title"] = json!(" Head ");
    let mut segment_meta = session_meta_at(PARENT_ID, None, "2026-07-10T03:05:00Z");
    segment_meta["payload"]["cwd"] = json!(r"\work\two\");
    segment_meta["payload"]["thread_name"] = json!("Continuation");
    write_jsonl(
        &root,
        &[
            root_meta,
            turn_context("model-a"),
            token_count_total(100, 10, 10, "2026-07-10T03:00:01Z"),
        ],
    );
    write_jsonl(
        &segment,
        &[
            segment_meta,
            turn_context("model-a"),
            token_count_total(130, 20, 15, "2026-07-10T03:05:01Z"),
        ],
    );
    compress_fixture(&segment);

    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "i".into(),
        name: "Instance".into(),
        data_dir: dir.clone(),
    }];
    let sync = store.sync(false, &instances).unwrap();
    assert!(sync.errors.is_empty(), "{:?}", sync.errors);
    let query = CodexSessionUsageQuery {
        session_id: Some(PARENT_ID.into()),
        include_projects: true,
        ..Default::default()
    };
    let report = store.query(&query, &instances).unwrap();
    assert_eq!(report.totals.request_count, 2);
    assert_eq!(report.by_project[0].label, "/work/one");
    assert_eq!(report.by_project[1].label, "/work/two");
    let rows = store.query_requests(&query, None, &instances).unwrap().rows;
    assert_eq!(rows[0].session_title, "Continuation");
    assert_eq!(rows[1].session_title, "Head");
    assert!(rows.iter().all(|row| row.session_id == PARENT_ID));

    let mut legacy_report = serde_json::to_value(&report).unwrap();
    for key in [
        "byPlan",
        "byProject",
        "projectsPending",
        "modelOptions",
        "projectOptions",
    ] {
        legacy_report.as_object_mut().unwrap().remove(key);
    }
    let decoded: CodexSessionUsageReport = serde_json::from_value(legacy_report).unwrap();
    assert_eq!(decoded.totals.request_count, report.totals.request_count);
    assert_eq!(decoded.session_tokens.unwrap()[0].input_tokens, 130);
    assert!(decoded.by_plan.is_empty());
    assert!(decoded.by_project.is_empty());
    assert!(!decoded.projects_pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn hourly_report_uses_epoch_boundaries_with_a_bounded_range() {
    let dir = make_temp_dir("usage-hourly-boundaries");
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let conn = store.open_conn().unwrap();
    let base = 1_780_002_000;
    for (id, timestamp, input_tokens) in [
        ("previous", base - 1, 500),
        ("before-hour", base + 3599, 100),
        ("at-hour", base + 3600, 200),
        ("outside", base + 3601, 500),
    ] {
        conn.execute(
            "INSERT INTO session_usage_events
             (request_id,instance_id,instance_name,session_id,model,timestamp,
              input_tokens,cached_input_tokens,output_tokens,file_path)
             VALUES (?1,'i','Instance','session','model-a',?2,?3,20,10,'f')",
            params![id, timestamp, input_tokens],
        )
        .unwrap();
    }
    let mut query = CodexSessionUsageQuery {
        from_timestamp: Some(base + 3599),
        to_timestamp: Some(base + 3600),
        ..Default::default()
    };
    let report = store.query(&query, &[]).unwrap();
    assert_eq!(
        report
            .by_hour
            .iter()
            .map(|row| (row.key.parse::<i64>().unwrap(), row.total_tokens))
            .collect::<Vec<_>>(),
        [(base, 110), (base + 3600, 210)]
    );
    assert_eq!(report.totals.request_count, 2);
    assert_eq!(
        report.session_tokens.as_ref().unwrap()[0].input_tokens,
        1300
    );

    let mut legacy = serde_json::to_value(&report).unwrap();
    legacy.as_object_mut().unwrap().remove("byHour");
    let restored: CodexSessionUsageReport = serde_json::from_value(legacy).unwrap();
    assert!(restored.by_hour.is_empty());

    query.to_timestamp = Some(base + 3599 + 48 * 3600);
    assert_eq!(store.query(&query, &[]).unwrap().by_hour.len(), 2);
    query.to_timestamp = Some(base + 3600 + 48 * 3600);
    assert!(store.query(&query, &[]).unwrap().by_hour.is_empty());
    query.to_timestamp = None;
    assert!(store.query(&query, &[]).unwrap().by_hour.is_empty());
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}
