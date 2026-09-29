//! Bounded SSH transport for session operations on a saved host.
use super::{load_store, ssh_command, validate_server};
use crate::modules::codex_ssh::shell_single_quote;
use crate::modules::remote_environment::transport::normalize_remote_script_newlines;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const REMOTE_PYTHON_MAX_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) async fn run_python(
    server_id: &str,
    script: &str,
    payload: &serde_json::Value,
    timeout_secs: u64,
) -> Result<String, String> {
    let server = load_store()?
        .servers
        .into_iter()
        .find(|server| server.id == server_id)
        .ok_or_else(|| format!("SSH server not found: {}", server_id))?;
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
    let mut command = ssh_command(&server, timeout_secs, &["-o", "ClearAllForwardings=yes"]);
    let script = normalize_remote_script_newlines(script);
    command.arg(format!("python3 -c {}", shell_single_quote(&script)));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ssh_server::{SshAuthConfig, SshCodexSyncResult, SshServer, SshServerStore};
    use crate::modules::ssh_server::{build_ssh_args, normalize_server, store};
    use serde_json::json;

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

    #[test]
    fn aliases_preserve_ssh_config_and_quote_remote_code() {
        let server = normalize_server(server("a"), None).unwrap();
        validate_server(&server).unwrap();
        let args = build_ssh_args(&server, 12);
        assert_eq!(args.last().unwrap(), "fixture-alias");
        assert!(!args.contains(&"-p".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking=no")));
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn only_selected_and_enabled_hosts_follow_switches() {
        let mut disabled = server("disabled");
        disabled.sync_on_codex_switch = false;
        let mut second = server("b");
        second.username = "user".into();
        second.port = 2222;
        let args = build_ssh_args(&second, 12);
        assert!(args.windows(2).any(|pair| pair == ["-p", "2222"]));
        assert_eq!(args.last().unwrap(), "user@fixture-alias");
        let saved = SshServerStore {
            servers: vec![server("a"), second, disabled, server("unselected")],
            selected_server_ids: vec!["a".into(), "b".into(), "disabled".into()],
            ..Default::default()
        };
        let targets: Vec<_> = store::switch_targets(&saved)
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(targets, ["a", "b"]);
    }

    #[test]
    fn legacy_selection_migrates_and_explicit_empty_multiple_selection_wins() {
        let old: SshServerStore = serde_json::from_value(json!({
            "version":"1", "selected_server_id":"old-host", "servers":[]
        }))
        .unwrap();
        let saved = serde_json::to_value(old).unwrap();
        assert_eq!(saved["selected_server_ids"], json!(["old-host"]));
        assert!(saved.get("selected_server_id").is_none());
        let cleared: SshServerStore = serde_json::from_value(json!({
            "version":"2", "selected_server_ids":[], "selected_server_id":"old-host", "servers":[]
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(cleared).unwrap()["selected_server_ids"],
            json!([])
        );
    }

    #[test]
    fn uploaded_credentials_with_a_failed_refresh_require_another_sync() {
        let mut result = SshCodexSyncResult {
            server_id: "fixture".into(),
            server_name: "Fixture".into(),
            account_id: "codex_local_access_runtime".into(),
            account_email: "API Service".into(),
            token_generation: 0,
            bundle_hash: "fixture".into(),
            verified: true,
            error: Some("ssh_connection_refresh_failed: ssh_daemon_restart_timeout".into()),
            synced_at: 0,
        };
        assert!(!result.succeeded());
        result.error = None;
        assert!(result.succeeded());
        result.verified = false;
        assert!(!result.succeeded());
    }
}
