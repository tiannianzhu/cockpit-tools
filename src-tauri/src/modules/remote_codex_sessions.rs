use crate::modules::codex_session_manager::{emit_session_transfer_progress, normalize_session_id_list};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use tauri::Emitter;
use uuid::Uuid;

const EXPORT_LIMIT: u64 = 64 * 1024 * 1024;
const CHUNK_SIZE: usize = 512 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCodexSession {
    pub id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub updated_at: i64,
    pub session_kind: String,
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    pub archived: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCodexSessionList {
    pub sessions: Vec<RemoteCodexSession>,
    pub total: usize,
    #[serde(default)]
    pub pending_trash: Vec<PendingRemoteTrash>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRemoteTrash {
    pub id: String,
    pub title: String,
    pub session_count: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCodexSessionTrashEntry {
    pub id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub session_kind: String,
    pub parent_thread_id: Option<String>,
    pub trash_root_id: String,
    pub deleted_at: i64,
    pub archived: bool,
    pub size_bytes: u64,
    #[serde(default)]
    pub session_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCodexSessionTrashSummary {
    pub trashed_session_count: usize,
    pub failures: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCodexSessionPurgeResult {
    pub purged_roots: usize,
    pub purged_sessions: usize,
}

fn registered_server(server_id: &str) -> Result<crate::models::ssh_server::SshServer, String> {
    crate::modules::ssh_server::list_servers()?
        .servers
        .into_iter()
        .find(|server| server.id == server_id)
        .ok_or_else(|| "Remote host is no longer registered".into())
}

fn report_progress(
    app: &tauri::AppHandle,
) -> impl Fn(crate::modules::codex_session_manager::CodexSessionTransferProgress) + '_ {
    |progress| {
        let _ = app.emit(
            crate::modules::codex_session_manager::SESSION_TRANSFER_PROGRESS_EVENT,
            progress,
        );
    }
}

async fn selected_package_sessions(
    server_id: &str,
    session_ids: Vec<String>,
    expand_descendants: bool,
) -> Result<(usize, Vec<RemoteCodexSession>, String), String> {
    let requested = normalize_session_id_list(session_ids);
    if requested.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }
    for id in &requested {
        valid_id(id)?;
    }
    let server = registered_server(server_id)?;
    let rows = list(server_id).await?.sessions;
    let mut included = requested.clone();
    if expand_descendants {
        loop {
            let before = included.len();
            for row in &rows {
                if row
                    .parent_thread_id
                    .as_ref()
                    .is_some_and(|parent| included.contains(parent))
                {
                    included.insert(row.id.clone());
                }
            }
            if included.len() == before {
                break;
            }
        }
    }
    let selected = rows
        .into_iter()
        .filter(|row| included.contains(&row.id))
        .collect();
    Ok((requested.len(), selected, server.name))
}

pub async fn preview_package_export(
    server_id: &str,
    session_ids: Vec<String>,
) -> Result<crate::modules::codex_session_manager::CodexSessionExportPreview, String> {
    use crate::modules::codex_session_manager::{
        CodexSessionExportPreview, CodexSessionExportPreviewItem,
    };
    let (requested_count, rows, source_name) =
        selected_package_sessions(server_id, session_ids, true).await?;
    let total_size_bytes = rows.iter().map(|row| row.size_bytes).sum();
    let items = rows
        .into_iter()
        .map(|row| CodexSessionExportPreviewItem {
            session_id: row.id,
            title: row.title,
            cwd: row.cwd.unwrap_or_default(),
            updated_at: Some(row.updated_at),
            size_bytes: row.size_bytes,
            source_instance_id: server_id.to_string(),
            source_instance_name: source_name.clone(),
        })
        .collect::<Vec<_>>();
    Ok(CodexSessionExportPreview {
        requested_session_count: requested_count,
        exportable_session_count: items.len(),
        missing_session_count: requested_count.saturating_sub(items.len()),
        total_size_bytes,
        items,
        unavailable: Vec::new(),
    })
}

pub async fn export_package(
    server_id: &str,
    session_ids: Vec<String>,
    output_path: String,
    transfer_id: Option<String>,
    app: tauri::AppHandle,
) -> Result<crate::modules::codex_session_manager::CodexSessionExportSummary, String> {
    use crate::modules::codex_session_manager::{export_session_package, SessionPackageSource};
    let (requested_count, rows, source_name) =
        selected_package_sessions(server_id, session_ids, false).await?;
    let staging = tempfile::tempdir().map_err(|e| format!("Cannot stage remote export: {e}"))?;
    let mut sources = Vec::with_capacity(rows.len());
    let total = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        emit_session_transfer_progress(
            Some(&report_progress(&app)),
            transfer_id.as_deref(),
            "export",
            "download",
            index,
            total,
            Some(row.title.clone()),
            true,
        );
        let staged = staging.path().join(format!("rollout-{}.jsonl", row.id));
        let relative_rollout_path = download_session(
            server_id,
            &row.id,
            staged.to_str().ok_or("Invalid staging path")?,
        )
        .await?;
        sources.push(SessionPackageSource {
            session_id: row.id.clone(),
            title: row.title.clone(),
            cwd: row.cwd.unwrap_or_default(),
            updated_at: Some(row.updated_at),
            relative_rollout_path,
            rollout_path: staged,
            session_index_entry: json!({"id": row.id, "thread_name": row.title}),
            source_instance_id: server_id.to_string(),
            source_instance_name: source_name.clone(),
            source_root: None,
        });
        emit_session_transfer_progress(
            Some(&report_progress(&app)),
            transfer_id.as_deref(),
            "export",
            "download",
            index + 1,
            total,
            None,
            true,
        );
    }
    tauri::async_runtime::spawn_blocking(move || {
        let _staging = staging;
        export_session_package(
            sources,
            requested_count,
            output_path,
            transfer_id,
            Some(&report_progress(&app)),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn existing_session_ids(server_id: &str) -> Result<HashSet<String>, String> {
    let result = call(server_id, json!({"action":"existingIds"})).await?;
    let ids: Vec<String> =
        serde_json::from_value(result).map_err(|e| format!("Invalid remote ID list: {e}"))?;
    Ok(ids.into_iter().collect())
}

pub async fn preview_package_import(
    server_id: &str,
    import_file_path: String,
) -> Result<crate::modules::codex_session_manager::CodexSessionImportPreview, String> {
    let server = registered_server(server_id)?;
    let existing = existing_session_ids(server_id).await?;
    tauri::async_runtime::spawn_blocking(move || {
        preview_remote_import(import_file_path, server.id, server.name, existing)
    })
    .await
    .map_err(|error| error.to_string())?
}

pub(crate) fn preview_remote_import(
    import_file_path: String,
    server_id: String,
    server_name: String,
    existing: HashSet<String>,
) -> Result<crate::modules::codex_session_manager::CodexSessionImportPreview, String> {
    use crate::modules::codex_session_manager::{
        open_session_package, read_session_export_manifest, verify_remote_session_entry,
        CodexSessionImportPreview, CodexSessionImportPreviewItem,
    };
    let path = Path::new(import_file_path.trim());
    let mut archive = open_session_package(path)?;
    let manifest = read_session_export_manifest(&mut archive)?;
    let duplicates = manifest.duplicate_ids();
    let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
    let entry = staging.path().join("verified.jsonl");
    let items = manifest
        .sessions
        .iter()
        .map(|item| {
            let verified = valid_id(&item.session_id).and_then(|()| {
                if duplicates.contains(item.session_id.as_str()) {
                    return Err(format!("duplicate session ID {}", item.session_id));
                }
                verify_remote_session_entry(&mut archive, item, &entry)
            });
            let (status, reason) = if let Err(error) = verified {
                ("invalid", Some(error))
            } else if existing.contains(&item.session_id) {
                (
                    "conflict",
                    Some("目标主机已存在相同 ID 的会话，已跳过避免覆盖".to_string()),
                )
            } else {
                ("ready", None)
            };
            CodexSessionImportPreviewItem {
                session_id: item.session_id.clone(),
                title: item.title.clone(),
                cwd: item.cwd.clone(),
                updated_at: item.updated_at,
                size_bytes: item.size_bytes,
                status: status.to_string(),
                reason,
                existing_instance_names: if existing.contains(&item.session_id) {
                    vec![server_name.clone()]
                } else {
                    Vec::new()
                },
            }
        })
        .collect::<Vec<_>>();
    let importable_session_count = items.iter().filter(|item| item.status == "ready").count();
    Ok(CodexSessionImportPreview {
        package_version: manifest.package_version,
        exported_at: Some(manifest.exported_at),
        import_file_path,
        target_instance_id: server_id,
        target_instance_name: server_name,
        total_session_count: items.len(),
        importable_session_count,
        items,
    })
}

pub async fn import_package(
    server_id: &str,
    import_file_path: String,
    session_ids: Vec<String>,
    transfer_id: Option<String>,
    app: tauri::AppHandle,
) -> Result<crate::modules::codex_session_manager::CodexSessionImportSummary, String> {
    use crate::modules::codex_session_manager::{
        package_import_relative_path, read_session_export_entry_bytes,
        read_session_export_manifest_from_path, validate_manifest_item, CodexSessionImportSummary,
    };
    let requested = normalize_session_id_list(session_ids);
    if requested.is_empty() {
        return Err("请至少选择一条要导入的会话".to_string());
    }
    let path = PathBuf::from(import_file_path.trim());
    let manifest =
        tauri::async_runtime::spawn_blocking(move || read_session_export_manifest_from_path(&path))
            .await
            .map_err(|e| e.to_string())??;
    let selected = manifest
        .sessions
        .iter()
        .filter(|item| requested.contains(&item.session_id))
        .cloned()
        .collect::<Vec<_>>();
    let duplicates = manifest.duplicate_ids();
    for item in &selected {
        validate_manifest_item(item)?;
        valid_id(&item.session_id)?;
        if duplicates.contains(item.session_id.as_str()) {
            return Err("Duplicate session ID in package manifest".to_string());
        }
    }
    let server = registered_server(server_id)?;
    let existing = existing_session_ids(server_id).await?;
    if let Some(item) = selected
        .iter()
        .find(|item| existing.contains(&item.session_id))
    {
        return Err(format!(
            "Remote session ID already exists: {}",
            item.session_id
        ));
    }
    if selected.is_empty() {
        return Ok(CodexSessionImportSummary {
            requested_session_count: requested.len(),
            imported_session_count: 0,
            skipped_session_count: requested.len(),
            target_instance_id: server_id.to_string(),
            target_instance_name: server.name,
            message: "没有匹配的会话可导入".to_string(),
        });
    }
    let reporter = report_progress(&app);
    let staging_id = Uuid::new_v4().to_string();
    let mut members = Vec::with_capacity(selected.len());
    let stage_result = async {
        for (index, item) in selected.iter().enumerate() {
            emit_session_transfer_progress(Some(&reporter), transfer_id.as_deref(), "import", "read", index, selected.len(), Some(item.title.clone()), true);
            let package_path = PathBuf::from(import_file_path.trim());
            let item_copy = item.clone();
            let bytes = tauri::async_runtime::spawn_blocking(move || {
                read_session_export_entry_bytes(&package_path, &item_copy)
            })
            .await
            .map_err(|e| e.to_string())??;
            for (index, chunk) in bytes.chunks(CHUNK_SIZE).enumerate() {
                call(
                    server_id,
                    json!({"action":"importStage","transferId":staging_id,"id":item.session_id,"offset":index*CHUNK_SIZE,"totalBytes":bytes.len(),"sha256":item.sha256,"data":STANDARD.encode(chunk)}),
                )
                .await?;
            }
            let relative_path = package_import_relative_path(item);
            let archived = relative_path.starts_with("archived_sessions/");
            members.push(json!({"id":item.session_id,"title":item.title,"relativePath":relative_path,"archived":archived,"sha256":item.sha256,"sizeBytes":item.size_bytes}));
            emit_session_transfer_progress(Some(&reporter), transfer_id.as_deref(), "import", "write", index+1, selected.len(), None, true);
        }
        emit_session_transfer_progress(Some(&reporter), transfer_id.as_deref(), "import", "rebuild", selected.len(), selected.len(), None, true);
        let result = call(
            server_id,
            json!({"action":"importCommit","transferId":staging_id,"members":members}),
        )
        .await
        .map_err(|error| format!("{error}; remote import may have registered some sessions or copied files; refresh the session list before retrying"))?;
        Ok::<usize, String>(result.get("importedCount").and_then(Value::as_u64).ok_or("Missing import count")? as usize)
    }
    .await;
    if stage_result.is_err() {
        let _ = call(
            server_id,
            json!({"action":"importAbort","transferId":staging_id}),
        )
        .await;
    }
    let imported_count = stage_result?;
    emit_session_transfer_progress(
        Some(&reporter),
        transfer_id.as_deref(),
        "import",
        "done",
        imported_count,
        selected.len(),
        None,
        false,
    );
    Ok(CodexSessionImportSummary {
        requested_session_count: requested.len(),
        imported_session_count: imported_count,
        skipped_session_count: requested.len().saturating_sub(imported_count),
        target_instance_id: server_id.to_string(),
        target_instance_name: server.name.clone(),
        message: format!("已导入 {} 条会话到 {}", imported_count, server.name),
    })
}

async fn call(server_id: &str, payload: Value) -> Result<Value, String> {
    call_with_timeout(server_id, payload, 30).await
}

async fn call_with_timeout(
    server_id: &str,
    payload: Value,
    timeout: u64,
) -> Result<Value, String> {
    let output =
        crate::modules::ssh_server::sessions::run_python(server_id, REMOTE_SCRIPT, &payload, timeout)
            .await?;
    let response: Value = serde_json::from_str(output.trim())
        .map_err(|e| format!("Invalid remote session response: {e}"))?;
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Remote session operation failed")
            .to_string());
    }
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

fn valid_id(id: &str) -> Result<(), String> {
    Uuid::parse_str(id)
        .map(|_| ())
        .map_err(|_| "Invalid session ID".to_string())
}

pub async fn open_target(server_id: &str, session_id: &str, folder: bool) -> Result<(), String> {
    valid_id(session_id)?;
    let server = registered_server(server_id)?;
    let config = tokio::process::Command::new("ssh")
        .args(["-G", "--", &server.host])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !config.status.success() {
        return Err("无法读取 VS Code 使用的 SSH 配置".into());
    }
    let config = String::from_utf8_lossy(&config.stdout);
    let setting = |key: &str| {
        config.lines().find_map(|line| {
            line.split_once(' ')
                .filter(|(name, _)| *name == key)
                .map(|(_, value)| value.trim())
        })
    };
    if (!server.username.is_empty() && setting("user") != Some(server.username.as_str()))
        || (server.port != 0
            && setting("port").and_then(|port| port.parse::<u16>().ok()) != Some(server.port))
    {
        return Err("此主机的 SSH 别名配置与 Cockpit 的用户名或端口不一致，请先在 SSH 配置中保持一致后使用 VS Code 打开".into());
    }
    if let crate::models::ssh_server::SshAuthConfig::PrivateKeyFile { path } = &server.auth {
        if !config
            .lines()
            .any(|line| line.strip_prefix("identityfile ") == Some(path.as_str()))
        {
            return Err(
                "请先在此主机的 SSH 配置中设置与 Cockpit 一致的 IdentityFile，再使用 VS Code 打开"
                    .into(),
            );
        }
    }
    let result = call(
        server_id,
        json!({"action":"location", "id":session_id, "folder":folder}),
    )
    .await?;
    let path = result
        .get("path")
        .and_then(Value::as_str)
        .ok_or("Missing remote path")?;
    // VS Code Remote SSH resolves this host through the user's existing SSH config.
    let uri = format!(
        "vscode-remote://ssh-remote+{}/{}",
        urlencoding::encode(&server.host),
        path.trim_start_matches('/')
            .split('/')
            .map(|part| urlencoding::encode(part).into_owned())
            .collect::<Vec<_>>()
            .join("/")
    );
    #[cfg(target_os = "macos")]
    let executable = "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code";
    #[cfg(not(target_os = "macos"))]
    let executable = "code";
    let output = tokio::process::Command::new(executable)
        .arg(if folder { "--folder-uri" } else { "--file-uri" })
        .arg(uri)
        .output()
        .await
        .map_err(|e| format!("无法启动 VS Code（需要 Remote SSH 扩展）：{e}"))?;
    if !output.status.success() {
        return Err(format!(
            "无法打开远程会话：{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

const USAGE_SOURCES: [(&str, &str); 16] = [
    (
        "Cargo.toml",
        include_str!("../../../crates/cockpit-session-usage/Cargo.toml"),
    ),
    (
        "Cargo.lock",
        include_str!("../../../crates/cockpit-session-usage/Cargo.lock"),
    ),
    (
        "src/lib.rs",
        include_str!("../../../crates/cockpit-session-usage/src/lib.rs"),
    ),
    (
        "src/main.rs",
        include_str!("../../../crates/cockpit-session-usage/src/main.rs"),
    ),
    (
        "src/rollout.rs",
        include_str!("../../../crates/cockpit-session-usage/src/rollout.rs"),
    ),
    (
        "src/checkpoint.rs",
        include_str!("../../../crates/cockpit-session-usage/src/checkpoint.rs"),
    ),
    (
        "src/parent_index.rs",
        include_str!("../../../crates/cockpit-session-usage/src/parent_index.rs"),
    ),
    (
        "src/rewrite.rs",
        include_str!("../../../crates/cockpit-session-usage/src/rewrite.rs"),
    ),
    (
        "src/rollup.rs",
        include_str!("../../../crates/cockpit-session-usage/src/rollup.rs"),
    ),
    (
        "src/segmented.rs",
        include_str!("../../../crates/cockpit-session-usage/src/segmented.rs"),
    ),
    (
        "src-tauri/src/modules/usage_rollup.rs",
        include_str!("usage_rollup.rs"),
    ),
    (
        "src/details.rs",
        include_str!("../../../crates/cockpit-session-usage/src/details.rs"),
    ),
    (
        "src/projects.rs",
        include_str!("../../../crates/cockpit-session-usage/src/projects.rs"),
    ),
    (
        "src/cursor_index.rs",
        include_str!("../../../crates/cockpit-session-usage/src/cursor_index.rs"),
    ),
    (
        "src/rebuild.rs",
        include_str!("../../../crates/cockpit-session-usage/src/rebuild.rs"),
    ),
    (
        "src/report.rs",
        include_str!("../../../crates/cockpit-session-usage/src/report.rs"),
    ),
];

async fn usage_request(
    server_id: &str,
    action: &str,
    rebuild: bool,
    query: &cockpit_session_usage::CodexSessionUsageQuery,
) -> Result<Value, String> {
    use sha2::{Digest, Sha256};
    let server = registered_server(server_id)?;
    let mut hash = Sha256::new();
    for (name, content) in USAGE_SOURCES {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(content.as_bytes());
        hash.update([0]);
    }
    let mut request = json!({"action":action, "version":format!("{:x}", hash.finalize()),
        "instanceId":server_id, "instanceName":if server.name.is_empty() {server.host} else {server.name},
        "rebuild":rebuild, "query":query, "timeZone":iana_time_zone::get_timezone().ok()});
    for install in [false, true] {
        if install {
            request["sources"] = serde_json::to_value(
                USAGE_SOURCES
                    .into_iter()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
            .map_err(|e| e.to_string())?;
        }
        let output = crate::modules::ssh_server::sessions::run_python(
            server_id,
            include_str!("remote_usage.py"),
            &request,
            1200, // First-use compilation and full usage rebuilds can take several minutes.
        )
        .await?;
        let response: Value = serde_json::from_str(output.trim())
            .map_err(|e| format!("Invalid remote usage response: {e}"))?;
        if response["ok"] != true {
            return Err(response["error"]
                .as_str()
                .unwrap_or("Remote usage failed")
                .to_string());
        }
        if response["result"]["needsInstall"] == true {
            continue;
        }
        return Ok(response["result"]["report"].clone());
    }
    Err("远端统计程序安装后不可用".into())
}

pub async fn query_usage(
    server_id: &str,
    query: cockpit_session_usage::CodexSessionUsageQuery,
) -> Result<cockpit_session_usage::CodexSessionUsageReport, String> {
    let mut report =
        serde_json::from_value(usage_request(server_id, "query", false, &query).await?)
            .map_err(|e| format!("Invalid remote usage report: {e}"))?;
    crate::modules::codex_session_usage::apply_report_cost(&mut report);
    Ok(report)
}

pub async fn sync_usage(
    server_id: &str,
    rebuild: bool,
    query: cockpit_session_usage::CodexSessionUsageQuery,
) -> Result<cockpit_session_usage::CodexSessionUsageSyncResult, String> {
    let mut result: cockpit_session_usage::CodexSessionUsageSyncResult =
        serde_json::from_value(usage_request(server_id, "sync", rebuild, &query).await?)
            .map_err(|e| format!("Invalid remote usage result: {e}"))?;
    if let Some(report) = result.report.as_mut() {
        crate::modules::codex_session_usage::apply_report_cost(report);
    }
    Ok(result)
}

pub async fn list(server_id: &str) -> Result<RemoteCodexSessionList, String> {
    let result = call(server_id, json!({"action":"list"})).await?;
    serde_json::from_value(result).map_err(|e| format!("Invalid session list: {e}"))
}

pub async fn preview(
    server_id: &str,
    session_id: &str,
    trash_root_id: Option<&str>,
    details: bool,
) -> Result<Value, String> {
    valid_id(session_id)?;
    if let Some(root) = trash_root_id {
        valid_id(root)?;
    }
    call(
        server_id,
        json!({"action":"preview", "id":session_id, "trashRootId":trash_root_id, "details":details}),
    )
    .await
}

pub async fn trash(
    server_id: &str,
    session_ids: Vec<String>,
    resume_only: bool,
) -> Result<RemoteCodexSessionTrashSummary, String> {
    let ids = crate::modules::codex_official_app_server::dedupe_session_ids(&session_ids);
    if ids.is_empty() {
        return Err("请至少选择一条会话".to_string());
    }
    for id in &ids {
        valid_id(id)?;
    }
    // Each backup and delete advances the remote watchdog. SSH allows extra
    // time for connection setup, cleanup and the final report.
    let idle_seconds = 90;
    let result = call_with_timeout(
        server_id,
        json!({"action":"trash", "ids":ids, "resumeOnly":resume_only, "idleSeconds":idle_seconds}),
        idle_seconds + 60,
    )
    .await?;
    serde_json::from_value(result).map_err(|e| format!("Invalid trash result: {e}"))
}

pub async fn list_trash(server_id: &str) -> Result<Vec<RemoteCodexSessionTrashEntry>, String> {
    let result = call(server_id, json!({"action":"listTrash"})).await?;
    serde_json::from_value(result).map_err(|e| format!("Invalid trash list: {e}"))
}

pub async fn restore(server_id: &str, session_id: &str) -> Result<RemoteCodexSession, String> {
    valid_id(session_id)?;
    let result = call(server_id, json!({"action":"restore", "id":session_id})).await?;
    serde_json::from_value(result).map_err(|e| format!("Invalid restore result: {e}"))
}

pub async fn purge(
    server_id: &str,
    session_id: &str,
) -> Result<RemoteCodexSessionPurgeResult, String> {
    valid_id(session_id)?;
    let result = call(server_id, json!({"action":"purge", "id":session_id})).await?;
    serde_json::from_value(result).map_err(|e| format!("Invalid purge result: {e}"))
}

pub async fn clear_trash(server_id: &str) -> Result<RemoteCodexSessionPurgeResult, String> {
    let result = call(server_id, json!({"action":"clearTrash"})).await?;
    serde_json::from_value(result).map_err(|e| format!("Invalid clear trash result: {e}"))
}

async fn download_session(
    server_id: &str,
    session_id: &str,
    output_path: &str,
) -> Result<String, String> {
    valid_id(session_id)?;
    let target = Path::new(output_path);
    if target.extension().and_then(|s| s.to_str()) != Some("jsonl")
        || !target.parent().is_some_and(Path::is_dir)
    {
        return Err("Choose an existing directory and a .jsonl output filename".to_string());
    }
    if target.exists() {
        return Err("Export target already exists".to_string());
    }
    let first = call(
        server_id,
        json!({"action":"readChunk", "id":session_id, "offset":0, "size":CHUNK_SIZE}),
    )
    .await?;
    let total = first
        .get("totalBytes")
        .and_then(Value::as_u64)
        .ok_or("Missing transcript size")?;
    let signature = first
        .get("signature")
        .and_then(Value::as_str)
        .ok_or("Missing transcript signature")?
        .to_string();
    let relative_path = first
        .get("relativePath")
        .and_then(Value::as_str)
        .ok_or("Missing remote rollout path")?
        .to_string();
    if total > EXPORT_LIMIT {
        return Err("Transcript exceeds the 64 MiB export limit".to_string());
    }
    let parent = target.parent().ok_or("Missing export directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("Cannot create temporary export: {e}"))?;
    let mut offset = 0u64;
    let mut chunk = first;
    loop {
        if chunk.get("totalBytes").and_then(Value::as_u64) != Some(total) {
            return Err("Remote transcript changed during export".to_string());
        }
        if chunk.get("signature").and_then(Value::as_str) != Some(signature.as_str()) {
            return Err("Remote transcript changed during export".to_string());
        }
        let encoded = chunk
            .get("data")
            .and_then(Value::as_str)
            .ok_or("Missing export chunk")?;
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|e| format!("Invalid export chunk: {e}"))?;
        if bytes.is_empty() && offset < total {
            return Err("Remote export ended early".to_string());
        }
        temp.write_all(&bytes)
            .map_err(|e| format!("Cannot write export: {e}"))?;
        offset += bytes.len() as u64;
        if offset == total {
            break;
        }
        if offset > total {
            return Err("Remote export exceeded expected size".to_string());
        }
        chunk = call(
            server_id,
            json!({"action":"readChunk", "id":session_id, "offset":offset, "size":CHUNK_SIZE}),
        )
        .await?;
    }
    temp.as_file().sync_all()
        .map_err(|e| format!("Cannot sync export: {e}"))?;
    temp.persist_noclobber(target)
        .map_err(|e| format!("Cannot finalize export: {e}"))?;
    Ok(relative_path)
}

const REMOTE_SCRIPT: &str = r#"
import base64, collections, contextlib, fcntl, hashlib, json, os, pathlib, queue, re, shutil, socket, sqlite3, subprocess, sys, threading, time, uuid

def fail(message):
    raise ValueError(message)

def session_id(value):
    try: return str(uuid.UUID(value))
    except (ValueError, AttributeError, TypeError): fail('Invalid session ID')

def safe_file(path):
    if path.is_symlink() or not path.is_file(): fail('Unsafe or missing session file')
    return path

def safe_dir(path):
    if path.is_symlink(): fail('Symlinked session directory is not allowed')
    return path

def rollout_path(root, thread, allow_compressed=False):
    raw = thread.get('path')
    if not isinstance(raw, str) or not raw: fail('Official thread has no rollout path')
    path = pathlib.Path(raw)
    if not path.is_absolute(): fail('Official rollout path is not absolute')
    if allow_compressed:
        if path.name.endswith('.jsonl.zst'): path=path.with_suffix('')
        if not path.is_file() and not path.is_symlink(): path=pathlib.Path(str(path)+'.zst')
    if path.is_symlink(): fail('Symlinked session file is not allowed')
    path = path.resolve(strict=True)
    if root not in path.parents or path.relative_to(root).parts[0] not in ('sessions','archived_sessions'):
        fail('Official rollout path is outside the registered Codex home')
    safe_file(path)
    return path

def relative_path(value):
    if not isinstance(value, str): fail('Invalid trash manifest path')
    path = pathlib.PurePosixPath(value)
    if path.is_absolute() or '..' in path.parts or len(path.parts) < 2 or path.parts[0] not in ('sessions','archived_sessions') or path.suffix != '.jsonl':
        fail('Invalid trash manifest path')
    return pathlib.Path(*path.parts)

def trash_root(root):
    data_dir = safe_dir(pathlib.Path.home() / '.antigravity_cockpit')
    return safe_dir(data_dir / 'cockpit-tools-codex-session-trash')

def import_directory(root,transfer):
    return safe_dir(safe_dir(root/'cockpit-tools-remote-session-import')/session_id(transfer))

def rollout_name_matches(path,sid):
    stem=path.stem
    if '_' in stem:
        stem,segment=stem.rsplit('_',1)
        session_id(segment)
    return path.suffix=='.jsonl' and stem.startswith('rollout-') and stem.endswith('-'+sid)

def family_segments(root,members):
    # The index holds only the current head. A revert can leave earlier
    # segments with the same logical ID in either rollout tree.
    heads={member['id']:member['relativePath'] for member,*_ in members}
    def walk_error(exc): raise exc
    for name in ('sessions','archived_sessions'):
        base=safe_dir(root/name)
        if not base.exists(): continue
        for directory,_,files in os.walk(base,onerror=walk_error):
            for filename in files:
                if not filename.startswith('rollout-'): continue
                match=re.search(r'-([0-9a-f-]{36})(?:_[0-9a-f-]{36})?\.jsonl(?:\.zst)?$',filename)
                if not match or match[1] not in heads: continue
                path=pathlib.Path(directory,filename)
                logical=path.with_suffix('') if filename.endswith('.zst') else path
                relative=logical.relative_to(root).as_posix()
                if relative==heads[match[1]] or (logical!=path and logical.is_file()): continue
                yield relative,safe_file(path)

def trash_segments(root,sid,data,members):
    base=safe_dir(trash_root(root)/sid/'segments')
    ids={member['id'] for member,_,_ in members}
    seen={relative for _,_,relative in members}
    for raw in data.get('segments',[]):
        relative=relative_path(raw)
        if relative in seen: fail('Duplicate segment in trash manifest')
        seen.add(relative)
        file=base/relative
        if file.resolve()!=base.resolve()/relative: fail('Symlinked backup segment is not allowed')
        mid=session_id(backup_session_meta(safe_file(file)).get('id'))
        if mid not in ids or not rollout_name_matches(relative,mid): fail('Trash segment session ID mismatch')
        yield None,file,relative

def trash_manifest(root,sid):
    entry = safe_dir(trash_root(root) / sid)
    data = json.loads(safe_file(entry / 'manifest.json').read_text())
    if not isinstance(data,dict) or data.get('id') != sid: fail('Trash manifest ID mismatch')
    return entry,data

def pending_trash(root,indexed):
    # Discovery reads only manifests. Confirmation revalidates every rollout.
    base=trash_root(root)
    if not base.is_dir(): return []
    pending=[]
    for entry in base.iterdir():
        if entry.name in indexed or entry.is_symlink() or not entry.is_dir(): continue
        try:
            sid=session_id(entry.name)
            _,data=trash_manifest(root,sid)
            if data.get('deletionPending') is not True or data.get('codexHome',str(root))!=str(root): continue
            if not isinstance(data.get('descendants'),list): continue
            pending.append(dict(id=sid,title=str(data.get('title') or sid),sessionCount=1+len(data['descendants'])))
        except (ValueError,OSError): continue
    return pending

def trash_members(root, sid):
    entry,data=trash_manifest(root,sid)
    members = [(data,safe_file(entry / 'rollout.jsonl'),relative_path(data.get('relativePath')))]
    seen = {sid}
    for member in data.get('descendants',[]):
        mid = session_id(member.get('id'))
        if mid in seen: fail('Duplicate session in trash manifest')
        seen.add(mid)
        if member.get('dbOnly') is True:
            members.append((member,None,None))
        else:
            members.append((member,safe_file(entry / ('rollout-' + mid + '.jsonl')),relative_path(member.get('relativePath'))))
    for member,file,relative in members:
        if file is None: continue
        mid=session_id(member.get('id'))
        if not rollout_name_matches(relative,mid): fail('Trash manifest path ID mismatch')
        if backup_session_meta(file).get('id')!=mid: fail('Trash backup session ID mismatch')
    return data,members

def open_rollout(file):
    if file.name.endswith('.jsonl.zst'):
        try: from compression import zstd
        except ImportError: fail('Reading compressed Codex sessions requires Python 3.14 or newer')
        return zstd.open(file,'rb')
    return file.open('rb')

def rollout_meta(first):
    try: record=json.loads(first)
    except (ValueError,UnicodeError): return {}
    payload=record.get('payload') if isinstance(record,dict) and record.get('type')=='session_meta' else None
    return payload if isinstance(payload,dict) else {}

def backup_session_meta(file):
    with open_rollout(file) as stream: return rollout_meta(stream.readline(1024*1024))

def trash_group(root,sid):
    data,members=trash_members(root,sid)
    root_meta=backup_session_meta(members[0][1])
    if data.get('sessionKind')=='attached' or attached_parent(root_meta):
        fail('Cannot directly mutate an attached session; use its main conversation')
    if kind(root_meta)=='subagent' or parent_thread_id(root_meta):
        fail('Cannot directly mutate a subagent session; use its main conversation')
    return data,members

def backup_originals_intact(root,members):
    return all(file is not None and relative is not None and not (root/relative).is_symlink() and (root/relative).is_file() and same_content(file,root/relative) for _,file,relative in members)

def rollout_exists(path):
    if path.name.endswith('.jsonl.zst'): path=path.with_suffix('')
    return any(file.exists() or file.is_symlink() for file in (path,pathlib.Path(str(path)+'.zst')))

def trash_rows(root,sid,data,members):
    session_ids=[member['id'] for member,_,_ in members]
    extra_bytes=sum(file.stat().st_size for _,file,_ in trash_segments(root,sid,data,members))
    rows=[]
    for member,file,_ in members:
        meta=backup_session_meta(file) if file else {}
        mid=member['id']
        session_kind=kind(meta) if meta else member.get('sessionKind','conversation')
        if member.get('sessionKind')=='attached': session_kind='attached'
        rows.append({'id':mid,'title':str(member.get('title') or meta.get('title') or mid),'cwd':meta.get('cwd') if isinstance(meta.get('cwd'),str) else member.get('cwd'),'sessionKind':session_kind,'parentThreadId':parent_thread_id(meta) or member.get('parentThreadId'),'trashRootId':sid,'deletedAt':int(data['deletedAt']),'archived':bool(member.get('archived')),'sizeBytes':file.stat().st_size if file else 0,'sessionIds':session_ids if mid==sid else []})
    rows[0]['sizeBytes']+=extra_bytes
    return rows

def codex_executable():
    located = shutil.which('codex')
    if located: return located
    home = pathlib.Path.home()
    candidates = [home/'.local/bin/codex',home/'.bun/bin/codex',home/'.npm-global/bin/codex',home/'.volta/bin/codex']
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK): return str(candidate)
    fail('Official Codex CLI is unavailable on this host')

class RpcResponseError(ValueError):
    pass

class AppServer:
    def __init__(self, root, shared=False):
        self.child = None
        self.socket = None
        self.websocket_buffer = bytearray()
        self.responses = queue.Queue(maxsize=1000)
        self.counter = 0
        if shared:
            control=root/'app-server-control'/'app-server-control.sock'
            connection=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
            connection.settimeout(20)
            try: connection.connect(str(control))
            except (FileNotFoundError,ConnectionRefusedError):
                connection.close()
                self._start_stdio(root)
            except Exception:
                connection.close()
                raise
            else:
                self.socket=connection
                try: self._websocket_handshake()
                except Exception:
                    self.close()
                    raise
        else:
            self._start_stdio(root)
        try:
            self.call('initialize',{'clientInfo':{'name':'cockpit-tools','version':'1.0'},'capabilities':{'experimentalApi':True}})
            self._send({'method':'initialized'})
        except Exception:
            self.close()
            raise
    def _start_stdio(self, root):
        self.child = subprocess.Popen([codex_executable(),'app-server'],env=dict(os.environ,CODEX_HOME=str(root)),stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,bufsize=0)
        threading.Thread(target=self._read,daemon=True).start()
        threading.Thread(target=self._drain_stderr,daemon=True).start()
    def _recv_exact(self, size, deadline):
        while len(self.websocket_buffer)<size:
            remaining=deadline-time.monotonic()
            if remaining<=0: fail('Official app-server timed out during WebSocket operation')
            self.socket.settimeout(remaining)
            chunk=self.socket.recv(max(4096,size-len(self.websocket_buffer)))
            if not chunk: fail('Official app-server WebSocket closed')
            self.websocket_buffer.extend(chunk)
            if len(self.websocket_buffer)>32*1024*1024+14: fail('Official app-server WebSocket frame exceeds size limit')
        result=bytes(self.websocket_buffer[:size]); del self.websocket_buffer[:size]
        return result
    def _websocket_handshake(self):
        key=base64.b64encode(os.urandom(16)).decode('ascii')
        request=('GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: '+key+'\r\nSec-WebSocket-Version: 13\r\n\r\n').encode('ascii')
        deadline=time.monotonic()+20
        self.socket.settimeout(20)
        self.socket.sendall(request)
        data=bytearray()
        while b'\r\n\r\n' not in data:
            if len(data)>16384: fail('Official app-server returned an oversized WebSocket handshake')
            data.extend(self._recv_exact(1,deadline))
        head=data[:-4]
        lines=head.decode('iso-8859-1').split('\r\n')
        headers={}
        for line in lines[1:]:
            if ':' not in line: fail('Official app-server returned an invalid WebSocket handshake')
            name,value=line.split(':',1); headers[name.strip().lower()]=value.strip()
        expected=base64.b64encode(hashlib.sha1((key+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode('ascii')).digest()).decode('ascii')
        if not lines or not lines[0].startswith('HTTP/1.1 101 ') or headers.get('upgrade','').lower()!='websocket' or 'upgrade' not in headers.get('connection','').lower() or headers.get('sec-websocket-accept')!=expected:
            fail('Official app-server WebSocket handshake validation failed')
    def _send(self, value):
        payload=json.dumps(value,separators=(',',':')).encode('utf-8')
        if self.socket is None:
            self.child.stdin.write(payload+b'\n'); self.child.stdin.flush(); return
        if len(payload)>32*1024*1024: fail('Official app-server request exceeds size limit')
        self.socket.settimeout(20)
        mask=os.urandom(4); size=len(payload)
        header=bytearray([0x81])
        if size<126: header.append(0x80|size)
        elif size<65536: header.extend((0x80|126).to_bytes(1,'big')+size.to_bytes(2,'big'))
        else: header.extend((0x80|127).to_bytes(1,'big')+size.to_bytes(8,'big'))
        header.extend(mask)
        self.socket.sendall(header+bytes(byte^mask[i%4] for i,byte in enumerate(payload)))
    def _recv_websocket_json(self, deadline):
        fragments=bytearray(); fragmented=False
        while True:
            first,second=self._recv_exact(2,deadline)
            fin=bool(first&0x80); opcode=first&0x0f; masked=bool(second&0x80); size=second&0x7f
            if first&0x70 or masked: fail('Official app-server returned an invalid WebSocket frame')
            if size==126: size=int.from_bytes(self._recv_exact(2,deadline),'big')
            elif size==127:
                size=int.from_bytes(self._recv_exact(8,deadline),'big')
                if size>>63: fail('Invalid WebSocket frame length')
            if opcode>=8 and (not fin or size>125): fail('Invalid WebSocket control frame')
            if size>32*1024*1024: fail('Official app-server WebSocket frame exceeds size limit')
            payload=self._recv_exact(size,deadline)
            if opcode==8: fail('Official app-server WebSocket closed during request')
            if opcode==9:
                mask=os.urandom(4); pong=bytearray([0x8a,0x80|len(payload)])+mask+bytes(byte^mask[i%4] for i,byte in enumerate(payload))
                self.socket.sendall(pong); continue
            if opcode==10: continue
            if opcode not in (0,1): fail('Official app-server returned an invalid WebSocket opcode')
            if opcode==1:
                if fragmented: fail('Invalid fragmented WebSocket text message')
                fragments.extend(payload); fragmented=not fin
            elif opcode==0 and fragmented:
                fragments.extend(payload); fragmented=not fin
            else: fail('Official app-server returned a non-text WebSocket response')
            if len(fragments)>32*1024*1024: fail('Official app-server response exceeds size limit')
            if not fragmented:
                try: return json.loads(fragments.decode('utf-8'))
                except (UnicodeError,ValueError): fail('Official app-server returned invalid JSON over WebSocket')
    def _read(self):
        try:
            for line in self.child.stdout:
                if len(line) > 32*1024*1024: fail('Official app-server response exceeds size limit')
                try: value=json.loads(line)
                except ValueError: continue
                if isinstance(value,dict) and 'id' in value:
                    try: self.responses.put(value,timeout=1)
                    except queue.Full: break
        finally:
            try: self.responses.put(None,timeout=1)
            except queue.Full: pass
    def _drain_stderr(self):
        for _ in iter(lambda:self.child.stderr.read(4096),b''): pass
    def call(self,method,params):
        self.counter += 1
        rid = self.counter
        deadline=time.monotonic()+20
        self._send({'id':rid,'method':method,'params':params})
        while True:
            if self.socket is not None:
                row=self._recv_websocket_json(deadline)
            else:
                try: row=self.responses.get(timeout=max(.001,deadline-time.monotonic()))
                except queue.Empty: fail('Official app-server timed out during '+method)
                if row is None: fail('Official app-server closed during '+method)
            # Notifications do not satisfy the RPC; the service also sends them
            # to its other clients, including the connected desktop app.
            if isinstance(row,dict) and row.get('id')==rid: break
            if time.monotonic()>=deadline: fail('Official app-server timed out during '+method)
        if 'error' in row:
            error=row['error']
            raise RpcResponseError('Official '+method+' failed: '+str(error.get('message',error) if isinstance(error,dict) else error))
        if 'result' not in row: raise RpcResponseError('Official app-server response is missing result during '+method)
        return row.get('result') or {}
    def close(self):
        if self.socket is not None:
            try: self.socket.close()
            except OSError: pass
            self.socket=None
        if self.child is not None and self.child.poll() is None:
            self.child.terminate()
            try: self.child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.child.kill(); self.child.wait(timeout=2)
        for stream in ((self.child.stdin,self.child.stdout,self.child.stderr) if self.child is not None else ()):
            try: stream.close()
            except OSError: pass
    def __enter__(self): return self
    def __exit__(self,*_): self.close()
    def read(self,sid):
        result=self.call('thread/read',{'threadId':sid,'includeTurns':False})
        thread=result.get('thread')
        if not isinstance(thread,dict) or thread.get('id') != sid: fail('Official thread/read returned wrong session')
        return thread

def attached_parent(thread):
    parent=thread.get('attached_thread_parent_id') or thread.get('attachedThreadParentId')
    if not parent and thread.get('attached_thread') is True: parent=thread.get('forked_from_id')
    return parent.strip() if isinstance(parent,str) and parent.strip() else None

def kind(thread):
    if attached_parent(thread): return 'attached'
    source=thread.get('source')
    if isinstance(source,dict) and ('subAgent' in source or 'subagent' in source): return 'subagent'
    return 'external' if source == 'exec' else 'conversation'

def parent_thread_id(thread):
    parent=attached_parent(thread) or thread.get('parentThreadId') or thread.get('parent_thread_id')
    if isinstance(parent,str) and parent.strip(): return parent.strip()
    source=thread.get('source')
    if not isinstance(source,dict): return None
    agent=source.get('subAgent')
    if not isinstance(agent,dict): agent=source.get('subagent')
    if not isinstance(agent,dict): return None
    spawn=agent.get('thread_spawn',agent.get('threadSpawn'))
    if not isinstance(spawn,dict): return None
    parent=spawn.get('parent_thread_id',spawn.get('parentThreadId'))
    return parent.strip() if isinstance(parent,str) and parent.strip() else None

def index_threads(root,selected_id=None,require_index=False):
    for directory in (root,root/'sqlite'):
        if directory.is_symlink() or not directory.is_dir(): continue
        candidates=[]
        for path in directory.iterdir():
            match=re.fullmatch(r'state_([0-9]+)\.sqlite',path.name)
            if match and not path.is_symlink() and path.is_file():
                version=int(match.group(1))
                if version <= 2**64-1: candidates.append((version,path.name,path))
        if candidates:
            path=max(candidates)[2]
            break
    else:
        if require_index: fail('Cannot confirm deletion without a Codex session index')
        return []
    required={'id','rollout_path','title','cwd','updated_at','source','archived'}
    try:
        with contextlib.closing(sqlite3.connect(path.as_uri()+'?mode=ro',uri=True)) as db:
            db.execute('PRAGMA query_only=ON')
            names={row[1] for row in db.execute('PRAGMA table_info(threads)')}
            missing=required-names
            if missing: fail('Codex session index has incompatible threads schema: missing '+', '.join(sorted(missing)))
            name_expr='name' if 'name' in names else 'NULL'
            attached_expr='attached_thread_parent_id' if 'attached_thread_parent_id' in names else 'NULL'
            query='SELECT id, rollout_path, '+name_expr+', title, cwd, updated_at, source, archived, '+attached_expr+' FROM threads'
            if selected_id is None:
                records=db.execute(query+' ORDER BY updated_at DESC, id').fetchall()
            else:
                records=db.execute(query+' WHERE id=? COLLATE NOCASE',(selected_id,)).fetchall()
    except sqlite3.DatabaseError as exc:
        fail('Cannot read Codex session index '+path.name+': '+str(exc))
    threads=[]
    for sid,rollout,name,title,cwd,updated,source,archived,attached in records:
        try:
            sid=session_id(sid)
            if not isinstance(rollout,str) or not rollout: raise ValueError('missing rollout path')
            rollout=str(root/rollout)
            if isinstance(source,str):
                try: source=json.loads(source)
                except ValueError: pass
            display=next((value.strip() for value in (name,title) if isinstance(value,str) and value.strip()),sid)
            thread={'id':sid,'path':rollout,'name':display,'cwd':cwd,'updatedAt':int(updated),'source':source,'archived':bool(archived),'attachedThreadParentId':attached}
            if selected_id is None and kind(thread)=='subagent' and not parent_thread_id(thread):
                try:
                    meta=backup_session_meta(rollout_path(root,thread,allow_compressed=True))
                    thread['parentThreadId']=parent_thread_id(meta)
                except Exception as exc:
                    print('Cannot enrich Codex session '+sid+': '+str(exc),file=sys.stderr)
            threads.append(thread)
        except (ValueError,TypeError) as exc:
            fail('Invalid row in Codex session index '+path.name+': '+str(exc))
    return threads

def preview_file(root,sid,trash_id):
    if trash_id is not None:
        data,members=trash_group(root,session_id(trash_id))
        if data.get('deletionPending') is True: fail('Deletion was not confirmed')
        for member,file,_ in members:
            if member['id']==sid and file is not None: return file
        fail('Session rollout not found in selected trash entry')
    threads=index_threads(root,sid)
    if len(threads)!=1: fail('Missing or ambiguous session in Codex index')
    file=rollout_path(root,threads[0],allow_compressed=True)
    logical=file.with_suffix('') if file.name.endswith('.jsonl.zst') else file
    if not rollout_name_matches(logical,sid): fail('Indexed rollout path ID mismatch')
    return file

def preview_parts(parts,allow_untyped=False):
    if not isinstance(parts,list): return []
    content=[]
    for part in parts:
        if not isinstance(part,dict) or not isinstance(part.get('text'),str): continue
        if part.get('type') in ('input_text','output_text','text'):
            content.append({'type':part['type'],'text':part['text']})
        elif allow_untyped and 'type' not in part:
            content.append({'text':part['text']})
    return content

def preview_record(record,details):
    if not isinstance(record,dict) or not isinstance(record.get('payload'),dict): return
    event=record.get('type')
    payload=record['payload']
    kind=payload.get('type')
    if event=='event_msg' and kind in ('user_message','agent_message'):
        if not isinstance(payload.get('message'),str): return
        item={'type':kind,'message':payload['message']}
    elif event=='event_msg' and kind=='item_completed':
        message=payload.get('item')
        if not isinstance(message,dict) or message.get('type') not in ('UserMessage','AgentMessage'): return
        content=preview_parts(message.get('content'),message['type']=='AgentMessage')
        if not content: return
        item={'type':kind,'item':{'type':message['type'],'content':content}}
    elif event=='response_item' and kind=='message':
        role=payload.get('role')
        if role not in ('user','assistant') and not (details and role in ('developer','system')): return
        content=preview_parts(payload.get('content'))
        if not content: return
        item={'type':kind,'role':role,'content':content}
    elif details and event=='response_item' and kind in ('function_call','function_call_output','custom_tool_call','custom_tool_call_output'):
        item={'type':kind}
        for key in ('name','arguments','input','output'):
            if isinstance(payload.get(key),str): item[key]=payload[key]
        if isinstance(payload.get('output'),list):
            parts=preview_parts(payload['output'])
            if parts: item['output']=parts
        if len(item)==1: return
    else: return
    return {'type':event,'payload':item}

def preview_rollout(file,sid,details):
    remaining=256*1024*1024
    max_line=8*1024*1024
    # Reserve half the response for dialogue even when tool outputs are large.
    budget=4*1024*1024-128
    detail_budget=budget//2
    detail_count=0
    records=[]
    skipping=False
    with open_rollout(file) as stream:
        first=stream.readline(max_line+1)
        meta=rollout_meta(first)
        if len(first)>max_line or meta.get('id')!=sid: fail('Rollout session ID mismatch')
        truncated=meta.get('history_base') is not None
        remaining-=len(first)
        while remaining>0:
            line=stream.readline(min(remaining,max_line+1))
            if not line: break
            remaining-=len(line)
            if skipping or len(line)>max_line:
                skipping=not line.endswith(b'\n')
                truncated=True
                continue
            try:
                record=preview_record(json.loads(line),details)
                if not record: continue
                size=len(json.dumps(record,ensure_ascii=False).encode('utf-8'))+2
            except (ValueError,RecursionError):
                truncated=True
                continue
            if len(records)>=10000:
                truncated=True
                break
            item=record['payload']
            detail=record['type']=='response_item' and item.get('role') not in ('user','assistant')
            if size>budget or (detail and (size>detail_budget or detail_count>=5000)):
                truncated=True
                continue
            if detail:
                detail_budget-=size
                detail_count+=1
            budget-=size
            records.append(record)
    return {'records':records,'truncated':truncated or remaining==0}

def session_row(root,thread,archived=None):
    try: path=rollout_path(root,thread,allow_compressed=archived is not None) if thread.get('path') else None
    except FileNotFoundError:
        if archived is None: raise
        path=None # The index can retain a session whose rollout was removed.
    if path is None and archived is None: fail('Official thread has no rollout path')
    sid=session_id(thread.get('id'))
    title=next((value for value in (thread.get('name'),thread.get('preview')) if isinstance(value,str) and value.strip()),sid)
    return {'id':sid,'title':title[:500],'cwd':thread.get('cwd') if isinstance(thread.get('cwd'),str) else None,'updatedAt':int(thread.get('updatedAt') or (path.stat().st_mtime if path else 0)),'sessionKind':kind(thread),'parentThreadId':parent_thread_id(thread),'archived':archived if archived is not None else path.relative_to(root).parts[0]=='archived_sessions','sizeBytes':path.stat().st_size if path else 0}

def raw_scan(root):
    found=[]
    for name in ('sessions','archived_sessions'):
        base=safe_dir(root/name)
        if not base.exists(): continue
        for directory,dirs,files in os.walk(base,followlinks=False):
            dirs[:]=[d for d in dirs if not pathlib.Path(directory,d).is_symlink()]
            for filename in files:
                if not filename.startswith('rollout-') or not filename.endswith(('.jsonl','.jsonl.zst')): continue
                path=pathlib.Path(directory,filename)
                if path.is_symlink(): continue
                if filename.endswith('.jsonl.zst') and path.with_suffix('').is_file(): continue
                try:
                    meta=backup_session_meta(path)
                    sid=session_id(meta.get('id'))
                    found.append((sid,path,meta))
                except Exception: continue # Unreadable metadata must not hide other rollouts.
    return found

def same_content(left,right,progress=None):
    if not any(file.name.endswith('.jsonl.zst') for file in (left,right)) and left.stat().st_size!=right.stat().st_size: return False
    with open_rollout(left) as a,open_rollout(right) as b:
        while True:
            a_chunk=a.read(1024*1024); b_chunk=b.read(1024*1024)
            if a_chunk!=b_chunk: return False
            if not a_chunk: return True
            if progress: progress()

def atomic_write(path,content):
    safe_dir(path.parent)
    temp=path.with_name(path.name+'.tmp-'+str(uuid.uuid4()))
    try:
        with temp.open('xb') as stream:
            stream.write(content); stream.flush(); os.fsync(stream.fileno())
        os.replace(temp,path)
    finally:
        if temp.exists(): temp.unlink()

def file_signature(path):
    st=path.lstat()
    return st.st_dev,st.st_ino,st.st_size,st.st_mtime_ns

def backup_still_current(signatures):
    for path,expected in signatures.items():
        if expected is None:
            if rollout_exists(path): return False
        elif not path.is_file() or file_signature(path)!=expected:
            return False
    return True

TrashPlan=collections.namedtuple('TrashPlan','entry manifest members saved signatures retained')

def resume_tree(root,sid,indexed,children,progress):
    # A deleted side chat can disconnect surviving agents from the live tree.
    # Validate the original parent-first order before using it to reconnect them.
    entry=trash_root(root)/sid
    manifest,backups=trash_group(root,sid)
    if manifest.get('deletionPending') is not True:
        fail('会话已在废纸篓中，请先核对原记录和废纸篓')
    if manifest.get('codexHome',str(root))!=str(root): fail('Backup belongs to another Codex home')
    if not isinstance(manifest.get('descendants'),list): fail('Invalid retained session manifest')
    signatures={entry/'manifest.json':file_signature(entry/'manifest.json')}
    members=[]
    seen=set()
    def verify(file,relative):
        target=root/relative
        if target.resolve()!=target: fail('Unsafe retained session path')
        signatures[file]=file_signature(file)
        for path in (target,pathlib.Path(str(target)+'.zst')):
            if path.is_symlink(): fail('Symlinked session file is not allowed')
            if path.exists():
                signatures[path]=file_signature(safe_file(path))
                if not same_content(file,path,progress): fail('会话内容与上次备份不一致，已保留备份并跳过')
    for member,file,relative in backups:
        progress()
        mid=member['id']
        parent=member.get('parentThreadId')
        if file is None or (mid!=sid and parent not in seen): fail('Invalid retained session tree')
        seen.add(mid)
        thread=indexed.get(mid)
        if thread is None:
            # Require independent evidence of the missing link in its saved rollout.
            meta=backup_session_meta(file)
            if rollout_exists(root/relative) or parent_thread_id(meta)!=parent or kind(meta)!=member['sessionKind']:
                fail('Cannot verify missing session in retained backup: '+mid)
            signatures[file]=file_signature(file)
            signatures[root/relative]=None
            continue
        if parent_thread_id(thread)!=parent or kind(thread)!=member['sessionKind']:
            fail('会话父子关系已变化，已保留备份并跳过')
        path=rollout_path(root,thread,allow_compressed=True)
        logical=path.with_suffix('') if path.name.endswith('.jsonl.zst') else path
        if logical!=root/relative: fail('会话文件位置已变化，已保留备份并跳过')
        verify(file,relative)
        members.append((member,path))
    if any(child['id'] not in seen for mid in seen for child in children.get(mid,[])):
        fail('会话新增了未备份的子会话，已保留备份并跳过')
    segments=list(trash_segments(root,sid,manifest,backups))
    for _,file,relative in segments: verify(file,relative)
    if sid not in indexed or any(m['sessionKind']=='attached' for m,_,_ in backups):
        saved_segments={relative.as_posix() for _,_,relative in segments}
        if any(rel not in saved_segments for rel,_ in family_segments(root,backups)):
            fail('会话新增了未备份的历史分段，已保留备份并跳过')
    return TrashPlan(entry,manifest,members,backups,signatures,True)

def backup_tree(root,tree,progress):
    sid=tree[0]['id']
    members=[]
    for thread in tree:
        path=rollout_path(root,thread,allow_compressed=True)
        row=session_row(root,thread,archived=path.relative_to(root).parts[0]=='archived_sessions')
        logical=path.with_suffix('') if path.name.endswith('.jsonl.zst') else path
        members.append((dict(id=row['id'],title=row['title'],archived=row['archived'],relativePath=logical.relative_to(root).as_posix(),parentThreadId=row['parentThreadId'],sessionKind=row['sessionKind'],cwd=row['cwd']),path))
    entry=trash_root(root)/sid
    manifest=dict(members[0][0],codexHome=str(root),deletionPending=True,deletedAt=int(time.time()),descendants=[m for m,_ in members[1:]])
    saved=[(m,entry/('rollout.jsonl' if i==0 else 'rollout-'+m['id']+'.jsonl'),path.relative_to(root)) for i,(m,path) in enumerate(members)]
    if any(m['sessionKind']=='attached' for m,_ in members):
        for relative,path in family_segments(root,members):
            manifest.setdefault('segments',[]).append(relative)
            saved.append((None,entry/'segments'/relative,path.relative_to(root)))
    signatures={}
    entry.mkdir(parents=True)
    try:
        for _,target,relative in saved:
            path=root/relative
            target.parent.mkdir(parents=True,exist_ok=True)
            before=file_signature(path)
            with open_rollout(path) as source,target.open('xb') as destination:
                for chunk in iter(lambda:source.read(1024*1024),b''):
                    destination.write(chunk)
                    progress()
            shutil.copystat(path,target)
            signatures[path]=file_signature(path)
            if before!=signatures[path] or (not path.name.endswith('.jsonl.zst') and target.stat().st_size!=before[2]):
                fail('Remote transcript changed during backup')
            with target.open('rb') as stream: os.fsync(stream.fileno())
        atomic_write(entry/'manifest.json',json.dumps(manifest).encode())
        # Verify the complete backup can be read before the first deletion.
        data,backed_up=trash_group(root,sid)
        list(trash_segments(root,sid,data,backed_up))
    except Exception:
        shutil.rmtree(entry)
        raise
    return TrashPlan(entry,manifest,members,saved,signatures,False)

def delete_tree(api,sid,members,progress):
    def delete(mid):
        progress()
        api.call('thread/delete',{'threadId':mid})
    # The original root may already be gone. Never discard the first surviving
    # child or repeat the original root request in that case.
    has_root=bool(members) and members[0][0]['id']==sid
    descendants=members[1:] if has_root else members
    # Attached threads are independent of the official spawn-edge cascade.
    for member,path in reversed(descendants):
        if member['sessionKind']!='attached': continue
        delete(member['id'])
        if rollout_exists(path): fail('Attached session deletion incomplete: '+member['id'])
    if has_root: delete(sid)
    # Internal review agents may survive the official cascade.
    errors=[]
    for member,path in reversed(descendants):
        if rollout_exists(path):
            try: delete(member['id'])
            except RpcResponseError as exc: errors.append(str(exc))
    remaining=[member['id'] for member,path in members if rollout_exists(path)]
    if errors or remaining:
        fail('Main session deleted; family cleanup incomplete: '+'; '.join(errors+remaining))

def trash_batch(root,p):
    idle=p.get('idleSeconds',90)
    last_progress=last_report=time.monotonic()
    def progress():
        nonlocal last_progress,last_report
        now=time.monotonic()
        if now-last_progress>=idle: fail('Remote deletion timed out waiting for progress')
        last_progress=now
        if now-last_report>=5:
            # JSON permits leading whitespace. Flush only after actual progress
            # so a stalled operation cannot keep the SSH request alive.
            print('',flush=True)
            last_report=now
    resume_only=p.get('resumeOnly') is True
    ids=p.get('ids')
    if not isinstance(ids,list) or not ids: fail('Select at least one session')
    ids=list(dict.fromkeys(session_id(sid) for sid in ids))
    indexed={}
    children={}
    for thread in index_threads(root,require_index=resume_only):
        sid=thread['id']
        if sid in indexed: fail('Duplicate session ID in Codex index: '+sid)
        indexed[sid]=thread
        parent=parent_thread_id(thread)
        if parent: children.setdefault(parent,[]).append(thread)
    # As with local deletion, verify every backup before the first mutation.
    pending={}
    failures=[]
    count=0
    try:
        for sid in ids:
            progress()
            thread=indexed.get(sid)
            if resume_only and thread:
                failures.append(sid+': 主会话已重新出现，请刷新列表后核对')
                continue
            if not thread and not resume_only:
                failures.append(sid+': Session no longer in Codex index')
                continue
            if thread and attached_parent(thread): fail('Cannot directly trash an attached session; trash its main conversation')
            if thread and (kind(thread)=='subagent' or parent_thread_id(thread)):
                fail('Cannot directly trash a subagent session; trash its main conversation')
            entry=trash_root(root)/sid
            if resume_only or entry.exists() or entry.is_symlink():
                try: pending[sid]=resume_tree(root,sid,indexed,children,progress)
                except Exception as exc: failures.append(sid+': '+str(exc))
                continue
            tree=[thread]
            # Each indexed child has one parent. Appending in breadth-first order
            # also gives us the reverse order needed for attached conversations.
            for member in tree: tree.extend(children.get(member['id'],[]))
            try: pending[sid]=backup_tree(root,tree,progress)
            except Exception as exc: fail(sid+': '+str(exc))
        if pending:
            needs_api=any(plan.members for plan in pending.values())
            with (AppServer(root,shared=True) if needs_api else contextlib.nullcontext()) as api:
                for sid in list(pending):
                    plan=pending[sid]
                    # The app may have appended messages while other trees were backed up.
                    if not backup_still_current(plan.signatures):
                        failures.append(sid+': Remote transcript changed since backup')
                        continue
                    del pending[sid]
                    try:
                        delete_tree(api,sid,plan.members,progress)
                        plan.manifest['deletionPending']=False
                        atomic_write(plan.entry/'manifest.json',json.dumps(plan.manifest).encode())
                        count+=1+len(plan.manifest['descendants'])
                    except RpcResponseError as exc:
                        if not plan.retained and backup_originals_intact(root,plan.saved):
                            shutil.rmtree(plan.entry)
                            failures.append(sid+': '+str(exc)+'; original files unchanged; temporary backup removed; no fallback was performed')
                        else:
                            failures.append(sid+': '+str(exc)+'; deletion incomplete; backup retained at '+str(plan.entry))
                    except Exception as exc:
                        # A lost reply may arrive after the timeout. Never retry or
                        # discard this backup, even if the originals still exist.
                        failures.append(sid+': '+str(exc)+'; deletion outcome uncertain; backup retained for inspection (not in trash) at '+str(plan.entry)+'; batch stopped, skipped '+str(len(pending)))
                        break
    finally:
        # Earlier attempts may already have removed part of a retained tree.
        for plan in pending.values():
            if not plan.retained: shutil.rmtree(plan.entry)
    if failures and not count: fail('\n'.join(failures))
    return {'trashedSessionCount':count,'failures':failures}

def main(p):
    home=p.get('codex_home')
    if not isinstance(home,str) or not home.strip(): fail('Registered Codex home is missing')
    root=pathlib.Path(os.path.expanduser(home)).resolve(strict=True)
    if not root.is_dir(): fail('Codex home is not a directory')
    action=p.get('action')
    if action=='preview':
        sid=session_id(p.get('id'))
        file=preview_file(root,sid,p.get('trashRootId'))
        return preview_rollout(file,sid,p.get('details') is True)
    if action=='existingIds':
        return sorted({thread['id'] for thread in index_threads(root)} | {sid for sid,_,_ in raw_scan(root)})
    if action=='importStage':
        sid=session_id(p.get('id'))
        transfer=import_directory(root,p.get('transferId'))
        offset=int(p.get('offset',-1)); total=int(p.get('totalBytes',0))
        if total<1 or total>64*1024*1024 or offset<0 or offset>=total: fail('Invalid import size or offset')
        data=base64.b64decode(p.get('data',''),validate=True)
        if not data or len(data)>512*1024 or offset+len(data)>total: fail('Invalid import chunk')
        if offset==0:
            transfer.mkdir(parents=True,exist_ok=True)
            with (transfer/('rollout-'+sid+'.jsonl')).open('xb') as stream:
                stream.write(data); stream.flush(); os.fsync(stream.fileno())
        else:
            file=safe_file(transfer/('rollout-'+sid+'.jsonl'))
            if file.stat().st_size!=offset: fail('Import chunks arrived out of order')
            with file.open('ab') as stream:
                stream.write(data); stream.flush(); os.fsync(stream.fileno())
        return {'receivedBytes':offset+len(data)}
    if action=='importAbort':
        transfer=import_directory(root,p.get('transferId'))
        if transfer.exists(): shutil.rmtree(transfer)
        if transfer.parent.exists():
            try: transfer.parent.rmdir()
            except OSError: pass
        return {'aborted':True}
    if action=='listTrash':
        base=trash_root(root)
        if not base.exists(): return []
        rows=[]
        for entry in base.iterdir():
            if entry.is_symlink() or not entry.is_dir(): continue
            try:
                sid=session_id(entry.name); data,members=trash_group(root,sid)
                if data.get('deletionPending') is not True: rows.extend(trash_rows(root,sid,data,members))
            except (ValueError,OSError,KeyError): continue
        return sorted(rows,key=lambda row:row['deletedAt'],reverse=True)
    if action in ('purge','clearTrash'):
        base=trash_root(root)
        if action=='purge':
            roots=[session_id(p.get('id'))]
        else:
            roots=[]
            if base.exists():
                for entry in base.iterdir():
                    if entry.is_symlink() or not entry.is_dir(): fail('Unexpected entry in remote session trash')
                    roots.append(session_id(entry.name))
        groups=[]
        for sid in roots:
            data,members=trash_group(root,sid)
            if data.get('deletionPending') is True:
                if action=='purge': fail('Deletion was not confirmed; backup is not a trashed session')
                continue
            groups.append((sid,len(members)))
        for sid,_ in groups: shutil.rmtree(base/sid)
        return {'purgedRoots':len(groups),'purgedSessions':sum(count for _,count in groups)}
    if action=='list':
        rows=[session_row(root,thread,thread['archived']) for thread in index_threads(root)]
        children={row['id']:row for row in rows if row['parentThreadId'] or row['sessionKind']=='subagent'}
        mains=[row for row in rows if not row['parentThreadId'] and row['sessionKind']!='subagent']
        mains.sort(key=lambda row:row['updatedAt'],reverse=True)
        main_ids={row['id'] for row in mains}
        included=set(main_ids)
        pending=set(main_ids)
        while pending:
            descendants={sid for sid,row in children.items() if row['parentThreadId'] in pending and sid not in included}
            included.update(descendants); pending=descendants
        result={'sessions':mains+[row for row in rows if row['id'] in included and row['id'] not in main_ids],'total':len(mains)}
        retained=pending_trash(root,{row['id'] for row in rows})
        if retained: result['pendingTrash']=retained
        return result
    if action=='importCommit':
        transfer=import_directory(root,p.get('transferId'))
        raw=p.get('members')
        if not isinstance(raw,list) or not raw: fail('No session package entries to import')
        indexed={thread['id'] for thread in index_threads(root)} | {sid for sid,_,_ in raw_scan(root)}
        prepared={}
        targets=set()
        for member in raw:
            if not isinstance(member,dict): fail('Invalid import member')
            mid=session_id(member.get('id'))
            if mid in prepared: fail('Duplicate session in import')
            if mid in indexed: fail('Remote session ID already exists')
            relative=relative_path(member.get('relativePath'))
            if not relative.name.startswith('rollout-'): fail('Invalid import rollout filename')
            archived=relative.parts[0]=='archived_sessions'
            if archived!=bool(member.get('archived')): fail('Import archive state mismatch')
            target=root/pathlib.Path('sessions',*relative.parts[1:])
            parent=target.parent
            while parent!=root:
                if parent.is_symlink(): fail('Symlinked import path is not allowed')
                parent=parent.parent
            if target.is_symlink() or target.exists() or target in targets:
                fail('Import target already exists')
            targets.add(target)
            file=safe_file(transfer/('rollout-'+mid+'.jsonl'))
            size=int(member.get('sizeBytes',-1)); digest=member.get('sha256')
            if size<1 or size>64*1024*1024 or file.stat().st_size!=size:
                fail('Import rollout size mismatch')
            if not isinstance(digest,str) or not re.fullmatch('[0-9a-fA-F]{64}',digest): fail('Invalid import checksum')
            with file.open('rb') as stream:
                if hashlib.sha256(stream.read()).hexdigest().lower()!=digest.lower(): fail('Import rollout checksum mismatch')
            meta=backup_session_meta(file)
            if meta.get('id')!=mid: fail('Import rollout session ID mismatch')
            prepared[mid]=(member,file,target,parent_thread_id(meta))
        ordered=[]
        pending=dict(prepared)
        while pending:
            ready=[mid for mid,(_,_,_,parent) in pending.items() if parent not in pending]
            if not ready: fail('Cycle in imported session hierarchy')
            for mid in sorted(ready):
                ordered.append((mid,*pending.pop(mid)))
        with AppServer(root) as api:
            for mid,member,file,target,_ in ordered:
                # Register one file at a time: archiving a parent must not move
                # an active child before that child is resumed.
                target.parent.mkdir(parents=True,exist_ok=True)
                with file.open('rb') as source,target.open('xb') as destination:
                    shutil.copyfileobj(source,destination)
                    destination.flush(); os.fsync(destination.fileno())
                result=api.call('thread/resume',{'threadId':mid,'path':str(target),'excludeTurns':True})
                if not isinstance(result.get('thread'),dict) or result['thread'].get('id')!=mid:
                    fail('Official thread/resume returned wrong session')
                api.read(mid)
                title=member.get('title')
                if isinstance(title,str) and title.strip() and title!=mid:
                    api.call('thread/name/set',{'threadId':mid,'name':title})
                if member['archived']:
                    api.call('thread/archive',{'threadId':mid})
            indexed={thread['id']:thread for thread in index_threads(root)}
            for mid,member,_,_,_ in ordered:
                thread=indexed.get(mid)
                if thread is None or thread['archived']!=member['archived']:
                    fail('Imported session archive state does not match package')
                final=rollout_path(root,thread)
                if backup_session_meta(final).get('id')!=mid:
                    fail('Imported session indexed path has wrong session ID')
        shutil.rmtree(transfer)
        try: transfer.parent.rmdir()
        except OSError: pass
        return {'importedCount':len(ordered)}
    if action=='trash': return trash_batch(root,p)
    with AppServer(root) as api:
        sid=session_id(p.get('id'))
        if action in ('location','readChunk'):
            thread=api.read(sid); path=rollout_path(root,thread)
            if action=='location': return {'path':str(path.parent if p.get('folder') else path)}
            size=path.stat().st_size
            offset=int(p.get('offset',0)); cap=max(1,min(512*1024,int(p.get('size',512*1024))))
            if offset<0 or offset>size: fail('Invalid export offset')
            before=path.stat()
            with path.open('rb') as stream: stream.seek(offset); content=stream.read(cap)
            after=path.stat()
            signature=lambda stat: ':'.join(str(v) for v in (stat.st_dev,stat.st_ino,stat.st_mtime_ns,stat.st_size))
            if signature(before)!=signature(after): fail('Remote transcript changed during export')
            return {'data':base64.b64encode(content).decode(),'totalBytes':size,'signature':signature(after),'relativePath':path.relative_to(root).as_posix()}
        if action=='restore':
            data,members=trash_group(root,sid)
            if data.get('deletionPending') is True: fail('Deletion was not confirmed; inspect the retained backup instead of restoring')
            targets=[]
            for member,file,relative in [*trash_segments(root,sid,data,members),*members]:
                if file is None: continue # Legacy database-only member has no rollout to recover.
                target=root/relative
                parent=target.parent
                while parent!=root:
                    if parent.is_symlink(): fail('Symlinked restore path is not allowed')
                    parent=parent.parent
                for existing in (target,pathlib.Path(str(target)+'.zst')):
                    if existing.is_symlink(): fail('Symlinked restore target is not allowed')
                    if existing.exists() and (not existing.is_file() or not same_content(file,existing)):
                        fail('Restore target already exists with different content')
                targets.append((member,file,target))
            # Backups are copied, never moved, so a failed registration stays retryable.
            for member,file,target in targets:
                target.parent.mkdir(parents=True,exist_ok=True)
                if not target.exists():
                    with file.open('rb') as source, target.open('xb') as destination:
                        shutil.copyfileobj(source,destination)
                        destination.flush(); os.fsync(destination.fileno())
            # Attached families are saved parent-first. Older manifests can be
            # unordered, so keep their archive-first registration behavior.
            targets=[item for item in targets if item[0] is not None]
            if not any(member.get('sessionKind')=='attached' for member,_,_ in targets):
                targets.sort(key=lambda item:not item[0].get('archived'))
            for member,_,target in targets:
                mid=session_id(member['id'])
                resume_path=target
                if member.get('archived'):
                    unarchived=api.call('thread/unarchive',{'threadId':mid})
                    thread=unarchived.get('thread')
                    if not isinstance(thread,dict) or thread.get('id')!=mid:
                        fail('Official thread/unarchive returned wrong session')
                    resume_path=rollout_path(root,thread)
                resumed=api.call('thread/resume',{'threadId':mid,'path':str(resume_path),'excludeTurns':True})
                if not isinstance(resumed.get('thread'),dict) or resumed['thread'].get('id')!=mid:
                    fail('Official thread/resume returned wrong session')
                api.read(mid)
                title=member.get('title')
                if isinstance(title,str) and title.strip() and title!=mid:
                    api.call('thread/name/set',{'threadId':mid,'name':title})
                if member.get('archived'):
                    api.call('thread/archive',{'threadId':mid})
            indexed={thread['id']:thread for thread in index_threads(root)}
            for member,_,_ in targets:
                thread=indexed.get(member['id'])
                if thread is None or bool(member.get('archived')) != thread['archived']:
                    fail('Restored session archive state does not match backup')
                if member.get('sessionKind')=='attached' and attached_parent(thread)!=member.get('parentThreadId'):
                    fail('Restored attached session parent does not match backup')
                final_path=rollout_path(root,thread)
                if backup_session_meta(final_path).get('id')!=member['id']:
                    fail('Restored session indexed path has wrong session ID')
            result=session_row(root,api.read(sid))
            shutil.rmtree(trash_root(root)/sid)
            return result
        fail('Unsupported remote session operation')

def locked_main(p):
    home=p.get('codex_home')
    if not isinstance(home,str) or not home.strip(): fail('Registered Codex home is missing')
    root=pathlib.Path(os.path.expanduser(home)).resolve(strict=True)
    if not root.is_dir(): fail('Codex home is not a directory')
    descriptor=os.open(root,os.O_RDONLY|getattr(os,'O_DIRECTORY',0))
    try:
        # Listing and usage scans run together when the session page opens.
        # Readers may coexist; mutations still exclude both readers and writers.
        read_only=p.get('action') in ('list','listTrash','existingIds','location','readChunk','preview')
        mode=fcntl.LOCK_SH if read_only else fcntl.LOCK_EX
        deadline=time.monotonic()+(3 if p.get('action')=='trash' else 0)
        while True:
            try:
                fcntl.flock(descriptor,mode|fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic()>=deadline: fail('远程会话正被其他操作占用，请等待操作完成后重试')
                time.sleep(.1)
        return main(p)
    finally: os.close(descriptor)

try:
    print(json.dumps({'ok':True,'result':locked_main(json.load(sys.stdin))},ensure_ascii=False))
except Exception as exc:
    print(json.dumps({'ok':False,'error':str(exc)},ensure_ascii=False))
"#;
