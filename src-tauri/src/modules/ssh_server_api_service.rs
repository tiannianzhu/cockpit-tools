//! Keep one reverse SSH forward per synchronized Codex profile.
use super::*;
use crate::modules::codex_local_access::SshApiService;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use tokio::sync::Notify;

const RETRY_INTERVAL: Duration = Duration::from_secs(20);
pub(super) static SYNC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CHANGED: Notify = Notify::const_new();
static WAIT_FOR_DESKTOP: AtomicBool = AtomicBool::new(false);
static TUNNELS: LazyLock<Mutex<Tunnels>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Tunnels {
    generation: u64,
    by_server: HashMap<String, Tunnel>,
}

struct Tunnel {
    server: SshServer,
    local_port: u16,
    forward: process::ReverseForward,
    applied: Option<SshApiService>,
    automatic: bool,
}

fn tunnels() -> MutexGuard<'static, Tunnels> {
    TUNNELS.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn close_api_service_tunnels() {
    let mut tunnels = tunnels();
    tunnels.generation += 1;
    tunnels.by_server.clear();
}

pub(crate) fn api_service_activated(wait_for_desktop: bool) {
    if wait_for_desktop {
        WAIT_FOR_DESKTOP.store(true, Ordering::Release);
    }
    CHANGED.notify_one();
}

pub(crate) fn default_binding_saved(binding: Option<&str>) {
    if !binding.is_some_and(codex_instance::is_api_service_bind_account_id) {
        close_api_service_tunnels();
    }
    CHANGED.notify_one();
}

pub(super) fn is_bound() -> bool {
    !crate::modules::app_lifecycle::is_shutdown_started()
        && codex_instance::load_default_settings().is_ok_and(|settings| {
            settings
                .bind_account_id
                .as_deref()
                .is_some_and(codex_instance::is_api_service_bind_account_id)
        })
}

fn same_target(saved: &SshServer, current: &SshServer) -> bool {
    saved.id == current.id
        && saved.host == current.host
        && saved.port == current.port
        && saved.username == current.username
        && saved.auth == current.auth
        && saved.codex_home == current.codex_home
        && saved.builtin_openai_relay == current.builtin_openai_relay
}

fn is_selected(server: &SshServer, selected_ids: &[String]) -> bool {
    server.sync_on_codex_switch && selected_ids.contains(&server.id)
}

pub(super) fn server_list_changed(list: &SshServerList) {
    tunnels().by_server.retain(|id, tunnel| {
        list.servers
            .iter()
            .find(|server| &server.id == id)
            .is_some_and(|server| {
                same_target(&tunnel.server, server)
                    && (!tunnel.automatic || is_selected(server, &list.selected_server_ids))
            })
    });
    CHANGED.notify_one();
}

pub(super) struct SyncRoute<'a> {
    service: &'a SshApiService,
    automatic: bool,
    generation: u64,
}

impl SyncRoute<'_> {
    pub(super) async fn verify(&self, server: &SshServer) -> Result<(), String> {
        let store = load_store()?;
        let still_selected = store.servers.iter().any(|candidate| {
            same_target(server, candidate)
                && (!self.automatic || is_selected(candidate, &store.selected_server_ids))
        });
        if still_selected
            && is_bound()
            && codex_local_access::running_api_service_for_ssh()
                .await
                .as_ref()
                == Some(self.service)
            && tunnels().generation == self.generation
        {
            return Ok(());
        }
        Err("ssh_sync_superseded: API Service or SSH target changed".into())
    }

    async fn connect(&self, server: &SshServer) -> Result<u16, String> {
        self.verify(server).await?;
        validate_server(server)?;
        if let Some(port) = live_port(server, self.service.port) {
            return Ok(port);
        }
        let forwarding = format!("127.0.0.1:0:127.0.0.1:{}", self.service.port);
        let mut command = ssh_command(
            server,
            TEST_COMMAND_TIMEOUT_SECS,
            &[
                "-o",
                "IgnoreUnknown=ForkAfterAuthentication,SessionType,StdinNull",
                "-T",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "LogLevel=INFO",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "RemoteCommand=none",
                "-o",
                "SessionType=default",
                "-o",
                "StdinNull=no",
                "-o",
                "ForwardAgent=no",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ClearAllForwardings=no",
                "-R",
                &forwarding,
            ],
        );
        command.args(["exec", "cat", ">/dev/null"]);
        let forward = process::reverse_forward(
            command,
            self.service.port,
            Duration::from_secs(TEST_COMMAND_TIMEOUT_SECS),
        )
        .await
        .map_err(|error| format!("ssh_tunnel_failed: {}", sanitize_error(error)))?;
        self.verify(server).await?;
        let port = forward.remote_port();
        let mut tunnels = tunnels();
        if tunnels.generation != self.generation {
            return Err("ssh_sync_superseded: API Service stopped".into());
        }
        tunnels.by_server.insert(
            server.id.clone(),
            Tunnel {
                server: server.clone(),
                local_port: self.service.port,
                forward,
                applied: None,
                automatic: self.automatic,
            },
        );
        Ok(port)
    }

    pub(super) async fn verify_forward(&self, server: &SshServer) -> Result<(), String> {
        self.verify(server).await?;
        live_port(server, self.service.port)
            .map(|_| ())
            .ok_or_else(|| "ssh_tunnel_failed: reverse forwarding disconnected".into())
    }
}

fn live_port(server: &SshServer, local_port: u16) -> Option<u16> {
    let mut tunnels = tunnels();
    let tunnel = tunnels.by_server.get_mut(&server.id)?;
    (same_target(server, &tunnel.server)
        && tunnel.local_port == local_port
        && tunnel.forward.is_running())
    .then(|| tunnel.forward.remote_port())
}

async fn resolve_projection_home(server: &SshServer) -> Result<String, String> {
    let output = run_ssh_script(server, r#"
if [ -d "$codex_home" ]; then
    CDPATH= cd -P -- "$codex_home"
    pwd -P
else
    case "$codex_home" in
        /*) printf '%s\n' "$codex_home" ;;
        *) printf '%s/%s\n' "$(pwd -P)" "$codex_home" ;;
    esac
fi
"#).await?;
    let home = output.strip_suffix('\n').unwrap_or(&output);
    if !home.starts_with('/') || contains_control_separator(home) {
        return Err("Invalid resolved remote CODEX_HOME".into());
    }
    Ok(home.to_string())
}

async fn project_service(
    server: &SshServer,
    route: &SyncRoute<'_>,
    job: &mut SyncJob,
    wait_for_desktop: bool,
) -> Result<(), String> {
    // Verify the saved target separately from the path used for remote writes.
    route.verify(server).await?;
    validate_server(server)?;
    let home = resolve_projection_home(server).await?;
    if !job.bind_remote_home(home) {
        return Err("ssh_sync_superseded: SSH target changed".into());
    }

    let target = job.target.as_ref().expect("bound remote home").clone();
    let _gate = target.gate.lock().await;
    let mut changed = job.host.latest.subscribe();
    let mut target_changed = target.latest.subscribe();
    if !job.is_current() {
        return Err("ssh_sync_superseded: SSH target changed".into());
    }
    tokio::select! {
        biased;
        _ = changed.changed() => Err("ssh_sync_superseded: SSH target changed".into()),
        _ = target_changed.changed() => Err("ssh_sync_superseded: SSH target changed".into()),
        result = async {
            let port = route.connect(server).await?;
            let account = route.service.remote_account(port);
            let existing_config = read_remote_config_toml(&job.server).await?;
            let catalog = codex_local_access::api_service_model_catalog_for_ssh()?;
            let bundle = codex_account::build_projection_bundle_for_remote(
                &account,
                existing_config.as_deref(),
                catalog.as_deref(),
                job.server.builtin_openai_relay,
            )
            .map_err(|e| format!("codex_bundle_failed: {}", sanitize_error(e)))?;
            route.verify_forward(server).await?;
            job.publish(SshSyncStage::Transferring, None);
            if !job.is_current() {
                return Err("ssh_sync_superseded: SSH target changed".into());
            }
            upload_and_verify_bundle(&job.server, &bundle).await?;
            job.status.account_id.clone_from(&bundle.account_id);
            job.status.account_email.clone_from(&bundle.account_email);
            job.status.token_generation = bundle.token_generation;
            job.status.bundle_hash.clone_from(&bundle.bundle_hash);
            job.publish(SshSyncStage::CredentialsSynced, None);
            route.verify_forward(server).await?;
            job.publish(SshSyncStage::Reloading, None);
            crate::modules::codex_app_injection::refresh_ssh_connection(
                &job.server, &account, Some(&bundle), wait_for_desktop,
            )
            .await
            .map_err(|error| format!("ssh_connection_refresh_failed: {}", sanitize_error(error)))?;
            route.verify_forward(server).await
        } => result,
    }
}

pub(super) async fn sync_server(
    server: SshServer,
    service: &SshApiService,
    automatic: bool,
    wait_for_desktop: bool,
) -> SshCodexSyncResult {
    let generation = tunnels().generation;
    let route = SyncRoute { service, automatic, generation };
    let snapshot = AuthSnapshot::pending(&service.remote_account(0));
    let mut job = SyncJob::reserve(server.clone(), snapshot, true);
    let outcome = project_service(&server, &route, &mut job, wait_for_desktop).await;
    match outcome {
        Ok(()) => job.publish(SshSyncStage::Applied, None),
        Err(error) if !job.is_current() || error.starts_with("ssh_sync_superseded:") => {
            job.publish(SshSyncStage::Superseded, None);
        }
        Err(error) => {
            logger::log_warn(&format!(
                "[Codex SSH] API 服务同步失败: server_id={}, error={}",
                server.id, sanitize_error(&error),
            ));
            job.publish(SshSyncStage::Failed, Some(error));
        }
    }
    let result = result_from_status(&server, job.status);
    let mut tunnels = tunnels();
    if tunnels.generation != generation || result.stage == SshSyncStage::Superseded {
        return result;
    }
    if let Some(tunnel) = tunnels.by_server.get_mut(&server.id) {
        if same_target(&server, &tunnel.server) && result.verified {
            tunnel.applied = result.succeeded().then(|| service.clone());
            tunnel.automatic = automatic;
        } else if same_target(&server, &tunnel.server) && tunnel.applied.is_none() {
            tunnels.by_server.remove(&server.id);
        }
    }
    result
}

async fn reconcile(wait_for_desktop: bool) -> bool {
    if !is_bound() {
        close_api_service_tunnels();
        return false;
    }
    let Some(service) = codex_local_access::running_api_service_for_ssh().await else {
        close_api_service_tunnels();
        return true;
    };
    let Ok(store) = load_store() else { return true };
    let manual_ids: Vec<String> = tunnels()
        .by_server
        .iter()
        .filter(|(_, tunnel)| !tunnel.automatic)
        .map(|(id, _)| id.clone())
        .collect();
    for server in store.servers {
        let automatic = is_selected(&server, &store.selected_server_ids);
        if !automatic && !manual_ids.contains(&server.id) {
            continue;
        }
        let _guard = SYNC_LOCK.lock().await;
        let synced = tunnels()
            .by_server
            .get_mut(&server.id)
            .is_some_and(|tunnel| {
                same_target(&server, &tunnel.server)
                    && tunnel.applied.as_ref() == Some(&service)
                    && tunnel.forward.is_running()
            });
        // Activation may launch Desktop after a background pass already wrote the files.
        if synced && !wait_for_desktop {
            continue;
        }
        sync_server(server, &service, automatic, wait_for_desktop).await;
    }
    true
}

pub(crate) async fn run_api_service_sync() {
    while !crate::modules::app_lifecycle::is_shutdown_started() {
        let wait = WAIT_FOR_DESKTOP.swap(false, Ordering::AcqRel);
        if reconcile(wait).await {
            tokio::select! {
                _ = CHANGED.notified() => {}
                _ = tokio::time::sleep(RETRY_INTERVAL) => {}
            }
        } else {
            CHANGED.notified().await;
        }
    }
}
