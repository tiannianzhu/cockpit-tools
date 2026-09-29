use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use cockpit_session_usage::rollout;
pub(crate) use cockpit_session_usage::read_token_stats_from_rollout_uncached;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::modules::{self, codex_session_rollout_reader as rollout_reader};

const DEFAULT_INSTANCE_ID: &str = "__default__";
const DEFAULT_INSTANCE_NAME: &str = "默认实例";
const SESSION_INDEX_FILE: &str = "session_index.jsonl";
const SESSION_DIRS: [&str; 2] = ["sessions", "archived_sessions"];
const SESSION_TRASH_ROOT_DIR: &str = "cockpit-tools-codex-session-trash";
const SESSION_EXPORT_KIND: &str = "codex-session-export";
const SESSION_EXPORT_VERSION: u32 = 1;
pub const SESSION_TRANSFER_PROGRESS_EVENT: &str = "codex:session-transfer-progress";
const ROLLOUT_ACTIVITY_READ_CHUNK_BYTES: usize = 64 * 1024;
const ROLLOUT_ACTIVITY_MAX_SCAN_BYTES: u64 = 4 * 1024 * 1024;
const CONTENT_SEARCH_READ_CHUNK_BYTES: usize = 64 * 1024;
const CONTENT_SEARCH_CACHE_MAX_ENTRIES: usize = 512;

static TOKEN_STATS_CACHE: LazyLock<Mutex<HashMap<PathBuf, TokenStatsCacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SESSION_ROLLOUT_PATH_CACHE: LazyLock<Mutex<HashMap<String, CachedRolloutPath>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CONTENT_SEARCH_CACHE: LazyLock<Mutex<HashMap<ContentSearchCacheKey, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionLocation {
    pub instance_id: String,
    pub instance_name: String,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionRecord {
    pub archived: bool,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    /// 官方客户端项目名；前端分组标题优先使用它，缺失时回退到目录名。
    pub project_name: Option<String>,
    pub updated_at: Option<i64>,
    pub location_count: usize,
    pub locations: Vec<CodexSessionLocation>,
    /// conversation | external | subagent | attached — vertical slice of #1510
    #[serde(default = "default_session_kind")]
    pub session_kind: String,
    pub parent_thread_id: Option<String>,
}

fn default_session_kind() -> String {
    "conversation".to_string()
}

// New indexes expose the parent directly. Rollouts also need the explicit
// attachment marker: ordinary forks share history but remain independent.
fn attached_parent(payload: &JsonValue) -> Option<&str> {
    payload.get("attached_thread_parent_id")
        .or_else(|| payload.get("attachedThreadParentId"))
        .or_else(|| {
            if payload.get("attached_thread")?.as_bool()? {
                payload.get("forked_from_id")
            } else {
                None
            }
        })
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// Classify from Codex session metadata, never from user-authored titles or paths.
fn classify_session_kind(meta: &JsonValue) -> String {
    let payload = meta.get("payload").unwrap_or(meta);
    if attached_parent(payload).is_some() {
        return "attached".to_string();
    }
    let source = payload.get("source");
    if source
        .and_then(|value| value.get("subAgent").or_else(|| value.get("subagent")))
        .is_some()
        || source.and_then(JsonValue::as_str) == Some("subagent")
    {
        return "subagent".to_string();
    }
    if source.and_then(JsonValue::as_str) == Some("exec") {
        return "external".to_string();
    }
    "conversation".to_string()
}

/// Only the official thread relation is authoritative; names and fork history are not parents.
fn parent_thread_id(meta: &JsonValue) -> Option<String> {
    let payload = meta.get("payload").unwrap_or(meta);
    if let Some(parent) = attached_parent(payload) {
        return Some(parent.to_string());
    }
    let direct = payload.get("parentThreadId")
        .or_else(|| payload.get("parent_thread_id"))
        .and_then(JsonValue::as_str);
    let nested = payload
        .get("source")
        .and_then(|source| {
            source
                .get("subAgent")
                .filter(|value| value.is_object())
                .or_else(|| source.get("subagent"))
        })
        .and_then(|agent| {
            agent
                .get("thread_spawn")
                .or_else(|| agent.get("threadSpawn"))
        })
        .and_then(|spawn| {
            spawn
                .get("parent_thread_id")
                .or_else(|| spawn.get("parentThreadId"))
        })
        .and_then(JsonValue::as_str);
    direct
        .filter(|id| !id.trim().is_empty())
        .or(nested)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionTokenStats {
    pub session_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionTrashSummary {
    pub requested_session_count: usize,
    pub trashed_session_count: usize,
    pub trashed_instance_count: usize,
    /// 运行中、删除后可能需要在客户端刷新才可见的实例数。
    pub running_instance_count: usize,
    pub trash_dirs: Vec<String>,
    pub failures: Vec<String>,
    /// 后端兜底文案：前端用翻译键组装提示，键不可用时回退到该文案。
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexTrashedSessionLocation {
    pub instance_id: String,
    pub instance_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexTrashedSessionRecord {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub deleted_at: Option<i64>,
    pub size_bytes: u64,
    pub location_count: usize,
    pub locations: Vec<CodexTrashedSessionLocation>,
    pub parent_thread_id: Option<String>,
    pub session_kind: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionRestoreSummary {
    pub requested_session_count: usize,
    pub restored_session_count: usize,
    pub restored_instance_count: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionTrashDeleteSummary {
    pub requested_session_count: usize,
    pub deleted_session_count: usize,
    pub deleted_entry_count: usize,
    pub freed_size_bytes: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionExportSummary {
    pub requested_session_count: usize,
    pub exported_session_count: usize,
    pub skipped_session_count: usize,
    pub export_path: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionExportPreview {
    pub requested_session_count: usize,
    pub exportable_session_count: usize,
    pub missing_session_count: usize,
    pub total_size_bytes: u64,
    pub items: Vec<CodexSessionExportPreviewItem>,
    pub unavailable: Vec<CodexSessionExportUnavailable>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionExportUnavailable {
    pub session_id: String,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionExportPreviewItem {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub updated_at: Option<i64>,
    pub size_bytes: u64,
    pub source_instance_id: String,
    pub source_instance_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionImportPreview {
    pub package_version: u32,
    pub exported_at: Option<String>,
    pub import_file_path: String,
    pub target_instance_id: String,
    pub target_instance_name: String,
    pub total_session_count: usize,
    pub importable_session_count: usize,
    pub items: Vec<CodexSessionImportPreviewItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionImportPreviewItem {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub updated_at: Option<i64>,
    pub size_bytes: u64,
    pub status: String,
    pub reason: Option<String>,
    pub existing_instance_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionImportSummary {
    pub requested_session_count: usize,
    pub imported_session_count: usize,
    pub skipped_session_count: usize,
    pub target_instance_id: String,
    pub target_instance_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionTransferProgress {
    pub transfer_id: String,
    pub operation: String,
    pub phase: String,
    pub current: usize,
    pub total: usize,
    pub percent: u8,
    pub current_label: Option<String>,
    pub running: bool,
}

pub(crate) type SessionTransferProgressReporter<'a> =
    &'a (dyn Fn(CodexSessionTransferProgress) + Send + Sync);

#[derive(Debug, Clone)]
pub(crate) struct SessionPackageSource {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub updated_at: Option<i64>,
    pub relative_rollout_path: String,
    pub rollout_path: PathBuf,
    pub session_index_entry: JsonValue,
    pub source_instance_id: String,
    pub source_instance_name: String,
    pub source_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct CodexSessionSearchFilter {
    pub title_query: Option<String>,
    pub content_query: Option<String>,
}

#[derive(Debug, Clone)]
struct CodexSyncInstance {
    id: String,
    name: String,
    data_dir: PathBuf,
    last_pid: Option<u32>,
}

#[derive(Debug, Clone)]
struct ThreadSnapshot {
    archived: bool,
    id: String,
    session_kind: String,
    parent_thread_id: Option<String>,
    title: String,
    cwd: String,
    /// 官方客户端可重命名的项目名（工作目录所属项目），缺失时由前端回退到目录名。
    project_name: Option<String>,
    updated_at: Option<i64>,
    rollout_path: PathBuf,
    session_index_entry: JsonValue,
    source_root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionExportManifest {
    pub(crate) kind: String,
    pub(crate) package_version: u32,
    pub(crate) exported_at: String,
    pub(crate) sessions: Vec<SessionExportManifestItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionExportManifestItem {
    pub(crate) session_id: String,
    pub(crate) title: String,
    pub(crate) cwd: String,
    pub(crate) updated_at: Option<i64>,
    pub(crate) relative_rollout_path: String,
    pub(crate) file_entry: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
    pub(crate) session_index_entry: JsonValue,
    pub(crate) source_instance: SessionExportInstance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionExportInstance {
    pub(crate) id: String,
    pub(crate) name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrashedSessionManifest {
    session_id: String,
    title: String,
    cwd: String,
    instance_id: String,
    instance_name: String,
    instance_root: PathBuf,
    original_rollout_path: PathBuf,
    relative_rollout_path: String,
    session_index_entry: JsonValue,
    deleted_at: Option<String>,
    #[serde(default)]
    parent_thread_id: Option<String>,
    #[serde(default)]
    session_kind: Option<String>,
    // Present (possibly empty) on every member of an attached tree.
    #[serde(default)]
    segments: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct TrashedSessionEntry {
    entry_dir: PathBuf,
    manifest: TrashedSessionManifest,
    trashed_rollout_path: PathBuf,
}

#[derive(Debug, Clone)]
struct TrashRoot {
    path: PathBuf,
    optional: bool,
}

#[derive(Debug, Clone)]
struct TokenStatsCacheEntry {
    file_len: u64,
    modified_at: Option<SystemTime>,
    stats: Option<(u64, u64, u64)>,
}

#[derive(Debug, Clone)]
struct CachedRolloutPath {
    path: PathBuf,
    unique_in_listing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ContentSearchCacheKey {
    rollout_path: PathBuf,
    query: String,
    file_len: u64,
    modified_at_nanos: Option<u128>,
}

/// 从 rollout JSONL 文件中读取 token 统计信息
/// 返回 (input_tokens, output_tokens, total_tokens)
fn read_token_stats_from_rollout(rollout_path: &Path) -> Option<(u64, u64, u64)> {
    let resolved_path = rollout::resolve_path(rollout_path).ok()?;
    let metadata = fs::metadata(&resolved_path).ok()?;
    if let Some(stats) = token_stats::read_cached_token_stats_from_memory(&resolved_path, &metadata) {
        return stats;
    }
    let stats = read_token_stats_from_rollout_uncached(&resolved_path, metadata.len());
    token_stats::store_token_stats_in_memory(&resolved_path, &metadata, stats);
    stats
}

fn byte_before_is_newline(file: &mut File, offset: u64) -> std::io::Result<bool> {
    if offset == 0 {
        return Ok(true);
    }

    file.seek(SeekFrom::Start(offset - 1))?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte)?;
    Ok(byte[0] == b'\n')
}

pub fn list_sessions_across_instances(
    title_query: Option<String>,
    content_query: Option<String>,
) -> Result<Vec<CodexSessionRecord>, String> {
    let filter = CodexSessionSearchFilter {
        title_query: normalize_search_query(title_query),
        content_query: normalize_content_search_query(content_query),
    };
    let instances = collect_instances()?;
    let process_entries = modules::process::collect_codex_process_entries();
    let mut session_map = HashMap::<String, CodexSessionRecord>::new();
    let mut unique_paths = HashMap::<String, Option<PathBuf>>::new();
    let has_search_filter = filter.title_query.is_some() || filter.content_query.is_some();
    let mut matched_session_ids = HashSet::<String>::new();

    for instance in &instances {
        let running = is_instance_running(instance, &process_entries);
        for snapshot in load_thread_snapshots(instance)? {
            unique_paths
                .entry(snapshot.id.clone())
                .and_modify(|path| *path = None)
                .or_insert_with(|| Some(snapshot.rollout_path.clone()));
            if !has_search_filter
                || matched_session_ids.contains(&snapshot.id)
                || matches_session_search_filter(&snapshot, &filter)?
            {
                matched_session_ids.insert(snapshot.id.clone());
            }

            let entry =
                session_map
                    .entry(snapshot.id.clone())
                    .or_insert_with(|| CodexSessionRecord {
                        archived: snapshot.archived,
                        session_id: snapshot.id.clone(),
                        title: snapshot.title.clone(),
                        cwd: snapshot.cwd.clone(),
                        project_name: snapshot.project_name.clone(),
                        updated_at: snapshot.updated_at,
                        location_count: 0,
                        locations: Vec::new(),
                        session_kind: snapshot.session_kind.clone(),
                        parent_thread_id: snapshot.parent_thread_id.clone(),
                    });

            // A session is archived only when every registered copy is archived.
            entry.archived &= snapshot.archived;
            if entry.updated_at.is_none() {
                entry.updated_at = snapshot.updated_at;
            }
            if entry.title.trim().is_empty() {
                entry.title = snapshot.title.clone();
            }
            if entry.cwd.trim().is_empty() {
                entry.cwd = snapshot.cwd.clone();
            }
            if entry.project_name.is_none() {
                entry.project_name = snapshot.project_name.clone();
            }
            if snapshot.session_kind == "attached" {
                entry.session_kind = snapshot.session_kind.clone();
            }
            if entry.parent_thread_id.is_none() {
                entry.parent_thread_id = snapshot.parent_thread_id.clone();
            }

            entry.locations.push(CodexSessionLocation {
                instance_id: instance.id.clone(),
                instance_name: instance.name.clone(),
                running,
            });
            entry.location_count = entry.locations.len();
        }
    }

    let unique_paths = unique_paths
        .into_iter()
        .filter_map(|(id, path)| {
            path.map(|path| (id, CachedRolloutPath { path, unique_in_listing: true }))
        })
        .collect();
    if let Ok(mut path_cache) = SESSION_ROLLOUT_PATH_CACHE.lock() {
        *path_cache = unique_paths;
    }

    let mut sessions = session_map
        .into_values()
        .filter(|session| !has_search_filter || matched_session_ids.contains(&session.session_id))
        .collect::<Vec<_>>();
    sessions.sort_by(|left, right| {
        right
            .updated_at
            .unwrap_or_default()
            .cmp(&left.updated_at.unwrap_or_default())
            .then_with(|| left.cwd.cmp(&right.cwd))
            .then_with(|| left.title.cmp(&right.title))
    });
    Ok(sessions)
}

fn normalize_search_query(value: Option<String>) -> Option<String> {
    value
        .map(|item| item.trim().to_lowercase())
        .filter(|item| !item.is_empty())
}

fn normalize_content_search_query(value: Option<String>) -> Option<String> {
    value
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
}

fn matches_session_search_filter(
    snapshot: &ThreadSnapshot,
    filter: &CodexSessionSearchFilter,
) -> Result<bool, String> {
    if let Some(query) = filter.title_query.as_deref() {
        if !text_contains_query(&snapshot.title, query) {
            return Ok(false);
        }
    }

    if let Some(query) = filter.content_query.as_deref() {
        if !rollout_conversation_contains_query(&snapshot.rollout_path, query)? {
            return Ok(false);
        }
    }

    Ok(true)
}

fn text_contains_query(value: &str, query: &str) -> bool {
    value.to_lowercase().contains(query)
}

fn rollout_conversation_contains_query(path: &Path, query: &str) -> Result<bool, String> {
    let cache_key = content_search_cache_key(path, query);
    if let Some(key) = cache_key.as_ref() {
        let cache = CONTENT_SEARCH_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.get(key) {
            return Ok(*cached);
        }
    }

    let matched = rollout_conversation_contains_query_uncached(path, query)?;
    if let Some(key) = cache_key {
        let mut cache = CONTENT_SEARCH_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= CONTENT_SEARCH_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(key, matched);
    }

    Ok(matched)
}

fn content_search_cache_key(path: &Path, query: &str) -> Option<ContentSearchCacheKey> {
    let resolved_path = rollout::resolve_path(path).ok()?;
    let metadata = fs::metadata(&resolved_path).ok()?;
    let modified_at_nanos = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos());

    Some(ContentSearchCacheKey {
        rollout_path: resolved_path,
        query: query.to_string(),
        file_len: metadata.len(),
        modified_at_nanos,
    })
}

fn rollout_conversation_contains_query_uncached(path: &Path, query: &str) -> Result<bool, String> {
    let physical = rollout::resolve_path(path)
        .map_err(|error| format!("打开 rollout 文件失败 ({}): {}", path.display(), error))?;
    let mut file = rollout_reader::open(&physical)
        .map_err(|error| format!("打开 rollout 文件失败 ({}): {}", physical.display(), error))?;
    let query_bytes = query.as_bytes();
    if query_bytes.is_empty() {
        return Ok(true);
    }

    let mut chunk = vec![0u8; CONTENT_SEARCH_READ_CHUNK_BYTES];
    let mut carry = Vec::<u8>::new();
    let keep_len = query_bytes.len().saturating_sub(1);

    let started = std::time::Instant::now();
    let mut decoded_bytes = 0u64;
    loop {
        let bytes_read = file
            .read(&mut chunk)
            .map_err(|error| format!("读取 rollout 文件失败 ({}): {}", path.display(), error))?;
        decoded_bytes += bytes_read as u64;
        if rollout_reader::is_compressed(&physical) && (decoded_bytes > 256 * 1024 * 1024 || started.elapsed() > Duration::from_secs(10)) {
            return Err(history_read_error("compressed rollout search exceeds bounded scan"));
        }
        if bytes_read == 0 {
            break;
        }

        let mut haystack = Vec::with_capacity(carry.len() + bytes_read);
        haystack.extend_from_slice(&carry);
        haystack.extend_from_slice(&chunk[..bytes_read]);
        if raw_bytes_contains_normalized_query(&haystack, query_bytes, query.is_ascii()) {
            return Ok(true);
        }

        if keep_len == 0 {
            carry.clear();
        } else {
            let next_carry_len = keep_len.min(haystack.len());
            carry.clear();
            carry.extend_from_slice(&haystack[haystack.len() - next_carry_len..]);
        }
    }

    Ok(false)
}

fn raw_bytes_contains_normalized_query(
    value: &[u8],
    query: &[u8],
    ascii_case_insensitive: bool,
) -> bool {
    if query.is_empty() {
        return true;
    }
    if ascii_case_insensitive {
        return ascii_case_insensitive_contains(value, query);
    }
    value.windows(query.len()).any(|window| window == query)
}

fn ascii_case_insensitive_contains(value: &[u8], query: &[u8]) -> bool {
    if query.is_empty() {
        return true;
    }
    if query.len() > value.len() {
        return false;
    }

    value.windows(query.len()).any(|window| {
        window
            .iter()
            .zip(query.iter())
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

#[path = "codex_session_preview.rs"]
pub(crate) mod preview;

#[path = "codex_session_token_stats.rs"]
mod token_stats;

pub use token_stats::get_session_token_stats_across_instances;

// thread/delete cascades through spawned agents, but refuses a parent
// with an attached conversation. Trees are built breadth-first below.
fn delete_session_trees(
    trees: &[Vec<ThreadSnapshot>],
    mut delete: impl FnMut(&[String]) -> Result<modules::codex_official_app_server::ThreadDeleteResult, String>,
) -> modules::codex_official_app_server::ThreadDeleteResult {
    use modules::codex_official_app_server::ThreadDeleteResult;
    let mut failures = Vec::new();
    let mut roots = Vec::new();
    'tree: for tree in trees {
        for side in tree.iter().rev().filter(|s| s.session_kind == "attached") {
            match delete(std::slice::from_ref(&side.id)) {
                Ok(result) if result.deleted.contains(&side.id) && rollout_is_missing(&side.rollout_path) => {
                    continue
                }
                Ok(result) => failures.extend(result.failures),
                Err(error) => failures.push(error),
            }
            failures.push(format!(
                "侧边对话 {} 删除未完成，已跳过主会话 {}",
                side.id, tree[0].id
            ));
            continue 'tree;
        }
        roots.push(tree[0].id.clone());
    }
    // Only confirmed roots enter the trash. The caller retains partial backups.
    let mut deleted = Vec::new();
    if !roots.is_empty() {
        match delete(&roots) {
            Ok(result) => {
                failures.extend(result.failures);
                deleted = result.deleted;
            }
            Err(error) => failures.push(error),
        }
    }
    ThreadDeleteResult { deleted, failures }
}

pub fn move_sessions_to_trash_across_instances(
    session_ids: Vec<String>,
) -> Result<CodexSessionTrashSummary, String> {
    let requested_ids = normalize_session_id_list(session_ids);
    if requested_ids.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }
    let instances = collect_instances()?;
    let process_entries = modules::process::collect_codex_process_entries();
    let mut plans = Vec::new();
    for instance in &instances {
        let known = load_thread_snapshots(instance)?;
        if let Some(child) = known.iter().find(|snapshot| {
            requested_ids.contains(&snapshot.id)
                && (snapshot.session_kind == "subagent" || snapshot.parent_thread_id.is_some())
        }) {
            return Err(format!(
                "不能单独删除侧边对话或子代理会话 {}；请删除其主会话",
                child.id
            ));
        }
        let mut trees = Vec::new();
        let mut seen = HashSet::new();
        for id in &requested_ids {
            let Some(root) = known.iter().find(|snapshot| &snapshot.id == id) else {
                continue;
            };
            seen.insert(root.id.clone());
            let mut snapshots = vec![root.clone()];
            let mut parents = HashSet::from([id.clone()]);
            loop {
                let next = known
                    .iter()
                    .filter(|snapshot| {
                        snapshot
                            .parent_thread_id
                            .as_ref()
                            .is_some_and(|parent| parents.contains(parent))
                            && !seen.contains(&snapshot.id)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if next.is_empty() {
                    break;
                }
                parents.clear();
                for snapshot in next {
                    parents.insert(snapshot.id.clone());
                    seen.insert(snapshot.id.clone());
                    snapshots.push(snapshot);
                }
            }
            trees.push(snapshots);
        }
        if !trees.is_empty() {
            plans.push((instance, trees));
        }
    }
    if plans.is_empty() {
        return Ok(CodexSessionTrashSummary {
            requested_session_count: requested_ids.len(),
            trashed_session_count: 0,
            trashed_instance_count: 0,
            running_instance_count: 0,
            trash_dirs: Vec::new(),
            failures: Vec::new(),
            message: "所选会话在当前实例集合中不存在，无需处理".to_string(),
        });
    }
    let trash_root = create_trash_root_dir()?;
    // Finish all recoverable copies before the first irreversible official delete.
    for (instance, trees) in &plans {
        if let Err(error) = backup_session_trees(instance, &trash_root, trees) {
            // This unique batch has not issued a single deletion yet.
            let _ = fs::remove_dir_all(&trash_root);
            return Err(error);
        }
    }
    let mut deleted_ids = HashSet::new();
    let mut running = 0;
    let mut completed_instances = 0;
    let mut failures = Vec::new();
    for (instance, trees) in &plans {
        let result = delete_session_trees(trees, |ids| {
            modules::codex_official_app_server::delete_threads(&instance.data_dir, ids)
        });
        failures.extend(
            result
                .failures
                .into_iter()
                .map(|error| format!("{}: {}", instance.name, error)),
        );
        if !result.deleted.is_empty() {
            completed_instances += 1;
            if is_instance_running(instance, &process_entries) {
                running += 1;
            }
        }
        let deleted = result.deleted.into_iter().collect::<HashSet<_>>();
        // Internal review agents may not participate in the official spawn cascade.
        let survivors = trees.iter()
            .filter(|tree| deleted.contains(&tree[0].id))
            .flatten().rev()
            .filter(|s| s.session_kind != "attached" && !rollout_is_missing(&s.rollout_path))
            .map(|s| s.id.clone()).collect::<Vec<_>>();
        if !survivors.is_empty() {
            match modules::codex_official_app_server::delete_threads(&instance.data_dir, &survivors) {
                Ok(result) => failures.extend(result.failures),
                Err(error) => failures.push(error),
            }
        }
        for tree in trees {
            let confirmed = deleted.contains(&tree[0].id);
            if tree.iter().any(|s| s.session_kind == "attached")
                && tree.iter().any(|s| rollout_is_missing(&s.rollout_path) != confirmed)
            {
                failures.push(format!("{} 删除未全部确认，整组备份保留供排查：{}", tree[0].id, trash_root.display()));
                continue;
            }
            for snapshot in tree {
                let entry = trash_root.join(format!(
                    "{}--{}",
                    sanitize_for_file_name(&instance.id),
                    sanitize_for_file_name(&snapshot.id)
                ));
                let removed = confirmed && rollout_is_missing(&snapshot.rollout_path);
                if removed {
                    deleted_ids.insert(snapshot.id.clone());
                }
                if let Err(error) = finish_delete_backup(&entry, removed) {
                    failures.push(format!("{}: {}", snapshot.id, error));
                }
            }
        }
    }

    Ok(CodexSessionTrashSummary {
        requested_session_count: requested_ids.len(),
        trashed_session_count: deleted_ids.len(),
        trashed_instance_count: completed_instances,
        running_instance_count: running,
        trash_dirs: vec![trash_root.to_string_lossy().to_string()],
        failures,
        message: format!(
            "已备份并通过官方 Codex 删除 {} 条会话（含侧边对话和子代理）",
            deleted_ids.len()
        ),
    })
}

pub fn list_trashed_sessions_across_instances() -> Result<Vec<CodexTrashedSessionRecord>, String> {
    let entries = load_trash_entries()?;
    let mut session_map = HashMap::<String, CodexTrashedSessionRecord>::new();

    for entry in entries {
        let deleted_at = parse_deleted_at(entry.manifest.deleted_at.as_deref());
        let record = session_map
            .entry(entry.manifest.session_id.clone())
            .or_insert_with(|| CodexTrashedSessionRecord {
                session_id: entry.manifest.session_id.clone(),
                title: entry.manifest.title.clone(),
                cwd: entry.manifest.cwd.clone(),
                deleted_at,
                size_bytes: 0,
                location_count: 0,
                locations: Vec::new(),
                parent_thread_id: entry.manifest.parent_thread_id.clone(),
                session_kind: entry.manifest.session_kind.clone(),
            });

        if deleted_at.unwrap_or_default() > record.deleted_at.unwrap_or_default() {
            record.deleted_at = deleted_at;
        }
        if record.title.trim().is_empty() {
            record.title = entry.manifest.title.clone();
        }
        if record.cwd.trim().is_empty() {
            record.cwd = entry.manifest.cwd.clone();
        }
        if record.parent_thread_id.is_none() {
            record.parent_thread_id = entry.manifest.parent_thread_id.clone();
        }
        if record.session_kind.is_none() {
            record.session_kind = entry.manifest.session_kind.clone();
        }

        record.locations.push(CodexTrashedSessionLocation {
            instance_id: entry.manifest.instance_id.clone(),
            instance_name: entry.manifest.instance_name.clone(),
        });
        record.location_count = record.locations.len();
        record.size_bytes = record
            .size_bytes
            .saturating_add(calculate_path_size(&entry.entry_dir).unwrap_or(0));
    }

    let mut sessions = session_map.into_values().collect::<Vec<_>>();
    sessions.sort_by(|left, right| {
        right
            .deleted_at
            .unwrap_or_default()
            .cmp(&left.deleted_at.unwrap_or_default())
            .then_with(|| left.cwd.cmp(&right.cwd))
            .then_with(|| left.title.cmp(&right.title))
    });
    Ok(sessions)
}

pub fn delete_trashed_sessions_across_instances(
    session_ids: Vec<String>,
) -> Result<CodexSessionTrashDeleteSummary, String> {
    let requested_ids = session_ids
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect::<HashSet<_>>();
    if requested_ids.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }

    let all_entries = load_trash_entries()?;
    reject_selected_trashed_children(&all_entries, &requested_ids)?;
    let entries = select_trash_family_entries(&all_entries, &requested_ids);

    if entries.is_empty() {
        return Ok(CodexSessionTrashDeleteSummary {
            requested_session_count: requested_ids.len(),
            deleted_session_count: 0,
            deleted_entry_count: 0,
            freed_size_bytes: 0,
            message: "所选会话在废纸篓中不存在，无需删除".to_string(),
        });
    }

    let (deleted_session_ids, deleted_entry_count, freed_size_bytes) =
        delete_trash_entries(&entries)?;
    Ok(CodexSessionTrashDeleteSummary {
        requested_session_count: requested_ids.len(),
        deleted_session_count: deleted_session_ids.len(),
        deleted_entry_count,
        freed_size_bytes,
        message: format!(
            "已永久删除 {} 条废纸篓会话，释放约 {}",
            deleted_session_ids.len(),
            format_bytes(freed_size_bytes)
        ),
    })
}

pub fn empty_session_trash_across_instances() -> Result<CodexSessionTrashDeleteSummary, String> {
    // Only purge confirmed entries. A pending backup may be the only copy
    // of a side conversation if the subsequent parent deletion failed.
    let entries = load_trash_entries()?;
    let (requested_session_ids, deleted_entry_count, freed_size_bytes) =
        delete_trash_entries(&entries)?;
    Ok(CodexSessionTrashDeleteSummary {
        requested_session_count: requested_session_ids.len(),
        deleted_session_count: requested_session_ids.len(),
        deleted_entry_count,
        freed_size_bytes,
        message: if entries.is_empty() {
            "废纸篓为空，无需清理".to_string()
        } else {
            format!(
                "已清空 Codex 会话废纸篓，永久删除 {} 条会话，释放约 {}",
                requested_session_ids.len(),
                format_bytes(freed_size_bytes)
            )
        },
    })
}

fn reject_selected_trashed_children(
    entries: &[TrashedSessionEntry],
    requested_ids: &HashSet<String>,
) -> Result<(), String> {
    if let Some(child) = entries.iter().find(|entry| {
        requested_ids.contains(&entry.manifest.session_id)
            && (entry.manifest.parent_thread_id.is_some()
                || matches!(entry.manifest.session_kind.as_deref(), Some("subagent" | "attached")))
    }) {
        return Err(format!(
            "不能单独操作侧边对话或子代理会话 {}；请选择其主会话",
            child.manifest.session_id
        ));
    }
    Ok(())
}

/// Expand a selected root only through explicit parent links in its own trash batch and instance.
/// Older manifests have no parent metadata and remain individually restorable.
fn select_trash_family_entries(
    entries: &[TrashedSessionEntry],
    requested_ids: &HashSet<String>,
) -> Vec<TrashedSessionEntry> {
    let mut selected = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| requested_ids.contains(&entry.manifest.session_id))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let mut seen = selected.iter().copied().collect::<HashSet<_>>();
    let mut changed = true;
    while changed {
        changed = false;
        for (index, candidate) in entries.iter().enumerate() {
            if seen.contains(&index) {
                continue;
            }
            let Some(parent_id) = candidate.manifest.parent_thread_id.as_deref() else {
                continue;
            };
            if selected.iter().any(|parent_index| {
                let parent = &entries[*parent_index];
                parent.manifest.session_id == parent_id
                    && parent.entry_dir.parent() == candidate.entry_dir.parent()
                    && parent.manifest.instance_id == candidate.manifest.instance_id
                    && parent.manifest.instance_root == candidate.manifest.instance_root
            }) {
                seen.insert(index);
                selected.push(index);
                changed = true;
            }
        }
    }
    // Insertion order keeps every parent before the children that reference it.
    selected.into_iter().map(|index| entries[index].clone()).collect()
}

pub fn restore_sessions_from_trash_across_instances(
    session_ids: Vec<String>,
) -> Result<CodexSessionRestoreSummary, String> {
    let requested_ids = session_ids
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect::<HashSet<_>>();
    if requested_ids.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }

    let all_entries = load_trash_entries()?;
    reject_selected_trashed_children(&all_entries, &requested_ids)?;
    let mut entries = select_trash_family_entries(&all_entries, &requested_ids);

    if entries.is_empty() {
        return Ok(CodexSessionRestoreSummary {
            requested_session_count: requested_ids.len(),
            restored_session_count: 0,
            restored_instance_count: 0,
            message: "所选会话在废纸篓中不存在，无需恢复".to_string(),
        });
    }

    // Keep legacy archive ordering for old backups. Attached histories must
    // be registered parent-first even when only the child was archived.
    let attached = entries.iter().any(|e| e.manifest.segments.is_some());
    if !attached {
        entries.sort_by_key(|entry| {
            !Path::new(&entry.manifest.relative_rollout_path).starts_with("archived_sessions")
        });
    }

    let instances = collect_instances()?;
    let process_entries = modules::process::collect_codex_process_entries();
    let running_instance_ids = instances
        .iter()
        .filter(|instance| is_instance_running(instance, &process_entries))
        .map(|instance| instance.id.clone())
        .collect::<HashSet<_>>();

    let mut restored_session_ids = HashSet::new();
    let mut restored_instance_ids = HashSet::new();

    for entry in &entries {
        restore_trashed_session_entry(entry)?;
        restored_session_ids.insert(entry.manifest.session_id.clone());
        restored_instance_ids.insert(entry.manifest.instance_id.clone());
    }

    // Keep attached trees selectable for retry until every child succeeds.
    for entry in entries.iter().filter(|e| e.manifest.segments.is_some()) {
        cleanup_restored_entry(entry);
    }
    let restored_running_instance = restored_instance_ids
        .iter()
        .any(|instance_id| running_instance_ids.contains(instance_id));
    let message = if restored_running_instance {
        format!(
            "已恢复 {} 条会话，并已通过官方 Codex 确认恢复；运行中的实例可能需要刷新或重启后显示",
            restored_session_ids.len()
        )
    } else {
        format!(
            "已恢复 {} 条会话，并已通过官方 Codex 确认恢复",
            restored_session_ids.len()
        )
    };

    Ok(CodexSessionRestoreSummary {
        requested_session_count: requested_ids.len(),
        restored_session_count: restored_session_ids.len(),
        restored_instance_count: restored_instance_ids.len(),
        message,
    })
}

pub fn preview_session_export(
    session_ids: Vec<String>,
) -> Result<CodexSessionExportPreview, String> {
    let requested_ids = normalize_session_id_list(session_ids);
    if requested_ids.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }

    let selected_entries = collect_export_session_sources(&requested_ids)?;
    let missing_session_count = requested_ids.len().saturating_sub(selected_entries.len());
    let staging = tempfile::tempdir().map_err(|error| history_read_error(&error.to_string()))?;
    let mut catalog = portable_history::Catalog::default();
    let mut items = Vec::with_capacity(selected_entries.len());
    let mut unavailable = Vec::new();
    let mut total_size_bytes = 0u64;

    for (number, mut source) in selected_entries.into_iter().enumerate() {
        let root = staging.path().join(number.to_string());
        if let Err(reason) = prepare_export_session_source(&mut source, root.clone(), &mut catalog) {
            let _ = fs::remove_dir_all(root);
            unavailable.push(CodexSessionExportUnavailable {
                session_id: source.session_id,
                title: source.title,
                reason,
            });
            continue;
        }
        let size_bytes = fs::metadata(&source.rollout_path)
            .map_err(|error| {
                format!(
                    "读取会话文件大小失败 ({}): {}",
                    source.rollout_path.display(),
                    error
                )
            })?
            .len();
        total_size_bytes = total_size_bytes.saturating_add(size_bytes);
        items.push(CodexSessionExportPreviewItem {
            session_id: source.session_id.clone(),
            title: source.title.clone(),
            cwd: source.cwd.clone(),
            updated_at: source.updated_at,
            size_bytes,
            source_instance_id: source.source_instance_id.clone(),
            source_instance_name: source.source_instance_name.clone(),
        });
        fs::remove_dir_all(root).map_err(|error| history_read_error(&error.to_string()))?;
    }

    Ok(CodexSessionExportPreview {
        requested_session_count: requested_ids.len(),
        exportable_session_count: items.len(),
        missing_session_count,
        total_size_bytes,
        items,
        unavailable,
    })
}

pub fn export_sessions(
    session_ids: Vec<String>,
    export_path: String,
    transfer_id: Option<String>,
    progress_reporter: Option<SessionTransferProgressReporter<'_>>,
) -> Result<CodexSessionExportSummary, String> {
    let requested_ids = normalize_session_id_list(session_ids);
    if requested_ids.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }
    let sources = collect_export_session_sources(&requested_ids)?;
    export_session_package(
        sources,
        requested_ids.len(),
        export_path,
        transfer_id,
        progress_reporter,
    )
}

pub(crate) fn export_session_package(
    sources: Vec<SessionPackageSource>,
    requested_count: usize,
    export_path: String,
    transfer_id: Option<String>,
    progress_reporter: Option<SessionTransferProgressReporter<'_>>,
) -> Result<CodexSessionExportSummary, String> {
    emit_session_transfer_progress(
        progress_reporter,
        transfer_id.as_deref(),
        "export",
        "collect",
        0,
        requested_count,
        None,
        true,
    );
    let (_export_staging, sources) = prepare_export_session_sources(sources)?;
    let export_path = PathBuf::from(export_path.trim());
    if export_path.as_os_str().is_empty() {
        return Err("请选择会话导出文件".to_string());
    }
    if let Some(parent) = export_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| {
                format!("创建会话导出目录失败 ({}): {}", parent.display(), error)
            })?;
        }
    }

    if sources.is_empty() {
        return Ok(CodexSessionExportSummary {
            requested_session_count: requested_count,
            exported_session_count: 0,
            skipped_session_count: requested_count,
            export_path: export_path.to_string_lossy().to_string(),
            message: "所选会话在当前实例集合中不存在，未导出任何内容".to_string(),
        });
    }

    let mut manifest_items = Vec::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        emit_session_transfer_progress(
            progress_reporter,
            transfer_id.as_deref(),
            "export",
            "hash",
            index,
            sources.len(),
            Some(source.title.clone()),
            true,
        );
        let (size_bytes, sha256) = sha256_file(&source.rollout_path)?;
        let file_entry = format!(
            "files/{:04}-{}/rollout.jsonl",
            index + 1,
            sanitize_for_file_name(&source.session_id)
        );
        manifest_items.push(SessionExportManifestItem {
            session_id: source.session_id.clone(),
            title: source.title.clone(),
            cwd: source.cwd.clone(),
            updated_at: source.updated_at,
            relative_rollout_path: source.relative_rollout_path.clone(),
            file_entry,
            size_bytes,
            sha256,
            session_index_entry: source.session_index_entry.clone(),
            source_instance: SessionExportInstance {
                id: source.source_instance_id.clone(),
                name: source.source_instance_name.clone(),
            },
        });
    }
    emit_session_transfer_progress(
        progress_reporter,
        transfer_id.as_deref(),
        "export",
        "write",
        0,
        manifest_items.len(),
        None,
        true,
    );

    let manifest = SessionExportManifest {
        kind: SESSION_EXPORT_KIND.to_string(),
        package_version: SESSION_EXPORT_VERSION,
        exported_at: Utc::now().to_rfc3339(),
        sessions: manifest_items,
    };

    write_session_export_package(
        &export_path,
        &manifest,
        &sources,
        transfer_id.as_deref(),
        progress_reporter,
    )?;
    emit_session_transfer_progress(
        progress_reporter,
        transfer_id.as_deref(),
        "export",
        "done",
        manifest.sessions.len(),
        manifest.sessions.len(),
        None,
        false,
    );

    Ok(CodexSessionExportSummary {
        requested_session_count: requested_count,
        exported_session_count: manifest.sessions.len(),
        skipped_session_count: requested_count.saturating_sub(manifest.sessions.len()),
        export_path: export_path.to_string_lossy().to_string(),
        message: format!("已导出 {} 条会话", manifest.sessions.len()),
    })
}

pub fn preview_session_import(
    import_file_path: String,
    target_instance_id: Option<String>,
) -> Result<CodexSessionImportPreview, String> {
    let import_file_path = PathBuf::from(import_file_path.trim());
    if import_file_path.as_os_str().is_empty() {
        return Err("请选择会话包文件".to_string());
    }
    let mut recovery_archive = open_session_package(&import_file_path)?;
    let manifest = read_session_export_manifest(&mut recovery_archive)?;
    let target = resolve_session_import_target(target_instance_id)?;
    let target_index = read_session_index_map(&target.data_dir)?;
    let existing_instance_names = collect_existing_session_instance_names()?;

    let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
    let duplicate_ids = manifest.duplicate_ids();
    let target_by_id = load_import_target_snapshots(&target, &manifest, &mut recovery_archive, &HashMap::new())?;
    let mut items = Vec::with_capacity(manifest.sessions.len());
    for (number, item) in manifest.sessions.iter().enumerate() {
        let mut status = "ready".to_string();
        let mut reason = None;

        let staged = staging.path().join(format!("{number}.jsonl"));
        let verified = validate_manifest_item(item).and_then(|()| {
            if duplicate_ids.contains(item.session_id.as_str()) {
                return Err(format!("duplicate session ID {}", item.session_id));
            }
            write_imported_rollout_from_archive(&mut recovery_archive, item, &staged, None)
        });
        if let Err(error) = verified {
            status = "invalid".to_string();
            reason = Some(history_read_error(&error));
        } else if let Some(existing) = target_by_id.get(&item.session_id) {
            let indexed = target_index.contains_key(&item.session_id);
            let matches = if existing.cwd != item.cwd {
                imported_rollout_matches(
                    &mut recovery_archive, item, &existing.rollout_path, Some(&existing.cwd),
                )
            } else {
                decoded_rollout_hash(&existing.rollout_path)
                    .and_then(|hash| Ok(hash == sha256_file(&staged)?))
            };
            match matches {
                Ok(true) if !indexed => {
                    // A prior publication succeeded but its index write failed.
                }
                Ok(true) => {
                    status = "duplicate".to_string();
                    reason = Some("目标实例已存在相同会话".to_string());
                }
                Ok(false) => {
                    status = "conflict".to_string();
                    reason = Some("目标实例已存在同 ID 的不同会话，已跳过避免覆盖".to_string());
                }
                Err(error) => {
                    status = "invalid".to_string();
                    reason = Some(history_read_error(&error));
                }
            }
        }
        if staged.is_file() {
            fs::remove_file(staged).map_err(|error| error.to_string())?;
        }

        items.push(CodexSessionImportPreviewItem {
            session_id: item.session_id.clone(),
            title: item.title.clone(),
            cwd: item.cwd.clone(),
            updated_at: item.updated_at,
            size_bytes: item.size_bytes,
            status,
            reason,
            existing_instance_names: existing_instance_names
                .get(&item.session_id)
                .cloned()
                .unwrap_or_default(),
        });
    }

    let importable_session_count = items.iter().filter(|item| item.status == "ready").count();
    Ok(CodexSessionImportPreview {
        package_version: manifest.package_version,
        exported_at: Some(manifest.exported_at),
        import_file_path: import_file_path.to_string_lossy().to_string(),
        target_instance_id: target.id,
        target_instance_name: target.name,
        total_session_count: items.len(),
        importable_session_count,
        items,
    })
}

pub fn import_sessions(
    import_file_path: String,
    target_instance_id: Option<String>,
    session_ids: Vec<String>,
    cwd_mappings: HashMap<String, String>,
    transfer_id: Option<String>,
    progress_reporter: Option<SessionTransferProgressReporter<'_>>,
) -> Result<CodexSessionImportSummary, String> {
    let requested_ids = normalize_session_id_list(session_ids);
    if requested_ids.is_empty() {
        return Err("请至少选择一条要导入的会话".to_string());
    }
    emit_session_transfer_progress(
        progress_reporter,
        transfer_id.as_deref(),
        "import",
        "read",
        0,
        requested_ids.len(),
        None,
        true,
    );
    let import_file_path = PathBuf::from(import_file_path.trim());
    if import_file_path.as_os_str().is_empty() {
        return Err("请选择会话包文件".to_string());
    }
    let target = resolve_session_import_target(target_instance_id)?;
    let mut archive = open_session_package(&import_file_path)?;
    let manifest = read_session_export_manifest(&mut archive)?;
    let mut selected_ids = HashSet::new();
    for item in manifest
        .sessions
        .iter()
        .filter(|item| requested_ids.contains(&item.session_id))
    {
        if !selected_ids.insert(&item.session_id) {
            return Err(history_read_error(&format!("duplicate session ID {}", item.session_id)));
        }
        validate_manifest_item(item)?;
        if let Some(target_cwd) = resolve_import_cwd_mapping(&item.cwd, &cwd_mappings) {
            if !Path::new(target_cwd).is_absolute() {
                return Err(format!("目标项目路径必须是绝对路径: {}", target_cwd));
            }
            if !Path::new(target_cwd).is_dir() {
                return Err(format!("目标项目目录不存在或无法访问: {}", target_cwd));
            }
        }
    }
    let manifest_by_id = manifest
        .sessions
        .iter()
        .map(|item| (item.session_id.clone(), item.clone()))
        .collect::<HashMap<_, _>>();

    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let mut mapped_threads = Vec::new();
    let mut metadata_warning = None;

    let target_snapshots = load_import_target_snapshots(&target, &manifest, &mut archive, &cwd_mappings)?;
    let mut target_session_ids = target_snapshots.keys().cloned().collect::<HashSet<_>>();

    for (index, session_id) in requested_ids.iter().enumerate() {
        let Some(item) = manifest_by_id.get(session_id) else {
            skipped_count += 1;
            continue;
        };
        emit_session_transfer_progress(
            progress_reporter,
            transfer_id.as_deref(),
            "import",
            "write",
            index,
            requested_ids.len(),
            Some(item.title.clone()),
            true,
        );
        if target_session_ids.contains(session_id) {
            let existing = target_snapshots.get(session_id);
            let mapped_cwd = resolve_import_cwd_mapping(&item.cwd, &cwd_mappings)
                .or_else(|| existing.filter(|snapshot| snapshot.cwd != item.cwd)
                    .map(|snapshot| snapshot.cwd.as_str()));
            let recovered = if let Some(existing) = existing {
                repair_imported_session_index(
                    &target.data_dir, &mut archive, item, &existing.rollout_path,
                    mapped_cwd,
                )?
            } else { false };
            if recovered {
                imported_count += 1;
                if let Some(cwd) = mapped_cwd {
                    mapped_threads.push((session_id.clone(), cwd.to_string()));
                }
            } else {
                skipped_count += 1;
            }
            continue;
        }

        let target_rollout_path = resolve_import_target_rollout_path(&target.data_dir, item);
        let target_rollout_path = if Uuid::parse_str(&item.session_id).is_ok() {
            // A suffix like "-import-1" is not a name the official client can resolve.
            target_rollout_path
        } else {
            uniquify_rollout_path(&target_rollout_path)
        };
        let mapped_cwd = resolve_import_cwd_mapping(&item.cwd, &cwd_mappings);
        let written_path = write_imported_rollout_from_archive(
            &mut archive,
            item,
            &target_rollout_path,
            mapped_cwd,
        )?;
        let mut session_index_entry = build_imported_session_index_entry(item, &written_path);
        if let Some(cwd) = mapped_cwd {
            set_session_index_entry_cwd(&mut session_index_entry, cwd);
        }
        commit_imported_session_index_with(|| {
            upsert_session_index_with_entry(&target.data_dir, session_id, &session_index_entry)
        })?;
        if let Some(cwd) = mapped_cwd {
            mapped_threads.push((session_id.clone(), cwd.to_string()));
        }
        target_session_ids.insert(session_id.clone());
        imported_count += 1;
        emit_session_transfer_progress(
            progress_reporter,
            transfer_id.as_deref(),
            "import",
            "write",
            index + 1,
            requested_ids.len(),
            Some(item.title.clone()),
            true,
        );
    }

    if imported_count > 0 {
        emit_session_transfer_progress(
            progress_reporter,
            transfer_id.as_deref(),
            "import",
            "rebuild",
            requested_ids.len(),
            requested_ids.len(),
            Some(target.name.clone()),
            true,
        );
        if let Err(error) = modules::codex_official_app_server::rebuild_imported_thread_metadata(
            &target.data_dir,
            &mapped_threads,
        ) {
            modules::logger::log_warn(&format!(
                "会话已导入，但官方 Codex 重建会话索引失败 ({}): {}",
                target.name, error
            ));
            metadata_warning = Some(error);
        }
    }
    emit_session_transfer_progress(
        progress_reporter,
        transfer_id.as_deref(),
        "import",
        "done",
        requested_ids.len(),
        requested_ids.len(),
        None,
        false,
    );

    let mut message = if imported_count > 0 {
        format!(
            "已导入 {} 条会话到 {}；已跳过 {} 条",
            imported_count, target.name, skipped_count
        )
    } else {
        format!("没有导入新会话；已跳过 {} 条", skipped_count)
    };
    if let Some(warning) = metadata_warning {
        message.push_str(&format!("；Codex 索引或项目归属更新未完成: {}", warning));
    }
    Ok(CodexSessionImportSummary {
        requested_session_count: requested_ids.len(),
        imported_session_count: imported_count,
        skipped_session_count: skipped_count,
        target_instance_id: target.id,
        target_instance_name: target.name.clone(),
        message,
    })
}

pub fn resolve_session_location_dir(
    session_id: String,
    instance_id: Option<String>,
) -> Result<PathBuf, String> {
    let rollout_path = resolve_session_rollout_path(session_id, instance_id)?;
    rollout_path
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("无法解析会话文件所在目录: {}", rollout_path.display()))
}

/// Resolve rollout JSONL path. When `instance_id` is set, only that instance is searched
/// (community #1510 multi-instance ambiguity fix). When omitted, newest match wins.
pub fn resolve_session_rollout_path(
    session_id: String,
    instance_id: Option<String>,
) -> Result<PathBuf, String> {
    let session_id = session_id.trim().to_string();
    if session_id.is_empty() {
        return Err("请选择一条会话".to_string());
    }
    let instances = collect_instances()?;
    if let Some(instance_id) = instance_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let instance = instances
            .iter()
            .find(|instance| instance.id == instance_id)
            .ok_or_else(|| "未找到所选实例".to_string())?;
        return resolve_rollout_path_in_instance(&instance.data_dir, &session_id);
    }

    let mut best_snapshot: Option<ThreadSnapshot> = None;
    for instance in &instances {
        for snapshot in load_thread_snapshots(instance)? {
            if snapshot.id != session_id {
                continue;
            }
            let should_replace = best_snapshot
                .as_ref()
                .map(|current| {
                    snapshot.updated_at.unwrap_or_default() > current.updated_at.unwrap_or_default()
                })
                .unwrap_or(true);
            if should_replace {
                best_snapshot = Some(snapshot);
            }
        }
    }
    let Some(snapshot) = best_snapshot else {
        return Err("未找到该会话文件".to_string());
    };
    Ok(snapshot.rollout_path)
}

fn resolve_rollout_path_in_instance(root: &Path, session_id: &str) -> Result<PathBuf, String> {
    let thread = modules::codex_official_app_server::read_thread(root, session_id)?;
    thread
        .get("path")
        .and_then(JsonValue::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| format!("官方会话未返回文件路径: {}", session_id))
}

pub(crate) fn preview_rollout_path(
    session_id: &str,
    instance_id: &str,
    trash: bool,
) -> Result<PathBuf, String> {
    if session_id.trim().is_empty() || instance_id.trim().is_empty() {
        return Err("请选择会话和实例".into());
    }
    if trash {
        return preview_trashed_rollout_path(
            &get_session_trash_roots_for_read()?,
            session_id,
            instance_id,
        );
    }
    let root = if instance_id == DEFAULT_INSTANCE_ID {
        modules::codex_instance::get_default_codex_home()?
    } else {
        // The regular instance loader can migrate profiles and save the registry.
        let registry = session_data_dir_for_read()?.join("codex_instances.json");
        let (store, _) = modules::instance_registry::read(&registry, None)?;
        let instance = store
            .instances
            .into_iter()
            .find(|item| item.id == instance_id && !item.user_data_dir.trim().is_empty())
            .ok_or("未找到所选实例")?;
        PathBuf::from(instance.user_data_dir.trim())
    };
    preview_indexed_rollout_path(&root, session_id)
}

fn preview_indexed_rollout_path(root: &Path, session_id: &str) -> Result<PathBuf, String> {
    let row = modules::codex_session_index::read_sessions(root)?
        .into_iter()
        .find(|row| row.id == session_id)
        .ok_or("未找到该会话文件")?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    verified_preview_rollout(&root, &row.rollout_path, session_id)
}

fn preview_trashed_rollout_path(
    roots: &[TrashRoot],
    session_id: &str,
    instance_id: &str,
) -> Result<PathBuf, String> {
    // Manifests are sorted newest first and pending deletions are excluded.
    let entry = read_trash_entries(roots, true)?
        .into_iter()
        .find(|entry| {
            entry.manifest.session_id == session_id && entry.manifest.instance_id == instance_id
        })
        .ok_or("未找到废纸篓中的会话文件")?;
    let root = entry.entry_dir.canonicalize().map_err(|e| e.to_string())?;
    verified_preview_rollout(&root.join("files"), &entry.trashed_rollout_path, session_id)
}

fn verified_preview_rollout(root: &Path, path: &Path, session_id: &str) -> Result<PathBuf, String> {
    let resolved = rollout::resolve_path(path).map_err(|e| e.to_string())?;
    let physical = resolved.canonicalize().map_err(|e| e.to_string())?;
    if resolved.is_symlink()
        || !SESSION_DIRS
            .iter()
            .any(|dir| physical.starts_with(root.join(dir)))
        || rollout::logical_path(&physical)
            .extension()
            .is_none_or(|ext| ext != "jsonl")
    {
        return Err("会话文件路径无效".into());
    }
    let meta = rollout_reader::metadata(&physical).map_err(|e| e.to_string())?;
    if meta.as_ref().and_then(session_meta_id).as_deref() != Some(session_id) {
        return Err("会话文件与所选会话不匹配".into());
    }
    Ok(physical)
}

fn collect_instances() -> Result<Vec<CodexSyncInstance>, String> {
    let mut instances = Vec::new();
    let default_dir = modules::codex_instance::get_default_codex_home()?;
    let store = modules::codex_instance::load_instance_store()?;
    instances.push(CodexSyncInstance {
        id: DEFAULT_INSTANCE_ID.to_string(),
        name: DEFAULT_INSTANCE_NAME.to_string(),
        data_dir: default_dir,
        last_pid: store.default_settings.last_pid,
    });

    for instance in store.instances {
        let user_data_dir = instance.user_data_dir.trim();
        if user_data_dir.is_empty() {
            continue;
        }
        instances.push(CodexSyncInstance {
            id: instance.id,
            name: instance.name,
            data_dir: PathBuf::from(user_data_dir),
            last_pid: instance.last_pid,
        });
    }

    Ok(instances)
}

pub(crate) fn normalize_session_id_list(session_ids: Vec<String>) -> HashSet<String> {
    session_ids
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect::<HashSet<_>>()
}

include!("codex_session_export_staging.rs");
#[path = "codex_session_portable_history.rs"]
mod portable_history;

fn collect_export_session_sources(
    requested_ids: &HashSet<String>,
) -> Result<Vec<SessionPackageSource>, String> {
    let instances = collect_instances()?;
    let mut selected = HashMap::<String, (CodexSyncInstance, ThreadSnapshot)>::new();
    for instance in &instances {
        for snapshot in scan_thread_snapshots(instance, Some(requested_ids))? {
            let should_replace = selected
                .get(&snapshot.id)
                .map(|(_, current)| {
                    snapshot.updated_at.unwrap_or_default() > current.updated_at.unwrap_or_default()
                })
                .unwrap_or(true);
            if should_replace {
                selected.insert(snapshot.id.clone(), (instance.clone(), snapshot));
            }
        }
    }

    let mut selected_entries = selected.into_values().collect::<Vec<_>>();
    selected_entries.sort_by(|left, right| {
        right
            .1
            .updated_at
            .unwrap_or_default()
            .cmp(&left.1.updated_at.unwrap_or_default())
            .then_with(|| left.1.title.cmp(&right.1.title))
    });
    Ok(selected_entries.into_iter().map(|(instance, snapshot)| snapshot_export_source(instance, snapshot)).collect())
}

pub(crate) fn emit_session_transfer_progress(
    progress_reporter: Option<SessionTransferProgressReporter<'_>>,
    transfer_id: Option<&str>,
    operation: &str,
    phase: &str,
    current: usize,
    total: usize,
    current_label: Option<String>,
    running: bool,
) {
    let (Some(progress_reporter), Some(transfer_id)) = (progress_reporter, transfer_id) else {
        return;
    };
    let percent = if total == 0 {
        0
    } else {
        ((current.min(total) * 100) / total).min(100) as u8
    };
    progress_reporter(CodexSessionTransferProgress {
        transfer_id: transfer_id.to_string(),
        operation: operation.to_string(),
        phase: phase.to_string(),
        current: current.min(total),
        total,
        percent,
        current_label,
        running,
    });
}

fn resolve_session_import_target(
    target_instance_id: Option<String>,
) -> Result<CodexSyncInstance, String> {
    let target_id = target_instance_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_INSTANCE_ID)
        .to_string();
    collect_instances()?
        .into_iter()
        .find(|instance| instance.id == target_id)
        .ok_or_else(|| "目标实例不存在".to_string())
}

fn snapshot_relative_rollout_path(snapshot: &ThreadSnapshot) -> String {
    snapshot
        .rollout_path
        .strip_prefix(&snapshot.source_root)
        .ok()
        .and_then(path_to_package_path)
        .unwrap_or_else(|| generated_import_rollout_relative_path(&snapshot.id))
}

fn path_to_package_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(value) => {
                let part = value.to_str()?.trim();
                if part.is_empty() || part == "." || part == ".." || part.contains(':') {
                    return None;
                }
                parts.push(part.to_string());
            }
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn normalize_package_entry_path(value: &str) -> Option<String> {
    let normalized = value.trim().replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') {
        return None;
    }
    let parts = normalized.split('/').collect::<Vec<_>>();
    if parts.is_empty() {
        return None;
    }
    for part in &parts {
        if part.is_empty() || *part == "." || *part == ".." || part.contains(':') {
            return None;
        }
    }
    Some(parts.join("/"))
}

pub(crate) fn validate_manifest_item(item: &SessionExportManifestItem) -> Result<(), String> {
    if item.session_id.trim().is_empty() {
        return Err("会话包中存在空会话 ID".to_string());
    }
    let file_entry = normalize_package_entry_path(&item.file_entry)
        .ok_or_else(|| format!("会话包文件路径无效: {}", item.file_entry))?;
    if !file_entry.starts_with("files/") || !file_entry.ends_with(".jsonl") {
        return Err(format!("会话包文件路径无效: {}", item.file_entry));
    }
    if item.sha256.len() != 64 || !item.sha256.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(format!("会话包 hash 无效: {}", item.session_id));
    }
    Ok(())
}

fn write_session_export_package(
    export_path: &Path,
    manifest: &SessionExportManifest,
    sources: &[SessionPackageSource],
    transfer_id: Option<&str>,
    progress_reporter: Option<SessionTransferProgressReporter<'_>>,
) -> Result<(), String> {
    let parent = export_path.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
        format!(
            "创建会话导出文件失败 ({}): {}",
            export_path.display(),
            error
        )
    })?;
    let mut zip = ZipWriter::new(file.as_file_mut());
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);

    zip.start_file("manifest.json", options)
        .map_err(|error| format!("写入会话包清单失败: {}", error))?;
    let manifest_content = serde_json::to_vec_pretty(manifest)
        .map_err(|error| format!("序列化会话包清单失败: {}", error))?;
    zip.write_all(&manifest_content)
        .map_err(|error| format!("写入会话包清单失败: {}", error))?;

    for (index, (item, source)) in manifest.sessions.iter().zip(sources.iter()).enumerate() {
        emit_session_transfer_progress(
            progress_reporter,
            transfer_id,
            "export",
            "write",
            index,
            manifest.sessions.len(),
            Some(item.title.clone()),
            true,
        );
        zip.start_file(item.file_entry.as_str(), options.large_file(item.size_bytes >= u32::MAX as u64))
            .map_err(|error| format!("写入会话包文件失败 ({}): {}", item.file_entry, error))?;
        let mut input = File::open(&source.rollout_path).map_err(|error| {
            format!(
                "打开会话 rollout 文件失败 ({}): {}",
                source.rollout_path.display(),
                error
            )
        })?;
        std::io::copy(&mut input, &mut zip)
            .map_err(|error| format!("写入会话包文件失败 ({}): {}", item.file_entry, error))?;
        emit_session_transfer_progress(
            progress_reporter,
            transfer_id,
            "export",
            "write",
            index + 1,
            manifest.sessions.len(),
            Some(item.title.clone()),
            true,
        );
    }

    zip.finish()
        .map_err(|error| format!("完成会话导出文件失败: {}", error))?;
    file.as_file().sync_all().map_err(|error| history_read_error(&error.to_string()))?;
    file.persist(export_path).map_err(|error| history_read_error(&error.to_string()))?;
    Ok(())
}

impl SessionExportManifest {
    pub(crate) fn duplicate_ids(&self) -> HashSet<&str> {
        let mut seen = HashSet::new();
        self.sessions
            .iter()
            .filter_map(|item| {
                let id = item.session_id.as_str();
                (!seen.insert(id)).then_some(id)
            })
            .collect()
    }
}

pub(crate) fn open_session_package(path: &Path) -> Result<ZipArchive<File>, String> {
    let file = File::open(path)
        .map_err(|error| format!("打开会话包失败 ({}): {}", path.display(), error))?;
    ZipArchive::new(file).map_err(|error| format!("读取会话包失败: {}", error))
}

pub(crate) fn read_session_export_manifest_from_path(
    path: &Path,
) -> Result<SessionExportManifest, String> {
    read_session_export_manifest(&mut open_session_package(path)?)
}

pub(crate) fn read_session_export_entry_bytes(
    path: &Path,
    item: &SessionExportManifestItem,
) -> Result<Vec<u8>, String> {
    let mut archive = open_session_package(path)?;
    let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
    let entry = staging.path().join("verified.jsonl");
    verify_remote_session_entry(&mut archive, item, &entry)?;
    fs::read(&entry).map_err(|error| error.to_string())
}

pub(crate) fn verify_remote_session_entry(
    archive: &mut ZipArchive<File>,
    item: &SessionExportManifestItem,
    path: &Path,
) -> Result<(), String> {
    validate_manifest_item(item)?;
    if item.size_bytes > 64 * 1024 * 1024 {
        return Err(format!("会话包文件超过 64 MiB 限制: {}", item.session_id));
    }
    let meta = verify_session_entry(archive, item, path)?;
    // The SSH importer registers the original bytes by their exact payload ID.
    if meta["payload"]["id"].as_str() != Some(item.session_id.as_str()) {
        return Err(format!("会话包文件 ID 校验失败: {}", item.session_id));
    }
    Ok(())
}

pub(crate) fn read_session_export_manifest(
    archive: &mut ZipArchive<File>,
) -> Result<SessionExportManifest, String> {
    let mut manifest_file = archive
        .by_name("manifest.json")
        .map_err(|error| format!("会话包缺少 manifest.json: {}", error))?;
    let mut content = String::new();
    manifest_file
        .read_to_string(&mut content)
        .map_err(|error| format!("读取会话包清单失败: {}", error))?;
    let manifest = serde_json::from_str::<SessionExportManifest>(&content)
        .map_err(|error| format!("解析会话包清单失败: {}", error))?;
    if manifest.kind != SESSION_EXPORT_KIND {
        return Err("这不是 Cockpit Tools Codex 会话包".to_string());
    }
    if manifest.package_version == 0 || manifest.package_version > SESSION_EXPORT_VERSION {
        return Err(format!("不支持的会话包版本: {}", manifest.package_version));
    }
    Ok(manifest)
}

fn collect_existing_session_instance_names() -> Result<HashMap<String, Vec<String>>, String> {
    let mut result = HashMap::<String, Vec<String>>::new();
    for instance in collect_instances()? {
        for snapshot in load_thread_snapshots(&instance)? {
            let names = result.entry(snapshot.id).or_default();
            if !names.iter().any(|name| name == &instance.name) {
                names.push(instance.name.clone());
            }
        }
    }
    Ok(result)
}

fn resolve_import_target_rollout_path(
    target_root: &Path,
    item: &SessionExportManifestItem,
) -> PathBuf {
    let relative_path = package_import_relative_path(item);
    target_root.join(PathBuf::from(relative_path))
}

pub(crate) fn package_import_relative_path(item: &SessionExportManifestItem) -> String {
    normalize_package_entry_path(&item.relative_rollout_path)
        .filter(|path| is_safe_rollout_relative_path(path))
        .filter(|path| {
            Uuid::parse_str(&item.session_id).is_err()
                || modules::codex_history_projection_repair::rollout_file_ids(Path::new(path))
                    .is_some_and(|(logical, _)| logical == item.session_id)
        })
        .unwrap_or_else(|| generated_import_rollout_relative_path(&item.session_id))
}

fn is_safe_rollout_relative_path(value: &str) -> bool {
    let Some(first) = value.split('/').next() else {
        return false;
    };
    if !SESSION_DIRS.contains(&first) {
        return false;
    }
    let Some(file_name) = value.rsplit('/').next() else {
        return false;
    };
    file_name.starts_with("rollout-") && file_name.ends_with(".jsonl")
}

fn generated_import_rollout_relative_path(session_id: &str) -> String {
    let now = Utc::now();
    format!(
        "sessions/{}/rollout-{}-{}.jsonl",
        now.format("%Y/%m/%d"),
        now.format("%Y-%m-%dT%H-%M-%S"),
        sanitize_for_file_name(session_id)
    )
}

fn uniquify_rollout_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("rollout");
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{}", value))
        .unwrap_or_default();
    for index in 1..1000 {
        let candidate = parent.join(format!("{}-import-{}{}", stem, index, extension));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{}-import-{}{}", stem, Uuid::new_v4(), extension))
}

fn verify_session_entry(
    archive: &mut ZipArchive<File>,
    item: &SessionExportManifestItem,
    temp_path: &Path,
) -> Result<JsonValue, String> {
    let entry_name = normalize_package_entry_path(&item.file_entry)
        .ok_or_else(|| format!("会话包文件路径无效: {}", item.file_entry))?;
    let mut zip_file = archive
        .by_name(&entry_name)
        .map_err(|error| format!("会话包缺少会话文件 ({}): {}", item.file_entry, error))?;
    if zip_file.size() != item.size_bytes {
        return Err(format!("会话包文件校验失败: {}", item.session_id));
    }
    let mut output = File::create(temp_path).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    let mut size_bytes = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];

    loop {
        let bytes_read = zip_file
            .read(&mut buffer)
            .map_err(|error| format!("读取会话包文件失败 ({}): {}", item.file_entry, error))?;
        if bytes_read == 0 {
            break;
        }
        size_bytes += bytes_read as u64;
        if size_bytes > item.size_bytes {
            return Err(format!("会话包文件校验失败: {}", item.session_id));
        }
        output.write_all(&buffer[..bytes_read]).map_err(|error| error.to_string())?;
        hasher.update(&buffer[..bytes_read]);
    }
    output.flush().map_err(|error| error.to_string())?;
    drop(output);

    let sha256 = hex_lower(hasher.finalize().as_slice());
    let metadata = rollout_reader::metadata(temp_path)
        .map_err(|error| history_read_error(&error.to_string()))?
        .ok_or_else(|| history_read_error("missing session metadata"))?;
    if size_bytes != item.size_bytes
        || !sha256.eq_ignore_ascii_case(&item.sha256)
        || session_meta_id(&metadata).as_deref() != Some(item.session_id.as_str())
    {
        return Err(format!("会话包文件校验失败: {}", item.session_id));
    }
    let checked = BufReader::new(File::open(temp_path).map_err(|e| e.to_string())?);
    modules::codex_session_import_paths::ensure_standalone_rollout_reader(checked)?;

    Ok(metadata)
}

fn write_imported_rollout_from_archive(
    archive: &mut ZipArchive<File>,
    item: &SessionExportManifestItem,
    target_path: &Path,
    cwd_override: Option<&str>,
) -> Result<PathBuf, String> {
    let parent = target_path
        .parent()
        .ok_or_else(|| format!("无法解析目标会话目录: {}", target_path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("创建目标会话目录失败 ({}): {}", parent.display(), error))?;
    let staging = tempfile::tempdir_in(parent).map_err(|error| error.to_string())?;
    let temp_path = staging.path().join("verified.jsonl");
    let metadata = verify_session_entry(archive, item, &temp_path)?;
    let mut import_temp_path = temp_path;
    if portable_history::is_paginated(&metadata) {
        // Earlier packages could include a paginated root without an ancestor.
        let portable = staging.path().join("portable.jsonl");
        portable_history::write_portable_rollout(
            parent, &import_temp_path, metadata, &portable, &mut portable_history::Catalog::default(),
        ).map_err(|error| history_read_error(&error))?;
        import_temp_path = portable;
    }
    if let Some(cwd) = cwd_override {
        let mapped = staging.path().join("mapped.jsonl");
        modules::codex_session_import_paths::rewrite_rollout_workspace_paths(
            &import_temp_path, &mapped, &item.cwd, cwd,
        )?;
        import_temp_path = mapped;
    }
    modules::codex_session_file_time::restore_modified_time(
        &import_temp_path, system_time_from_unix_seconds(item.updated_at),
    )?;
    File::options().write(true).open(&import_temp_path).and_then(|file| file.sync_all())
        .map_err(|error| history_read_error(&error.to_string()))?;
    fs::hard_link(&import_temp_path, target_path).map_err(|error| {
        format!(
            "写入目标会话文件失败 ({}): {}",
            target_path.display(),
            error
        )
    })?;
    Ok(target_path.to_path_buf())
}

fn imported_rollout_matches(
    archive: &mut ZipArchive<File>,
    item: &SessionExportManifestItem,
    rollout: &Path,
    cwd_override: Option<&str>,
) -> Result<bool, String> {
    // Reuse the exact validated import transform in private staging. Never
    // transform a durable rollout, and do not hold a whole history in memory.
    let staging = tempfile::tempdir().map_err(|e| e.to_string())?;
    let expected = staging.path().join("rollout-expected.jsonl");
    write_imported_rollout_from_archive(archive, item, &expected, cwd_override)?;
    Ok(sha256_file(&expected)? == sha256_rollout(rollout)?)
}

fn load_import_target_snapshots(
    target: &CodexSyncInstance,
    manifest: &SessionExportManifest,
    archive: &mut ZipArchive<File>,
    cwd_mappings: &HashMap<String, String>,
) -> Result<HashMap<String, ThreadSnapshot>, String> {
    let mut snapshots = load_thread_snapshots(target)?.into_iter()
        .map(|snapshot| (snapshot.id.clone(), snapshot)).collect::<HashMap<_, _>>();
    for item in &manifest.sessions {
        if snapshots.contains_key(&item.session_id) || validate_manifest_item(item).is_err() {
            continue;
        }
        // A failed index publication may leave history absent from the official
        // DB. Inspect only this package's destination and its collision names.
        let destination = resolve_import_target_rollout_path(&target.data_dir, item);
        let Some(parent) = destination.parent().filter(|parent| parent.is_dir()) else { continue; };
        let stem = destination.file_stem().and_then(|name| name.to_str()).ok_or("Invalid import filename")?;
        let prefix = format!("{stem}-import-");
        let mut candidates = Vec::new();
        for entry in fs::read_dir(parent).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            if !entry.file_type().map_err(|error| error.to_string())?.is_file() { continue; }
            let path = rollout::logical_path(&entry.path());
            let collision = path.file_name().and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(&prefix))
                .and_then(|name| name.strip_suffix(".jsonl"))
                .is_some_and(|suffix| suffix.parse::<usize>().is_ok_and(|number| (1..1000).contains(&number))
                    || Uuid::parse_str(suffix).is_ok());
            if path == destination || collision { candidates.push(path); }
        }
        candidates.sort();
        candidates.dedup();
        let mut conflict = None;
        for path in candidates {
            let Some(meta) = read_rollout_session_meta(&path)? else { continue; };
            if session_meta_id(&meta).as_deref() != Some(item.session_id.as_str()) { continue; }
            let cwd = session_meta_cwd(&meta).unwrap_or_else(|| item.cwd.clone());
            let mapped_cwd = resolve_import_cwd_mapping(&item.cwd, cwd_mappings)
                .or_else(|| (cwd != item.cwd).then_some(cwd.as_str()));
            let matches = imported_rollout_matches(archive, item, &path, mapped_cwd)?;
            let snapshot = ThreadSnapshot {
                archived: path.starts_with(target.data_dir.join("archived_sessions")),
                session_kind: classify_session_kind(&meta),
                parent_thread_id: parent_thread_id(&meta),
                id: item.session_id.clone(), title: item.title.clone(), cwd,
                project_name: None, updated_at: item.updated_at, rollout_path: path,
                session_index_entry: item.session_index_entry.clone(),
                source_root: target.data_dir.clone(),
            };
            if matches {
                snapshots.insert(item.session_id.clone(), snapshot);
                conflict = None;
                break;
            }
            // Keep changed history visible to import conflict handling so a retry
            // cannot silently publish another copy of the same session.
            conflict.get_or_insert(snapshot);
        }
        if let Some(snapshot) = conflict { snapshots.insert(item.session_id.clone(), snapshot); }
    }
    Ok(snapshots)
}

fn repair_imported_session_index(
    root: &Path,
    archive: &mut ZipArchive<File>,
    item: &SessionExportManifestItem,
    rollout: &Path,
    cwd_override: Option<&str>,
) -> Result<bool, String> {
    if read_session_index_map(root)?.contains_key(&item.session_id)
        || !imported_rollout_matches(archive, item, rollout, cwd_override)?
    { return Ok(false); }
    let mut entry = build_imported_session_index_entry(item, rollout);
    if let Some(cwd) = cwd_override { set_session_index_entry_cwd(&mut entry, cwd); }
    commit_imported_session_index_with(|| upsert_session_index_with_entry(root, &item.session_id, &entry))?;
    Ok(true)
}

fn commit_imported_session_index_with(
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    // The published rollout may already have been observed or appended by Codex.
    // Never unlink it or restore an older index snapshot after a later failure.
    persist().map_err(|error| modules::i18n::translate(
        &modules::config::get_user_config().language,
        "codex.sessionManager.messages.importIndexRetry",
        &[("error", &error)],
    ))
}

fn resolve_import_cwd_mapping<'a>(
    source_cwd: &str,
    cwd_mappings: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let target_cwd = cwd_mappings.get(source_cwd.trim())?.trim();
    if target_cwd.is_empty() || target_cwd == source_cwd.trim() {
        return None;
    }
    Some(target_cwd)
}

fn set_session_index_entry_cwd(entry: &mut JsonValue, cwd: &str) {
    if let Some(object) = entry.as_object_mut() {
        object.insert("cwd".to_string(), JsonValue::String(cwd.to_string()));
    }
}

fn build_imported_session_index_entry(
    item: &SessionExportManifestItem,
    rollout_path: &Path,
) -> JsonValue {
    let mut imported = item.session_index_entry.clone();
    if !imported.is_object() {
        imported = json!({});
    }
    let Some(object) = imported.as_object_mut() else {
        return json!({
            "id": item.session_id.clone(),
            "thread_name": item.title.clone(),
        });
    };
    object.insert("id".to_string(), JsonValue::String(item.session_id.clone()));
    if !item.title.trim().is_empty() {
        object
            .entry("thread_name".to_string())
            .or_insert_with(|| JsonValue::String(item.title.clone()));
    }
    if let Some(updated_at) = item
        .updated_at
        .or_else(|| rollout_file_activity_seconds(rollout_path))
        .or_else(|| rollout_file_modified_seconds(rollout_path))
    {
        object.insert(
            "updated_at".to_string(),
            JsonValue::String(format_session_index_updated_at(updated_at)),
        );
    }
    imported
}

fn sha256_rollout(path: &Path) -> Result<(u64, String), String> {
    let path = rollout::resolve_path(path).map_err(|error| error.to_string())?;
    if !rollout_reader::is_compressed(&path) {
        return sha256_file(&path);
    }
    let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
    let decoded = staging.path().join("rollout.jsonl");
    rollout_reader::materialize_bounded(&path, &decoded).map_err(|error| error.to_string())?;
    sha256_file(&decoded)
}

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let file = File::open(path)
        .map_err(|error| format!("打开文件失败 ({}): {}", path.display(), error))?;
    sha256_reader(file).map_err(|error| format!("读取文件失败 ({}): {}", path.display(), error))
}

fn decoded_rollout_hash(path: &Path) -> Result<(u64, String), String> {
    let path = rollout::resolve_path(path).map_err(|error| history_read_error(&error.to_string()))?;
    rollout_reader::open(&path).and_then(sha256_reader)
        .map_err(|error| history_read_error(&error.to_string()))
}

fn sha256_reader(mut input: impl Read) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut size_bytes = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let bytes_read = input.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
        size_bytes += bytes_read as u64;
    }
    Ok((size_bytes, hex_lower(hasher.finalize().as_slice())))
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect::<String>()
}

fn system_time_from_unix_seconds(value: Option<i64>) -> Option<SystemTime> {
    let seconds = value?;
    if seconds < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
}

fn is_instance_running(
    instance: &CodexSyncInstance,
    process_entries: &[(u32, Option<String>)],
) -> bool {
    let codex_home = if instance.id == DEFAULT_INSTANCE_ID { None } else { instance.data_dir.to_str() };
    modules::process::resolve_codex_pid_from_entries(instance.last_pid, codex_home, process_entries)
        .is_some()
}

fn load_thread_snapshots(instance: &CodexSyncInstance) -> Result<Vec<ThreadSnapshot>, String> {
    scan_thread_snapshots(instance, None)
}

fn scan_thread_snapshots(
    instance: &CodexSyncInstance,
    selected: Option<&HashSet<String>>,
) -> Result<Vec<ThreadSnapshot>, String> {
    if !instance.data_dir.exists() {
        return Ok(Vec::new());
    }
    // SQLite determines membership. The optional index preserves custom
    // fields for export and recovery without hiding sessions when unreadable.
    let mut session_index = read_session_index_map(&instance.data_dir).unwrap_or_default();
    let display = modules::codex_session_display::SessionDisplayContext::load(&instance.data_dir);
    let mut snapshots = Vec::new();
    for row in modules::codex_session_index::read_sessions(&instance.data_dir)? {
        if selected.is_some_and(|ids| !ids.contains(&row.id)) {
            continue;
        }
        let mut metadata = json!({"source": row.source, "attached_thread_parent_id": row.attached_thread_parent_id});
        if classify_session_kind(&metadata) == "subagent" && parent_thread_id(&metadata).is_none() {
            match read_rollout_session_meta(&row.rollout_path) {
                Ok(Some(meta)) => metadata["parentThreadId"] = json!(parent_thread_id(&meta)),
                Ok(None) => {}
                Err(error) => modules::logger::log_warn(&format!(
                    "[Codex Session Manager] 无法补全会话 {} 的父子关系: {}",
                    row.id, error
                )),
            }
        }
        let index_entry = session_index.remove(&row.id);
        let index_title = index_entry.as_ref().and_then(session_index_title);
        let title = display.resolve_title(&row.id, index_title.as_deref())
            .unwrap_or(row.title);
        snapshots.push(ThreadSnapshot {
            archived: row.archived,
            session_kind: classify_session_kind(&metadata),
            parent_thread_id: parent_thread_id(&metadata),
            session_index_entry: index_entry.unwrap_or_else(|| json!({"id":row.id,"thread_name":title})),
            project_name: display.project_name_for_cwd(&row.cwd),
            id: row.id,
            title,
            cwd: row.cwd,
            updated_at: Some(row.updated_at),
            rollout_path: row.rollout_path,
            source_root: instance.data_dir.clone(),
        });
    }
    Ok(snapshots)
}

fn list_rollout_files(root_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    let entries = fs::read_dir(root_dir)
        .map_err(|error| format!("读取目录失败 ({}): {}", root_dir.display(), error))?;

    for entry in entries {
        let entry =
            entry.map_err(|error| format!("读取目录项失败 ({}): {}", root_dir.display(), error))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("读取文件类型失败 ({}): {}", path.display(), error))?;
        if file_type.is_dir() {
            result.extend(list_rollout_files(&path)?);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let file_name = path
            .file_name()
            .and_then(|item| item.to_str())
            .unwrap_or_default();
        if file_name.starts_with("rollout-")
            && (file_name.ends_with(".jsonl") || file_name.ends_with(".jsonl.zst")) {
            result.push(path);
        }
    }

    result.sort();
    Ok(result)
}

fn history_read_error(detail: &str) -> String {
    modules::i18n::translate(&modules::config::get_user_config().language,
        "codex.sessionManager.messages.historyReadFailed", &[("error", detail)])
}

fn read_rollout_session_meta(path: &Path) -> Result<Option<JsonValue>, String> {
    rollout::resolve_path(path)
        .and_then(|physical| rollout_reader::metadata(&physical))
        .map_err(|error| history_read_error(&error.to_string()))
}

fn session_meta_id(meta: &JsonValue) -> Option<String> {
    meta.get("payload")
        .and_then(|payload| payload.get("id").or_else(|| payload.get("session_id")))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .or_else(|| {
            meta.get("id")
                .or_else(|| meta.get("session_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
}

fn session_meta_cwd(meta: &JsonValue) -> Option<String> {
    meta.get("payload")
        .and_then(|payload| payload.get("cwd"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn create_trash_root_dir() -> Result<PathBuf, String> {
    let root = get_session_trash_base_dir()?.join(format!(
        "{}-{}", Utc::now().format("%Y%m%d-%H%M%S"), Uuid::new_v4()
    ));
    fs::create_dir_all(&root)
        .map_err(|error| format!("创建会话废纸篓目录失败 ({}): {}", root.display(), error))?;
    Ok(root)
}

fn get_session_trash_base_dir() -> Result<PathBuf, String> {
    Ok(modules::account::get_data_dir()?.join(SESSION_TRASH_ROOT_DIR))
}

fn get_legacy_session_trash_base_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join(".Trash").join(SESSION_TRASH_ROOT_DIR))
}

fn session_data_dir_for_read() -> Result<PathBuf, String> {
    // Preserve account::get_data_dir's test overrides without creating a directory.
    for key in ["COCKPIT_TOOLS_TEST_DATA_DIR", "COCKPIT_TEST_DATA_DIR"] {
        if let Ok(path) = std::env::var(key) {
            if !path.trim().is_empty() {
                return Ok(PathBuf::from(path.trim()));
            }
        }
    }
    modules::account::resolve_data_dir()
}

fn get_session_trash_roots_for_read() -> Result<Vec<TrashRoot>, String> {
    let primary = session_data_dir_for_read()?.join(SESSION_TRASH_ROOT_DIR);
    let mut roots = vec![TrashRoot {
        path: primary.clone(),
        optional: false,
    }];
    if let Some(legacy) = get_legacy_session_trash_base_dir() {
        if legacy != primary {
            roots.push(TrashRoot {
                path: legacy,
                optional: true,
            });
        }
    }
    Ok(roots)
}

// Only NotFound confirms deletion; an unreadable rollout remains unconfirmed.
fn rollout_is_missing(path: &Path) -> bool {
    rollout::resolve_path(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn finish_delete_backup(entry: &Path, deleted: bool) -> Result<(), String> {
    let path = entry.join("manifest.json");
    let mut manifest: JsonValue =
        serde_json::from_str(&fs::read_to_string(&path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if deleted {
        manifest["deletionPending"] = json!(false);
        return modules::atomic_write::write_string_atomic(&path, &manifest.to_string())
            .map_err(|e| e.to_string());
    }
    let original = Path::new(manifest["originalRolloutPath"].as_str().ok_or("缺少原会话路径")?);
    let backup = entry
        .join("files")
        .join(manifest["relativeRolloutPath"].as_str().ok_or("缺少备份路径")?);
    if let (Ok(original_hash), Ok(backup_hash)) = (sha256_file(original), sha256_file(&backup)) {
        let intact = manifest["segments"].as_array().into_iter().flatten().all(|file| {
            let Some(relative) = file.as_str() else { return false };
            let Some(root) = manifest["instanceRoot"].as_str() else { return false };
            matches!((sha256_file(&Path::new(root).join(relative)), sha256_file(&entry.join("segments").join(relative))),
                     (Ok(left), Ok(right)) if left == right)
        });
        if original_hash == backup_hash && intact {
            return fs::remove_dir_all(entry).map_err(|e| e.to_string());
        }
    }
    Err(format!(
        "删除结果或原文件状态不确定，备份保留供排查，不进入废纸篓：{}",
        entry.display()
    ))
}

// A side conversation can reference a non-head segment of its parent.
// Scan filenames once per instance, only for affected trees, never following
// fork history into a different logical session.
fn backup_session_trees(
    instance: &CodexSyncInstance,
    trash_root: &Path,
    trees: &[Vec<ThreadSnapshot>],
) -> Result<(), String> {
    let mut segments: HashMap<_, _> = trees
        .iter()
        .filter(|tree| tree.iter().any(|s| s.session_kind == "attached"))
        .flatten()
        .map(|s| (&s.id, (&s.rollout_path, Vec::new())))
        .collect();
    if !segments.is_empty() {
        for dir in SESSION_DIRS.map(|name| instance.data_dir.join(name)) {
            if dir.is_symlink() {
                return Err(format!("会话目录不能是符号链接：{}", dir.display()));
            }
            if !dir.try_exists().map_err(|e| e.to_string())? {
                continue;
            }
            for path in list_rollout_files(&dir)? {
                let Some((id, _)) = modules::codex_history_projection_repair::rollout_file_ids(&path) else {
                    continue;
                };
                let Some((head, extra)) = segments.get_mut(&id) else {
                    continue;
                };
                if !rollout_reader::same_storage_path(&path, head)
                    && rollout::resolve_path(&path).map_err(|e| e.to_string())? == path
                {
                    let relative = path.strip_prefix(&instance.data_dir).map_err(|e| e.to_string())?;
                    extra.push(path_to_package_path(relative).ok_or("无效的历史分段路径")?);
                }
            }
        }
    }
    for snapshot in trees.iter().flatten() {
        let files = segments.get(&snapshot.id).map(|(_, files)| files.as_slice());
        copy_snapshot_rollout_to_trash(instance, trash_root, snapshot, files)?;
    }
    Ok(())
}

fn copy_snapshot_rollout_to_trash(
    instance: &CodexSyncInstance,
    trash_root: &Path,
    snapshot: &ThreadSnapshot,
    segments: Option<&[String]>,
) -> Result<(), String> {
    let resolved_path = rollout::resolve_path(&snapshot.rollout_path).map_err(|error| {
        format!("无法定位会话文件，无法备份，未执行删除 ({}): {}", snapshot.rollout_path.display(), error)
    })?;

    let source_root = fs::canonicalize(&snapshot.source_root)
        .map_err(|error| format!("无法定位会话根目录: {}", error))?;
    let source_path = fs::canonicalize(&resolved_path)
        .map_err(|error| format!("无法定位会话文件: {}", error))?;
    let relative_path = source_path.strip_prefix(&source_root).map_err(|_| {
        format!(
            "会话路径不在实例目录中，未执行删除: {}",
            source_path.display()
        )
    })?;
    let entry_dir = trash_root.join(format!(
        "{}--{}",
        sanitize_for_file_name(&instance.id),
        sanitize_for_file_name(&snapshot.id)
    ));
    let file_target = entry_dir.join("files").join(relative_path);
    if let Some(parent) = file_target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("创建废纸篓会话目录失败 ({}): {}", parent.display(), error))?;
    }

    if let Some(files) = segments {
        for file in files {
            let source = source_root.join(file);
            let target = entry_dir.join("segments").join(file);
            fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::copy(&source, &target).map_err(|e| format!("备份历史分段失败: {e}"))?;
            if rollout_session_id(&target)?.as_ref() != Some(&snapshot.id) {
                return Err(format!("历史分段与会话 {} 不匹配，未执行删除", snapshot.id));
            }
        }
    }
    let mut manifest = json!({
        "deletionPending": true,
        "sessionId": snapshot.id,
        "title": snapshot.title,
        "cwd": snapshot.cwd,
        "instanceId": instance.id,
        "instanceName": instance.name,
        "instanceRoot": instance.data_dir,
        "originalRolloutPath": resolved_path,
        "relativeRolloutPath": relative_path.to_string_lossy(),
        "sessionIndexEntry": snapshot.session_index_entry,
        "deletedAt": Utc::now().to_rfc3339(),
        "parentThreadId": snapshot.parent_thread_id,
        "sessionKind": snapshot.session_kind,
    });

    if let Some(files) = segments {
        manifest["segments"] = json!(files);
    }
    fs::create_dir_all(&entry_dir)
        .map_err(|error| format!("创建废纸篓条目失败 ({}): {}", entry_dir.display(), error))?;
    let manifest_path = entry_dir.join("manifest.json");
    let manifest_content = format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest)
            .map_err(|error| format!("序列化会话废纸篓清单失败: {}", error))?
    );
    modules::atomic_write::write_string_atomic(&manifest_path, &manifest_content).map_err(
        |error| {
            format!(
                "写入会话废纸篓清单失败 ({}): {}",
                entry_dir.display(),
                error
            )
        },
    )?;
    let modified_at = modules::codex_session_file_time::read_modified_time(&source_path);
    fs::copy(&source_path, &file_target).map_err(|error| {
        format!(
            "复制会话文件到废纸篓失败 ({} -> {}): {}",
            source_path.display(),
            file_target.display(),
            error
        )
    })?;
    if segments.is_some() && rollout_session_id(&file_target)?.as_ref() != Some(&snapshot.id) {
        return Err(format!("备份与会话 {} 不匹配，未执行删除", snapshot.id));
    }
    modules::codex_session_file_time::restore_modified_time(&file_target, modified_at)
}

fn read_session_index_map(root_dir: &Path) -> Result<HashMap<String, JsonValue>, String> {
    let path = root_dir.join(SESSION_INDEX_FILE);
    if !path.exists() {
        return Ok(HashMap::new());
    }

    let content = fs::read_to_string(&path).map_err(|error| {
        format!(
            "读取 session_index.jsonl 失败 ({}): {}",
            path.display(),
            error
        )
    })?;
    let mut entries = HashMap::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<JsonValue>(trimmed) else {
            continue;
        };
        let Some(id) = parsed.get("id").and_then(JsonValue::as_str) else {
            continue;
        };
        entries.insert(id.to_string(), parsed);
    }

    Ok(entries)
}

fn sanitize_for_file_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
}

fn session_index_title(entry: &JsonValue) -> Option<String> {
    ["thread_name", "threadName", "title", "name"]
        .iter()
        .filter_map(|key| entry.get(*key))
        .find_map(|value| value.as_str().map(str::trim))
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn rollout_file_activity_seconds(path: &Path) -> Option<i64> {
    if rollout_reader::is_compressed(path) {
        let mut decoded = Vec::new();
        rollout_reader::open(path).ok()?.take(ROLLOUT_ACTIVITY_MAX_SCAN_BYTES + 1)
            .read_to_end(&mut decoded).ok()?;
        return (decoded.len() as u64 <= ROLLOUT_ACTIVITY_MAX_SCAN_BYTES)
            .then(|| parse_latest_rollout_activity_seconds(&decoded)).flatten();
    }

    let metadata = fs::metadata(path).ok()?;
    let file_len = metadata.len();
    let mut file = File::open(path).ok()?;
    let mut offset = file_len;
    let mut scanned_bytes = 0u64;
    let mut pending_prefix = Vec::new();

    while offset > 0 && scanned_bytes < ROLLOUT_ACTIVITY_MAX_SCAN_BYTES {
        let remaining_scan = ROLLOUT_ACTIVITY_MAX_SCAN_BYTES - scanned_bytes;
        let chunk_len = ROLLOUT_ACTIVITY_READ_CHUNK_BYTES
            .min(offset as usize)
            .min(remaining_scan as usize);
        if chunk_len == 0 {
            break;
        }
        offset -= chunk_len as u64;
        scanned_bytes += chunk_len as u64;

        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut chunk = vec![0u8; chunk_len];
        file.read_exact(&mut chunk).ok()?;

        let starts_on_line_boundary =
            offset == 0 || byte_before_is_newline(&mut file, offset).ok()?;
        chunk.extend_from_slice(&pending_prefix);

        let parse_from_index = if starts_on_line_boundary {
            pending_prefix.clear();
            0
        } else if let Some(newline_index) = chunk.iter().position(|byte| *byte == b'\n') {
            pending_prefix = chunk[..newline_index].to_vec();
            newline_index + 1
        } else {
            pending_prefix = chunk;
            continue;
        };

        if let Some(timestamp) = parse_latest_rollout_activity_seconds(&chunk[parse_from_index..]) {
            return Some(timestamp);
        }
    }

    if offset == 0 && !pending_prefix.is_empty() {
        parse_latest_rollout_activity_seconds(&pending_prefix)
    } else {
        None
    }
}

fn parse_latest_rollout_activity_seconds(content: &[u8]) -> Option<i64> {
    for line in content.split(|byte| *byte == b'\n').rev() {
        let raw = String::from_utf8_lossy(line);
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<JsonValue>(trimmed) else {
            continue;
        };
        if let Some(timestamp) = parse_rollout_line_timestamp_seconds(&parsed) {
            return Some(timestamp);
        }
    }

    None
}

fn parse_rollout_line_timestamp_seconds(value: &JsonValue) -> Option<i64> {
    value
        .get("timestamp")
        .or_else(|| value.get("time"))
        .or_else(|| value.get("created_at"))
        .or_else(|| value.get("createdAt"))
        .and_then(parse_json_timestamp_seconds)
        .or_else(|| {
            value
                .get("payload")
                .and_then(|payload| {
                    payload
                        .get("timestamp")
                        .or_else(|| payload.get("time"))
                        .or_else(|| payload.get("created_at"))
                        .or_else(|| payload.get("createdAt"))
                })
                .and_then(parse_json_timestamp_seconds)
        })
}

fn parse_json_timestamp_seconds(value: &JsonValue) -> Option<i64> {
    match value {
        JsonValue::Number(number) => number.as_i64().map(normalize_codex_timestamp_seconds),
        JsonValue::String(text) => DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|value| value.timestamp())
            .or_else(|| {
                text.parse::<i64>()
                    .ok()
                    .map(normalize_codex_timestamp_seconds)
            }),
        _ => None,
    }
}

fn normalize_codex_timestamp_seconds(timestamp: i64) -> i64 {
    if timestamp > 10_000_000_000_000 {
        timestamp / 1_000_000
    } else if timestamp > 10_000_000_000 {
        timestamp / 1_000
    } else {
        timestamp
    }
}

fn rollout_file_modified_seconds(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|value| i64::try_from(value.as_secs()).ok())
}

fn parse_deleted_at(value: Option<&str>) -> Option<i64> {
    let parsed = value.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())?;
    Some(parsed.timestamp())
}

fn load_trash_entries() -> Result<Vec<TrashedSessionEntry>, String> {
    load_trash_entries_from_roots(&get_session_trash_roots_for_read()?)
}

fn load_trash_entries_from_roots(roots: &[TrashRoot]) -> Result<Vec<TrashedSessionEntry>, String> {
    read_trash_entries(roots, false)
}

fn read_trash_entries(
    roots: &[TrashRoot],
    preview_only: bool,
) -> Result<Vec<TrashedSessionEntry>, String> {
    let mut entries = Vec::new();

    for root in roots {
        let mut root_entries = match load_trash_entries_from_root(root, preview_only) {
            Ok(root_entries) => root_entries,
            Err(error) if root.optional => {
                modules::logger::log_warn(&format!(
                    "跳过旧会话废纸篓目录，读取失败 ({}): {}",
                    root.path.display(),
                    error
                ));
                continue;
            }
            Err(error) => return Err(error),
        };
        entries.append(&mut root_entries);
    }

    entries.sort_by(|left, right| {
        parse_deleted_at(right.manifest.deleted_at.as_deref())
            .unwrap_or_default()
            .cmp(&parse_deleted_at(left.manifest.deleted_at.as_deref()).unwrap_or_default())
            .then_with(|| left.manifest.session_id.cmp(&right.manifest.session_id))
            .then_with(|| left.manifest.instance_id.cmp(&right.manifest.instance_id))
    });
    Ok(entries)
}

fn load_trash_entries_from_root(
    root: &TrashRoot,
    preview_only: bool,
) -> Result<Vec<TrashedSessionEntry>, String> {
    let root = &root.path;
    // Batch and entry traversal already uses DirEntry::file_type without following links.
    if (preview_only && root.is_symlink()) || !root.exists() {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    let timestamp_dirs = fs::read_dir(&root)
        .map_err(|error| format!("读取会话废纸篓目录失败 ({}): {}", root.display(), error))?;
    for timestamp_dir in timestamp_dirs {
        let timestamp_dir = timestamp_dir
            .map_err(|error| format!("读取会话废纸篓目录项失败 ({}): {}", root.display(), error))?;
        let timestamp_path = timestamp_dir.path();
        let file_type = timestamp_dir.file_type().map_err(|error| {
            format!(
                "读取会话废纸篓目录类型失败 ({}): {}",
                timestamp_path.display(),
                error
            )
        })?;
        if !file_type.is_dir() {
            continue;
        }

        let entry_dirs = fs::read_dir(&timestamp_path).map_err(|error| {
            format!(
                "读取会话废纸篓批次目录失败 ({}): {}",
                timestamp_path.display(),
                error
            )
        })?;
        for entry in entry_dirs {
            let entry = entry.map_err(|error| {
                format!(
                    "读取会话废纸篓条目失败 ({}): {}",
                    timestamp_path.display(),
                    error
                )
            })?;
            let entry_path = entry.path();
            let entry_type = entry.file_type().map_err(|error| {
                format!(
                    "读取会话废纸篓条目类型失败 ({}): {}",
                    entry_path.display(),
                    error
                )
            })?;
            if !entry_type.is_dir() {
                continue;
            }

            let manifest_path = entry_path.join("manifest.json");
            if (preview_only && manifest_path.is_symlink()) || !manifest_path.exists() {
                continue;
            }
            let manifest_content = fs::read_to_string(&manifest_path).map_err(|error| {
                format!(
                    "读取会话废纸篓清单失败 ({}): {}",
                    manifest_path.display(),
                    error
                )
            })?;
            let raw: JsonValue = serde_json::from_str(&manifest_content)
                .map_err(|e| format!("解析废纸篓清单失败: {e}"))?;
            if raw.get("deletionPending").and_then(JsonValue::as_bool) == Some(true) {
                continue;
            }
            let mut manifest = serde_json::from_str::<TrashedSessionManifest>(&manifest_content)
                .map_err(|error| {
                    format!(
                        "解析会话废纸篓清单失败 ({}): {}",
                        manifest_path.display(),
                        error
                    )
                })?;
            let trashed_rollout_path = entry_path
                .join("files")
                .join(PathBuf::from(&manifest.relative_rollout_path));
            // Preview verifies the selected backup's containment before opening any rollout.
            if !preview_only {
                hydrate_trash_relation(&mut manifest, &trashed_rollout_path)?;
            }
            entries.push(TrashedSessionEntry {
                entry_dir: entry_path,
                manifest,
                trashed_rollout_path,
            });
        }
    }

    Ok(entries)
}

fn hydrate_trash_relation(
    manifest: &mut TrashedSessionManifest,
    trashed_rollout_path: &Path,
) -> Result<(), String> {
    if (manifest.parent_thread_id.is_none() || manifest.session_kind.is_none())
        && trashed_rollout_path.is_file()
    {
        if let Some(meta) = read_rollout_session_meta(trashed_rollout_path)? {
            if manifest.parent_thread_id.is_none() {
                manifest.parent_thread_id = parent_thread_id(&meta);
            }
            if manifest.session_kind.is_none() {
                manifest.session_kind = Some(classify_session_kind(&meta));
            }
        }
    }
    Ok(())
}

#[path = "codex_session_restore_publish.rs"]
mod restore_publish;
include!("codex_session_restore.rs");

fn rollout_session_id(path: &Path) -> Result<Option<String>, String> {
    Ok(read_rollout_session_meta(path)?.and_then(|meta| session_meta_id(&meta)))
}

fn format_session_index_updated_at(seconds: i64) -> String {
    Utc.timestamp_opt(seconds, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn build_restored_session_index_entry(
    entry: &TrashedSessionEntry,
    rollout_path: &Path,
) -> JsonValue {
    let mut restored = entry.manifest.session_index_entry.clone();
    if !restored.is_object() {
        restored = json!({});
    }
    let Some(object) = restored.as_object_mut() else {
        return json!({
            "id": entry.manifest.session_id.clone(),
            "thread_name": entry.manifest.title.clone(),
        });
    };
    object.insert(
        "id".to_string(),
        JsonValue::String(entry.manifest.session_id.clone()),
    );
    if !entry.manifest.title.trim().is_empty() {
        object
            .entry("thread_name".to_string())
            .or_insert_with(|| JsonValue::String(entry.manifest.title.clone()));
    }
    if let Some(updated_at) = rollout_file_activity_seconds(rollout_path)
        .or_else(|| rollout_file_modified_seconds(rollout_path))
    {
        object.insert(
            "updated_at".to_string(),
            JsonValue::String(format_session_index_updated_at(updated_at)),
        );
    }
    restored
}

fn merge_session_index_entry(existing: JsonValue, restored: &JsonValue) -> JsonValue {
    let (JsonValue::Object(mut existing_object), JsonValue::Object(restored_object)) =
        (existing, restored)
    else {
        return restored.clone();
    };
    for (key, value) in restored_object {
        existing_object.insert(key.clone(), value.clone());
    }
    JsonValue::Object(existing_object)
}

fn upsert_session_index_with_entry(
    root_dir: &Path,
    session_id: &str,
    entry: &JsonValue,
) -> Result<(), String> {
    let path = root_dir.join(SESSION_INDEX_FILE);
    let existing = read_session_index_map(root_dir)?.remove(session_id);
    let merged = existing.map(|existing| merge_session_index_entry(existing, entry))
        .unwrap_or_else(|| entry.clone());
    let serialized = serde_json::to_string(&merged)
        .map_err(|error| format!("序列化 session_index 条目失败 ({}): {}", session_id, error))?;
    // Official 26.1021 index updates are append-only; the newest matching entry
    // wins. Prefix a newline so an interrupted old tail cannot hide this entry.
    let content = format!("\n{}\n", serialized);
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)
        .map_err(|error| format!("写入 session_index.jsonl 失败 ({}): {}", path.display(), error))?;
    file.write_all(content.as_bytes()).and_then(|_| file.sync_data())
        .map_err(|error| format!("写入 session_index.jsonl 失败 ({}): {}", path.display(), error))
}

fn delete_trash_entries(
    entries: &[TrashedSessionEntry],
) -> Result<(HashSet<String>, usize, u64), String> {
    let mut deleted_session_ids = HashSet::new();
    let mut deleted_entry_count = 0usize;
    let mut freed_size_bytes = 0u64;

    for entry in entries {
        freed_size_bytes =
            freed_size_bytes.saturating_add(calculate_path_size(&entry.entry_dir).unwrap_or(0));
        remove_path_recursively(&entry.entry_dir)?;
        cleanup_empty_trash_ancestors(&entry.entry_dir);
        deleted_session_ids.insert(entry.manifest.session_id.clone());
        deleted_entry_count += 1;
    }

    Ok((deleted_session_ids, deleted_entry_count, freed_size_bytes))
}

fn calculate_path_size(path: &Path) -> Result<u64, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("读取路径大小失败 ({}): {}", path.display(), error))?;
    let file_type = metadata.file_type();
    if file_type.is_file() || file_type.is_symlink() {
        return Ok(metadata.len());
    }
    if !file_type.is_dir() {
        return Ok(metadata.len());
    }

    let mut total = metadata.len();
    for entry in fs::read_dir(path)
        .map_err(|error| format!("读取目录大小失败 ({}): {}", path.display(), error))?
    {
        let entry =
            entry.map_err(|error| format!("读取目录项大小失败 ({}): {}", path.display(), error))?;
        total = total.saturating_add(calculate_path_size(&entry.path())?);
    }
    Ok(total)
}

fn remove_path_recursively(path: &Path) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "读取待删除路径失败 ({}): {}",
                path.display(),
                error
            ))
        }
    };
    let file_type = metadata.file_type();
    if file_type.is_dir() && !file_type.is_symlink() {
        fs::remove_dir_all(path)
            .map_err(|error| format!("删除目录失败 ({}): {}", path.display(), error))
    } else {
        fs::remove_file(path)
            .map_err(|error| format!("删除文件失败 ({}): {}", path.display(), error))
    }
}

fn format_bytes(value: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    let value = value as f64;
    if value >= GB {
        format!("{:.1} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{} B", value as u64)
    }
}

fn cleanup_empty_trash_ancestors(entry_dir: &Path) {
    let mut current = entry_dir.parent();
    while let Some(dir) = current {
        if dir.file_name().and_then(|value| value.to_str()) == Some(SESSION_TRASH_ROOT_DIR) {
            break;
        }
        let is_empty = fs::read_dir(dir)
            .ok()
            .and_then(|mut iterator| iterator.next().transpose().ok())
            .flatten()
            .is_none();
        if !is_empty {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

#[cfg(test)]
#[path = "codex_session_manager_tests.rs"]
mod tests;
