//! Codex session usage adapter for desktop instance discovery and pricing.
//! Parsing, rebuilds, indexed cursors, and cached reports live in `cockpit-session-usage`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cockpit_session_usage::SessionUsageStore;
pub use cockpit_session_usage::{
    CodexSessionUsageCursor, CodexSessionUsagePage, CodexSessionUsageQuery,
    CodexSessionUsageReport, CodexSessionUsageSyncResult, UsageInstance,
};

use crate::modules::{account, codex_instance};

#[path = "codex_session_usage_performance.rs"]
mod performance;

const DEFAULT_INSTANCE_ID: &str = "__default__";
const DEFAULT_INSTANCE_NAME: &str = "默认实例";
const DB_FILE_NAME: &str = "codex_session_usage.sqlite";
static SYNC_LOCK: Mutex<Option<CleanSync>> = Mutex::new(None);
const RECENT_SCAN_REUSE_WINDOW: Duration = Duration::from_millis(2500);

struct CleanSync {
    db_path: PathBuf,
    instances: Vec<UsageInstance>,
    finished_at: Instant,
}

impl CleanSync {
    fn covers(&self, db_path: &Path, instances: &[UsageInstance], wait_started: Instant) -> bool {
        self.db_path == db_path
            && self.instances == instances
            && (self.finished_at >= wait_started
                || self.finished_at.elapsed() <= RECENT_SCAN_REUSE_WINDOW)
    }
}
#[cfg(not(test))]
const USAGE_PROJECTS_UPDATED: &str = "codex-session-usage-projects-updated";

fn usage_db_path() -> Result<PathBuf, String> {
    Ok(account::get_data_dir()?.join(DB_FILE_NAME))
}

pub fn lookup_cached_rollout_token_stats(
    rollout_paths: &[PathBuf],
) -> HashMap<PathBuf, (u64, u64, u64)> {
    if rollout_paths.is_empty() {
        return HashMap::new();
    }
    let Ok(path) = usage_db_path() else {
        return HashMap::new();
    };
    SessionUsageStore::open_path(path).lookup_cached_rollout_token_stats(rollout_paths)
}

fn usage_store(path: &Path) -> SessionUsageStore {
    #[cfg(not(test))]
    {
        let maintenance_path = path.to_path_buf();
        schedule_project_backfill(path.to_path_buf());
        crate::modules::background_maintenance::schedule(
            format!("session-rollup:{}", path.display()),
            move || {
                let Ok(_guard) = SYNC_LOCK.try_lock() else {
                    return Ok(false);
                };
                SessionUsageStore::open_path(maintenance_path.clone()).maintenance_batch()
            },
        );
    }
    SessionUsageStore::open_path(path.to_path_buf())
}

#[cfg(not(test))]
fn schedule_project_backfill(path: PathBuf) {
    use cockpit_session_usage::ProjectBackfillStatus;
    crate::modules::background_maintenance::schedule(
        format!("session-usage-projects:{}", path.display()),
        move || {
            let Ok(_guard) = SYNC_LOCK.try_lock() else {
                return Ok(false);
            };
            match SessionUsageStore::open_path(path.clone()).project_backfill_batch()? {
                ProjectBackfillStatus::Pending => Ok(false),
                ProjectBackfillStatus::AlreadyComplete => Ok(true),
                ProjectBackfillStatus::Completed => {
                    if let Some(app) = crate::get_app_handle() {
                        use tauri::Emitter;
                        let _ = app.emit(USAGE_PROJECTS_UPDATED, ());
                    }
                    Ok(true)
                }
            }
        },
    );
}

fn collect_usage_instances() -> Result<Vec<UsageInstance>, String> {
    let mut instances = Vec::new();
    let default_dir = codex_instance::get_default_codex_home()?;
    let store = codex_instance::load_instance_store()?;
    instances.push(UsageInstance {
        id: DEFAULT_INSTANCE_ID.to_string(),
        name: DEFAULT_INSTANCE_NAME.to_string(),
        data_dir: default_dir,
    });
    for instance in store.instances {
        let user_data_dir = instance.user_data_dir.trim();
        if user_data_dir.is_empty() {
            continue;
        }
        instances.push(UsageInstance {
            id: instance.id,
            name: instance.name,
            data_dir: PathBuf::from(user_data_dir),
        });
    }
    Ok(instances)
}

fn price_usage(
    model: &str,
    usage: &cockpit_session_usage::CodexSessionUsagePricingGroup,
) -> Option<f64> {
    crate::modules::codex_local_access::try_estimate_model_token_cost_usd_for_service_tier(
        model,
        usage.service_tier.as_deref(),
        usage.context_input_tokens,
        usage.input_tokens,
        usage.cached_input_tokens,
        usage.output_tokens,
    )
}

pub fn apply_report_cost(report: &mut CodexSessionUsageReport) {
    for session in report.session_tokens.iter_mut().flatten() {
        session.apply_cost(price_usage);
    }
    for row in report
        .by_day
        .iter_mut()
        .chain(&mut report.by_hour)
        .chain(&mut report.by_plan)
        .chain(&mut report.by_instance)
        .chain(&mut report.by_project)
    {
        row.apply_cost(price_usage);
    }
    report.totals.estimated_cost_usd = report.by_model.iter_mut().fold(0.0, |sum, row| {
        row.apply_cost(price_usage);
        sum + row.estimated_cost_usd.unwrap_or(0.0)
    });
}

pub fn query_session_usage_requests(
    query: CodexSessionUsageQuery,
    cursor: Option<CodexSessionUsageCursor>,
) -> Result<CodexSessionUsagePage, String> {
    let store = usage_store(&usage_db_path()?);
    let instances = collect_usage_instances()?;
    let mut page = store.query_requests(&query, cursor.as_ref(), &instances)?;
    page.apply_cost(price_usage);
    performance::attach_gateway_request_performance(&mut page.rows);
    Ok(page)
}

pub fn query_session_usage(
    query: CodexSessionUsageQuery,
) -> Result<CodexSessionUsageReport, String> {
    let store = usage_store(&usage_db_path()?);
    let instances = collect_usage_instances()?;
    let mut report = store.query(&query, &instances)?;
    apply_report_cost(&mut report);
    Ok(report)
}

pub fn sync_session_usage(
    rebuild: bool,
    query: CodexSessionUsageQuery,
) -> Result<CodexSessionUsageSyncResult, String> {
    let wait_started = Instant::now();
    let mut last_clean = if rebuild {
        SYNC_LOCK
            .try_lock()
            .map_err(|_| crate::modules::background_maintenance::busy_message())?
    } else {
        SYNC_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    let db_path = usage_db_path()?;
    let store = usage_store(&db_path);
    let instances = collect_usage_instances()?;
    let reuse = !rebuild
        && db_path.is_file()
        && last_clean
            .as_ref()
            .is_some_and(|scan| scan.covers(&db_path, &instances, wait_started));
    let mut result = if reuse {
        CodexSessionUsageSyncResult::default()
    } else {
        *last_clean = None;
        let result = store.sync_with_batch_control(rebuild, &instances, || loop {
            if crate::modules::app_lifecycle::is_shutdown_started() {
                return None;
            }
            if let Some(resource) = crate::modules::background_maintenance::try_resource() {
                return Some(resource);
            }
            std::thread::sleep(Duration::from_millis(150));
        })?;
        if result.errors.is_empty()
            && result.deferred_files == 0
            && !crate::modules::app_lifecycle::is_shutdown_started()
        {
            *last_clean = Some(CleanSync {
                db_path,
                instances: instances.clone(),
                finished_at: Instant::now(),
            });
        }
        result
    };
    drop(last_clean);
    let mut report = store.query(&query, &instances)?;
    apply_report_cost(&mut report);
    result.report = Some(report);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_sync_reuse_is_scoped_and_allows_scans_completed_during_a_wait() {
        let path = PathBuf::from("usage.sqlite");
        let instances = vec![UsageInstance {
            id: "i".into(),
            name: "Instance".into(),
            data_dir: PathBuf::from("profile"),
        }];
        let now = Instant::now();
        let finished_at = now - Duration::from_secs(3);
        let scan = CleanSync {
            db_path: path.clone(),
            instances: instances.clone(),
            finished_at,
        };
        let waiting_since = now - Duration::from_secs(4);
        assert!(scan.covers(&path, &instances, waiting_since));
        assert!(!scan.covers(&path, &instances, now));
        assert!(!scan.covers(Path::new("other.sqlite"), &instances, waiting_since));
        assert!(!scan.covers(&path, &[], waiting_since));
    }
}
