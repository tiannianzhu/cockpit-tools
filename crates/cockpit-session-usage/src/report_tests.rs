fn report_fixture() -> (PathBuf, SessionUsageStore, Connection) {
    let dir = make_temp_dir("codex-usage-report");
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let conn = store.open_conn().unwrap();
    conn.execute_batch(
        "INSERT INTO session_log_sync VALUES('a','instance',1,1,1),('b','instance',1,1,1);
         INSERT INTO session_usage_projects VALUES
            ('a','s1','project-z','/tmp/a','A'),('b','s2','project-b','/tmp/b','B');
         INSERT INTO session_usage_events
            (request_id,instance_id,instance_name,session_id,model,timestamp,input_tokens,cached_input_tokens,output_tokens,file_path)
         VALUES ('r1','instance','Instance','s1','zeta',119,100,10,20,'a'),
                ('r2','instance','Instance','s1','zeta',120,10,3,10,'a'),
                ('r3','instance','Instance','s2','alpha',123,3,1,1,'b'),
                ('r4','instance','Instance','s2','alpha',180,1000,10,100,'b');
         UPDATE session_usage_v2_state SET complete=1;
         INSERT OR REPLACE INTO session_usage_meta VALUES('usage_project_v1_complete','1');",
    )
    .unwrap();
    (dir, store, conn)
}

#[test]
fn session_report_range_exact_endpoints_projects_and_active_rewrite() {
    let (dir, store, conn) = report_fixture();
    let mut query = CodexSessionUsageQuery {
        from_timestamp: Some(120),
        to_timestamp: Some(179),
        include_projects: true,
        ..Default::default()
    };
    let report = store.query(&query, &[]).unwrap();
    assert_eq!(
        (
            report.totals.request_count,
            report.totals.total_tokens,
            report.event_count
        ),
        (2, 24, 4)
    );
    assert_eq!(report.by_project.len(), 2);
    query.project_key = Some("project-b".into());
    let filtered = store.query(&query, &[]).unwrap();
    assert_eq!(filtered.totals.total_tokens, 4);
    assert_eq!(filtered.session_tokens.unwrap()[0].total_tokens, 140);
    assert_eq!(
        filtered
            .project_options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        ["project-z", "project-b"]
    );
    assert_eq!(
        filtered
            .model_options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        ["zeta", "alpha"]
    );

    query.project_key = None;
    query.from_timestamp = Some(121);
    query.to_timestamp = Some(180);
    assert_eq!(store.query(&query, &[]).unwrap().totals.total_tokens, 1104);
    query.to_timestamp = Some(122);
    assert_eq!(store.query(&query, &[]).unwrap().totals.request_count, 0);

    conn.execute_batch(
        "INSERT INTO session_rewrite_events
            (request_id,instance_id,instance_name,session_id,model,service_tier,timestamp,input_tokens,cached_input_tokens,output_tokens,file_path)
         SELECT request_id,instance_id,instance_name,session_id,model,service_tier,timestamp,
                input_tokens,cached_input_tokens,output_tokens,file_path
         FROM session_usage_events WHERE file_path='a';
         INSERT INTO session_rewrite_state VALUES('a',0,2);
         DELETE FROM session_usage_events WHERE file_path='a';",
    )
    .unwrap();
    query.from_timestamp = Some(119);
    query.to_timestamp = Some(120);
    let report = store.query(&query, &[]).unwrap();
    assert_eq!((report.totals.total_tokens, report.event_count), (140, 4));
    query.session_id = Some("s1".into());
    assert_eq!(store.query(&query, &[]).unwrap().totals.total_tokens, 140);
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn session_report_uses_timestamp_indexes_and_noop_sync_reuses_groups() {
    let (dir, store, mut conn) = report_fixture();
    let query = CodexSessionUsageQuery {
        from_timestamp: Some(120),
        to_timestamp: Some(179),
        ..Default::default()
    };
    let explain = |sql| {
        let mut plan = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        plan.query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let sql = session_report_source(&conn, 120, 179);
    assert!(!sql.contains("FROM session_usage_events s"), "{sql}");
    let plan = explain(sql);
    assert!(
        plan.iter().any(|row| {
            row.contains("SEARCH session_usage_v2_buckets") && row.contains("timestamp")
        }),
        "{plan:?}"
    );
    let plan = explain(session_report_source(&conn, 119, 180));
    assert!(
        plan.iter()
            .any(|row| row.contains("idx_session_usage_timestamp") && row.contains("timestamp")),
        "{plan:?}"
    );

    let cache = RwLock::new(None);
    let mut snapshot = || {
        let tx = conn.transaction().unwrap();
        store.read_usage_report(&tx, &query, &cache).unwrap()
    };
    let first = snapshot();
    assert!(Arc::ptr_eq(&first, &snapshot()));
    store.sync(false, &[]).unwrap();
    assert!(Arc::ptr_eq(&first, &snapshot()));
    let updated = store.query(&query, &[]).unwrap();
    assert!(updated.last_synced_at.is_some());
    assert_eq!(
        updated.totals.total_tokens,
        first.breakdowns.totals.total_tokens
    );

    // Writes through an independent connection change the same transaction's
    // generation. A rolled-back batch leaves published data and cache valid.
    let writer = store.open_conn().unwrap();
    writer.execute_batch("BEGIN; UPDATE session_usage_events SET output_tokens=99 WHERE request_id='r2'; ROLLBACK;").unwrap();
    assert!(Arc::ptr_eq(&first, &snapshot()));
    writer
        .execute(
            "UPDATE session_usage_events SET output_tokens=20 WHERE request_id='r2'",
            [],
        )
        .unwrap();
    let modified = snapshot();
    assert!(!Arc::ptr_eq(&first, &modified));
    assert_eq!(modified.breakdowns.totals.total_tokens, 34);
    assert_eq!(modified.session_tokens[0].total_tokens, 150);

    store.sync(true, &[]).unwrap();
    assert_eq!(snapshot().breakdowns.totals.request_count, 0);
    drop(writer);
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}
