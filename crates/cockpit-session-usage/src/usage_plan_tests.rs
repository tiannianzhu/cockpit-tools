fn plan_snapshot(total: u64, last: u64, plan: &str) -> JsonValue {
    let mut snapshot = token_count_with_last(
        total,
        0,
        total / 10,
        last,
        0,
        last / 10,
        "codex",
        "2026-07-10T03:00:01Z",
    );
    snapshot["payload"]["rate_limits"]["plan_type"] = json!(plan);
    snapshot
}

fn plan_record(id: &str, total: u64, last: u64) -> JsonValue {
    usage_record(
        id,
        last,
        0,
        last / 10,
        total,
        0,
        total / 10,
        "2026-07-10T03:00:01Z",
    )
}

fn stored_plans(store: &SessionUsageStore) -> Vec<(u64, String)> {
    let conn = store.open_conn().unwrap();
    let mut stmt = conn.prepare(
        "SELECT input_tokens,usage_plan FROM session_usage_events ORDER BY session_id,request_id",
    ).unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn usage_plan_pairs_requests_despite_different_cumulative_baselines() {
    let dir = make_temp_dir("usage-plan");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let mut legacy = token_count_total(10, 0, 1, "2026-07-10T03:00:00Z");
    legacy["payload"]["rate_limits"] = json!({"plan_type":" Plus "});
    let mut cumulative = token_count_total(300, 0, 30, "2026-07-10T03:00:02Z");
    cumulative["payload"]["rate_limits"] = json!({"plan_type": "business"});
    let mut other = plan_snapshot(120, 20, "plus");
    other["payload"]["rate_limits"]["limit_id"] = json!("secondary");
    write_jsonl(
        &file,
        &[
            session_meta(PARENT_ID),
            legacy,
            plan_record("first", 30, 20),
            plan_snapshot(120, 20, "PLUS"),
            other,
            plan_record("second", 50, 20),
            // A stale snapshot can repeat after the next request with equal last usage.
            plan_snapshot(120, 20, "plus"),
            plan_snapshot(140, 20, "enterprise"),
            plan_record("compaction", 90, 40),
            plan_snapshot(180, 50, "free"),
            plan_record("third", 150, 60),
            plan_snapshot(240, 60, "team"),
            plan_snapshot(240, 60, "pro"),
            plan_snapshot(240, 60, "team"),
            plan_record("fourth", 220, 70),
            plan_record("first", 30, 20),
            plan_record("fifth", 300, 80),
            cumulative,
        ],
    );
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    for rebuild in [false, true] {
        let result = store.sync(rebuild, &instances).unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            stored_plans(&store),
            vec![
                (10, "plus".into()),
                (20, "plus".into()),
                (20, "enterprise".into()),
                (40, "".into()),
                (60, "".into()),
                (70, "".into()),
                (80, "business".into()),
            ]
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_repairs_only_the_matching_request_across_checkpoints() {
    let dir = make_temp_dir("usage-plan-incremental");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let mut log = vec![session_meta(PARENT_ID), plan_record("a", 10, 10)];
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    let sync = |lines: &[JsonValue]| {
        write_jsonl(&file, lines);
        let result = store.sync(false, &instances).unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        result.imported
    };
    assert_eq!(sync(&log), 1);
    assert_eq!(stored_plans(&store), vec![(10, "".into())]);
    log.push(plan_snapshot(10, 10, "Pro"));
    assert_eq!(sync(&log), 0);
    assert_eq!(stored_plans(&store), vec![(10, "pro".into())]);
    log.extend([
        plan_snapshot(10, 10, "business"),
        plan_snapshot(30, 20, "plus"),
    ]);
    assert_eq!(sync(&log), 0);
    log.push(plan_record("b", 30, 20));
    assert_eq!(sync(&log), 1);
    assert_eq!(
        stored_plans(&store),
        vec![(10, "".into()), (20, "plus".into())]
    );
    // A v5 cache needs one automatic replay even for an unchanged file.
    let conn = store.open_conn().unwrap();
    conn.execute("UPDATE session_usage_events SET usage_plan=''", [])
        .unwrap();
    set_meta(&conn, "usage_parser_version", "5").unwrap();
    drop(conn);
    assert_eq!(store.sync(false, &instances).unwrap().imported, 2);
    assert_eq!(
        stored_plans(&store),
        vec![(10, "".into()), (20, "plus".into())]
    );
    assert_eq!(store.sync(false, &instances).unwrap().files_changed, 0);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_preserves_segment_and_fork_boundaries() {
    let dir = make_temp_dir("usage-plan-fork");
    let sessions = dir.join("sessions");
    let first = plan_record("a", 10, 10);
    write_jsonl(
        &rollout_path(&sessions, PARENT_ID),
        &[
            session_meta(PARENT_ID),
            plan_snapshot(10, 10, "plus"),
            first.clone(),
        ],
    );
    let segment = sessions.join(format!(
        "rollout-2026-07-10T03-00-02-{PARENT_ID}_10000000-0000-4000-8000-000000000001.jsonl"
    ));
    write_jsonl(
        &segment,
        &[
            session_meta_at(PARENT_ID, None, "2026-07-10T03:00:02Z"),
            plan_record("b", 30, 20),
            plan_snapshot(30, 20, "pro"),
        ],
    );
    write_jsonl(
        &rollout_path(&sessions, CHILD_ID),
        &[
            session_meta_at(CHILD_ID, Some(PARENT_ID), "2026-07-10T03:00:03Z"),
            first,
            plan_snapshot(10, 10, "free"),
            plan_record("c", 40, 30),
            plan_snapshot(40, 30, "team"),
        ],
    );
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    let result = store.sync(false, &instances).unwrap();
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        stored_plans(&store),
        vec![(10, "plus".into()), (20, "pro".into()), (30, "team".into())]
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_prefers_the_next_exact_record_over_equal_last_usage() {
    let dir = make_temp_dir("usage-plan-early");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    let log = [
        session_meta(PARENT_ID),
        plan_record("a", 10, 10),
        plan_snapshot(20, 10, "pro"),
        plan_record("b", 20, 10),
    ];
    write_jsonl(&file, &log[..3]);
    store.sync(false, &instances).unwrap();
    write_jsonl(&file, &log);
    for rebuild in [false, true] {
        let result = store.sync(rebuild, &instances).unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let page = store
            .query_requests(&Default::default(), None, &instances)
            .unwrap();
        assert_eq!(page.rows.len(), 2);
        // Request pages list the newer request first when timestamps tie.
        assert!(page.rows[0].request_id.ends_with(":2"));
        assert_eq!(page.rows[0].usage_plan, "pro");
        assert_eq!(page.rows[1].usage_plan, "");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_keeps_distinct_tasks_with_identical_usage_without_totals() {
    let dir = make_temp_dir("usage-plan-tasks");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let mut legacy = plan_snapshot(10, 10, "pro");
    legacy["payload"]["info"]["total_token_usage"] = JsonValue::Null;
    let mut record = plan_record("b", 10, 10);
    record["payload"]["thread_token_usage"] = JsonValue::Null;
    write_jsonl(
        &file,
        &[
            session_meta(PARENT_ID),
            legacy,
            json!({"type":"event_msg","payload":{"type":"task_complete"}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            record,
        ],
    );
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    store.sync(false, &instances).unwrap();
    let report = store.query(&Default::default(), &instances).unwrap();
    assert_eq!(report.totals.request_count, 2);
    assert_eq!(report.totals.total_tokens, 22);
    assert_eq!(report.by_plan.len(), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_early_snapshot_keeps_official_model_and_time() {
    let dir = make_temp_dir("usage-plan-model");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    let mut record = plan_record("a", 10, 10);
    record["timestamp"] = json!("2026-07-10T03:00:02Z");
    record["payload"]["model"] = json!("gpt-5");
    let log = [
        session_meta(PARENT_ID),
        plan_snapshot(10, 10, "pro"),
        record,
    ];
    write_jsonl(&file, &log[..2]);
    store.sync(false, &instances).unwrap();
    write_jsonl(&file, &log);
    for rebuild in [false, true] {
        let result = store.sync(rebuild, &instances).unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let page = store
            .query_requests(&Default::default(), None, &instances)
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        let row = &page.rows[0];
        assert_eq!(row.usage_plan, "pro");
        assert_eq!(row.model, "gpt-5");
        assert_eq!(
            row.timestamp,
            Utc.with_ymd_and_hms(2026, 7, 10, 3, 0, 2)
                .unwrap()
                .timestamp()
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_total_only_snapshot_counts_once_in_either_order() {
    let dir = make_temp_dir("usage-plan-total-only");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    let mut snapshot = token_count_total(10, 0, 1, "2026-07-10T03:00:01Z");
    snapshot["payload"]["rate_limits"] = json!({"plan_type":"pro"});
    let mut record = plan_record("a", 10, 10);
    record["payload"]["model"] = json!("gpt-5");
    let mut log = [session_meta(PARENT_ID), snapshot, record];
    for _ in 0..2 {
        write_jsonl(&file, &log[..2]);
        store.sync(true, &instances).unwrap();
        write_jsonl(&file, &log);
        store.sync(false, &instances).unwrap();
        let report = store.query(&Default::default(), &instances).unwrap();
        assert_eq!(report.totals.request_count, 1);
        assert_eq!(report.totals.total_tokens, 11);
        assert_eq!(report.by_plan[0].key, "pro");
        assert_eq!(report.by_model[0].key, "gpt-5");
        log.swap(1, 2);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_plan_late_snapshots_follow_their_records_across_batches() {
    let dir = make_temp_dir("usage-plan-late");
    let file = rollout_path(&dir.join("sessions"), PARENT_ID);
    let store = SessionUsageStore::open_path(dir.join("usage.sqlite"));
    let instances = [UsageInstance {
        id: "a".into(),
        name: "Fixture".into(),
        data_dir: dir.clone(),
    }];
    let log = [
        session_meta(PARENT_ID),
        plan_record("a", 10, 10),
        plan_record("b", 20, 10),
        plan_snapshot(10, 10, "pro"),
        plan_snapshot(20, 10, "self_serve_business_prolite"),
        plan_record("c", 30, 10),
        plan_snapshot(30, 10, "pro"),
    ];
    write_jsonl(&file, &log[..3]);
    store.sync(false, &instances).unwrap();
    write_jsonl(&file, &log);
    for rebuild in [false, true] {
        let result = store.sync(rebuild, &instances).unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let page = store
            .query_requests(&Default::default(), None, &instances)
            .unwrap();
        let plans: Vec<_> = page
            .rows
            .iter()
            .rev()
            .map(|row| row.usage_plan.as_str())
            .collect();
        assert_eq!(plans, ["pro", "self_serve_business_prolite", "pro"]);
    }
    // The next request's snapshot can arrive before the first one's late
    // correction. Keep it available for its own exact match.
    let mut crossed = log;
    crossed.swap(2, 4);
    write_jsonl(&file, &crossed);
    store.sync(true, &instances).unwrap();
    let page = store
        .query_requests(&Default::default(), None, &instances)
        .unwrap();
    assert_eq!(page.rows[1].usage_plan, "self_serve_business_prolite");
    assert_eq!(page.rows[2].usage_plan, "pro");
    // A displaced snapshot with no exact match must not migrate on last
    // usage alone when it could describe either request.
    crossed[2] = plan_snapshot(120, 10, "plus");
    write_jsonl(&file, &crossed[..5]);
    store.sync(true, &instances).unwrap();
    let page = store
        .query_requests(&Default::default(), None, &instances)
        .unwrap();
    assert_eq!(page.rows[0].usage_plan, "");
    assert_eq!(page.rows[1].usage_plan, "pro");
    fs::remove_dir_all(dir).unwrap();
}
