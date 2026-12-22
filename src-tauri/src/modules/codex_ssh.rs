//! Legacy SSH server registry. Credential projection goes through ssh_server.

use crate::modules::atomic_write;
use serde::{Deserialize, Serialize};
use std::fs;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const STORE_FILE: &str = "codex_ssh_servers.json";
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSshServer {
    pub id: String,
    pub name: String,
    pub host: String,
    pub user: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Remote directory that should receive auth.json (e.g. ~/.codex)
    pub remote_codex_dir: String,
}

fn default_port() -> u16 {
    22
}

/// Validate and return a shell-safe remote directory path for ssh/scp.
/// Rejects shell metacharacters; allows `~`, letters, digits, `.`, `_`, `-`, `/`.
pub fn sanitize_remote_codex_dir(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let path = if trimmed.is_empty() {
        "~/.codex"
    } else {
        trimmed
    };
    if path.len() > 512 {
        return Err("远端 Codex 目录过长".to_string());
    }
    // Disallow shell metacharacters and whitespace to prevent injection into `ssh … sh -c`.
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~');
    if !path.chars().all(allowed) {
        return Err("远端 Codex 目录含非法字符（仅允许字母数字、~、/、.、_、-）".to_string());
    }
    if path.contains("..") {
        return Err("远端 Codex 目录不允许包含 ..".to_string());
    }
    Ok(path.to_string())
}

/// Single-quote for remote shell (POSIX): wrap in '…' and escape embedded ' as '\''.
pub fn shell_single_quote(path: &str) -> String {
    let mut out = String::from("'");
    for ch in path.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CodexSshStore {
    #[serde(default)]
    servers: Vec<CodexSshServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_id: Option<String>,
}

fn store_path() -> Result<PathBuf, String> {
    let dir = dirs::data_local_dir()
        .or_else(dirs::data_dir)
        .ok_or("无法定位应用数据目录")?;
    Ok(dir.join("cockpit-tools").join(STORE_FILE))
}

fn load_store() -> Result<CodexSshStore, String> {
    let path = store_path()?;
    if !path.exists() {
        return Ok(CodexSshStore::default());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 SSH 配置失败: {e}"))?;
    if raw.trim().is_empty() {
        return Ok(CodexSshStore::default());
    }
    serde_json::from_str(&raw).map_err(|e| format!("解析 SSH 配置失败: {e}"))
}

fn save_store(store: &CodexSshStore) -> Result<(), String> {
    let path = store_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let raw = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    atomic_write::write_string_atomic(&path, &raw)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSshListResult {
    pub servers: Vec<CodexSshServer>,
    pub selected_id: Option<String>,
}

pub fn list_servers() -> Result<(Vec<CodexSshServer>, Option<String>), String> {
    let store = load_store()?;
    Ok((store.servers, store.selected_id))
}

fn validate_ssh_user_or_host(kind: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{kind} 不能为空"));
    }
    if trimmed.len() > 253 {
        return Err(format!("{kind} 过长"));
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '@')
    {
        return Err(format!("{kind} 含非法空白、控制字符或 @"));
    }
    Ok(trimmed.to_string())
}

pub fn upsert_server(server: CodexSshServer) -> Result<CodexSshServer, String> {
    let host = validate_ssh_user_or_host("host", &server.host)?;
    let user = validate_ssh_user_or_host("user", &server.user)?;
    let remote_codex_dir = sanitize_remote_codex_dir(&server.remote_codex_dir)?;
    let name = {
        let n = server.name.trim();
        if n.is_empty() {
            format!("{user}@{host}")
        } else {
            n.to_string()
        }
    };
    let port = if server.port == 0 { 22 } else { server.port };
    let server = CodexSshServer {
        id: server.id,
        name,
        host,
        user,
        port,
        remote_codex_dir,
    };
    let mut store = load_store()?;
    if let Some(existing) = store.servers.iter_mut().find(|s| s.id == server.id) {
        *existing = server.clone();
    } else {
        store.servers.push(server.clone());
    }
    if store.selected_id.is_none() {
        store.selected_id = Some(server.id.clone());
    }
    save_store(&store)?;
    Ok(server)
}

pub fn delete_server(id: &str) -> Result<(), String> {
    let mut store = load_store()?;
    store.servers.retain(|s| s.id != id);
    if store.selected_id.as_deref() == Some(id) {
        store.selected_id = store.servers.first().map(|s| s.id.clone());
    }
    save_store(&store)
}

pub fn select_server(id: &str) -> Result<(), String> {
    let mut store = load_store()?;
    if !store.servers.iter().any(|s| s.id == id) {
        return Err(format!("未找到 SSH 服务器: {id}"));
    }
    store.selected_id = Some(id.to_string());
    save_store(&store)
}

fn ssh_base_args(server: &CodexSshServer) -> Vec<String> {
    vec![
        "-p".to_string(),
        server.port.to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ConnectTimeout=8".to_string(),
        format!("{}@{}", server.user.trim(), server.host.trim()),
    ]
}

fn run_hidden(cmd: &str, args: &[String]) -> Result<String, String> {
    let mut command = Command::new(cmd);
    command.args(args);
    #[cfg(target_os = "windows")]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .map_err(|e| format!("执行 {cmd} 失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{cmd} 失败 (code={:?}): {}",
            output.status.code(),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn test_connection(id: &str) -> Result<String, String> {
    let store = load_store()?;
    let server = store
        .servers
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("未找到 SSH 服务器: {id}"))?;
    let mut args = ssh_base_args(server);
    args.push("echo".to_string());
    args.push("cockpit-ssh-ok".to_string());
    let out = run_hidden("ssh", &args)?;
    if !out.contains("cockpit-ssh-ok") {
        return Err(format!("意外输出: {out}"));
    }
    Ok("连接成功".to_string())
}
