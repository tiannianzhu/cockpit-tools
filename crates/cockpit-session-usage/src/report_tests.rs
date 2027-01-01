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
         UPDATE session_usage_v3_state SET complete=1;
         INSERT OR REPLACE INTO session_usage_meta VALUES('usage_project_v1_complete','1');",
    )
    .unwrap();
    (dir, store, conn)
}

#[test]
fn plan_selection_distinguishes_missing_labels_and_empty_filters() {
    let (dir, store, conn) = report_fixture();
    for (plans, exclude, expected) in [
        (json!(["plus"]), false, 0),
        (json!([""]), false, 4),
        (json!([]), false, 0),
        (json!([]), true, 4),
        (json!([""]), true, 0),
        (json!(null), false, 4),
    ] {
        let query = serde_json::from_value(json!({
            "usagePlans": plans, "excludeUsagePlans": exclude,
        }))
        .unwrap();
        assert_eq!(
            store.query(&query, &[]).unwrap().totals.request_count,
            expected
        );
        assert_eq!(
            store.query_requests(&query, None, &[]).unwrap().rows.len() as u64,
            expected
        );
    }
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn plan_breakdowns_and_filters_keep_published_requests_and_lifetime_totals() {
    let (dir, store, conn) = report_fixture();
    conn.execute_batch(
        "UPDATE session_usage_events SET model='model-a', usage_plan='plus' WHERE request_id='r2';
         UPDATE session_usage_events SET model='model-b', usage_plan='plus' WHERE request_id='r3';
         INSERT INTO session_usage_events
            (request_id,instance_id,instance_name,session_id,model,timestamp,input_tokens,cached_input_tokens,output_tokens,file_path,usage_plan)
         VALUES ('r5','instance','Instance','s1','model-a',121,50,10,5,'a','pro'),
                ('r6','instance','Instance','s1','model-a',122,20,1,2,'a','future');",
    )
    .unwrap();
    while !prepare_rewrite_batch(&conn, "a").unwrap() {}
    let mut query = CodexSessionUsageQuery {
        from_timestamp: Some(119),
        to_timestamp: Some(179),
        include_projects: true,
        ..Default::default()
    };
    let report = store.query(&query, &[]).unwrap();
    let mut transported: CodexSessionUsageReport =
        serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
    assert_eq!(
        transported
            .by_plan
            .iter()
            .map(|row| (row.key.as_str(), row.total_tokens))
            .collect::<Vec<_>>(),
        [("", 120), ("pro", 55), ("plus", 24), ("future", 22)]
    );
    let plus = &mut transported.by_plan[2];
    plus.apply_cost(daily_fixture_price);
    // model-a: (7 + 3/4 + 40) * 2, model-b: (2 + 1/4 + 4) * 4.
    assert_eq!(plus.estimated_cost_usd, Some(120.5));

    query.usage_plans = Some(vec!["plus".into(), "pro".into()]);
    let selected = store.query(&query, &[]).unwrap();
    assert_eq!(selected.totals.total_tokens, 79);
    assert_eq!(selected.by_plan.len(), 2);
    assert_eq!(selected.by_model[0].total_tokens, 75);
    assert_eq!(selected.by_project[0].total_tokens, 75);
    assert_eq!(selected.event_count, 6);
    assert_eq!(selected.session_tokens.unwrap()[0].total_tokens, 217);
    query.exclude_usage_plans = true;
    let remainder = store.query(&query, &[]).unwrap();
    assert_eq!(remainder.totals.total_tokens, 142);
    let page = store.query_requests(&query, None, &[]).unwrap();
    assert_eq!(
        page.rows
            .iter()
            .map(|row| (row.request_id.as_str(), row.usage_plan.as_str()))
            .collect::<Vec<_>>(),
        [("r6", "future"), ("r1", "")]
    );
    query.model = Some("model-a".into());
    assert_eq!(store.query(&query, &[]).unwrap().totals.total_tokens, 22);
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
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
            row.contains("SEARCH session_usage_v3_buckets") && row.contains("timestamp")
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

#[test]
fn plan_upgrade_replaces_stale_minute_buckets_without_losing_published_usage() {
    let (dir, store, conn) = report_fixture();
    while !prepare_rewrite_batch(&conn, "a").unwrap() {}
    for current in [SESSION_USAGE_ROLLUP, SESSION_REWRITE_ROLLUP] {
        drop_session_rollup(&conn, current.prefix).unwrap();
        conn.execute_batch(&format!(
            "ALTER TABLE {} DROP COLUMN usage_plan",
            current.source
        ))
        .unwrap();
        let legacy = usage_rollup::Rollup {
            dimensions: &[
                "instance_id",
                "instance_name",
                "model",
                "file_path",
                "session_id",
                "service_tier",
                "pricing_band",
            ],
            ..current
        };
        legacy
            .ensure_with_max(&conn, Some("context_input_tokens"))
            .unwrap();
        while !legacy.batch(&conn).unwrap() {}
    }
    drop(conn);

    let conn = store.open_conn().unwrap();
    let query = CodexSessionUsageQuery {
        from_timestamp: Some(120),
        to_timestamp: Some(179),
        ..Default::default()
    };
    let before = store.query(&query, &[]).unwrap();
    assert_eq!(before.by_plan[0].key, "");
    assert_eq!(before.by_plan[0].total_tokens, 24);
    for current in [SESSION_USAGE_ROLLUP, SESSION_REWRITE_ROLLUP] {
        while !current.batch(&conn).unwrap() {}
    }
    conn.execute(
        "UPDATE session_usage_events SET usage_plan='free' WHERE request_id='r3'",
        [],
    )
    .unwrap();
    let after = store.query(&query, &[]).unwrap();
    let revision = |report: &CodexSessionUsageReport| json!(report)["revision"].clone();
    assert_ne!(revision(&before), revision(&after));
    assert_eq!(revision(&after), revision(&store.query(&query, &[]).unwrap()));
    assert_eq!(after.by_plan[0].total_tokens, 20);
    assert_eq!(after.by_plan[1].key, "free");
    assert_eq!(after.by_plan[1].total_tokens, 4);
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pricing_upgrade_preserves_live_and_rewriting_sessions_during_backfill() {
    let dir = make_temp_dir("codex-pricing-upgrade");
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let conn = store.open_conn().unwrap();
    for (current, prefix, file) in [
        (SESSION_USAGE_ROLLUP, "session_usage_v2", "live"),
        (SESSION_REWRITE_ROLLUP, "session_rewrite_v2", "backup"),
    ] {
        drop_session_rollup(&conn, current.prefix).unwrap();
        let source = current.source;
        conn.execute_batch(&format!(
            "ALTER TABLE {source} DROP COLUMN pricing_band;
             ALTER TABLE {source} ADD COLUMN context_band TEXT GENERATED ALWAYS AS (
                CASE WHEN input_tokens>272000 THEN 'long' ELSE 'short' END
             ) VIRTUAL;"
        ))
        .unwrap();
        let legacy = usage_rollup::Rollup {
            prefix,
            dimensions: &[
                "instance_id",
                "instance_name",
                "model",
                "file_path",
                "session_id",
                "service_tier",
                "context_band",
            ],
            ..current
        };
        legacy
            .ensure_with_max(&conn, Some("context_input_tokens"))
            .unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO {source}
                (request_id,instance_id,instance_name,session_id,model,timestamp,input_tokens,cached_input_tokens,output_tokens,file_path)
             VALUES ('a','i','I','{file}','grok-4.7',120,199999,0,0,'{file}'),
                    ('b','i','I','{file}','grok-4.7',121,200000,0,0,'{file}');"
        ))
        .unwrap();
        let count: i64 = conn
            .query_row(
                &format!("SELECT request_count FROM {prefix}_buckets"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }
    conn.execute_batch("INSERT INTO session_rewrite_state VALUES('backup',0,2)")
        .unwrap();
    drop(conn);

    let conn = store.open_conn().unwrap();
    let check = || {
        let source = session_report_source(&conn, 120, 179);
        let (sessions, events) = query_session_tokens(&conn, &source).unwrap();
        assert_eq!((sessions.len(), events), (2, 4));
        for session in sessions {
            assert_eq!(session.input_tokens, 399_999);
            let groups = &session.by_model[0].pricing_usage;
            assert_eq!(
                groups
                    .iter()
                    .map(|g| g.context_input_tokens)
                    .collect::<Vec<_>>(),
                [199_999, 200_000]
            );
        }
    };
    check();
    for rollup in [SESSION_USAGE_ROLLUP, SESSION_REWRITE_ROLLUP] {
        assert!(!rollup.batch(&conn).unwrap());
        assert!(rollup.batch(&conn).unwrap());
        check();
    }
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}
