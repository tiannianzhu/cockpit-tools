use std::sync::{Arc, RwLock};

static USAGE_REPORT_CACHE: RwLock<Option<Arc<UsageReportSnapshot>>> = RwLock::new(None);

struct UsageReportSnapshot {
    db_path: PathBuf,
    generation: String,
    timezone: (Option<String>, i32, Option<std::ffi::OsString>),
    query: CodexSessionUsageQuery,
    breakdowns: UsageBreakdowns,
    model_options: Vec<CodexSessionUsageInstanceOption>,
    project_options: Vec<CodexSessionUsageInstanceOption>,
    session_tokens: Vec<CodexSessionTokenStats>,
    files_tracked: u64,
    event_count: u64,
}

impl UsageReportSnapshot {
    fn cacheable(&self) -> bool {
        const MAX_ROWS: usize = 8192;
        const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
        let plans = self.query.usage_plans.as_deref().unwrap_or_default();
        let mut entries = plans.len();
        let mut bytes = self.db_path.as_os_str().len()
            + plans.iter().map(String::len).sum::<usize>()
            + [
                &self.query.instance_id,
                &self.query.model,
                &self.query.project_key,
                &self.query.session_id,
            ]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum::<usize>();
        for row in self
            .breakdowns
            .by_model
            .iter()
            .chain(&self.breakdowns.by_plan)
            .chain(&self.breakdowns.by_instance)
            .chain(&self.breakdowns.by_project)
            .chain(&self.breakdowns.by_day)
            .chain(&self.breakdowns.by_hour)
            .chain(
                self.session_tokens
                    .iter()
                    .flat_map(|session| &session.by_model),
            )
        {
            entries += 1 + row.pricing_usage.len();
            bytes += row.key.len() + row.label.len();
            for pricing in &row.pricing_usage {
                bytes += pricing.model.as_ref().map_or(0, String::len);
                bytes += pricing.service_tier.as_ref().map_or(0, String::len);
            }
            if entries > MAX_ROWS || bytes > MAX_TEXT_BYTES {
                return false;
            }
        }

        entries +=
            self.session_tokens.len() + self.model_options.len() + self.project_options.len();
        bytes += self
            .session_tokens
            .iter()
            .map(|session| session.session_id.len())
            .sum::<usize>();
        bytes += self
            .model_options
            .iter()
            .chain(&self.project_options)
            .map(|option| option.id.len() + option.name.len())
            .sum::<usize>();
        entries <= MAX_ROWS && bytes <= MAX_TEXT_BYTES
    }
}

fn ensure_usage_report_cache(conn: &Connection) -> Result<(), String> {
    let initialized: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='session_usage_report_revision')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if initialized {
        return Ok(());
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_usage_report_revision (
            id INTEGER PRIMARY KEY CHECK(id=1), generation BLOB NOT NULL
         );
         INSERT OR IGNORE INTO session_usage_report_revision VALUES(1,randomblob(16));",
    )
    .map_err(|error| error.to_string())?;
    // Track the inputs to published reports in the transaction that changes
    // them. This also covers writes by the CLI and an interrupted import.
    for (table, operations) in [
        ("session_usage_events", &["INSERT", "UPDATE", "DELETE"][..]),
        (
            "session_rewrite_events",
            &["INSERT", "UPDATE", "DELETE"][..],
        ),
        ("session_rewrite_state", &["INSERT", "UPDATE", "DELETE"][..]),
        (
            "session_usage_projects",
            &["INSERT", "UPDATE", "DELETE"][..],
        ),
        ("session_log_sync", &["INSERT", "DELETE"][..]),
    ] {
        for operation in operations {
            tx.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS {table}_report_{operation}
                 AFTER {operation} ON {table} BEGIN
                    UPDATE session_usage_report_revision SET generation=randomblob(16) WHERE id=1;
                 END;",
            ))
            .map_err(|error| error.to_string())?;
        }
    }
    tx.commit().map_err(|error| error.to_string())
}

impl SessionUsageStore {
    fn read_usage_report(
        &self,
        conn: &Connection,
        query: &CodexSessionUsageQuery,
        report_cache: &RwLock<Option<Arc<UsageReportSnapshot>>>,
    ) -> Result<Arc<UsageReportSnapshot>, String> {
        // This first read pins the same SQLite snapshot used for all report
        // sections and live sync metadata.
        let generation: String = conn
            .query_row(
                "SELECT hex(generation) FROM session_usage_report_revision WHERE id=1",
                [],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let timezone = (
            iana_time_zone::get_timezone().ok(),
            Local::now().offset().local_minus_utc(),
            std::env::var_os("TZ"),
        );
        if let Ok(cache) = report_cache.read() {
            if let Some(snapshot) = cache.as_ref().filter(|snapshot| {
                snapshot.db_path == self.db_path
                    && snapshot.generation == generation
                    && snapshot.timezone == timezone
                    && snapshot.query == *query
            }) {
                return Ok(Arc::clone(snapshot));
            }
        }

        let rollup_source = session_report_source(
            conn,
            query.from_timestamp.unwrap_or(0),
            query.to_timestamp.unwrap_or(i64::MAX / 2),
        );
        let source = if query.include_projects || query.project_key.is_some() {
            with_usage_projects(&rollup_source)
        } else {
            rollup_source.clone()
        };
        let (where_sql, params) = usage_filters(query);
        let include_hour = query
            .from_timestamp
            .zip(query.to_timestamp)
            .is_some_and(|(from, to)| (0..=48 * 3600).contains(&to.saturating_sub(from)));
        let breakdowns = query_usage_breakdowns(
            conn,
            &source,
            &where_sql,
            &params,
            query.include_projects,
            include_hour,
        )?;
        let has_dimension_filter =
            query.model.is_some() || query.project_key.is_some() || query.session_id.is_some();
        let (model_options, project_options) = if query.include_projects && has_dimension_filter {
            usage_filter_options(conn, query, &rollup_source)?
        } else {
            (
                usage_options(&breakdowns.by_model),
                usage_options(&breakdowns.by_project),
            )
        };
        let files_tracked = conn
            .query_row("SELECT COUNT(*) FROM session_log_sync", [], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?;
        let lifetime_source = session_report_source(conn, 0, i64::MAX / 2);
        let (session_tokens, event_count) = query_session_tokens(conn, &lifetime_source)?;
        let snapshot = Arc::new(UsageReportSnapshot {
            db_path: self.db_path.clone(),
            generation,
            timezone,
            query: query.clone(),
            breakdowns,
            model_options,
            project_options,
            session_tokens,
            files_tracked,
            event_count,
        });
        if snapshot.cacheable() {
            if let Ok(mut cache) = report_cache.write() {
                *cache = Some(Arc::clone(&snapshot));
            }
        }
        Ok(snapshot)
    }
}
