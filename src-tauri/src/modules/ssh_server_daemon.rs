//! Refresh the service belonging to the configured remote CODEX_HOME over SSH
//! stdio only. No Desktop process, renderer, automatic connection or CDP needed.
use super::{
    remote_account::{projected_identity, ReconnectIdentity},
    ssh_command, CodexAccount, SshServer,
};
use crate::modules::{
    codex_account::CodexAccountProjectionBundle, codex_cli_daemon::rpc,
    codex_ssh::shell_single_quote,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{future::Future, process::Stdio, time::Duration};
use tokio::{
    io::{join, AsyncReadExt, AsyncWriteExt, Join},
    process::{Child, ChildStdin, ChildStdout},
    time::timeout,
};
use tokio_tungstenite::{client_async, WebSocketStream};

const HELPER: &str = include_str!("ssh_server_daemon.py");
const PROBE: Duration = Duration::from_secs(14);
const UNAVAILABLE: &str = "ssh_daemon_unavailable";
const UNCONFIRMED: &str = "ssh_daemon_restart_unconfirmed";
pub(super) const BUSY: &str = "ssh_daemon_busy";

/// A deferred attempt holds no raw auth files. Ignore the volatile timestamp
/// in the marker for deduplication, but verify its exact digest before restart.
pub(super) struct Plan {
    hashes: [String; 4],
    identity: Result<ReconnectIdentity, String>,
    interrupt: bool,
    busy_pid: Option<u32>,
    previous_receipt: Option<String>,
}

fn receipt(pid: u32, hashes: &[String; 4]) -> String {
    let mut hash = Sha256::new();
    hash.update(pid.to_be_bytes());
    for item in [&hashes[0], &hashes[1], &hashes[3]] {
        hash.update(item.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

struct Channel {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}
type Socket = WebSocketStream<Join<ChildStdout, ChildStdin>>;

impl Channel {
    fn open(server: &SshServer, previous: u32, hashes: &[String; 4]) -> Result<Self, String> {
        let mut command = ssh_command(server, 8, &["-T", "-o", "ClearAllForwardings=yes"]);
        let mut child = command
            .args(["python3", "-I", "-c"])
            .arg(shell_single_quote(&HELPER.replace("\r\n", "\n")))
            .arg(shell_single_quote(&server.codex_home))
            .arg(previous.to_string())
            .args(hashes)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| UNAVAILABLE)?;
        Ok(Self {
            output: child.stdout.take().ok_or(UNAVAILABLE)?,
            input: child.stdin.take().ok_or(UNAVAILABLE)?,
            child,
        })
    }

    async fn header(&mut self, error: &'static str) -> Result<([u8; 4], u32), String> {
        let mut magic = [0; 4];
        self.output
            .read_exact(&mut magic)
            .await
            .map_err(|_| error)?;
        let pid = self.output.read_u32().await.map_err(|_| error)?;
        match &magic {
            b"CHG2" => Err("ssh_projection_changed".into()),
            b"PEER" => Err("ssh_daemon_changed".into()),
            b"MODE" => Err("ssh_daemon_launch_unsupported".into()),
            b"ENV2" => Err("ssh_daemon_environment_unavailable".into()),
            b"SIG2" => Err("ssh_daemon_stop_failed".into()),
            b"STOP" => Err("ssh_daemon_stop_pending".into()),
            b"BOOT" => Err("ssh_daemon_start_failed".into()),
            _ => Ok((magic, pid)),
        }
    }

    async fn send_control(&mut self, byte: u8) -> Result<(), String> {
        // On Windows flush the pipe before waiting for the helper's response.
        self.input
            .write_all(&[byte])
            .await
            .map_err(|_| UNCONFIRMED)?;
        self.input.flush().await.map_err(|_| UNCONFIRMED.into())
    }

    async fn proxy(self, error: &'static str) -> Result<(Child, Socket, u64), String> {
        let (mut socket, _) = client_async("ws://localhost/rpc", join(self.output, self.input))
            .await
            .map_err(|_| error)?;
        let mut id = 0;
        rpc::initialize(&mut socket, &mut id).await.ok_or(error)?;
        Ok((self.child, socket, id))
    }
}

const PRECHECK_ERRORS: (&str, &str) = (
    "ssh_daemon_precheck_timeout",
    "ssh_daemon_precheck_read_failed",
);
const POST_RESTART_ERRORS: (&str, &str) = (
    "ssh_daemon_account_timeout",
    "ssh_daemon_account_read_failed",
);

async fn read_account(
    socket: &mut WebSocketStream<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
    id: &mut u64,
    (timed_out, failed): (&'static str, &'static str),
) -> Result<Value, &'static str> {
    let reply = timeout(
        Duration::from_secs(20),
        rpc::request_reply(socket, id, "account/read", json!({"refreshToken":false})),
    )
    .await
    .map_err(|_| timed_out)?
    .ok_or(failed)?;
    // Keep remote error details (including credentials or URLs) out of sync status.
    if let Some(error) = reply.get("error") {
        return Err(match error["message"].as_str() {
            Some(message) if message.contains("workspace routing discovery timed out") => timed_out,
            _ => failed,
        });
    }
    reply
        .get("result")
        .filter(|r| r.get("account").is_some())
        .cloned()
        .ok_or(failed)
}

impl Plan {
    pub(super) fn new(
        account: &CodexAccount,
        bundle: &CodexAccountProjectionBundle,
        interrupt: bool,
        previous_receipt: Option<String>,
    ) -> Result<Self, String> {
        let digest = |name: &str| match bundle.files.iter().find(|f| f.relative_path == name) {
            Some(f) if f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Ok(f.sha256.clone())
            }
            None if name == "cockpit-model-catalog.json" => Ok("-".to_string()),
            _ => Err("projected_hash_unavailable"),
        };
        Ok(Self {
            hashes: [
                digest("auth.json")?,
                digest("config.toml")?,
                digest(".cockpit_codex_auth.json")?,
                digest("cockpit-model-catalog.json")?,
            ],
            identity: projected_identity(account, bundle),
            interrupt,
            busy_pid: None,
            previous_receipt,
        })
    }

    async fn check_activity(
        &mut self,
        pid: u32,
        socket: &mut WebSocketStream<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
        id: &mut u64,
    ) -> Result<(), String> {
        // Selection only opts into uploads. Only an explicit restart may interrupt work.
        if self.interrupt {
            return Ok(());
        }
        match rpc::check_threads(socket, id, true).await {
            Some(true) => Ok(()),
            Some(false) => {
                self.busy_pid = Some(pid);
                Err(BUSY.into())
            }
            None => Err("ssh_daemon_idle_unconfirmed".into()),
        }
    }

    async fn needs_reload(
        &mut self,
        pid: u32,
        socket: &mut WebSocketStream<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
        id: &mut u64,
        same_receipt: bool,
    ) -> Result<bool, String> {
        let identity = self.identity.as_ref().map_err(Clone::clone)?;
        // Only a possible no-op needs the old account. Give routing discovery
        // its full timeout, independent of SSH setup and the activity check.
        if same_receipt {
            let before = read_account(socket, id, PRECHECK_ERRORS).await?;
            if identity.verify_daemon(&before).is_ok() {
                return Ok(false);
            }
        }
        timeout(PROBE, self.check_activity(pid, socket, id))
            .await
            .map_err(|_| "ssh_daemon_probe_timeout")??;
        Ok(true)
    }

    /// Only a positive OFF2 means file-only success. An SSH error, unsupported
    /// runtime, malformed reply or unidentified daemon must not be treated as idle.
    pub(super) async fn refresh<F: Future<Output = Result<(), String>>>(
        &mut self,
        server: &SshServer,
        check: impl Fn() -> F,
    ) -> Result<Option<String>, String> {
        check().await?;
        let probe = timeout(PROBE, async {
            let mut channel = Channel::open(server, 0, &self.hashes)?;
            let (tag, pid) = channel.header(UNAVAILABLE).await?;
            if &tag == b"OFF2" && pid == 0 {
                return Ok::<_, String>(None);
            }
            if &tag != b"CTD2" || pid <= 1 {
                return Err(UNAVAILABLE.into());
            }
            if self.busy_pid.is_some_and(|old| old != pid) {
                return Err("ssh_daemon_changed".into());
            }
            let (child, socket, id) = channel.proxy(UNAVAILABLE).await?;
            Ok(Some((pid, child, socket, id)))
        })
        .await
        .map_err(|_| "ssh_daemon_probe_timeout")??;
        let Some((pid, _child, mut socket, mut id)) = probe else {
            return Ok(None);
        };
        let signature = receipt(pid, &self.hashes);
        let same_receipt = self.previous_receipt.as_ref() == Some(&signature);
        if !self
            .needs_reload(pid, &mut socket, &mut id, same_receipt)
            .await?
        {
            return Ok(Some(signature));
        }
        let mut channel = Channel::open(server, pid, &self.hashes)?;
        timeout(PROBE, async {
            if channel.header(UNAVAILABLE).await? != (*b"RDY2", pid) {
                return Err("ssh_daemon_changed".to_string());
            }
            // Recheck after SSH setup because a turn may have started meanwhile.
            self.check_activity(pid, &mut socket, &mut id).await?;
            check().await
        })
        .await
        .map_err(|_| "ssh_daemon_probe_timeout")??;
        drop(socket);
        drop(_child);
        // One restart transaction. Never open a second one on an ambiguous outcome.
        let new_pid = timeout(Duration::from_secs(45), async {
            channel.send_control(b'R').await?;
            let mut result = channel.header(UNCONFIRMED).await?;
            if result == (*b"DRN2", pid) {
                // The same direct listener is draining active turns. Only a
                // still-current explicit restart may interrupt those turns.
                let approval = if self.interrupt {
                    timeout(Duration::from_secs(3), check())
                        .await
                        .map_err(|_| UNCONFIRMED)?
                } else {
                    Ok(())
                };
                let finish = self.interrupt && approval.is_ok();
                channel
                    .send_control(if finish { b'F' } else { b'W' })
                    .await?;
                approval?;
                result = channel.header(UNCONFIRMED).await?;
            }
            let (tag, new_pid) = result;
            if &tag != b"CTD2" || new_pid <= 1 || new_pid == pid {
                return Err(UNCONFIRMED.to_string());
            }
            Ok(new_pid)
        })
        .await
        .map_err(|_| "ssh_daemon_restart_timeout")??;
        let reconnect = "ssh_daemon_reconnect_failed";
        let (_child, mut socket, mut id) = timeout(PROBE, channel.proxy(reconnect))
            .await
            .map_err(|_| reconnect)??;
        let result = read_account(&mut socket, &mut id, POST_RESTART_ERRORS).await?;
        self.identity
            .as_ref()
            .map_err(Clone::clone)?
            .verify_daemon(&result)?;
        Ok(Some(receipt(new_pid, &self.hashes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn account_reply(
        delay: u64,
        mut reply: Value,
    ) -> (
        WebSocketStream<tokio::io::DuplexStream>,
        impl Future<Output = ()>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{protocol::Role, Message};
        let (a, b) = tokio::io::duplex(4096);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let serve = async move {
            let text = server.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(request["method"], "account/read");
            assert_eq!(request["params"]["refreshToken"], false);
            tokio::time::sleep(Duration::from_secs(delay)).await;
            if !reply.is_null() {
                reply["id"] = request["id"].clone();
                server
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        };
        (client, serve)
    }

    #[tokio::test(start_paused = true)]
    async fn account_probe_distinguishes_routing_timeout_without_exposing_remote_errors() {
        for (reply, expected) in [
            (
                json!({"error":{"message":"workspace routing discovery timed out"}}),
                Err("ssh_daemon_account_timeout"),
            ),
            (
                json!({"error":{"message":"private diagnostic"}}),
                Err("ssh_daemon_account_read_failed"),
            ),
            (json!({"result":{}}), Err("ssh_daemon_account_read_failed")),
            (
                json!({"result":{"account":null}}),
                Ok(json!({"account":null})),
            ),
            (Value::Null, Err("ssh_daemon_account_timeout")),
        ] {
            let (mut client, serve) =
                account_reply(if reply.is_null() { 25 } else { 0 }, reply).await;
            let mut id = 1;
            let (result, ()) = tokio::join!(
                read_account(&mut client, &mut id, POST_RESTART_ERRORS),
                serve
            );
            assert_eq!(result, expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repeat_sync_gives_account_verification_its_own_timeout() {
        let mut plan = Plan {
            hashes: Default::default(),
            identity: Ok(ReconnectIdentity::test_workspace()),
            interrupt: false,
            busy_pid: None,
            previous_receipt: None,
        };
        for (delay, reply, expected) in [
            (
                15,
                json!({"result":{"account":{"type":"chatgpt","accountId":"business"}}}),
                Ok(false),
            ),
            (
                0,
                json!({"error":{"message":"workspace routing discovery timed out"}}),
                Err("ssh_daemon_precheck_timeout"),
            ),
            (
                0,
                json!({"error":{"message":"private diagnostic"}}),
                Err("ssh_daemon_precheck_read_failed"),
            ),
            (21, Value::Null, Err("ssh_daemon_precheck_timeout")),
        ] {
            let (mut client, serve) = account_reply(delay, reply).await;
            let mut id = 1;
            let (result, ()) =
                tokio::join!(plan.needs_reload(44, &mut client, &mut id, true), serve);
            assert_eq!(result, expected.map_err(str::to_string));
        }
    }

    #[tokio::test]
    async fn only_explicit_restart_skips_activity_checks() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (client, peer) = tokio::io::duplex(128);
        drop(peer);
        let mut socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut plan = Plan {
            hashes: Default::default(),
            identity: Err("unused".into()),
            interrupt: true,
            busy_pid: None,
            previous_receipt: None,
        };
        let mut id = 7;
        for _ in 0..2 {
            plan.check_activity(44, &mut socket, &mut id).await.unwrap();
        }
        assert_eq!(id, 7);
        assert_eq!(plan.busy_pid, None);
        plan.interrupt = false;
        assert_eq!(
            plan.check_activity(44, &mut socket, &mut id)
                .await
                .unwrap_err(),
            "ssh_daemon_idle_unconfirmed"
        );
    }

    #[test]
    fn skip_requires_same_daemon_and_all_effective_files_but_not_marker_timestamp() {
        let hashes = ["a", "b", "c", "d"].map(str::to_owned);
        let first = receipt(2, &hashes);
        assert_ne!(first, receipt(3, &hashes));
        for i in 0..4 {
            let mut next = hashes.clone();
            next[i].push('x');
            assert_eq!(first == receipt(2, &next), i == 2);
        }
    }
}
