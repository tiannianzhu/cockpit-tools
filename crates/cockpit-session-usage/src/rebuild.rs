const REBUILD_INCOMPLETE: &str = "SESSION_USAGE_REBUILD_INCOMPLETE";

impl SessionUsageStore {
    fn rebuild<G>(
        &self,
        instances: &[UsageInstance],
        acquire: &mut impl FnMut() -> Option<G>,
    ) -> Result<CodexSessionUsageSyncResult, String> {
        let Some(guard) = acquire() else {
            return Ok(CodexSessionUsageSyncResult::default());
        };
        let mut active = self.open_conn()?;
        let original_version = usage_data_version(&active)?;
        for instance in instances {
            // Retain the existing report when an offline profile disappears.
            if !instance.data_dir.try_exists().map_err(|error| error.to_string())?
                && active
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM session_log_sync WHERE instance_id=?1)",
                        [&instance.id],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|error| error.to_string())?
            {
                return Err(format!("{REBUILD_INCOMPLETE} {}", instance.data_dir.display()));
            }
        }

        // SQLite owns the private database and removes it when the scan ends.
        let mut staged = Connection::open("").map_err(|error| error.to_string())?;
        Self::initialize_schema(&mut staged)?;
        staged
            .execute("UPDATE session_usage_v2_state SET complete=1 WHERE id=1", [])
            .map_err(|error| error.to_string())?;
        set_meta(&staged, CURSOR_INDEX_DONE, "1")?;
        set_meta(&staged, PROJECT_BACKFILL_COMPLETE, "1")?;
        drop(guard);

        let pending = Mutex::new(ReplayCaches::default());
        let mut deferred_groups = HashSet::new();
        let (result, completed) = Self::sync_files(
            &mut staged,
            instances,
            acquire,
            &pending,
            Some(&mut deferred_groups),
        )?;
        if let Some(error) = result.errors.first() {
            return Err(error.clone());
        }
        if !completed {
            return Err(REBUILD_INCOMPLETE.into());
        }

        let pending = pending.into_inner().unwrap_or_else(|error| error.into_inner());
        if incomplete_usage_would_be_lost(&active, &staged, &pending, &deferred_groups)? {
            return Err(REBUILD_INCOMPLETE.into());
        }
        Self::write_sync_metadata(&staged, &result)?;
        publish_usage_rebuild(&staged, &mut active, original_version, acquire)?;
        Ok(result)
    }
}

fn usage_data_version(conn: &Connection) -> Result<i64, String> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
        .map_err(|error| error.to_string())
}

fn incomplete_usage_would_be_lost(
    active: &Connection,
    staged: &Connection,
    pending: &ReplayCaches,
    deferred_groups: &HashSet<String>,
) -> Result<bool, String> {
    let deferred: HashSet<_> = pending
        .pending
        .keys()
        .filter_map(|path| logical_rollout_name(path))
        .collect();

    // A live single-file rollout can have an unfinished last line. Its complete
    // prefix can replace the published rows only if it covers their event count.
    let mut partial = HashMap::new();
    let mut scan = staged
        .prepare("SELECT file_path FROM session_log_sync WHERE last_modified=0")
        .map_err(|error| error.to_string())?;
    for path in scan
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
    {
        let path = path.map_err(|error| error.to_string())?;
        if let Some(name) = logical_rollout_name(Path::new(&path)) {
            partial.insert(name, path);
        }
    }

    if deferred.is_empty() && partial.is_empty() && deferred_groups.is_empty() {
        return Ok(false);
    }
    let mut scan = active
        .prepare("SELECT file_path FROM session_log_sync")
        .map_err(|error| error.to_string())?;
    for path in scan
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
    {
        let path = path.map_err(|error| error.to_string())?;
        let Some(identity) = rollout_identity(Path::new(&path)) else {
            continue;
        };
        let Some(name) = logical_rollout_name(Path::new(&path)) else {
            continue;
        };
        if deferred.contains(&name) || deferred_groups.contains(&identity.root_id) {
            return Ok(true);
        }
        if let Some(next) = partial.get(&name) {
            let previous: i64 = active
                .query_row(
                    "SELECT CASE WHEN EXISTS(
                         SELECT 1 FROM session_rewrite_state WHERE file_path=?1 AND phase>=1
                     ) THEN (
                         SELECT COUNT(*) FROM session_rewrite_events WHERE file_path=?1
                     ) ELSE (
                         SELECT COUNT(*) FROM session_usage_events WHERE file_path=?1
                     ) END",
                    [path],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let rebuilt: i64 = staged
                .query_row(
                    "SELECT COUNT(*) FROM session_usage_events WHERE file_path=?1",
                    [next],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if rebuilt < previous {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn publish_usage_rebuild<G>(
    staged: &Connection,
    active: &mut Connection,
    original_version: i64,
    acquire: &mut impl FnMut() -> Option<G>,
) -> Result<(), String> {
    use rusqlite::backup::{Backup, StepResult};

    let Some(mut guard) = acquire() else {
        return Err(REBUILD_INCOMPLETE.into());
    };
    if usage_data_version(active)? != original_version {
        return Err(REBUILD_INCOMPLETE.into());
    }
    active
        .busy_timeout(std::time::Duration::from_millis(50))
        .map_err(|error| error.to_string())?;
    // Dropping the backup before Done rolls back the copy and leaves the reader's
    // previous publication intact in WAL mode.
    let copy = Backup::new(staged, active).map_err(|error| error.to_string())?;
    loop {
        let step = copy.step(256).map_err(|error| error.to_string())?;
        drop(guard);
        match step {
            StepResult::Done => return Ok(()),
            StepResult::More => std::thread::yield_now(),
            _ => return Err(REBUILD_INCOMPLETE.into()),
        }
        let Some(next) = acquire() else {
            return Err(REBUILD_INCOMPLETE.into());
        };
        guard = next;
    }
}
