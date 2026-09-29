use super::usage_rollup::{Metric, Rollup};
use rusqlite::Connection;

const TEST: Rollup = Rollup {
    source: "events",
    prefix: "test_rollup",
    width: 60,
    dimensions: &["model"],
    metrics: &[Metric {
        name: "tokens",
        expression: "MAX($tokens,0)",
        real: false,
    }],
};

fn total(c: &Connection, start: i64, end: i64) -> (i64, i64) {
    c.query_row(
        &format!(
            "SELECT COALESCE(SUM(request_count),0),COALESCE(SUM(tokens),0) FROM ({})",
            TEST.select(c, start, end)
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

#[test]
fn backfill_live_update_delete_boundaries_and_restart_are_exact() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE events(id INTEGER PRIMARY KEY,timestamp INTEGER,model TEXT,tokens INTEGER);CREATE INDEX time ON events(timestamp);
        INSERT INTO events VALUES(1,60,'m',10),(2,80,'m',20),(3,121,'n',30);").unwrap();
    TEST.ensure(&c).unwrap();
    assert_eq!(total(&c, 0, 179), (3, 60));
    c.execute("UPDATE events SET tokens=25 WHERE id=2", [])
        .unwrap();
    assert_eq!(total(&c, 0, 179), (3, 65));
    assert!(!TEST.batch(&c).unwrap());
    TEST.ensure(&c).unwrap();
    assert!(TEST.batch(&c).unwrap());
    assert_eq!(total(&c, 70, 121), (2, 55));
    c.execute("DELETE FROM events WHERE id=2", []).unwrap();
    assert_eq!(total(&c, 0, 179), (2, 40));
    assert_eq!(
        c.query_row(
            "SELECT updated_at FROM test_rollup_buckets WHERE model='m'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        60
    );
    c.execute_batch("BEGIN; UPDATE events SET tokens=99; ROLLBACK;")
        .unwrap();
    assert_eq!(total(&c, 0, 179), (2, 40));
    c.execute("DELETE FROM events", []).unwrap();
    assert_eq!(total(&c, 0, 179), (0, 0));
    c.execute("INSERT INTO events VALUES(1,60,'m',7)", [])
        .unwrap();
    assert_eq!(total(&c, 0, 179), (1, 7));
}

#[test]
fn epoch_bucket_does_not_leak_negative_timestamps() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE events(id INTEGER PRIMARY KEY,timestamp INTEGER,model TEXT,tokens INTEGER);",
    )
    .unwrap();
    TEST.ensure(&c).unwrap();
    c.execute_batch("INSERT INTO events VALUES(1,-1,'m',1),(2,0,'m',2),(3,59,'m',4),(4,60,'m',8);")
        .unwrap();
    assert_eq!(total(&c, 0, 119), (3, 14));
    assert_eq!(total(&c, -1, 59), (3, 7));
}
