use crate::models::codex::{CodexAccount, CodexApiProviderMode};
use crate::models::ssh_server::{
    SshAuthConfig, SshCodexSyncResult, SshCodexSyncStatus, SshRemoteAccountSummary, SshServer,
    SshServerStore, SshSyncStage,
};
use crate::modules::codex_account::CodexAccountProjectionBundle;
use crate::modules::{account, codex_account, codex_instance, codex_local_access, logger};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tauri::Emitter;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::timeout;
use uuid::Uuid;

const SSH_SERVERS_FILE: &str = "ssh_servers.json";
#[path = "ssh_server_store.rs"]
mod store;
#[cfg(test)]
#[path = "ssh_server_batch.rs"]
mod batch;
#[path = "ssh_server_process.rs"]
mod process;
#[path = "ssh_server_api_service.rs"]
mod api_service;
pub use crate::models::ssh_server::SshServerList;
pub(crate) use api_service::{
    api_service_activated, close_api_service_tunnels, default_binding_saved, run_api_service_sync,
};

pub(crate) use process::output as command_output;

pub(crate) fn has_auto_sync_targets() -> bool {
    load_store().is_ok_and(|state| !store::switch_targets(&state).is_empty())
}
static STORE_LOCK: Mutex<()> = Mutex::new(());
static SYNC_STATUSES: LazyLock<Mutex<HashMap<String, SshCodexSyncStatus>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// TCP/SSH 握手超时（传给 OpenSSH ConnectTimeout）
const CONNECTION_TIMEOUT_SECS: u64 = 12;
/// 测连整段命令墙钟超时
const TEST_COMMAND_TIMEOUT_SECS: u64 = 20;
/// 读写同步脚本墙钟超时
const SYNC_TIMEOUT_SECS: u64 = 45;
const APPLY_TIMEOUT_SECS: u64 = 120;
const REMOTE_PYTHON_TIMEOUT_SECS: u64 = 30;
const REMOTE_PYTHON_MAX_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn sync_binding_id(account: &CodexAccount) -> &str {
    if codex_local_access::is_local_access_runtime_account_id(&account.id) {
        codex_instance::CODEX_API_SERVICE_BIND_ACCOUNT_ID
    } else {
        &account.id
    }
}

pub(crate) fn is_current_sync_account(account: &CodexAccount) -> bool {
    if codex_local_access::is_local_access_runtime_account_id(&account.id) {
        return api_service::is_bound();
    }
    codex_account::get_current_account().is_some_and(|current| {
        current.id == account.id && current.token_generation == account.token_generation
    })
}

fn now_timestamp() -> i64 {
    chrono::Utc::now().timestamp()
}

fn store_path() -> Result<PathBuf, String> {
    Ok(account::get_data_dir()?.join(SSH_SERVERS_FILE))
}

fn default_codex_home() -> String {
    "~/.codex".to_string()
}

fn contains_control_separator(value: &str) -> bool {
    value.contains('\n') || value.contains('\r') || value.contains('\0')
}

fn normalize_text(value: &str) -> String {
    value.trim().to_string()
}

fn sanitize_error(error: impl ToString) -> String {
    let mut value = error.to_string();
    for marker in [
        "OPENAI_API_KEY",
        "experimental_bearer_token",
        "access_token",
        "refresh_token",
        "id_token",
    ] {
        value = redact_secret_values(&value, marker);
    }
    value
}

fn redact_secret_values(value: &str, marker: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(index) = remaining.find(marker) {
        let (before, matched_and_after) = remaining.split_at(index);
        output.push_str(before);
        output.push_str(marker);

        let after_marker = &matched_and_after[marker.len()..];
        let Some((delimiter_end, quote)) = secret_value_start(after_marker) else {
            remaining = after_marker;
            continue;
        };
        output.push_str(&after_marker[..delimiter_end]);

        let value_start = delimiter_end;
        let value_end = secret_value_end(&after_marker[value_start..], quote);
        output.push_str("[redacted]");
        remaining = &after_marker[value_start + value_end..];
    }
    output.push_str(remaining);
    output
}

fn secret_value_start(value: &str) -> Option<(usize, Option<char>)> {
    let mut chars = value.char_indices().peekable();
    let mut end = 0;
    while let Some((index, ch)) = chars.peek().copied() {
        if ch.is_whitespace() || ch == '"' || ch == '\'' {
            end = index + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    let (_, delimiter) = chars.next()?;
    if delimiter != '=' && delimiter != ':' {
        return None;
    }
    end += delimiter.len_utf8();
    while let Some((index, ch)) = chars.peek().copied() {
        if ch.is_whitespace() {
            end = index + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    if let Some((index, quote @ ('"' | '\''))) = chars.peek().copied() {
        return Some((index + quote.len_utf8(), Some(quote)));
    }
    Some((end, None))
}

fn secret_value_end(value: &str, quote: Option<char>) -> usize {
    match quote {
        Some(quote) => value.find(quote).unwrap_or(value.len()),
        None => value
            .find(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';' || ch == '}')
            .unwrap_or(value.len()),
    }
}

fn validate_server(server: &SshServer) -> Result<(), String> {
    if server.name.trim().is_empty() {
        return Err("SSH server name is required".to_string());
    }
    for (label, value) in [
        ("host", server.host.as_str()),
        ("username", server.username.as_str()),
        ("codex_home", server.codex_home.as_str()),
    ] {
        if value.trim().is_empty() && label != "username" {
            return Err(format!("SSH server {} is required", label));
        }
        if contains_control_separator(value) {
            return Err(format!(
                "SSH server {} contains unsupported characters",
                label
            ));
        }
    }
    if server.host.starts_with('-')
        || server.host.chars().any(char::is_whitespace)
        || server.username.starts_with('-')
        || server.username.chars().any(char::is_whitespace)
    {
        return Err("SSH host and username contain unsupported characters".to_string());
    }
    match &server.auth {
        SshAuthConfig::Agent => {}
        SshAuthConfig::PrivateKeyFile { path } => {
            if path.trim().is_empty() {
                return Err("SSH private key path is required".to_string());
            }
            if contains_control_separator(path) {
                return Err("SSH private key path contains unsupported characters".to_string());
            }
        }
    }
    Ok(())
}

fn normalize_server(
    mut server: SshServer,
    existing: Option<&SshServer>,
) -> Result<SshServer, String> {
    let now = now_timestamp();
    if server.id.trim().is_empty() {
        server.id = Uuid::new_v4().to_string();
    } else {
        server.id = normalize_text(&server.id);
    }
    server.name = normalize_text(&server.name);
    server.host = normalize_text(&server.host);
    if server.name.is_empty() { server.name = server.host.clone(); }
    server.username = normalize_text(&server.username);
    server.codex_home = normalize_text(&server.codex_home);
    if server.codex_home.is_empty() {
        server.codex_home = default_codex_home();
    }

    if server.created_at <= 0 {
        server.created_at = existing.map(|item| item.created_at).unwrap_or(now);
    }
    server.updated_at = now;
    if let Some(existing) = existing {
        server.last_sync = existing.last_sync.clone();
        server.sync_on_codex_switch = existing.sync_on_codex_switch;
    }
    validate_server(&server)?;
    Ok(server)
}

pub fn load_store() -> Result<SshServerStore, String> {
    let mut state = store::load(&store_path()?)?;
    let statuses = SYNC_STATUSES.lock().unwrap_or_else(|e| e.into_inner());
    for server in &mut state.servers {
        server.last_sync = statuses.get(&server.id).cloned();
    }
    Ok(state)
}

pub fn list_servers() -> Result<SshServerList, String> {
    Ok(load_store()?.into())
}

pub fn upsert_server(server: SshServer) -> Result<SshServerList, String> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    store::update(&store_path()?, |state| {
        let index = state.servers.iter().position(|item| item.id == server.id);
        let existing = index.and_then(|index| state.servers.get(index));
        let server = normalize_server(server, existing)?;
        if let Some(index) = index {
            let existing = &state.servers[index];
            if existing.host != server.host || existing.username != server.username
                || existing.port != server.port || existing.codex_home != server.codex_home
                || existing.auth != server.auth
                || existing.builtin_openai_relay != server.builtin_openai_relay
            {
                cancel_server_jobs(existing);
            }
            state.servers[index] = server;
        } else {
            // A newly saved enabled host joins the existing targets.
            if server.sync_on_codex_switch {
                state.selected_server_ids.push(server.id.clone());
            }
            state.servers.push(server);
        }
        Ok(())
    })?;
    list_servers().inspect(api_service::server_list_changed)
}

pub fn delete_server(server_id: &str) -> Result<SshServerList, String> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server_id = server_id.trim();
    store::update(&store_path()?, |state| {
        if let Some(server) = state.servers.iter().find(|server| server.id == server_id) {
            cancel_server_jobs(server);
        }
        state.servers.retain(|server| server.id != server_id);
        Ok(())
    })?;
    SYNC_STATUSES.lock().unwrap_or_else(|e| e.into_inner()).remove(server_id);
    list_servers().inspect(api_service::server_list_changed)
}

pub fn select_servers(server_ids: Vec<String>) -> Result<SshServerList, String> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    store::update(&store_path()?, |state| {
        let mut selected = Vec::new();
        for id in server_ids {
            let id = id.trim().to_string();
            if id.is_empty() { continue; }
            if !state.servers.iter().any(|server| server.id == id) {
                return Err(format!("SSH server not found: {}", id));
            }
            if !selected.contains(&id) { selected.push(id); }
        }
        for server in &state.servers {
            if state.selected_server_ids.contains(&server.id) && !selected.contains(&server.id) {
                cancel_server_jobs(server);
            }
        }
        apply_selection(state, selected);
        Ok(())
    })?;
    list_servers().inspect(api_service::server_list_changed)
}

pub fn set_server_selected(server_id: &str, selected: bool) -> Result<SshServerList, String> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    store::update(&store_path()?, |state| {
        let server = state.servers.iter().find(|server| server.id == server_id)
            .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
        if !selected { cancel_server_jobs(server); }
        let mut ids = state.selected_server_ids.clone();
        ids.retain(|id| id != server_id);
        if selected { ids.push(server_id.to_string()); }
        apply_selection(state, ids);
        Ok(())
    })?;
    list_servers().inspect(api_service::server_list_changed)
}

fn apply_selection(state: &mut SshServerStore, selected: Vec<String>) {
    for server in &mut state.servers {
        server.sync_on_codex_switch = selected.contains(&server.id);
    }
    state.selected_server_ids = selected;
}

fn selected_servers(state: &SshServerStore, automatic: bool) -> Vec<SshServer> {
    state.servers.iter().filter(|server| {
        state.selected_server_ids.contains(&server.id)
            && (!automatic || server.sync_on_codex_switch)
    }).cloned().collect()
}

/// OpenSSH 参数：非交互、握手超时与私钥 IdentitiesOnly，避免 agent 里一堆 key 拖慢/超时。
fn build_ssh_args(server: &SshServer, connect_timeout_secs: u64) -> Vec<String> {
    let connect_timeout = connect_timeout_secs.clamp(3, 30);
    let mut args = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "NumberOfPasswordPrompts=0".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={}", connect_timeout),
        "-o".to_string(),
        "ServerAliveInterval=5".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=2".to_string(),
    ];
    if server.port != 0 {
        args.extend(["-p".to_string(), server.port.to_string()]);
    }
    if let SshAuthConfig::PrivateKeyFile { path } = &server.auth {
        // 与手动 `ssh -o IdentitiesOnly=yes -i key` 对齐：只用指定私钥，不试 agent 其它身份
        args.push("-o".to_string());
        args.push("IdentitiesOnly=yes".to_string());
        args.push("-i".to_string());
        args.push(path.clone());
    }
    args.push("--".to_string());
    args.push(if server.username.is_empty() {
        server.host.clone()
    } else {
        format!("{}@{}", server.username, server.host)
    });
    args
}

fn ssh_command(server: &SshServer, timeout_secs: u64, options: &[&str]) -> Command {
    let mut command = Command::new("ssh");
    command.args(options).args(build_ssh_args(
        server,
        timeout_secs.min(CONNECTION_TIMEOUT_SECS),
    ));
    #[cfg(target_os = "windows")]
    command.creation_flags(0x0800_0000);
    command
}

async fn run_ssh(
    server: &SshServer,
    timeout_secs: u64,
    remote_args: &[&str],
    stdin_payload: Option<String>,
) -> Result<String, String> {
    let mut command = ssh_command(server, timeout_secs, &["-o", "ClearAllForwardings=yes"]);
    command.args(remote_args);

    let output = process::output(command, Duration::from_secs(timeout_secs), stdin_payload).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let category = if stderr.to_ascii_lowercase().contains("permission denied") {
            "ssh_auth_failed"
        } else {
            "ssh_connection_failed"
        };
        return Err(format!(
            "{}: {}",
            category,
            sanitize_error(if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            })
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub async fn test_connection(server_id: &str) -> Result<String, String> {
    let store = load_store()?;
    let server = store
        .servers
        .iter()
        .find(|server| server.id == server_id)
        .cloned()
        .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
    let output = run_ssh(
        &server,
        TEST_COMMAND_TIMEOUT_SECS,
        &["printf", "cockpit-tools-ssh-ok"],
        None,
    )
    .await?;
    if output.trim() == "cockpit-tools-ssh-ok" {
        Ok(output)
    } else {
        Err("ssh_connection_failed: unexpected SSH test output".to_string())
    }
}

/// Run a small Python request on a saved host. The caller cannot substitute a
/// different CODEX_HOME; stderr and remote exception text are never returned.
pub async fn run_remote_python(
    server_id: &str,
    script: &str,
    payload: &serde_json::Value,
) -> Result<String, String> {
    let server = load_store()?
        .servers
        .into_iter()
        .find(|server| server.id == server_id)
        .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
    run_remote_python_on_server(&server, script, payload, REMOTE_PYTHON_TIMEOUT_SECS).await
}

pub(crate) async fn run_remote_usage_python(
    server_id: &str,
    script: &str,
    payload: &serde_json::Value,
) -> Result<String, String> {
    let server = load_store()?.servers.into_iter().find(|server| server.id == server_id)
        .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
    // First-use compilation and a full remote rebuild can exceed normal RPC timeouts.
    run_remote_python_on_server(&server, script, payload, 1200).await
}

async fn run_remote_python_on_server(
    server: &SshServer,
    script: &str,
    payload: &serde_json::Value,
    timeout_secs: u64,
) -> Result<String, String> {
    validate_server(&server)?;
    let mut request = payload
        .as_object()
        .cloned()
        .ok_or("Remote Python payload must be a JSON object")?;
    request.insert(
        "codex_home".into(),
        serde_json::Value::String(server.codex_home.clone()),
    );
    let bytes = serde_json::to_vec(&request).map_err(|_| "Cannot encode remote request")?;
    if bytes.len() as u64 > REMOTE_PYTHON_MAX_BYTES {
        return Err("Remote request exceeds size limit".into());
    }
    let mut command = ssh_command(server, timeout_secs, &["-o", "ClearAllForwardings=yes"]);
    command.arg(format!("python3 -c {}", shell_quote(script)));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| "Cannot start SSH")?;
    let mut stdin = child.stdin.take().ok_or("SSH stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("SSH stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("SSH stderr unavailable")?;
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let operation = async {
        stdin
            .write_all(&bytes)
            .await
            .map_err(|_| "SSH request write failed")?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|_| "SSH request write failed")?;
        drop(stdin);
        let mut bounded_stdout = stdout.take(REMOTE_PYTHON_MAX_BYTES + 1);
        let mut bounded_stderr = stderr.take(REMOTE_PYTHON_MAX_BYTES + 1);
        let reads = tokio::try_join!(
            bounded_stdout.read_to_end(&mut output),
            bounded_stderr.read_to_end(&mut diagnostics),
        );
        reads.map_err(|_| "SSH response read failed")?;
        if output.len() as u64 > REMOTE_PYTHON_MAX_BYTES
            || diagnostics.len() as u64 > REMOTE_PYTHON_MAX_BYTES
        {
            return Err("Remote response exceeds size limit");
        }
        let status = child.wait().await.map_err(|_| "SSH wait failed")?;
        if !status.success() {
            return Err("Remote Python request failed; check SSH access and remote Python 3");
        }
        String::from_utf8(output).map_err(|_| "Remote response is not UTF-8")
    };
    timeout(Duration::from_secs(timeout_secs), operation)
        .await
        .map_err(|_| "Remote Python request timed out".to_string())?
        .map_err(str::to_string)
}

const REMOTE_CODEX_HOME_SCRIPT: &str = r#"set -eu
codex_home=$1
case "$codex_home" in
  "~") codex_home="$HOME" ;;
  "~/"*) codex_home="$HOME/${codex_home#\~/}" ;;
esac
"#;

async fn run_ssh_script(server: &SshServer, body: &str) -> Result<String, String> {
    let home = shell_quote(&server.codex_home);
    run_ssh(
        server,
        SYNC_TIMEOUT_SECS,
        &["sh", "-s", "--", &home],
        Some([REMOTE_CODEX_HOME_SCRIPT, body].concat()),
    )
    .await
}

async fn read_remote_config_toml(server: &SshServer) -> Result<Option<String>, String> {
    let script = r#"
target="$codex_home/config.toml"
if [ -f "$target" ]; then
  printf '__COCKPIT_EXISTS__\n'
  cat "$target"
elif [ -e "$target" ]; then
  printf 'config.toml is not a regular file\n' >&2
  exit 3
else
  printf '__COCKPIT_MISSING__\n'
fi
"#;
    let output = run_ssh_script(server, script)
        .await
        .map_err(|e| format!("ssh_remote_read_failed: {}", sanitize_error(e)))?;
    if let Some(rest) = output.strip_prefix("__COCKPIT_EXISTS__\n") {
        return Ok(Some(rest.to_string()));
    }
    if output.trim() == "__COCKPIT_MISSING__" {
        return Ok(None);
    }
    Err("ssh_remote_read_failed: unexpected remote read response".to_string())
}

async fn upload_and_verify_bundle(
    server: &SshServer,
    bundle: &codex_account::CodexAccountProjectionBundle,
) -> Result<(), String> {
    let mut payload = String::new();
    for file in &bundle.files {
        payload.push_str(&format!(
            "{}\t{:o}\t{}\t{}\n",
            file.relative_path,
            file.mode,
            file.sha256,
            STANDARD.encode(file.content.as_bytes())
        ));
    }
    let script = format!(
        r#"umask 077
mkdir -p -- "$codex_home"
chmod 700 "$codex_home" 2>/dev/null || true
tmp_dir="$(mktemp -d "$codex_home/.cockpit-codex-sync.XXXXXXXX")"
cleanup() {{ rm -rf -- "$tmp_dir"; }}
trap cleanup EXIT INT TERM
hash_file() {{
  if command -v sha256sum >/dev/null 2>&1; then
    digest="$(sha256sum "$1")" || return 1
  else
    digest="$(shasum -a 256 "$1")" || return 1
  fi
  printf '%s' "${{digest%% *}}"
}}
while IFS='	' read -r rel mode expected encoded; do
  [ -n "$rel" ] || continue
  case "$rel" in
    auth.json|config.toml|.cockpit_codex_auth.json|cockpit-model-catalog.json) ;;
    *) printf 'invalid relative path: %s\n' "$rel" >&2; exit 4 ;;
  esac
  tmp="$tmp_dir/$rel"
  target="$codex_home/$rel"
  if ! printf '%s' "$encoded" | base64 -d > "$tmp" 2>/dev/null; then
    printf '%s' "$encoded" | base64 -D > "$tmp"
  fi
  [ ! -d "$target" ]
  chmod "$mode" "$tmp"
  actual="$(hash_file "$tmp")"
  if [ "$actual" != "$expected" ]; then
    printf 'hash mismatch for %s\n' "$rel" >&2
    exit 5
  fi
done <<'__COCKPIT_CODEX_PAYLOAD__'
{payload}__COCKPIT_CODEX_PAYLOAD__
for rel in auth.json .cockpit_codex_auth.json cockpit-model-catalog.json config.toml; do
  tmp="$tmp_dir/$rel"
  [ -f "$tmp" ] || continue
  target="$codex_home/$rel"
  mv -f -- "$tmp" "$target"
  printf '%s\t%s\n' "$rel" "$(hash_file "$target")"
done
"#
    );
    let output = run_ssh_script(server, &script)
        .await
        .map_err(|e| format!("ssh_remote_write_failed: {}", sanitize_error(e)))?;

    for file in &bundle.files {
        let verified = output
            .lines()
            .any(|line| line == format!("{}\t{}", file.relative_path, file.sha256));
        if !verified {
            return Err(format!(
                "ssh_remote_verify_failed: missing verification for {}",
                file.relative_path
            ));
        }
    }
    Ok(())
}

const REMOTE_RESOLVE_HOME_SCRIPT: &str = r#"
import json, os, sys
request = json.loads(sys.stdin.buffer.readline())
print(json.dumps(os.path.realpath(os.path.expanduser(request['codex_home']))))
"#;

async fn resolve_remote_codex_home(server: &SshServer) -> Result<String, String> {
    let output = run_remote_python_on_server(
        server,
        REMOTE_RESOLVE_HOME_SCRIPT,
        &serde_json::json!({}),
        REMOTE_PYTHON_TIMEOUT_SECS,
    )
    .await?;
    let home: String = serde_json::from_str(&output)
        .map_err(|_| "Invalid remote CODEX_HOME response".to_string())?;
    if !home.starts_with('/') || contains_control_separator(&home) {
        return Err("Invalid resolved remote CODEX_HOME".into());
    }
    Ok(home)
}

/// A directory flock covers transfer and app-server reload, including
/// independent SSH aliases. The stdin lease cancels a pending stop if the
/// desktop job disappears.
/// Python 3 and POSIX flock are required on the remote Linux host.
const REMOTE_SYNC_SCRIPT: &str = r#"
import base64, fcntl, hashlib, json, os, select, signal, socket, stat, struct, sys, tempfile, threading, time

ALLOWED_FILES = {'auth.json', 'config.toml', '.cockpit_codex_auth.json', 'cockpit-model-catalog.json'}
FILE_LIMIT = 10 * 1024 * 1024

def emit(stage):
    print(stage, flush=True)

def stop(signum, frame):
    raise InterruptedError('SSH command cancelled')

for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
    signal.signal(sig, stop)

def atomic_file(home, name, content, mode=0o600, alive=None):
    fd, temporary = tempfile.mkstemp(prefix='.cockpit-auth-', dir=home)
    try:
        with os.fdopen(fd, 'wb') as output:
            os.fchmod(output.fileno(), mode)
            output.write(content)
            output.flush()
            os.fsync(output.fileno())
        if alive is not None and not alive.is_set():
            raise RuntimeError('superseded or disconnected')
        os.replace(temporary, os.path.join(home, name))
    finally:
        if os.path.exists(temporary): os.unlink(temporary)

def restore_bundle(home, originals):
    for name, original in originals.items():
        if name not in ALLOWED_FILES:
            raise ValueError('invalid rollback target')
        if original is None:
            try: os.unlink(os.path.join(home, name))
            except FileNotFoundError: pass
        else:
            atomic_file(home, name, *original)

def process_identity(pid):
    try:
        with open('/proc/'+str(pid)+'/stat') as source:
            fields = source.read().rsplit(')', 1)[1].split()
        # A zombie has already exited; its parent may reap it later.
        return None if fields[0] == 'Z' else fields[19]
    except FileNotFoundError:
        return None

def stop_desktop_server(home, alive):
    # The selected CODEX_HOME socket identifies exactly one service. Never scan
    # command-line text or signal proxies, other homes, or other users.
    socket_path = os.path.join(home, 'app-server-control', 'app-server-control.sock')
    try:
        os.stat(socket_path)
    except FileNotFoundError:
        return
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(5)
        try:
            connection.connect(os.path.realpath(socket_path))
        except (FileNotFoundError, ConnectionRefusedError):
            return  # No listener: Desktop will load the saved files on connection.
        pid, uid, _ = struct.unpack('3i', connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if pid <= 1 or uid != os.getuid():
            raise RuntimeError('Control socket is not owned by the current user app-server')
        identity = process_identity(pid)
        if identity is None:
            return
        try:
            executable = os.path.basename(os.readlink('/proc/'+str(pid)+'/exe'))
            with open('/proc/'+str(pid)+'/cmdline', 'rb') as source:
                args = source.read().split(b'\0')
        except FileNotFoundError:
            return
        if executable != 'codex' or b'app-server' not in args or b'--listen' not in args:
            raise RuntimeError('Control socket owner is not a listening Codex app-server')
        if not alive.is_set():
            raise RuntimeError('Remote restart cancelled')
        if process_identity(pid) != identity:
            return
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            return
    deadline = time.monotonic() + 15
    while process_identity(pid) == identity:
        if not alive.is_set():
            raise RuntimeError('Remote restart cancelled')
        if time.monotonic() >= deadline:
            raise RuntimeError('App-server did not exit within 15 seconds after SIGTERM; no force kill performed')
        time.sleep(0.1)

def main():
    request = json.loads(sys.stdin.buffer.readline())
    home = os.path.expanduser(request['home'])
    files = request.get('files')
    if files is None:
        files = [{'name': 'auth.json', 'data': request['auth'], 'sha256': request['sha256']}]
    payloads = {}
    for file in files:
        name = file['name']
        if name not in ALLOWED_FILES or name in payloads:
            raise ValueError('invalid or repeated projection target')
        payload = base64.b64decode(file['data'], validate=True)
        expected = file['sha256']
        if len(payload) > FILE_LIMIT or hashlib.sha256(payload).hexdigest() != expected:
            raise RuntimeError('invalid projection size or SHA256')
        payloads[name] = (payload, expected)
    if 'auth.json' not in payloads:
        raise ValueError('missing auth.json')
    os.makedirs(home, mode=0o700, exist_ok=True)
    alive = threading.Event()
    alive.set()
    def lease():
        while alive.is_set():
            # The sender sends one heartbeat every two seconds. A disconnected
            # or partitioned SSH session cannot leave a deferred reset running.
            ready, _, _ = select.select([sys.stdin.buffer], [], [], 10)
            if not ready or not sys.stdin.buffer.readline():
                alive.clear()
                return
    threading.Thread(target=lease, daemon=True).start()
    lock = os.open(home, os.O_RDONLY | os.O_DIRECTORY)
    originals = {}
    committed = False
    try:
        while alive.is_set():
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                time.sleep(0.1)
        if not alive.is_set():
            raise RuntimeError('superseded or disconnected')
        backups = {}
        for name in payloads:
            target = os.path.join(home, name)
            try:
                mode = os.lstat(target).st_mode
            except FileNotFoundError:
                backups[name] = None
                continue
            if not stat.S_ISREG(mode):
                raise ValueError('projection target is not a regular file')
            with open(target, 'rb') as source:
                content = source.read(FILE_LIMIT + 1)
            if len(content) > FILE_LIMIT:
                raise ValueError('oversize projection target')
            backups[name] = (content, stat.S_IMODE(mode))
        emit('transferring')
        for name, (payload, _) in payloads.items():
            originals[name] = backups[name]
            atomic_file(home, name, payload, alive=alive)
        os.fsync(lock)
        for name, (_, expected) in payloads.items():
            target = os.path.join(home, name)
            with open(target, 'rb') as source:
                actual = hashlib.sha256(source.read()).hexdigest()
            if actual != expected or stat.S_IMODE(os.stat(target).st_mode) != 0o600:
                raise RuntimeError('remote auth verification failed')
        emit('credentials_synced')
        if not alive.is_set():
            raise RuntimeError('superseded or disconnected')
        # Credentials remain committed even if the old service cannot be stopped.
        committed = True
        emit('reloading')
        try:
            stop_desktop_server(home, alive)
        except (OSError, RuntimeError) as error:
            detail = str(error) if isinstance(error, RuntimeError) else 'Cannot stop remote app-server (OS error '+str(error.errno)+')'
            emit('reload_error:' + json.dumps(detail))
            raise
        if not alive.is_set():
            raise RuntimeError('superseded or disconnected')
        os.fsync(lock)
        committed = True
        # Files are verified and no old service remains. Desktop owns reconnection;
        # this is not a claim that a new client has connected or authenticated.
        emit('applied')
    finally:
        alive.clear()
        if originals and not committed:
            restore_bundle(home, originals)
            os.fsync(lock)
            emit('rolled_back')
        os.close(lock)

try:
    main()
except Exception as error:
    # No exception details: OS errors must never echo auth payloads.
    print('remote auth sync or reload failed: ' + type(error).__name__, file=sys.stderr)
    sys.exit(1)
"#;

/// Only identity metadata and one-way credential digests leave the remote host.
const REMOTE_INSPECT_SCRIPT: &str = r#"
import base64, hashlib, json, os, sys

def response(identity):
    metadata = {}
    try:
        import tomllib
        from urllib.parse import urlsplit, urlunsplit
        with open(os.path.join(home, 'config.toml'), 'rb') as source:
            raw = source.read(1024 * 1024 + 1)
        if len(raw) > 1024 * 1024: raise ValueError('oversize config')
        config = tomllib.loads(raw.decode())
        provider = config.get('model_provider', 'openai')
        metadata['model_provider'] = provider if isinstance(provider, str) else None
        metadata['model'] = config.get('model') if isinstance(config.get('model'), str) else None
        settings = config.get('model_providers', {}).get(provider, {})
        name = settings.get('name')
        metadata['model_provider_name'] = name.strip() if isinstance(name, str) and name.strip() else None
        url = settings.get('base_url') or config.get('openai_base_url')
        if isinstance(url, str):
            parsed = urlsplit(url)
            metadata['base_url'] = urlunsplit((parsed.scheme, parsed.netloc.split('@')[-1], parsed.path, '', ''))
        catalog = config.get('model_catalog_json')
        if isinstance(catalog, str):
            metadata['model_catalog_path'] = catalog
            path = os.path.expanduser(catalog)
            if not os.path.isabs(path): path = os.path.join(home, path)
            metadata['model_catalog_exists'] = os.path.isfile(path)
            if metadata['model_catalog_exists']:
                with open(path, 'rb') as source: raw = source.read(10 * 1024 * 1024 + 1)
                if len(raw) <= 10 * 1024 * 1024:
                    models = json.loads(raw).get('models')
                    if isinstance(models, list): metadata['catalog_model_count'] = len(models)
    except Exception:
        pass
    return dict(identity, **metadata)

def digest(value):
    return hashlib.sha256(value.encode('utf-8')).hexdigest() if isinstance(value, str) and value else None

def jwt_claim(token, key):
    try:
        encoded = token.split('.')[1]
        payload = json.loads(base64.urlsafe_b64decode(encoded + '=' * (-len(encoded) % 4)))
        value = payload.get(key)
        return value if isinstance(value, str) and value else None
    except (AttributeError, IndexError, ValueError, TypeError):
        return None

try:
    request = json.loads(sys.stdin.buffer.readline())
    home = os.path.expanduser(request['codex_home'])
    with open(os.path.join(home, 'auth.json'), 'rb') as source:
        data = source.read(10 * 1024 * 1024 + 1)
    if len(data) > 10 * 1024 * 1024:
        raise ValueError('oversize')
    auth = json.loads(data)
    if not isinstance(auth, dict):
        raise ValueError('invalid auth')
    tokens = auth.get('tokens') if isinstance(auth.get('tokens'), dict) else {}
    identity = auth.get('agent_identity') if isinstance(auth.get('agent_identity'), dict) else {}
    api_key = auth.get('OPENAI_API_KEY')
    personal = auth.get('personal_access_token')
    access = tokens.get('access_token')
    if isinstance(api_key, str) and api_key:
        mode, secret = 'api_key', api_key
    elif isinstance(identity.get('agent_private_key'), str) and identity['agent_private_key']:
        mode, secret = 'agent_identity', identity['agent_private_key']
    elif isinstance(personal, str) and personal:
        mode, secret = 'personal_access_token', personal
    elif isinstance(access, str) and access:
        mode, secret = 'oauth', access
    else:
        mode, secret = 'unknown', None
    account_id = identity.get('account_id') or tokens.get('account_id') or jwt_claim(tokens.get('id_token'), 'chatgpt_account_id')
    email = identity.get('email') or jwt_claim(tokens.get('id_token'), 'email') or jwt_claim(access, 'email')
    if not isinstance(account_id, str): account_id = None
    if not isinstance(email, str): email = None
    print(json.dumps(response({'auth_mode': mode, 'account_id': account_id, 'email': email, 'fingerprint': digest(secret)})))
except FileNotFoundError:
    print(json.dumps(response({'auth_mode': 'none', 'account_id': None, 'email': None, 'fingerprint': None})))
except Exception:
    print(json.dumps(response({'auth_mode': 'unknown', 'account_id': None, 'email': None, 'fingerprint': None})))
"#;

const REMOTE_AUTH_COMPATIBILITY_SCRIPT: &str = r#"
import json, os, re, sys

try:
    request = json.loads(sys.stdin.buffer.readline())
    home = os.path.expanduser(request['codex_home'])
    with open(os.path.join(home, 'config.toml'), 'rb') as source:
        data = source.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        raise ValueError('oversize')
    text = data.decode('utf-8')
    try:
        import tomllib
    except ImportError:
        # Python 3.10 lacks tomllib. Fail closed for every provider/auth
        # declaration; a plain model/settings config remains compatible.
        risky = r'^\s*(model_provider|openai_base_url|profile|cli_auth_credentials_store|forced_login_method|forced_chatgpt_workspace_id)\s*='
        custom_openai = r'^\s*\[\s*model_providers\.openai(?:\.|\s*\])'
        compatible = not re.search(risky, text, re.M) and not re.search(custom_openai, text, re.M)
    else:
        config = tomllib.loads(text)
        compatible = (
            config.get('model_provider') in (None, 'openai')
            and not config.get('openai_base_url')
            and not config.get('profile')
            and not config.get('forced_chatgpt_workspace_id')
            and not (isinstance(config.get('model_providers'), dict) and 'openai' in config['model_providers'])
            and config.get('cli_auth_credentials_store') in (None, 'file')
            and config.get('forced_login_method') in (None, 'chatgpt' if request['target_mode'] == 'oauth' else 'api')
        )
    print(json.dumps({'compatible': compatible}))
except FileNotFoundError:
    print(json.dumps({'compatible': True}))
except Exception:
    print(json.dumps({'compatible': False}))
"#;

async fn ensure_remote_auth_compatible(
    server: &SshServer,
    snapshot: &AuthSnapshot,
) -> Result<(), String> {
    let auth: serde_json::Value = serde_json::from_slice(&snapshot.bytes).map_err(|_| "Invalid auth snapshot")?;
    let target_mode = if auth["OPENAI_API_KEY"].as_str().is_some_and(|key| !key.is_empty()) { "apikey" } else { "oauth" };
    let output = run_remote_python_on_server(
        server,
        REMOTE_AUTH_COMPATIBILITY_SCRIPT,
        &serde_json::json!({"target_mode": target_mode}),
        REMOTE_PYTHON_TIMEOUT_SECS,
    )
    .await?;
    if serde_json::from_str::<serde_json::Value>(&output)
        .ok()
        .and_then(|value| value.get("compatible").and_then(|item| item.as_bool()))
        != Some(true)
    {
        return Err("Remote config.toml uses provider, profile, or credential settings incompatible with auth-only switching".into());
    }
    Ok(())
}

#[derive(Deserialize)]
struct RemoteInspectResponse {
    auth_mode: String,
    account_id: Option<String>,
    email: Option<String>,
    fingerprint: Option<String>,
    #[serde(default)]
    model_provider: Option<String>,
    #[serde(default)]
    model_provider_name: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    model_catalog_path: Option<String>,
    #[serde(default)]
    model_catalog_exists: bool,
    #[serde(default)]
    catalog_model_count: Option<usize>,
}

fn account_fingerprint(account: &CodexAccount) -> Option<String> {
    let secret = if account.is_api_key_auth() {
        account.openai_api_key.as_deref()
    } else if let Some(identity) = &account.agent_identity {
        Some(identity.agent_private_key.as_str())
    } else {
        Some(account.tokens.access_token.as_str())
    }?;
    if secret.is_empty() {
        None
    } else {
        Some(format!("{:x}", Sha256::digest(secret.as_bytes())))
    }
}

fn remote_matches_account(remote: &RemoteInspectResponse, account: &CodexAccount) -> bool {
    let mode_matches = match remote.auth_mode.as_str() {
        "api_key" => account.is_api_key_auth(),
        "agent_identity" => account.agent_identity.is_some(),
        "oauth" | "personal_access_token" => {
            !account.is_api_key_auth() && account.agent_identity.is_none()
        }
        _ => false,
    };
    let provider_matches = remote.auth_mode != "api_key" || match remote.base_url.as_deref() {
        Some(url) => account.api_base_url.as_deref().is_some_and(|base| base.trim().trim_end_matches('/') == url.trim().trim_end_matches('/')),
        None => account.api_provider_mode == CodexApiProviderMode::OpenaiBuiltin && account.api_base_url.as_deref().unwrap_or("").trim().is_empty(),
    };
    mode_matches && provider_matches
        && remote
            .fingerprint
            .as_ref()
            .is_some_and(|fingerprint| account_fingerprint(account).as_ref() == Some(fingerprint))
}

fn resolved_ssh_address(output: &str) -> Option<String> {
    let fields: HashMap<&str, &str> = output.lines().filter_map(|line| line.split_once(' '))
        .map(|(key, value)| (key, value.trim())).collect();
    let host = *fields.get("hostname")?;
    let user = *fields.get("user")?;
    let port = fields.get("port")?.parse::<u16>().ok()?;
    if host.is_empty() || user.is_empty() || port == 0 { return None; }
    let host = if host.contains(':') { format!("[{}]", host) } else { host.to_string() };
    Some(format!("{}@{}:{}", user, host, port))
}

async fn inspect_ssh_address(server_id: &str) -> Option<String> {
    let server = load_store().ok()?.servers.into_iter().find(|server| server.id == server_id)?;
    let mut command = Command::new("ssh");
    command.arg("-G").args(build_ssh_args(&server, 5))
        .stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let output = timeout(Duration::from_secs(5), command.output()).await.ok()?.ok()?;
    if !output.status.success() { return None; }
    resolved_ssh_address(&String::from_utf8_lossy(&output.stdout))
}

pub async fn inspect_account(server_id: &str) -> Result<SshRemoteAccountSummary, String> {
    let output =
        run_remote_python(server_id, REMOTE_INSPECT_SCRIPT, &serde_json::json!({})).await?;
    let remote: RemoteInspectResponse = serde_json::from_str(output.trim())
        .map_err(|_| "Invalid remote account response".to_string())?;
    let accounts = codex_account::list_accounts();
    let matched_account_id = accounts
        .iter()
        .find(|account| remote_matches_account(&remote, account))
        .map(|account| account.id.clone())
        .or_else(|| {
            // A remote OAuth token may have rotated since the library copy.
            // An official account ID is useful only when it identifies one
            // unambiguous local entry; email alone is not identity proof.
            let official_id = remote.account_id.as_deref()?;
            if !matches!(
                remote.auth_mode.as_str(),
                "oauth" | "personal_access_token" | "agent_identity"
            ) {
                return None;
            }
            let mut matches = accounts.iter().filter(|account| {
                account.account_id.as_deref() == Some(official_id)
                    || account
                        .agent_identity
                        .as_ref()
                        .is_some_and(|identity| identity.account_id == official_id)
            });
            let only = matches.next()?;
            matches.next().is_none().then(|| only.id.clone())
        });
    let connection_address = inspect_ssh_address(server_id).await;
    Ok(SshRemoteAccountSummary {
        connection_address,
        server_id: server_id.to_string(),
        auth_mode: remote.auth_mode,
        account_id: remote.account_id,
        email: remote.email,
        matched_account_id,
        model_provider: remote.model_provider,
        model_provider_name: remote.model_provider_name,
        base_url: remote.base_url,
        model: remote.model,
        model_catalog_path: remote.model_catalog_path,
        model_catalog_exists: remote.model_catalog_exists,
        catalog_model_count: remote.catalog_model_count,
    })
}

fn validate_auth_only_account(account: &CodexAccount) -> Result<(), String> {
    if account.is_api_key_auth()
        && (account.api_provider_mode != CodexApiProviderMode::OpenaiBuiltin
            || !account.api_base_url.as_deref().unwrap_or("").trim().is_empty())
    {
        return Err("SSH account sync supports official accounts and OpenAI API keys without a custom endpoint".into());
    }
    Ok(())
}

#[derive(Clone)]
struct AuthSnapshot {
    account_id: String,
    account_email: String,
    token_generation: u64,
    bytes: Vec<u8>,
    hash: String,
}

impl AuthSnapshot {
    fn pending(account: &CodexAccount) -> Self {
        Self {
            account_id: account.id.clone(),
            account_email: account.email.clone(),
            token_generation: account.token_generation,
            bytes: Vec::new(),
            hash: String::new(),
        }
    }

    fn read(account: &CodexAccount) -> Result<Self, String> {
        Self::from_file(account, &codex_account::get_codex_home().join("auth.json"))
    }

    fn from_file(account: &CodexAccount, auth_path: &Path) -> Result<Self, String> {
        validate_auth_only_account(account)?;
        let bytes = std::fs::read(auth_path)
            .map_err(|_| "Cannot read current local Codex auth.json".to_string())?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Current local Codex auth.json is invalid JSON".to_string())?;
        if !value.is_object() {
            return Err("Current local Codex auth.json must be an object".to_string());
        }
        let matches = if account.is_api_key_auth() {
            account
                .openai_api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .is_some_and(|key| {
                    value.get("OPENAI_API_KEY").and_then(|v| v.as_str()) == Some(key)
                })
        } else if let Some(identity) = &account.agent_identity {
            value.get("agent_identity") == serde_json::to_value(identity).ok().as_ref()
        } else {
            let token = value
                .pointer("/tokens/access_token")
                .or_else(|| value.get("personal_access_token"))
                .and_then(|v| v.as_str());
            !account.tokens.access_token.is_empty()
                && token == Some(account.tokens.access_token.as_str())
        };
        if !matches {
            return Err(
                "Current official auth.json does not match the selected account; SSH sync skipped"
                    .to_string(),
            );
        }
        codex_account::validate_oauth_auth_for_account(account, &value)?;
        Ok(Self {
            account_id: account.id.clone(),
            account_email: account.email.clone(),
            token_generation: account.token_generation,
            hash: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
        })
    }

    fn from_stored_account(account: &CodexAccount) -> Result<Self, String> {
        validate_auth_only_account(account)?;
        if account.is_web_session_auth() {
            return Err("Web session accounts cannot be used for Codex SSH authentication".into());
        }
        let auth = if account.is_api_key_auth() {
            let key = account
                .openai_api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .ok_or("Stored API key account has no credential")?;
            serde_json::json!({"auth_mode": "apikey", "OPENAI_API_KEY": key})
        } else if let Some(identity) = &account.agent_identity {
            if identity.agent_private_key.is_empty() {
                return Err("Stored agent identity has no private key".into());
            }
            serde_json::json!({"auth_mode": "agentIdentity", "agent_identity": identity})
        } else {
            let access = account.tokens.access_token.trim();
            if access.is_empty() {
                return Err("Stored OAuth account has no access token".into());
            }
            codex_account::validate_account_oauth_workspace(account)?;
            let refresh = account.tokens.refresh_token.as_deref().unwrap_or("").trim();
            if account.tokens.id_token.trim().is_empty() && refresh.is_empty() {
                serde_json::json!({"OPENAI_API_KEY": null, "personal_access_token": access})
            } else {
                let last_refresh = account
                    .token_updated_at
                    .and_then(|timestamp| {
                        chrono::DateTime::<chrono::Utc>::from_timestamp(timestamp, 0)
                    })
                    .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                serde_json::json!({
                    "auth_mode": "chatgpt",
                    "OPENAI_API_KEY": null,
                    "tokens": {
                        "id_token": account.tokens.id_token,
                        "access_token": access,
                        "refresh_token": refresh,
                        "account_id": account.account_id,
                    },
                    "last_refresh": last_refresh,
                })
            }
        };
        let bytes =
            serde_json::to_vec(&auth).map_err(|_| "Cannot encode stored account credentials")?;
        Ok(Self {
            account_id: account.id.clone(),
            account_email: account.email.clone(),
            token_generation: account.token_generation,
            hash: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
        })
    }
}

struct HostJobs {
    latest: watch::Sender<HostReservation>,
    gate: tokio::sync::Mutex<()>,
}

#[derive(Clone, Copy)]
struct HostReservation {
    generation: u64,
    tied_to_local_account: bool,
}

static JOB_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static JOB_SESSION_PREFIX: LazyLock<String> = LazyLock::new(|| format!("{}:", Uuid::new_v4()));

fn next_generation() -> u64 {
    let now = chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or_default()
        .max(0) as u64;
    let previous = JOB_SEQUENCE
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |previous| {
            Some(now.max(previous + 1))
        })
        .expect("generation update cannot fail");
    now.max(previous + 1)
}

pub fn cancel_pending_syncs_on_account_switch() {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hosts = HOST_JOBS.lock().unwrap_or_else(|e| e.into_inner());
    for ((_, resolved), host) in hosts.iter() {
        cancel_local_follow_job(host, *resolved);
    }
}

// Caller holds STORE_LOCK while checking and updating the latest reservation.
fn cancel_local_follow_job(host: &HostJobs, resolved: bool) {
    let reservation = *host.latest.borrow();
    if reservation.tied_to_local_account {
        host.latest.send_replace(HostReservation {
            // The entry reservation cancels the running job. Keep the directory's
            // cutoff so a newer independent request still awaiting lookup survives.
            generation: if resolved { reservation.generation } else { next_generation() },
            tied_to_local_account: false,
        });
    }
}

// Configured paths and resolved directories have separate reservation scopes.
static HOST_JOBS: LazyLock<Mutex<HashMap<(String, bool), Arc<HostJobs>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn host_key(server: &SshServer) -> String {
    format!(
        "{}@{}:{}:{}",
        server.username, server.host, server.port, server.codex_home
    )
}

// Caller holds STORE_LOCK, matching reservation and publication ordering.
fn cancel_server_jobs(server: &SshServer) {
    if let Some(host) = HOST_JOBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(host_key(server), false))
    {
        host.latest.send_replace(HostReservation {
            generation: next_generation(),
            tied_to_local_account: false,
        });
    }
}

fn host_jobs(server: &SshServer, resolved: bool) -> Arc<HostJobs> {
    let key = (host_key(server), resolved);
    HOST_JOBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_insert_with(|| {
            let (latest, _) = watch::channel(HostReservation {
                generation: 0,
                tied_to_local_account: false,
            });
            Arc::new(HostJobs {
                latest,
                gate: tokio::sync::Mutex::new(()),
            })
        })
        .clone()
}

struct SyncJob {
    server: SshServer,
    snapshot: AuthSnapshot,
    // The configured path remains cancellable when an entry is edited or removed.
    host: Arc<HostJobs>,
    // The resolved directory shares ordering across equivalent configured paths.
    target: Option<Arc<HostJobs>>,
    generation: u64,
    status: SshCodexSyncStatus,
}

fn result_from_status(server: &SshServer, status: SshCodexSyncStatus) -> SshCodexSyncResult {
    SshCodexSyncResult {
        server_id: server.id.clone(),
        server_name: server.name.clone(),
        job_id: status.job_id,
        stage: status.stage,
        account_id: status.account_id,
        account_email: status.account_email,
        token_generation: status.token_generation,
        bundle_hash: status.bundle_hash,
        verified: status.verified,
        error: status.error,
        synced_at: status.synced_at,
    }
}

fn emit_result(result: &SshCodexSyncResult) {
    if let Some(app) = crate::get_app_handle() {
        if let Err(error) = app.emit("codex:ssh-sync-result", result) {
            logger::log_warn(&format!("[Codex SSH] Cannot emit sync status: {}", error));
        }
    }
}

impl SyncJob {
    fn reserve(server: SshServer, snapshot: AuthSnapshot, tied_to_local_account: bool) -> Self {
        let host = host_jobs(&server, false);
        // Reserve and publish under the same lock as in-memory status updates, so a
        // previous job can never replace a newer job's status.
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let generation = next_generation();
        host.latest.send_replace(HostReservation {
            generation,
            tied_to_local_account,
        });
        let job = Self {
            status: SshCodexSyncStatus {
                job_id: format!("{}{}", *JOB_SESSION_PREFIX, Uuid::new_v4()),
                stage: SshSyncStage::Pending,
                account_id: snapshot.account_id.clone(),
                account_email: snapshot.account_email.clone(),
                token_generation: snapshot.token_generation,
                bundle_hash: snapshot.hash.clone(),
                synced_at: now_timestamp(),
                verified: false,
                error: None,
            },
            server,
            snapshot,
            host,
            target: None,
            generation,
        };
        job.cache_and_emit();
        job
    }

    fn is_current(&self) -> bool {
        self.host.latest.borrow().generation == self.generation
            && self.target.as_ref().map_or(true, |target| {
                target.latest.borrow().generation == self.generation
            })
    }

    fn bind_remote_home(&mut self, home: String) -> bool {
        let mut server = self.server.clone();
        server.codex_home = home;
        let target = host_jobs(&server, true);
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_current() {
            return false;
        }
        let reservation = *self.host.latest.borrow();
        self.target = Some(target.clone());
        // Keep request order even when an older SSH path lookup finishes later.
        if target.latest.borrow().generation > self.generation {
            return false;
        }
        target.latest.send_replace(reservation);
        self.server = server;
        true
    }

    // Caller holds STORE_LOCK.
    fn cache_and_emit(&self) {
        let result = result_from_status(&self.server, self.status.clone());
        let mut statuses = SYNC_STATUSES.lock().unwrap_or_else(|e| e.into_inner());
        let same_job = statuses.get(&self.server.id).is_some_and(|status| status.job_id == self.status.job_id);
        if self.is_current() || (same_job && self.status.stage == SshSyncStage::Superseded) {
            statuses.insert(self.server.id.clone(), self.status.clone());
        }
        drop(statuses);
        emit_result(&result);
    }

    fn publish(&mut self, stage: SshSyncStage, error: Option<String>) {
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.status.stage = if self.is_current() {
            stage
        } else {
            SshSyncStage::Superseded
        };
        if stage == SshSyncStage::CredentialsSynced {
            self.status.verified = true;
        }
        self.status.error = error.map(sanitize_error);
        self.status.synced_at = now_timestamp();
        self.cache_and_emit();
    }
}

pub(super) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn transfer_and_apply(
    job: &mut SyncJob,
    bundle: Option<&CodexAccountProjectionBundle>,
) -> Result<(), String> {
    validate_server(&job.server)?;
    let mut command = ssh_command(&job.server, SYNC_TIMEOUT_SECS, &["-o", "ClearAllForwardings=yes"]);
    command.arg(format!("python3 -c {}", shell_quote(REMOTE_SYNC_SCRIPT)));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|e| format!("ssh_binary_missing: {}", e))?;
    let mut stdin = child.stdin.take().ok_or("SSH stdin unavailable")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("SSH stdout unavailable")?).lines();
    let stderr = child.stderr.take().ok_or("SSH stderr unavailable")?;
    // Drain stderr concurrently to prevent SSH diagnostics blocking the process.
    // Deliberately do not expose raw remote output (which could contain secrets).
    let stderr_task = tauri::async_runtime::spawn(async move {
        let mut stderr = stderr;
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    });
    let payload = if let Some(bundle) = bundle {
        let files: Vec<_> = bundle
            .files
            .iter()
            .map(|file| {
                serde_json::json!({
                    "name": file.relative_path,
                    "data": STANDARD.encode(file.content.as_bytes()),
                    "sha256": file.sha256,
                })
            })
            .collect();
        serde_json::json!({"home": job.server.codex_home, "files": files})
    } else {
        serde_json::json!({
            "home": job.server.codex_home,
            "auth": STANDARD.encode(&job.snapshot.bytes),
            "sha256": job.snapshot.hash,
        })
    };
    let payload = payload.to_string() + "\n";
    let mut changed = job.host.latest.subscribe();
    let mut target_changed = job
        .target
        .as_ref()
        .ok_or("Remote CODEX_HOME has not been resolved")?
        .latest
        .subscribe();
    let exchange = async {
        if !job.is_current() {
            return Err("superseded".to_string());
        }
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|_| "SSH transfer failed".to_string())?;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
        let mut applied = false;
        let mut reload_error = None;
        let transfer_deadline = tokio::time::sleep(Duration::from_secs(SYNC_TIMEOUT_SECS));
        tokio::pin!(transfer_deadline);
        loop {
            if !job.is_current() {
                return Err("superseded".to_string());
            }
            tokio::select! {
                biased;
                _ = changed.changed() => return Err("superseded".to_string()),
                _ = target_changed.changed() => return Err("superseded".to_string()),
                _ = &mut transfer_deadline, if !job.status.verified => return Err("SSH credentials transfer timed out".to_string()),
                line = stdout.next_line() => {
                    match line.map_err(|_| "SSH result read failed".to_string())?.as_deref() {
                        Some("superseded") => return Err("superseded".to_string()),
                        Some("transferring") => job.publish(SshSyncStage::Transferring, None),
                        Some("rolled_back") => { job.status.verified = false; },
                        Some("credentials_synced") => job.publish(SshSyncStage::CredentialsSynced, None),
                        Some("reloading") if job.status.verified => job.publish(SshSyncStage::Reloading, None),
                        Some(line) if line.starts_with("reload_error:") => {
                            reload_error = serde_json::from_str::<String>(&line[13..]).ok();
                        },
                        Some("applied") if job.status.verified => { applied = true; },
                        Some(_) => {},
                        None => break,
                    }
                },
                _ = heartbeat.tick() => {
                    stdin.write_all(b"alive\n").await.map_err(|_| "SSH heartbeat failed".to_string())?;
                },
            }
        }
        let exit = child
            .wait()
            .await
            .map_err(|_| "SSH wait failed".to_string())?;
        if exit.success() && applied {
            Ok(())
        } else if let Some(error) = reload_error {
            Err(format!("认证已同步，但旧的远端服务未确认退出：{}。", error))
        } else if job.status.verified {
            Err("Credentials verified; remote reload was interrupted. Reconnect remote Codex to use the saved configuration.".to_string())
        } else {
            Err("SSH credentials transfer failed. Check SSH access, remote Python 3, and existing CODEX_HOME.".to_string())
        }
    };
    let outcome = timeout(Duration::from_secs(APPLY_TIMEOUT_SECS), exchange)
        .await
        .unwrap_or_else(|_| Err("SSH sync or reload timed out".to_string()));
    // Close the remote lease first. Even if transport is partitioned, the remote
    // wrapper expires its lease and cancels pending work before releasing flock.
    drop(stdin);
    let _ = child.kill().await;
    stderr_task.abort();
    outcome
}

async fn run_job(
    mut job: SyncJob,
    wait_for_desktop: bool,
    relay_account: Option<CodexAccount>,
) -> SshCodexSyncResult {
    let outcome = async {
        if !job.is_current() {
            return Err("superseded".to_string());
        }
        if relay_account
            .as_ref()
            .is_some_and(CodexAccount::is_web_session_auth)
        {
            return Err("Web session accounts cannot be used for Codex SSH authentication".into());
        }
        let home = resolve_remote_codex_home(&job.server).await?;
        if !job.bind_remote_home(home) {
            return Err("superseded".to_string());
        }
        let target = job.target.as_ref().unwrap().clone();
        let _gate = target.gate.lock().await;
        if !job.is_current() {
            return Err("superseded".to_string());
        }
        let bundle = if let Some(account) = relay_account.as_ref() {
            let follows_local = job.host.latest.borrow().tied_to_local_account;
            if follows_local && !is_current_sync_account(account) {
                return Err("superseded".to_string());
            }
            let config = read_remote_config_toml(&job.server).await?;
            let bundle = codex_account::build_projection_bundle_for_remote(
                account,
                config.as_deref(),
                None,
                job.server.builtin_openai_relay,
            )
            .map_err(|error| format!("codex_bundle_failed: {}", sanitize_error(error)))?;
            if follows_local && !is_current_sync_account(account) {
                return Err("superseded".to_string());
            }
            job.status.bundle_hash.clone_from(&bundle.bundle_hash);
            Some(bundle)
        } else {
            ensure_remote_auth_compatible(&job.server, &job.snapshot).await?;
            None
        };
        transfer_and_apply(&mut job, bundle.as_ref()).await?;
        if !job.is_current() { return Err("superseded".to_string()); }
        // The remote transaction only verifies files and stops its old service.
        // Refresh a matching local Desktop connection once, after that transaction.
        if job.host.latest.borrow().tied_to_local_account {
            let account = codex_account::get_current_account()
                .filter(|account| account.id == job.snapshot.account_id
                    && account.token_generation == job.snapshot.token_generation)
                .ok_or_else(|| "superseded".to_string())?;
            let mut changed = job.host.latest.subscribe();
            let mut target_changed = target.latest.subscribe();
            // A subscription starts at the latest reservation, so recheck after
            // subscribing to catch cancellation during account lookup.
            if !job.is_current() { return Err("superseded".to_string()); }
            let refreshed = tokio::select! {
                biased;
                _ = changed.changed() => return Err("superseded".to_string()),
                _ = target_changed.changed() => return Err("superseded".to_string()),
                result = crate::modules::codex_app_injection::refresh_ssh_connection(
                    &job.server, &account, bundle.as_ref(), wait_for_desktop,
                ) => result,
            };
            refreshed.map_err(|error| format!("ssh_connection_refresh_failed: {}", sanitize_error(error)))?;
        }
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => job.publish(SshSyncStage::Applied, None),
        Err(error) if !job.is_current() || error == "superseded" => {
            job.publish(SshSyncStage::Superseded, None)
        }
        Err(error) => job.publish(SshSyncStage::Failed, Some(error)),
    }
    result_from_status(&job.server, job.status)
}

/// Called after the successful local auth projection while the local switch lock
/// still protects the snapshot. Network and idle waits run only in spawned jobs.
pub fn dispatch_selected_servers_after_codex_switch(account: &CodexAccount, wait_for_desktop: bool) -> Result<(), String> {
    if api_service::is_bound() {
        api_service_activated(wait_for_desktop);
        return Ok(());
    }
    let store = load_store()?;
    let (relay_servers, servers): (Vec<_>, Vec<_>) = selected_servers(&store, true)
        .into_iter()
        .partition(|server| server.builtin_openai_relay);
    for server in relay_servers {
        let job = SyncJob::reserve(server, AuthSnapshot::pending(account), true);
        tauri::async_runtime::spawn(run_job(job, wait_for_desktop, Some(account.clone())));
    }
    if servers.is_empty() {
        return Ok(());
    }
    let snapshot = match AuthSnapshot::read(account) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let snapshot = AuthSnapshot::pending(account);
            for server in servers {
                let mut job = SyncJob::reserve(server, snapshot.clone(), true);
                job.publish(SshSyncStage::Failed, Some(error.clone()));
            }
            return Err(error);
        }
    };
    for server in servers {
        let job = SyncJob::reserve(server, snapshot.clone(), true);
        tauri::async_runtime::spawn(run_job(job, wait_for_desktop, None));
    }
    Ok(())
}

pub async fn sync_current_account_to_server(
    server_id: String,
) -> Result<SshCodexSyncResult, String> {
    let store = load_store()?;
    let server = store
        .servers
        .into_iter()
        .find(|server| server.id == server_id)
        .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
    if api_service::is_bound() {
        let service = codex_local_access::running_api_service_for_ssh().await
            .ok_or("ssh_tunnel_failed: Codex API Service is not running")?;
        let automatic = server.sync_on_codex_switch && store.selected_server_ids.contains(&server.id);
        let _guard = api_service::SYNC_LOCK.lock().await;
        return Ok(api_service::sync_server(server, &service, automatic, false).await);
    }
    let (job, relay_account) = {
        let home = codex_account::get_codex_home();
        let _lease = codex_account::try_acquire_profile_mutation_lease(&home, "ssh-auth-snapshot")?;
        let account = codex_account::get_current_account().ok_or("No current Codex account")?;
        if server.builtin_openai_relay {
            let job = SyncJob::reserve(server, AuthSnapshot::pending(&account), true);
            (job, Some(account))
        } else {
            let snapshot = AuthSnapshot::read(&account)?;
            (SyncJob::reserve(server, snapshot, true), None)
        }
    };
    Ok(run_job(job, false, relay_account).await)
}

/// Switch only the selected remote host. The local official auth file and
/// current account selection are neither read nor changed.
pub async fn switch_account(
    server_id: &str,
    account_id: &str,
) -> Result<SshCodexSyncResult, String> {
    let account = codex_account::list_accounts_checked()?
        .into_iter()
        .find(|account| account.id == account_id)
        .ok_or("Stored Codex account not found")?;
    let server = load_store()?
        .servers
        .into_iter()
        .find(|server| server.id == server_id)
        .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
    if server.builtin_openai_relay {
        let job = SyncJob::reserve(server, AuthSnapshot::pending(&account), false);
        return Ok(run_job(job, false, Some(account)).await);
    }
    let snapshot = AuthSnapshot::from_stored_account(&account)?;
    let job = SyncJob::reserve(server, snapshot, false);
    Ok(run_job(job, false, None).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::codex::CodexTokens;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    #[test]
    fn resolved_address_uses_ssh_config_fields_and_formats_ipv6() {
        assert_eq!(resolved_ssh_address("hostname host.example\nuser alice\nport 2202\n"), Some("alice@host.example:2202".into()));
        assert_eq!(resolved_ssh_address("hostname 2001:db8::1\nuser alice\nport 22\n"), Some("alice@[2001:db8::1]:22".into()));
        assert!(resolved_ssh_address("hostname example\n").is_none());
    }

    #[test]
    fn blank_display_name_defaults_to_host_without_replacing_custom_name() {
        let mut draft = server("test");
        draft.name = " ".into();
        draft.host = "my-host".into();
        assert_eq!(normalize_server(draft.clone(), None).unwrap().name, "my-host");
        draft.name = "My workstation".into();
        assert_eq!(normalize_server(draft, None).unwrap().name, "My workstation");
    }

    fn server(id: &str) -> SshServer {
        SshServer {
            id: id.into(),
            name: id.into(),
            host: "fixture-alias".into(),
            port: 0,
            username: String::new(),
            codex_home: "~/.codex".into(),
            auth: SshAuthConfig::Agent,
            sync_on_codex_switch: true,
            builtin_openai_relay: false,
            created_at: 1,
            updated_at: 1,
            last_sync: None,
        }
    }

    fn sync_job(server: SshServer) -> SyncJob {
        let bytes = br#"{"fixture":true}"#.to_vec();
        let snapshot = AuthSnapshot {
            account_id: Uuid::new_v4().to_string(),
            account_email: "fixture@example.test".into(),
            token_generation: 1,
            hash: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
        };
        SyncJob::reserve(server, snapshot, false)
    }

    #[test]
    fn stored_openai_api_key_snapshot_contains_only_authentication() {
        let account = CodexAccount::new_api_key(
            "fixture-api".into(), "fixture".into(), " fixture-key ".into(),
            CodexApiProviderMode::OpenaiBuiltin, None, None, None, Vec::new(),
        );
        let snapshot = AuthSnapshot::from_stored_account(&account).unwrap();
        let auth: serde_json::Value = serde_json::from_slice(&snapshot.bytes).unwrap();
        assert_eq!(auth, serde_json::json!({"auth_mode": "apikey", "OPENAI_API_KEY": "fixture-key"}));
    }

    #[test]
    fn validation_rejects_empty_host() {
        let mut server = server("validation-fixture");
        server.host.clear();
        assert!(validate_server(&server).is_err());
    }

    #[test]
    fn validation_rejects_private_key_without_path() {
        let mut server = server("validation-fixture");
        server.auth = SshAuthConfig::PrivateKeyFile {
            path: String::new(),
        };
        assert!(validate_server(&server).is_err());
    }

    #[test]
    fn ssh_args_include_batch_mode_without_disabling_host_key_checks() {
        let server = server("validation-fixture");
        let args = build_ssh_args(&server, 10);
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ConnectTimeout=10".to_string()));
        assert!(!args
            .iter()
            .any(|arg| arg.contains("StrictHostKeyChecking=no")));
        // agent 模式不强制 IdentitiesOnly
        assert!(!args.iter().any(|arg| arg == "IdentitiesOnly=yes"));
    }

    #[test]
    fn ssh_args_use_identities_only_for_private_key() {
        let mut server = server("validation-fixture");
        server.auth = SshAuthConfig::PrivateKeyFile {
            path: "/tmp/id_test".to_string(),
        };
        let args = build_ssh_args(&server, 12);
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-o" && w[1] == "IdentitiesOnly=yes"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-i" && w[1] == "/tmp/id_test"));
    }

    #[test]
    fn sanitize_error_redacts_secret_values() {
        let error = r#"access_token=abc123 refresh_token: 'def456' {"id_token":"ghi789","OPENAI_API_KEY":"sk-test","experimental_bearer_token":"bearer-fixture"}"#;
        let sanitized = sanitize_error(error);
        for secret in ["abc123", "def456", "ghi789", "sk-test", "bearer-fixture"] {
            assert!(!sanitized.contains(secret));
        }
        assert!(sanitized.contains("access_token=[redacted]"));
        assert!(sanitized.contains("refresh_token: '[redacted]'"));
        assert!(sanitized.contains(r#""id_token":"[redacted]""#));
        assert!(sanitized.contains(r#""OPENAI_API_KEY":"[redacted]""#));
        assert!(sanitized.contains(r#""experimental_bearer_token":"[redacted]""#));
    }

    #[test]
    fn stored_api_key_snapshot_rejects_custom_providers_and_endpoints() {
        for (mode, endpoint) in [
            (CodexApiProviderMode::Custom, None),
            (CodexApiProviderMode::OpenaiBuiltin, Some("https://provider.example/v1".into())),
        ] {
            let account = CodexAccount::new_api_key(
                "fixture-api".into(), "fixture".into(), "fixture-key".into(),
                mode, endpoint, None, None, Vec::new(),
            );
            let error = AuthSnapshot::from_stored_account(&account)
                .err().expect("custom provider authentication must be rejected before transfer");
            assert!(error.contains("without a custom endpoint"));
        }
    }

    const OAUTH_FIXTURE_EMAIL: &str = "person@example.test";

    fn workspace_token(workspace: &str) -> String {
        let claims = serde_json::json!({
            "email": OAUTH_FIXTURE_EMAIL,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": workspace,
                "chatgpt_user_id": "fixture-user",
            },
        });
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("e30.{payload}.fixture")
    }

    fn oauth_account_fixture() -> CodexAccount {
        let mut account = CodexAccount::new(
            "library-entry".into(),
            OAUTH_FIXTURE_EMAIL.into(),
            CodexTokens {
                id_token: workspace_token("workspace-business"),
                access_token: workspace_token("workspace-business"),
                refresh_token: Some("refresh-fixture".into()),
            },
        );
        account.account_id = Some("workspace-business".into());
        account.user_id = Some("fixture-user".into());
        account
    }

    #[test]
    fn stored_oauth_snapshot_uses_library_credentials_without_local_profile() {
        let account = oauth_account_fixture();
        let snapshot = AuthSnapshot::from_stored_account(&account).unwrap();
        let auth: serde_json::Value = serde_json::from_slice(&snapshot.bytes).unwrap();
        assert_eq!(auth["auth_mode"], "chatgpt");
        assert_eq!(auth["tokens"]["account_id"], "workspace-business");
        assert_eq!(auth["tokens"]["access_token"], account.tokens.access_token);
        assert_eq!(snapshot.account_id, "library-entry");
    }

    #[test]
    fn stored_oauth_snapshot_rejects_same_email_tokens_from_another_workspace() {
        let mut account = oauth_account_fixture();
        account.tokens.id_token = workspace_token("workspace-pro");
        account.tokens.access_token = workspace_token("workspace-pro");

        let error = AuthSnapshot::from_stored_account(&account).err().unwrap();
        assert!(error.starts_with("CODEX_OAUTH_WORKSPACE_MISMATCH"));
    }

    #[test]
    fn local_oauth_snapshot_requires_workspace_agreement_when_access_tokens_match() {
        let account = oauth_account_fixture();
        let profile = tempfile::tempdir().unwrap();
        let auth_path = profile.path().join("auth.json");
        let mut auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": "workspace-business",
                "access_token": account.tokens.access_token,
                "id_token": workspace_token("workspace-business"),
                "refresh_token": "refresh-fixture",
            },
        });
        let clean_bytes = serde_json::to_vec(&auth).unwrap();
        std::fs::write(&auth_path, &clean_bytes).unwrap();
        assert_eq!(
            AuthSnapshot::from_file(&account, &auth_path).unwrap().bytes,
            clean_bytes
        );

        auth["tokens"]["id_token"] = workspace_token("workspace-pro").into();
        std::fs::write(&auth_path, serde_json::to_vec(&auth).unwrap()).unwrap();
        let error = AuthSnapshot::from_file(&account, &auth_path).err().unwrap();
        assert!(error.starts_with("CODEX_OAUTH_WORKSPACE_MISMATCH"));

        auth["tokens"]["id_token"] = workspace_token("workspace-business").into();
        auth["tokens"]["account_id"] = "workspace-pro".into();
        std::fs::write(&auth_path, serde_json::to_vec(&auth).unwrap()).unwrap();
        let error = AuthSnapshot::from_file(&account, &auth_path).err().unwrap();
        assert!(error.starts_with("CODEX_OAUTH_WORKSPACE_MISMATCH"));
    }

    fn personal_access_token_account_fixture() -> CodexAccount {
        let workspace_id = "workspace-personal";
        let storage_id = format!(
            "codex_{:x}",
            md5::compute(format!("{OAUTH_FIXTURE_EMAIL}|{workspace_id}"))
        );
        let mut account = CodexAccount::new(
            storage_id,
            OAUTH_FIXTURE_EMAIL.into(),
            CodexTokens {
                id_token: String::new(),
                access_token: "at-standalone-ssh-fixture".into(),
                refresh_token: None,
            },
        );
        account.account_id = Some(workspace_id.into());
        account
    }

    #[test]
    fn stored_personal_access_token_snapshot_omits_saved_workspace_hint() {
        let account = personal_access_token_account_fixture();
        let snapshot = AuthSnapshot::from_stored_account(&account).unwrap();
        let auth: serde_json::Value = serde_json::from_slice(&snapshot.bytes).unwrap();
        assert_eq!(
            auth,
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "personal_access_token": "at-standalone-ssh-fixture",
            })
        );
    }

    #[test]
    fn local_personal_access_token_snapshot_requires_the_same_standalone_credential() {
        let account = personal_access_token_account_fixture();
        let profile = tempfile::tempdir().unwrap();
        let auth_path = profile.path().join("auth.json");
        let standalone = br#"{"personal_access_token":"at-standalone-ssh-fixture"}"#;
        std::fs::write(&auth_path, standalone).unwrap();
        assert_eq!(
            AuthSnapshot::from_file(&account, &auth_path).unwrap().bytes,
            standalone
        );

        for (reason, invalid_auth) in [
            (
                "different bearer",
                br#"{"personal_access_token":"at-other-ssh-fixture"}"#.as_slice(),
            ),
            (
                "bearer in a token envelope",
                br#"{"tokens":{"id_token":"","access_token":"at-standalone-ssh-fixture"}}"#.as_slice(),
            ),
            (
                "competing authentication modes",
                br#"{"personal_access_token":"at-standalone-ssh-fixture","OPENAI_API_KEY":"fixture-key"}"#.as_slice(),
            ),
        ] {
            std::fs::write(&auth_path, invalid_auth).unwrap();
            assert!(AuthSnapshot::from_file(&account, &auth_path).is_err(), "{reason}");
        }
    }

    #[test]
    fn selection_is_the_single_opt_in_and_disabled_legacy_target_stays_disabled() {
        let mut disabled = server("a");
        disabled.sync_on_codex_switch = false;
        let mut state: SshServerStore = serde_json::from_value(serde_json::json!({
            "version": "1", "selected_server_id": "a", "servers": [disabled, server("b")]
        })).unwrap();
        assert!(selected_servers(&state, true).is_empty());
        apply_selection(&mut state, vec!["a".into(), "b".into()]);
        assert_eq!(selected_servers(&state, true).len(), 2);
        apply_selection(&mut state, vec!["b".into()]);
        assert!(!state.servers[0].sync_on_codex_switch);
        assert_eq!(selected_servers(&state, true)[0].id, "b");
        let mut edited = state.servers[1].clone();
        edited.sync_on_codex_switch = false;
        assert!(normalize_server(edited, Some(&state.servers[1])).unwrap().sync_on_codex_switch);
        apply_selection(&mut state, vec![]);
        assert!(selected_servers(&state, true).is_empty());
    }

    #[test]
    fn aliases_preserve_ssh_config_and_quote_remote_code() {
        let server = server("a");
        validate_server(&server).unwrap();
        let args = build_ssh_args(&server, 12);
        assert_eq!(args.last().unwrap(), "fixture-alias");
        assert!(!args.contains(&"-p".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking=no")));
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn generations_are_monotonic_and_shared_per_host_and_home() {
        let a = server("ordering-a");
        let b = server("ordering-b");
        let first = host_jobs(&a, false);
        let second = host_jobs(&b, false);
        assert!(Arc::ptr_eq(&first, &second));
        let old = next_generation();
        let new = next_generation();
        assert!(new > old);
        first.latest.send_replace(HostReservation {
            generation: old,
            tied_to_local_account: true,
        });
        second.latest.send_replace(HostReservation {
            generation: new,
            tied_to_local_account: true,
        });
        assert_eq!(first.latest.borrow().generation, new);
    }

    #[test]
    fn equivalent_homes_supersede_older_jobs_and_preserve_entry_cancellation() {
        for alias in ["~/.codex/", "~/.codex/.", "/fixture/.codex", "profile-link"] {
            let mut first_server = server(&Uuid::new_v4().to_string());
            first_server.host = Uuid::new_v4().to_string();
            let mut second_server = first_server.clone();
            second_server.id = Uuid::new_v4().to_string();
            second_server.codex_home = alias.into();
            let mut first = sync_job(first_server);
            assert!(first.bind_remote_home("/fixture/.codex".into()));
            let changes = first.target.as_ref().unwrap().latest.subscribe();
            let mut second = sync_job(second_server.clone());
            assert!(second.bind_remote_home("/fixture/.codex".into()));
            assert!(!first.is_current());
            assert!(second.is_current());
            assert!(changes.has_changed().unwrap());
            assert!(Arc::ptr_eq(
                first.target.as_ref().unwrap(),
                second.target.as_ref().unwrap(),
            ));
            assert_eq!(second.server.codex_home, "/fixture/.codex");
            let entry_changes = second.host.latest.subscribe();
            let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            cancel_server_jobs(&second_server);
            assert!(!second.is_current());
            assert!(entry_changes.has_changed().unwrap());
        }
    }

    #[test]
    fn slower_home_resolution_cannot_replace_a_newer_request() {
        let mut older_server = server(&Uuid::new_v4().to_string());
        older_server.host = Uuid::new_v4().to_string();
        let mut newer_server = older_server.clone();
        newer_server.id = Uuid::new_v4().to_string();
        newer_server.codex_home = "~/.codex/".into();
        let mut older = sync_job(older_server);
        let mut newer = sync_job(newer_server);
        assert!(newer.bind_remote_home("/fixture/.codex".into()));
        assert!(!older.bind_remote_home("/fixture/.codex".into()));
        assert!(!older.is_current());
        assert!(newer.is_current());
        assert_eq!(
            newer.target.as_ref().unwrap().latest.borrow().generation,
            newer.generation,
        );
    }

    #[test]
    fn cancelled_home_resolution_cannot_supersede_a_live_target() {
        let mut live_server = server(&Uuid::new_v4().to_string());
        live_server.host = Uuid::new_v4().to_string();
        let mut cancelled_server = live_server.clone();
        cancelled_server.id = Uuid::new_v4().to_string();
        cancelled_server.codex_home = "~/.codex/".into();
        let mut live = sync_job(live_server);
        assert!(live.bind_remote_home("/fixture/.codex".into()));
        let mut cancelled = sync_job(cancelled_server.clone());
        {
            let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            cancel_server_jobs(&cancelled_server);
        }
        assert!(!cancelled.bind_remote_home("/fixture/.codex".into()));
        assert!(live.is_current());
    }

    #[test]
    fn distinct_resolved_homes_remain_independent() {
        let mut first_server = server(&Uuid::new_v4().to_string());
        first_server.host = Uuid::new_v4().to_string();
        let mut second_server = first_server.clone();
        second_server.id = Uuid::new_v4().to_string();
        second_server.codex_home = "~/.second-profile".into();
        let mut first = sync_job(first_server.clone());
        let mut second = sync_job(second_server);
        assert!(first.bind_remote_home("/fixture/.codex".into()));
        assert!(second.bind_remote_home("/fixture/.second-profile".into()));
        assert!(first.is_current());
        assert!(second.is_current());
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        cancel_server_jobs(&first_server);
        assert!(!first.is_current());
        assert!(second.is_current());
    }

    #[test]
    fn configured_path_does_not_reserve_a_directory_until_it_is_resolved() {
        let mut first_server = server(&Uuid::new_v4().to_string());
        first_server.host = Uuid::new_v4().to_string();
        let mut second_server = first_server.clone();
        second_server.id = Uuid::new_v4().to_string();
        second_server.codex_home = "/fixture/.codex".into();
        let mut first = sync_job(first_server);
        assert!(first.bind_remote_home("/fixture/.codex".into()));
        let mut second = sync_job(second_server);
        assert!(first.is_current());
        // The absolute configured path may now be a symlink to another profile.
        assert!(second.bind_remote_home("/fixture/.second-profile".into()));
        assert!(first.is_current());
        assert!(second.is_current());
    }

    #[test]
    fn local_switch_preserves_a_newer_independent_job_awaiting_home_resolution() {
        let mut following_server = server(&Uuid::new_v4().to_string());
        following_server.host = Uuid::new_v4().to_string();
        let mut independent_server = following_server.clone();
        independent_server.id = Uuid::new_v4().to_string();
        independent_server.codex_home = "~/.codex/".into();
        let mut following = sync_job(following_server);
        following.host.latest.send_replace(HostReservation {
            generation: following.generation,
            tied_to_local_account: true,
        });
        assert!(following.bind_remote_home("/fixture/.codex".into()));
        let mut independent = sync_job(independent_server);
        {
            let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            cancel_local_follow_job(&following.host, false);
            cancel_local_follow_job(following.target.as_ref().unwrap(), true);
        }
        assert!(!following.is_current());
        assert!(independent.is_current());
        assert!(independent.bind_remote_home("/fixture/.codex".into()));
        assert!(independent.is_current());
    }

    #[test]
    fn different_homes_on_the_same_host_do_not_supersede_or_cancel_each_other() {
        let mut first_server = server("first-profile");
        first_server.host = format!("profiles-{}", Uuid::new_v4());
        let mut second_server = first_server.clone();
        second_server.id = "second-profile".into();
        second_server.codex_home = "~/.second-profile".into();
        let first = host_jobs(&first_server, false);
        let second = host_jobs(&second_server, false);
        assert!(!Arc::ptr_eq(&first, &second));
        let first_generation = next_generation();
        let second_generation = next_generation();
        first.latest.send_replace(HostReservation {
            generation: first_generation,
            tied_to_local_account: true,
        });
        second.latest.send_replace(HostReservation {
            generation: second_generation,
            tied_to_local_account: false,
        });
        assert_eq!(first.latest.borrow().generation, first_generation);
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        cancel_server_jobs(&first_server);
        assert!(first.latest.borrow().generation > first_generation);
        assert_eq!(second.latest.borrow().generation, second_generation);
    }

    #[test]
    fn local_account_change_cancels_only_local_follow_jobs() {
        let mut independent_server = server("independent");
        independent_server.host = format!("independent-{}", Uuid::new_v4());
        let mut following_server = server("following");
        following_server.host = format!("following-{}", Uuid::new_v4());
        let independent = host_jobs(&independent_server, false);
        let following = host_jobs(&following_server, false);
        let independent_generation = next_generation();
        let following_generation = next_generation();
        independent.latest.send_replace(HostReservation {
            generation: independent_generation,
            tied_to_local_account: false,
        });
        following.latest.send_replace(HostReservation {
            generation: following_generation,
            tied_to_local_account: true,
        });
        cancel_local_follow_job(&independent, false);
        cancel_local_follow_job(&following, false);
        assert_eq!(
            independent.latest.borrow().generation,
            independent_generation
        );
        assert!(following.latest.borrow().generation > following_generation);
        assert!(!following.latest.borrow().tied_to_local_account);
    }

    #[cfg(unix)]
    struct Fixture {
        root: PathBuf,
        home: PathBuf,
    }

    #[cfg(unix)]
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("cockpit-ssh-fixture-{}", Uuid::new_v4()));
            let home = root.join("existing profile");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(
                home.join("config.toml"),
                "# fixture must remain byte-identical\n",
            )
            .unwrap();
            Self { root, home }
        }

        fn start(&self, generation: u64, payload: &[u8]) -> std::process::Child {
            use std::io::Write;
            let mut child = std::process::Command::new("python3")
                .args(["-c", REMOTE_SYNC_SCRIPT])
                .env("HOME", &self.root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let request = serde_json::json!({
                "home": self.home, "generation": generation.to_string(),
                "auth": STANDARD.encode(payload), "sha256": format!("{:x}", Sha256::digest(payload)),
            });
            writeln!(child.stdin.as_mut().unwrap(), "{}", request).unwrap();
            child
        }

        fn complete(&self, generation: u64, payload: &[u8]) -> std::process::Output {
            let mut child = self.start(generation, payload);
            // Keep the stdin lease open until the transaction exits.
            let stdin = child.stdin.take().unwrap();
            let output = child.wait_with_output().unwrap();
            drop(stdin);
            output
        }
    }

    #[cfg(unix)]
    fn run_fixture_python(
        script: &str,
        home: &std::path::Path,
        target_mode: &str,
    ) -> serde_json::Value {
        use std::io::Write;
        let mut child = std::process::Command::new("python3")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let request = serde_json::json!({"codex_home": home, "target_mode": target_mode});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn inspect_reports_digest_without_credential_and_checks_provider_config() {
        let fixture = Fixture::new();
        let auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "fixture-private-access", "account_id": "official-id"}
        });
        std::fs::write(fixture.home.join("auth.json"), auth.to_string()).unwrap();
        let inspected = run_fixture_python(REMOTE_INSPECT_SCRIPT, &fixture.home, "oauth");
        assert_eq!(inspected["auth_mode"], "oauth");
        assert_eq!(inspected["account_id"], "official-id");
        assert_eq!(
            inspected["fingerprint"],
            format!("{:x}", Sha256::digest(b"fixture-private-access"))
        );
        assert!(!inspected.to_string().contains("fixture-private-access"));
        let compatible =
            run_fixture_python(REMOTE_AUTH_COMPATIBILITY_SCRIPT, &fixture.home, "oauth");
        assert_eq!(compatible["compatible"], true);
        std::fs::write(
            fixture.home.join("config.toml"),
            "[model_providers.openai]\nbase_url = 'https://example.test'\n",
        )
        .unwrap();
        let incompatible =
            run_fixture_python(REMOTE_AUTH_COMPATIBILITY_SCRIPT, &fixture.home, "oauth");
        assert_eq!(incompatible["compatible"], false);
        std::fs::write(fixture.home.join("config.toml"), "forced_login_method = 'api'\n").unwrap();
        let api = run_fixture_python(REMOTE_AUTH_COMPATIBILITY_SCRIPT, &fixture.home, "apikey");
        assert_eq!(api["compatible"], true);
        let oauth = run_fixture_python(REMOTE_AUTH_COMPATIBILITY_SCRIPT, &fixture.home, "oauth");
        assert_eq!(oauth["compatible"], false);
    }

    #[cfg(unix)]
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn sync_creates_a_private_home_without_changing_another_profile() {
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = Fixture::new();
        let existing_home = fixture.home.clone();
        let existing_auth = br#"{"fixture":"existing"}"#;
        std::fs::write(existing_home.join("auth.json"), existing_auth).unwrap();
        fixture.home = fixture.root.join("new profile");
        assert!(!fixture.home.exists());
        let new_auth = br#"{"fixture":"new"}"#;
        let output = fixture.complete(1, new_auth);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(fixture.home.join("auth.json")).unwrap(), new_auth);
        assert_eq!(
            std::fs::metadata(&fixture.home).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read(existing_home.join("auth.json")).unwrap(),
            existing_auth
        );
        assert_eq!(
            std::fs::read_to_string(existing_home.join("config.toml")).unwrap(),
            "# fixture must remain byte-identical\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_auth_only_atomic_secure_write_leaves_no_sidecars() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let output = fixture.complete(20, br#"{"fixture":"new"}"#);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "transferring\ncredentials_synced\nreloading\napplied\n"
        );
        assert_eq!(
            std::fs::read(fixture.home.join("auth.json")).unwrap(),
            br#"{"fixture":"new"}"#
        );
        assert_eq!(
            std::fs::metadata(fixture.home.join("auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(fixture.home.join("config.toml")).unwrap(),
            "# fixture must remain byte-identical\n"
        );
        let files: Vec<_> = std::fs::read_dir(&fixture.home)
            .unwrap()
            .map(|p| p.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 2); // only the existing config and auth
    }

    #[cfg(unix)]
    #[test]
    fn no_listener_syncs_files_and_initializes_missing_home() {
        let fixture = Fixture::new();
        let failed = fixture.complete(1, br#"{"fixture":true}"#);
        assert!(failed.status.success());
        let stages = String::from_utf8_lossy(&failed.stdout);
        assert!(stages.contains("credentials_synced"));
        assert!(stages.contains("applied"));
        std::fs::remove_dir_all(&fixture.home).unwrap();
        let missing = fixture.complete(2, br#"{"fixture":true}"#);
        assert!(missing.status.success());
        assert_eq!(
            std::fs::read(fixture.home.join("auth.json")).unwrap(),
            br#"{"fixture":true}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_remote_waiter_cannot_apply_after_new_credentials() {
        use std::io::{BufRead, BufReader as StdBufReader};
        let fixture = Fixture::new();
        let mut holder = std::process::Command::new("python3")
            .args(["-u", "-c", "import fcntl,os,sys; fd=os.open(sys.argv[1],os.O_RDONLY); fcntl.flock(fd,fcntl.LOCK_EX); print('locked',flush=True); sys.stdin.read()"])
            .arg(&fixture.home)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        StdBufReader::new(holder.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "locked");
        let mut old = fixture.start(1, br#"{"fixture":"old"}"#);
        drop(old.stdin.take());
        let output = old.wait_with_output().unwrap();
        drop(holder.stdin.take());
        holder.wait().unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("credentials_synced"));
        let new = fixture.complete(2, br#"{"fixture":"new"}"#);
        assert!(new.status.success());
        assert_eq!(std::fs::read(fixture.home.join("auth.json")).unwrap(), br#"{"fixture":"new"}"#);
    }
}
