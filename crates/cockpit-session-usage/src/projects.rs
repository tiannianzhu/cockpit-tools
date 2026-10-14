const PROJECT_BACKFILL_CURSOR: &str = "usage_project_v1_cursor";
const PROJECT_BACKFILL_END: &str = "usage_project_v1_high_water";
const PROJECT_BACKFILL_COMPLETE: &str = "usage_project_v1_complete";
const PROJECT_METADATA_LIMIT: u64 = 1024 * 1024;

pub enum ProjectBackfillStatus {
    Pending,
    Completed,
    AlreadyComplete,
}

fn ensure_usage_projects(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_usage_projects (
            file_path TEXT PRIMARY KEY REFERENCES session_log_sync(file_path) ON DELETE CASCADE,
            session_id TEXT NOT NULL,
            project_key TEXT NOT NULL,
            project_path TEXT NOT NULL,
            session_title TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_session_usage_project_key
            ON session_usage_projects(project_key, file_path);
        CREATE INDEX IF NOT EXISTS idx_session_usage_project_session
            ON session_usage_projects(session_id, file_path);",
    )
    .map_err(|error| error.to_string())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RolloutUsageProject {
    key: String,
    path: String,
    title: String,
}

impl RolloutUsageProject {
    fn from_payload(payload: &JsonValue) -> Self {
        let read = |key| {
            payload
                .get(key)
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .trim()
        };
        let path = read("cwd").replace('\\', "/");
        let path = path.trim_end_matches('/');
        let key = if cfg!(windows) {
            path.to_ascii_lowercase()
        } else {
            path.to_owned()
        };
        let title = read("title");
        Self {
            key,
            path: path.to_owned(),
            title: if title.is_empty() {
                read("thread_name")
            } else {
                title
            }
            .to_owned(),
        }
    }
}

fn read_usage_project(path: &Path) -> std::io::Result<(RolloutUsageProject, u64)> {
    let stream = rollout::open_reader(path).or_else(|error| {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error);
        }
        // Usage may still point to the active path after a logical archive move.
        let Some((home, name)) = path
            .ancestors()
            .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "sessions"))
            .and_then(Path::parent)
            .zip(path.file_name())
        else {
            return Err(error);
        };
        rollout::open_reader(&home.join("archived_sessions").join(name))
    })?;
    let mut reader = stream.take(PROJECT_METADATA_LIMIT + 1);
    let mut line = Vec::new();
    let mut consumed = 0;
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line)? as u64;
        consumed += count;
        if consumed > PROJECT_METADATA_LIMIT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "rollout metadata exceeds 1 MiB",
            ));
        }
        if count == 0 {
            return Ok((RolloutUsageProject::default(), consumed));
        }
        if !line.iter().all(u8::is_ascii_whitespace) {
            let project = serde_json::from_slice::<JsonValue>(&line)
                .ok()
                .filter(|value| value["type"] == "session_meta")
                .map(|value| RolloutUsageProject::from_payload(&value["payload"]))
                .unwrap_or_default();
            return Ok((project, consumed));
        }
    }
}

fn save_usage_project(
    conn: &Connection,
    file_path: &str,
    session_id: &str,
    project: Option<&RolloutUsageProject>,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO session_usage_projects(file_path, session_id, project_key, project_path, session_title)
         VALUES (?1,?2,COALESCE(?3,''),COALESCE(?4,''),COALESCE(?5,''))
         ON CONFLICT(file_path) DO UPDATE SET
         session_id=excluded.session_id,
         project_key=COALESCE(?3,project_key), project_path=COALESCE(?4,project_path),
         session_title=COALESCE(?5,session_title)
         WHERE session_id<>excluded.session_id OR
         (?3 IS NOT NULL AND (project_key<>?3 OR project_path<>?4 OR session_title<>?5))",
        params![
            file_path, session_id,
            project.map(|p| &p.key), project.map(|p| &p.path), project.map(|p| &p.title),
        ],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn usage_projects_complete(conn: &Connection) -> bool {
    get_meta_i64(conn, PROJECT_BACKFILL_COMPLETE) == Some(1)
}

fn backfill_usage_projects(conn: &Connection) -> Result<ProjectBackfillStatus, String> {
    if usage_projects_complete(conn) {
        return Ok(ProjectBackfillStatus::AlreadyComplete);
    }
    let end = match get_meta_i64(conn, PROJECT_BACKFILL_END) {
        Some(end) => end,
        None => {
            let end: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(rowid),0) FROM session_log_sync",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            set_meta(conn, PROJECT_BACKFILL_END, &end.to_string())?;
            end
        }
    };
    let cursor = get_meta_i64(conn, PROJECT_BACKFILL_CURSOR).unwrap_or(0);
    let batch = {
        let mut statement = conn
            .prepare(
                "SELECT s.rowid,s.file_path,p.file_path IS NOT NULL
                 FROM session_log_sync s LEFT JOIN session_usage_projects p USING(file_path)
                 WHERE s.rowid>?1 AND s.rowid<=?2 ORDER BY s.rowid LIMIT ?3",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![cursor, end, INSERT_BATCH_SIZE as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    if batch.is_empty() {
        set_meta(conn, PROJECT_BACKFILL_COMPLETE, "1")?;
        return Ok(ProjectBackfillStatus::Completed);
    }

    let started = std::time::Instant::now();
    let mut next = cursor;
    let mut updates = Vec::new();
    let mut bytes = 0;
    for (rowid, file_path, indexed) in batch {
        if !indexed {
            let path = Path::new(&file_path);
            let project = match read_usage_project(path) {
                Ok((project, consumed)) => {
                    bytes += consumed;
                    Some(project)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    bytes += PROJECT_METADATA_LIMIT + 1;
                    eprintln!(
                        "[CODEX-SESSION-USAGE] 项目索引回填跳过 {}: {error}",
                        path.display()
                    );
                    None
                }
            };
            let session_id: String = conn
                .query_row(
                    "SELECT COALESCE(
                    (SELECT session_id FROM session_usage_events WHERE file_path=?1 LIMIT 1),
                    (SELECT session_id FROM session_rewrite_events WHERE file_path=?1 LIMIT 1),'')",
                    [&file_path],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            updates.push((file_path, session_id, project));
        }
        next = rowid;
        if bytes + PROJECT_METADATA_LIMIT >= BATCH_BYTES || started.elapsed() >= BATCH_TIME {
            break;
        }
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    for (file_path, session_id, project) in updates {
        // A different process might have published fresh metadata during the scan.
        if tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_log_sync WHERE file_path=?1)
                 AND NOT EXISTS(SELECT 1 FROM session_usage_projects WHERE file_path=?1)",
                [&file_path],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?
        {
            save_usage_project(&tx, &file_path, &session_id, project.as_ref())?;
        }
    }
    set_meta(&tx, PROJECT_BACKFILL_CURSOR, &next.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(ProjectBackfillStatus::Pending)
}
