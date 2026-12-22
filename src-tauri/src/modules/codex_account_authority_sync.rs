// Codex 账号模块：Official auth-store and runtime authority synchronization。
// 通过 include! 保持原 modules::codex_account 作用域，完整保留私有调用关系。
#[derive(Debug, Clone)]
struct LocalCodexOAuthSnapshot {
    tokens: CodexTokens,
    email: String,
    user_id: Option<String>,
    subscription_active_until: Option<String>,
    account_id: Option<String>,
    organization_id: Option<String>,
    id_workspace: OAuthWorkspace,
    last_refresh_at: Option<i64>,
}

/// 官方 profile 持久化的 OAuth 身份，不包含任何 Token 内容。
///
/// 账号总览、默认实例和多开实例都通过 profile 的 auth.json/Keychain 读取此身份，
/// 用于确认“当前实例实际落盘账号”后再写入 CDP 观测状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodexOfficialOAuthIdentity {
    pub(crate) email: String,
    pub(crate) user_id: Option<String>,
    pub(crate) account_id: Option<String>,
    pub(crate) organization_id: Option<String>,
    /// An ID-token workspace can rule out an ambiguous read-only match.
    pub(crate) id_token_account_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexOfficialOAuthIdentityMatch {
    Matched,
    Mismatched,
    Unknown,
}

fn parse_auth_file_last_refresh(value: Option<&serde_json::Value>) -> Option<i64> {
    let value = value?;
    if let Some(raw) = value.as_i64() {
        return Some(if raw > 1_000_000_000_000 {
            raw / 1000
        } else {
            raw
        });
    }
    if let Some(raw) = value.as_u64() {
        let normalized = if raw > 1_000_000_000_000 {
            raw / 1000
        } else {
            raw
        };
        return i64::try_from(normalized).ok();
    }

    let raw = value.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(parsed.timestamp());
    }
    if let Ok(parsed) = raw.parse::<i64>() {
        return Some(if parsed > 1_000_000_000_000 {
            parsed / 1000
        } else {
            parsed
        });
    }

    None
}

pub(super) const OAUTH_WORKSPACE_MISMATCH: &str =
    "CODEX_OAUTH_WORKSPACE_MISMATCH: OAuth 凭据与目标 Codex 工作区不一致";
const OAUTH_WORKSPACE_UNVERIFIED: &str =
    "CODEX_OAUTH_WORKSPACE_UNVERIFIED: 无法核对目标 Codex 工作区，请重新授权";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OAuthWorkspace {
    account_id: Option<String>,
    organization_id: Option<String>,
}

fn oauth_workspace_conflicts(left: &OAuthWorkspace, right: &OAuthWorkspace) -> bool {
    matches!((&left.account_id, &right.account_id), (Some(a), Some(b)) if a != b)
        || matches!((&left.organization_id, &right.organization_id), (Some(a), Some(b)) if a != b)
}

fn consistent_workspace_id(a: Option<String>, b: Option<String>) -> Result<Option<String>, String> {
    if matches!((&a, &b), (Some(a), Some(b)) if a != b) {
        return Err(OAUTH_WORKSPACE_MISMATCH.into());
    }
    Ok(a.or(b))
}

fn oauth_workspace_claims(token: &str) -> Result<OAuthWorkspace, String> {
    let payload = decode_jwt_payload_value(token);
    let Some(auth) = payload.as_ref().and_then(|p| p.get("https://api.openai.com/auth")) else {
        return Ok(OAuthWorkspace::default());
    };
    Ok(OAuthWorkspace {
        account_id: consistent_workspace_id(
            first_json_string(auth, &[&["chatgpt_account_id"]]),
            first_json_string(auth, &[&["account_id"]]),
        )?,
        organization_id: extract_chatgpt_organization_id_from_auth_claims(auth),
    })
}

fn oauth_token_workspaces(
    access_token: &str,
    id_token: &str,
) -> Result<(OAuthWorkspace, OAuthWorkspace), String> {
    let access = oauth_workspace_claims(access_token)?;
    let id = oauth_workspace_claims(id_token)?;
    if oauth_workspace_conflicts(&access, &id) {
        return Err(OAUTH_WORKSPACE_MISMATCH.into());
    }
    // Only the bearer can provide the workspace proof used to write credentials.
    Ok((access, id))
}

fn oauth_target_workspace(account: &CodexAccount) -> Result<OAuthWorkspace, String> {
    let mut target = OAuthWorkspace {
        account_id: normalize_optional_ref(account.account_id.as_deref()),
        organization_id: normalize_optional_ref(account.organization_id.as_deref()),
    };
    if target.account_id.is_none() {
        let (previous, _) =
            oauth_token_workspaces(&account.tokens.access_token, &account.tokens.id_token)?;
        if oauth_workspace_conflicts(&target, &previous) {
            return Err(OAUTH_WORKSPACE_MISMATCH.into());
        }
        target.account_id = previous.account_id;
        target.organization_id = target.organization_id.or(previous.organization_id);
    }
    Ok(target)
}

fn verify_oauth_workspace(
    target: &OAuthWorkspace,
    observed: &OAuthWorkspace,
    id: &OAuthWorkspace,
) -> Result<(), String> {
    if oauth_workspace_conflicts(target, observed) || oauth_workspace_conflicts(target, id) {
        return Err(OAUTH_WORKSPACE_MISMATCH.into());
    }
    let verified = if target.account_id.is_some() {
        observed.account_id.is_some()
    } else {
        target.organization_id.is_some()
            && observed.organization_id.is_some()
            && observed.account_id.is_none()
    };
    if !verified {
        return Err(OAUTH_WORKSPACE_UNVERIFIED.into());
    }
    Ok(())
}

fn is_opaque_codex_personal_access_token(tokens: &CodexTokens) -> bool {
    let token = tokens.access_token.trim();
    token.starts_with("at-")
        && !token.contains('.')
        && tokens.id_token.trim().is_empty()
        && normalize_optional_ref(tokens.refresh_token.as_deref()).is_none()
}

pub(super) fn validate_account_oauth_workspace(account: &CodexAccount) -> Result<(), String> {
    if account.is_api_key_auth() || account.is_agent_identity_auth() {
        return Ok(());
    }
    validate_oauth_tokens_for_account(account, &account.tokens).map(|_| ())
}

fn validate_oauth_tokens_for_account(
    account: &CodexAccount,
    tokens: &CodexTokens,
) -> Result<(OAuthWorkspace, OAuthWorkspace), String> {
    // A saved standalone PAT may carry a routing hint in the account store.
    // It can be reused byte-for-byte in its own auth mode only.
    if is_opaque_codex_personal_access_token(&account.tokens)
        && is_opaque_codex_personal_access_token(tokens)
        && account.tokens.access_token == tokens.access_token
    {
        return Ok(Default::default());
    }
    let target = oauth_target_workspace(account)?;
    let (bearer, id) = oauth_token_workspaces(&tokens.access_token, &tokens.id_token)?;
    verify_oauth_workspace(&target, &bearer, &id)?;
    Ok((bearer, id))
}

// A missing bearer claim cannot confirm a declared ID. A conflicting ID
// must also block restoring the original backup, even if it is incomplete.
fn declared_workspace_matches(
    workspace: &OAuthWorkspace,
    outer: Option<&str>,
    nested: Option<&str>,
) -> Result<bool, String> {
    let declared = consistent_workspace_id(normalize_optional_ref(outer), normalize_optional_ref(nested))?;
    if let Some(declared) = declared {
        let Some(actual) = &workspace.account_id else { return Ok(false) };
        if actual != &declared {
            return Err(OAUTH_WORKSPACE_MISMATCH.into());
        }
    }
    Ok(true)
}

fn load_local_oauth_snapshot_from_auth_file(
    auth_file: CodexAuthFile,
) -> Option<LocalCodexOAuthSnapshot> {
    let tokens = auth_file.tokens.as_ref()?;
    let (bearer, id) = oauth_token_workspaces(&tokens.access_token, &tokens.id_token).ok()?;
    if !declared_workspace_matches(
        &bearer,
        auth_file.declared_account_id.as_deref(),
        tokens.account_id.as_deref(),
    )
    .ok()?
    {
        return None;
    }
    build_local_oauth_snapshot(auth_file, bearer, id)
}

fn build_local_oauth_snapshot(
    auth_file: CodexAuthFile,
    workspace: OAuthWorkspace,
    id_workspace: OAuthWorkspace,
) -> Option<LocalCodexOAuthSnapshot> {
    if is_auth_mode_apikey(auth_file.auth_mode.as_deref())
        || auth_file.agent_identity.is_some()
        || auth_file
            .openai_api_key
            .as_ref()
            .and_then(|key| key.as_str())
            .is_some_and(|key| !key.trim().is_empty())
        || auth_file.personal_access_token.is_some()
    {
        return None;
    }
    let last_refresh_at = parse_auth_file_last_refresh(auth_file.last_refresh.as_ref());
    let tokens = auth_file.tokens?;
    let tokens = CodexTokens {
        id_token: tokens.id_token,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
    };
    let id_token_info = extract_user_info(&tokens.id_token).ok();
    let (access_email, access_user_id, _, access_subscription_active_until, _, _) =
        extract_access_token_identity(&tokens.access_token);
    let email = id_token_info
        .as_ref()
        .map(|info| info.0.clone())
        .or(access_email)?;
    let user_id = id_token_info
        .as_ref()
        .and_then(|info| info.1.clone())
        .or(access_user_id);
    let subscription_active_until = id_token_info
        .as_ref()
        .and_then(|info| info.3.clone())
        .or(access_subscription_active_until);
    Some(LocalCodexOAuthSnapshot {
        tokens,
        email,
        user_id,
        subscription_active_until,
        account_id: workspace.account_id,
        organization_id: workspace.organization_id,
        id_workspace,
        last_refresh_at,
    })
}

/// 从官方认证存储读取当前 profile 的身份摘要。
///
/// 认证存储可能是 auth.json，也可能是配置指定的 macOS Keychain；两者均属于
/// 官方持久化数据。读取失败返回 None，由调用方按 Unknown 处理，不能据此判定账号失效。
pub(crate) fn read_official_oauth_identity(base_dir: &Path) -> Option<CodexOfficialOAuthIdentity> {
    load_local_oauth_snapshot_from_official_store(base_dir).map(local_oauth_identity)
}

pub(super) fn codex_auth_file_oauth_identity(
    auth_file: CodexAuthFile,
) -> Option<CodexOfficialOAuthIdentity> {
    load_local_oauth_snapshot_from_auth_file(auth_file).map(local_oauth_identity)
}

fn local_oauth_identity(snapshot: LocalCodexOAuthSnapshot) -> CodexOfficialOAuthIdentity {
    CodexOfficialOAuthIdentity {
        email: snapshot.email,
        user_id: snapshot.user_id,
        account_id: snapshot.account_id,
        organization_id: snapshot.organization_id,
        id_token_account_id: snapshot.id_workspace.account_id,
    }
}

/// 将官方 profile 身份与本地账号身份进行强字段优先匹配。
///
/// account ID、组织 ID 和 user ID 只要双方都有就必须一致；如果没有任何强字段，
/// 才回退到不区分大小写的 email，避免 profile 串号时把错误状态写入绑定账号。
pub(crate) fn compare_official_oauth_identity(
    identity: &CodexOfficialOAuthIdentity,
    account: &CodexAccount,
) -> CodexOfficialOAuthIdentityMatch {
    let account_id_pair = (
        account.account_id.as_deref(),
        identity.account_id.as_deref(),
    );
    let user_id_pair = (account.user_id.as_deref(), identity.user_id.as_deref());
    let mut primary_identity_matched = false;

    for (expected, observed) in [account_id_pair, user_id_pair] {
        if let (Some(expected), Some(observed)) = (expected, observed) {
            if !expected.trim().eq_ignore_ascii_case(observed.trim()) {
                return CodexOfficialOAuthIdentityMatch::Mismatched;
            }
            primary_identity_matched = true;
        }
    }

    if let (Some(expected), Some(observed)) = (
        account.organization_id.as_deref(),
        identity.organization_id.as_deref(),
    ) {
        if !expected.trim().eq_ignore_ascii_case(observed.trim()) {
            return CodexOfficialOAuthIdentityMatch::Mismatched;
        }
    }

    if primary_identity_matched {
        return CodexOfficialOAuthIdentityMatch::Matched;
    }

    let has_one_sided_primary_identity =
        matches!(account_id_pair, (Some(_), None) | (None, Some(_)))
            || matches!(user_id_pair, (Some(_), None) | (None, Some(_)));
    if has_one_sided_primary_identity {
        return CodexOfficialOAuthIdentityMatch::Unknown;
    }

    if account.email.eq_ignore_ascii_case(&identity.email) {
        CodexOfficialOAuthIdentityMatch::Matched
    } else {
        CodexOfficialOAuthIdentityMatch::Mismatched
    }
}

fn read_codex_auth_file_from_dir(base_dir: &Path) -> Option<CodexAuthFile> {
    let auth_path = base_dir.join("auth.json");
    if !auth_path.exists() {
        return None;
    }

    let content = fs::read_to_string(&auth_path).ok()?;
    serde_json::from_str(&content).ok()
}

#[cfg(target_os = "macos")]
fn is_codex_keychain_item_not_found(status: std::process::ExitStatus, stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    status.code() == Some(44)
        || lower.contains("could not be found")
        || lower.contains("errsecitemnotfound")
        || lower.contains("specified item could not be found")
}

#[cfg(target_os = "macos")]
fn read_codex_keychain_auth_file_from_dir(
    base_dir: &Path,
) -> Result<Option<CodexAuthFile>, String> {
    let keychain_account = build_codex_keychain_account(base_dir);
    let output = std::process::Command::new("security")
        .arg("find-generic-password")
        .arg("-s")
        .arg(CODEX_KEYCHAIN_SERVICE)
        .arg("-a")
        .arg(&keychain_account)
        .arg("-w")
        .output()
        .map_err(|e| format!("执行 security 命令失败: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_codex_keychain_item_not_found(output.status, &stderr) {
            return Ok(None);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "读取 Codex keychain 失败: status={}, stderr={}, stdout={}",
            output.status,
            if stderr.trim().is_empty() {
                "<empty>"
            } else {
                stderr.trim()
            },
            if stdout.trim().is_empty() {
                "<empty>"
            } else {
                stdout.trim()
            }
        ));
    }

    let secret = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if secret.is_empty() {
        return Ok(None);
    }

    let auth_file: CodexAuthFile = serde_json::from_str(&secret)
        .map_err(|e| format!("解析 Codex keychain JSON 失败: {}", e))?;
    Ok(Some(auth_file))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn read_codex_keychain_auth_file_from_dir(
    _base_dir: &Path,
) -> Result<Option<CodexAuthFile>, String> {
    Ok(None)
}

#[cfg(target_os = "windows")]
fn read_codex_keychain_auth_file_from_dir(
    base_dir: &Path,
) -> Result<Option<CodexAuthFile>, String> {
    windows_auth_store::read(base_dir)?
        .map(|value| serde_json::from_value(value).map_err(|e| e.to_string()))
        .transpose()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexAuthCredentialsStoreMode {
    File,
    Keyring,
    Auto,
    Ephemeral,
}

fn codex_auth_credentials_store_mode(base_dir: &Path) -> CodexAuthCredentialsStoreMode {
    let config_path = get_config_toml_path(base_dir);
    let Ok(content) = fs::read_to_string(config_path) else {
        return CodexAuthCredentialsStoreMode::File;
    };
    let Ok(doc) = crate::modules::codex_config_format::read_codex_config_doc_from_str(&content)
    else {
        return CodexAuthCredentialsStoreMode::File;
    };

    match doc
        .get(CODEX_CONFIG_CLI_AUTH_CREDENTIALS_STORE_KEY)
        .and_then(|item| item.as_str())
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("keyring") => CodexAuthCredentialsStoreMode::Keyring,
        Some("auto") => CodexAuthCredentialsStoreMode::Auto,
        Some("ephemeral") => CodexAuthCredentialsStoreMode::Ephemeral,
        _ => CodexAuthCredentialsStoreMode::File,
    }
}

fn load_local_oauth_snapshot_from_official_store_with_keychain_reader<F>(
    base_dir: &Path,
    read_keychain: F,
) -> Option<LocalCodexOAuthSnapshot>
where
    F: FnOnce(&Path) -> Result<Option<CodexAuthFile>, String>,
{
    match codex_auth_credentials_store_mode(base_dir) {
        CodexAuthCredentialsStoreMode::File => read_codex_auth_file_from_dir(base_dir)
            .and_then(load_local_oauth_snapshot_from_auth_file),
        CodexAuthCredentialsStoreMode::Ephemeral => None,
        CodexAuthCredentialsStoreMode::Keyring => read_keychain(base_dir)
            .ok()
            .flatten()
            .and_then(load_local_oauth_snapshot_from_auth_file),
        CodexAuthCredentialsStoreMode::Auto => match read_keychain(base_dir) {
            Ok(Some(auth)) => load_local_oauth_snapshot_from_auth_file(auth),
            Ok(None) | Err(_) => read_codex_auth_file_from_dir(base_dir)
                .and_then(load_local_oauth_snapshot_from_auth_file),
        },
    }
}

/// One authoritative raw-store selection for OAuth, API keys and identity logins.
pub(crate) fn read_configured_codex_auth_value(base_dir: &Path) -> Result<Option<serde_json::Value>, String> {
    let read_file = || -> Result<Option<serde_json::Value>, String> {
        match fs::read(base_dir.join("auth.json")) {
            Ok(raw) => serde_json::from_slice(&raw)
                .map(Some)
                .map_err(|e| e.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    };
    let read_keyring = || {
        read_codex_keychain_auth_file_from_dir(base_dir).and_then(|auth| {
            auth.map(|auth| serde_json::to_value(auth).map_err(|e| e.to_string()))
                .transpose()
        })
    };
    match codex_auth_credentials_store_mode(base_dir) {
        CodexAuthCredentialsStoreMode::File => read_file(),
        CodexAuthCredentialsStoreMode::Keyring => read_keyring(),
        CodexAuthCredentialsStoreMode::Auto => match read_keyring() {
            Ok(Some(auth)) => Ok(Some(auth)),
            Ok(None) | Err(_) => read_file(),
        },
        CodexAuthCredentialsStoreMode::Ephemeral => Ok(None),
    }
}

fn load_local_oauth_snapshot_from_official_store(
    base_dir: &Path,
) -> Option<LocalCodexOAuthSnapshot> {
    load_local_oauth_snapshot_from_official_store_with_keychain_reader(
        base_dir,
        read_codex_keychain_auth_file_from_dir,
    )
}

/// 读取官方 app-server 登录完成后写入的 OAuth 凭据。
/// 官方存储（auth.json 或 Keychain）是认证权威源，账号库只保存管理索引。
pub(crate) fn read_official_oauth_tokens(base_dir: &Path) -> Option<CodexTokens> {
    load_local_oauth_snapshot_from_official_store(base_dir).map(|snapshot| snapshot.tokens)
}

fn local_oauth_snapshot_matches_account(
    snapshot: &LocalCodexOAuthSnapshot,
    account: &CodexAccount,
) -> bool {
    account.email.eq_ignore_ascii_case(&snapshot.email)
        && oauth_target_workspace(account).is_ok_and(|target| snapshot.matches_workspace(&target))
}

impl LocalCodexOAuthSnapshot {
    fn matches_workspace(&self, target: &OAuthWorkspace) -> bool {
        let bearer = OAuthWorkspace {
            account_id: self.account_id.clone(),
            organization_id: self.organization_id.clone(),
        };
        verify_oauth_workspace(target, &bearer, &self.id_workspace).is_ok()
    }
}

fn apply_local_oauth_snapshot(
    account: &mut CodexAccount,
    snapshot: &LocalCodexOAuthSnapshot,
) -> bool {
    let mut changed = false;
    let mut token_changed = false;

    if account.tokens.id_token != snapshot.tokens.id_token {
        account.tokens.id_token = snapshot.tokens.id_token.clone();
        changed = true;
        token_changed = true;
    }

    if account.tokens.access_token != snapshot.tokens.access_token {
        account.tokens.access_token = snapshot.tokens.access_token.clone();
        changed = true;
        token_changed = true;
    }

    if let Some(refresh_token) = normalize_optional_ref(snapshot.tokens.refresh_token.as_deref()) {
        if account.tokens.refresh_token.as_deref() != Some(refresh_token.as_str()) {
            account.tokens.refresh_token = Some(refresh_token);
            changed = true;
            token_changed = true;
        }
    }

    if let Some(account_id) = &snapshot.account_id {
        if normalize_optional_ref(account.account_id.as_deref()).as_ref() != Some(account_id) {
            account.account_id = Some(account_id.clone());
            changed = true;
        }
    }

    if let Some(organization_id) = &snapshot.organization_id {
        if normalize_optional_ref(account.organization_id.as_deref()).as_ref() != Some(organization_id) {
            account.organization_id = Some(organization_id.clone());
            changed = true;
        }
    }

    if normalize_optional_ref(account.subscription_active_until.as_deref())
        != snapshot.subscription_active_until
    {
        account.subscription_active_until = snapshot.subscription_active_until.clone();
        changed = true;
    }

    if token_changed {
        mark_token_chain_updated(account);
    }

    changed
}

fn local_oauth_snapshot_has_token_delta(
    account: &CodexAccount,
    snapshot: &LocalCodexOAuthSnapshot,
) -> bool {
    account.tokens.id_token != snapshot.tokens.id_token
        || account.tokens.access_token != snapshot.tokens.access_token
        || normalize_optional_ref(account.tokens.refresh_token.as_deref())
            != normalize_optional_ref(snapshot.tokens.refresh_token.as_deref())
}

fn authority_snapshot_has_older_access_token(
    account: &CodexAccount,
    snapshot: &LocalCodexOAuthSnapshot,
) -> bool {
    let Some(account_exp) =
        codex_oauth::jwt_token_expiration_timestamp(&account.tokens.access_token)
    else {
        return false;
    };
    let Some(snapshot_exp) =
        codex_oauth::jwt_token_expiration_timestamp(&snapshot.tokens.access_token)
    else {
        return false;
    };
    snapshot_exp < account_exp
}

fn should_accept_authority_snapshot(
    account: &CodexAccount,
    snapshot: &LocalCodexOAuthSnapshot,
) -> bool {
    if !local_oauth_snapshot_has_token_delta(account, snapshot) {
        return false;
    }

    // `last_refresh` 由官方 auth.json 提供，不能单独证明 Token 链更新了。
    // 某些旧文件会在凭据未轮换时刷新这个时间戳；如果 snapshot 的 JWT
    // access_token 明确比账号库里的 Token 更早过期，禁止回写覆盖新凭据。
    if authority_snapshot_has_older_access_token(account, snapshot) {
        return false;
    }

    let account_updated_at = account.token_updated_at.unwrap_or(0);
    if snapshot
        .last_refresh_at
        .map(|value| value >= account_updated_at)
        .unwrap_or(false)
    {
        return true;
    }

    managed_account_tokens_need_refresh(account)
        && !codex_oauth::is_token_expired(&snapshot.tokens.access_token)
}

fn should_accept_managed_authority_snapshot(
    account: &CodexAccount,
    snapshot: &LocalCodexOAuthSnapshot,
    base_dir: &Path,
) -> bool {
    if authority_snapshot_has_older_access_token(account, snapshot) {
        return false;
    }
    if should_accept_authority_snapshot(account, snapshot) {
        return true;
    }
    if !local_oauth_snapshot_has_token_delta(account, snapshot) {
        return false;
    }

    let Some(projection) = read_managed_projection_from_dir(base_dir) else {
        return false;
    };
    let projection_is_not_older = projection.written_at >= account.token_updated_at.unwrap_or(0);
    if let Some(credential_account_id) = projection.credential_account_id.as_deref() {
        return credential_account_id == account.id
            && (projection.credential_token_generation == Some(account.token_generation)
                || projection_is_not_older);
    }
    if projection.account_id == account.id {
        return projection.token_generation == account.token_generation || projection_is_not_older;
    }

    // v1 的 API Key + OAuth 组合投影只记录 API Key 账号。只有确认它确实是
    // API Key 配置，且该目录的写入时间不早于账号库 Token 时，才把身份匹配的
    // auth.json/keychain 视为同一轮 RT 链产生的新凭据。
    load_account(&projection.account_id)
        .is_some_and(|runtime_account| runtime_account.is_api_key_auth())
        && projection_is_not_older
}

fn sync_account_from_authority_dir_if_current(
    account: &mut CodexAccount,
    base_dir: &Path,
) -> Result<bool, String> {
    let Some(snapshot) = load_local_oauth_snapshot_from_official_store(base_dir) else {
        crate::modules::codex_auth_diagnostic::log_event(
            "authority_snapshot_missing",
            serde_json::json!({
                "account_id": account.id,
                "source_dir": base_dir.display().to_string(),
            }),
        );
        return Ok(false);
    };

    if !local_oauth_snapshot_matches_account(&snapshot, account) {
        crate::modules::codex_auth_diagnostic::log_event(
            "authority_snapshot_account_mismatch",
            serde_json::json!({
                "account_id": account.id,
                "source_dir": base_dir.display().to_string(),
                "snapshot_account_id": snapshot.account_id,
                "snapshot_email": snapshot.email,
                "snapshot_last_refresh_at": snapshot.last_refresh_at,
                "tokens": crate::modules::codex_auth_diagnostic::tokens_summary(&snapshot.tokens),
            }),
        );
        return Ok(false);
    }

    if !should_accept_managed_authority_snapshot(account, &snapshot, base_dir) {
        crate::modules::codex_auth_diagnostic::log_event(
            "authority_snapshot_rejected_as_older",
            serde_json::json!({
                "account_id": account.id,
                "source_dir": base_dir.display().to_string(),
                "account_token_generation": account.token_generation,
                "account_token_updated_at": account.token_updated_at,
                "snapshot_last_refresh_at": snapshot.last_refresh_at,
                "tokens": crate::modules::codex_auth_diagnostic::tokens_summary(&snapshot.tokens),
            }),
        );
        // A newer generation or written_at can make the next read accept this
        // same snapshot. Only repair ownership for already-current credentials.
        if !local_oauth_snapshot_has_token_delta(account, &snapshot) {
            persist_managed_projection_credential_owner_best_effort(
                base_dir,
                account,
                "authority-snapshot-current",
            );
        }
        return Ok(false);
    }

    if apply_local_oauth_snapshot(account, &snapshot) {
        *account = save_account_preserving_egress_proxy(account)?;
        persist_managed_projection_credential_owner_best_effort(
            base_dir,
            account,
            "authority-snapshot-updated",
        );
        logger::log_info(&format!(
            "Codex 账号刷新前已采用更近的官方凭证: account_id={}, source_dir={}, last_refresh_at={}",
            account.id,
            base_dir.display(),
            snapshot
                .last_refresh_at
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));
        crate::modules::codex_auth_diagnostic::log_event(
            "authority_snapshot_applied",
            serde_json::json!({
                "account_id": account.id,
                "source_dir": base_dir.display().to_string(),
                "token_generation": account.token_generation,
                "last_refresh_at": snapshot.last_refresh_at,
                "tokens": crate::modules::codex_auth_diagnostic::tokens_summary(&account.tokens),
            }),
        );
        return Ok(true);
    }

    Ok(false)
}

fn local_oauth_snapshot_freshness_key(snapshot: &LocalCodexOAuthSnapshot) -> (i64, i64, i64) {
    (
        codex_oauth::jwt_token_expiration_timestamp(&snapshot.tokens.access_token).unwrap_or(0),
        snapshot.last_refresh_at.unwrap_or(0),
        codex_oauth::jwt_token_expiration_timestamp(&snapshot.tokens.id_token).unwrap_or(0),
    )
}

pub(crate) fn sync_account_from_runtime_authority_dirs(
    account_id: &str,
    runtime_dirs: &[PathBuf],
) -> Result<bool, String> {
    let mut account =
        load_account(account_id).ok_or_else(|| format!("账号不存在: {}", account_id))?;
    let mut candidates = runtime_dirs
        .iter()
        .filter_map(|dir| {
            let snapshot = load_local_oauth_snapshot_from_official_store(dir)?;
            local_oauth_snapshot_matches_account(&snapshot, &account).then_some((dir, snapshot))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(_, snapshot)| local_oauth_snapshot_freshness_key(snapshot));
    let Some((source_dir, snapshot)) = candidates.pop() else {
        return Ok(false);
    };

    let stored_access_exp =
        codex_oauth::jwt_token_expiration_timestamp(&account.tokens.access_token).unwrap_or(0);
    let snapshot_access_exp =
        codex_oauth::jwt_token_expiration_timestamp(&snapshot.tokens.access_token).unwrap_or(0);
    if !should_accept_managed_authority_snapshot(&account, &snapshot, source_dir)
        && snapshot_access_exp <= stored_access_exp
    {
        return Ok(false);
    }

    if !apply_local_oauth_snapshot(&mut account, &snapshot) {
        persist_managed_projection_credential_owner_best_effort(
            source_dir,
            &account,
            "runtime-transfer-current",
        );
        return Ok(false);
    }
    account = save_account_preserving_egress_proxy(&account)?;
    persist_managed_projection_credential_owner_best_effort(
        source_dir,
        &account,
        "runtime-transfer-updated",
    );
    // The rotated credential is durable. A separate API service projection
    // must not cancel the switch after the previous client has stopped.
    sync_managed_account_sidecar(&account);
    logger::log_info(&format!(
        "Codex 已从多个运行态 profile 中采用最新凭证并写回账号库: account_id={}, source_dir={}",
        account.id,
        source_dir.display()
    ));
    Ok(true)
}

#[cfg(test)]
pub(super) fn isolated_account_store() -> Option<PathBuf> {
    // Isolate the account store and sidecar config from the other test threads.
    const CHILD: &str = "COCKPIT_TEST_OAUTH_WORKSPACE_DIR";
    let Some(root) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            child.creation_flags(0x08000000);
        }
        let output = child
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .env("HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env_remove("CODEX_ELECTRON_USER_DATA_PATH")
            .env(CHILD, dir.path())
            .env("COCKPIT_TOOLS_TEST_DATA_DIR", dir.path())
            .env("COCKPIT_TOOLS_DATA_DIR", dir.path())
            .env("CODEX_HOME", dir.path().join("profile"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}", String::from_utf8_lossy(&output.stderr)
        );
        return None;
    };
    let root = PathBuf::from(root);
    assert_eq!(account::get_data_dir().unwrap(), root);
    assert_eq!(get_codex_home(), root.join("profile"));
    Some(root)
}

#[cfg(test)]
#[test]
fn rotated_credentials_survive_sidecar_read_failure() {
    let Some(root) = isolated_account_store() else { return };
    let profile = root.join("profile");
    fs::create_dir_all(&profile).unwrap();
    let mut old = CodexAccount::new("rotated".into(), "rotation@example.test".into(), CodexTokens {
        id_token: String::new(),
        access_token: "previous".into(),
        refresh_token: Some("previous".into()),
    });
    old.account_id = Some("workspace".into());
    save_account(&old).unwrap();
    fs::write(root.join("codex_local_access.json"), [0xff]).unwrap();
    assert!(sync_managed_account_sidecar_checked(&old).is_err());

    let payload = URL_SAFE_NO_PAD.encode(br#"{
        "email":"rotation@example.test","exp":4102444800,
        "https://api.openai.com/auth":{"chatgpt_account_id":"workspace"}
    }"#);
    let access = format!("header.{payload}.signature");
    for (workspace, accepted) in [("other", false), ("workspace", true)] {
        let auth = serde_json::json!({ "tokens": {
            "account_id": workspace, "id_token": "", "access_token": access, "refresh_token": "rotated"
        }});
        fs::write(profile.join("auth.json"), auth.to_string()).unwrap();
        assert_eq!(sync_account_from_runtime_authority_dirs(&old.id, std::slice::from_ref(&profile)).unwrap(), accepted);
    }
    let stored = load_account(&old.id).unwrap();
    assert_eq!(stored.tokens.access_token, access);
    assert_eq!(stored.tokens.refresh_token.as_deref(), Some("rotated"));
    assert!(stored.token_generation > old.token_generation);
}

#[cfg(test)]
#[test]
fn rejected_snapshot_does_not_advance_projection_on_reread() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let payload = URL_SAFE_NO_PAD.encode(br#"{
        "email":"projection@example.test","exp":4102444800,
        "https://api.openai.com/auth":{"chatgpt_account_id":"workspace"}
    }"#);
    let mut account = CodexAccount::new(
        "projection".into(),
        "projection@example.test".into(),
        CodexTokens {
            id_token: String::new(),
            access_token: format!("header.{payload}.signature"),
            refresh_token: Some("current".into()),
        },
    );
    account.account_id = Some("workspace".into());
    account.token_generation = 2;
    account.token_updated_at = Some(200);
    let mut projection = build_managed_projection(&account);
    projection.credential_token_generation = Some(1);
    projection.token_generation = 1;
    projection.written_at = 100;
    write_managed_projection_value_to_dir(profile, &projection).unwrap();

    let write_snapshot = |refresh: &str| {
        let auth = serde_json::json!({
            "last_refresh": 100,
            "tokens": {
                "id_token": "", "access_token": format!("header.{payload}.signature"),
                "refresh_token": refresh, "account_id": "workspace"
            }
        });
        fs::write(profile.join("auth.json"), auth.to_string()).unwrap();
    };
    write_snapshot("previous");
    let snapshot = load_local_oauth_snapshot_from_official_store(profile).unwrap();
    let before = fs::read(projection_path_for_dir(profile)).unwrap();
    for _ in 0..2 {
        assert!(!should_accept_managed_authority_snapshot(
            &account, &snapshot, profile
        ));
        assert!(!sync_account_from_authority_dir_if_current(&mut account, profile).unwrap());
        assert_eq!(fs::read(projection_path_for_dir(profile)).unwrap(), before);
    }

    // The original repair for a matching snapshot must keep working.
    write_snapshot("current");
    assert!(!sync_account_from_authority_dir_if_current(&mut account, profile).unwrap());
    let repaired = read_managed_projection_from_dir(profile).unwrap();
    assert_eq!(repaired.credential_token_generation, Some(2));
    assert_eq!(account.tokens.refresh_token.as_deref(), Some("current"));
}

fn sync_account_from_authority_sources(account: &mut CodexAccount) -> Result<bool, String> {
    let process_entries = crate::modules::process::collect_codex_process_entries();
    sync_account_from_authority_sources_with_entries(account, &process_entries)
}

/// Retain a selected profile's OAuth rotation before rewriting its credentials.
pub(crate) async fn preserve_profile_oauth_before_replacement(
    profile: &Path,
    previous_binding: Option<&str>,
) -> Result<(), String> {
    // Switch-and-launch can persist the new binding before writing the profile.
    // Prefer the credential owner of the profile actually on disk.
    let account_id = read_managed_projection_from_dir(profile)
        .and_then(|projection| {
            projection.credential_account_id.or_else(|| {
                oauth_account_id_for_runtime_binding(Some(&projection.account_id))
            })
        })
        .or_else(|| oauth_account_id_for_runtime_binding(previous_binding));
    let Some(account_id) = account_id else {
        return Ok(());
    };
    if !load_account(&account_id).is_some_and(|account| {
        !account.is_api_key_auth() && !account.is_agent_identity_auth() && !account.is_web_session_auth()
    }) {
        return Ok(());
    }
    let lock = codex_token_lock_for(&account_id);
    let _guard = lock.lock().await;
    let Some(_file_guard) =
        try_acquire_codex_token_refresh_file_lock(&account_id, "profile-replace").await?
    else {
        return Ok(());
    };
    sync_account_from_runtime_authority_dirs(&account_id, &[profile.to_path_buf()])?;
    Ok(())
}

fn sync_account_from_authority_sources_with_entries(
    account: &mut CodexAccount,
    process_entries: &[(u32, Option<String>)],
) -> Result<bool, String> {
    let mut dirs = vec![get_codex_home()];
    dirs.extend(authority_projection_dirs_for_account_with_entries(
        account,
        process_entries,
    ));

    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.to_string_lossy().to_string()));

    let mut changed = false;
    for dir in dirs {
        if sync_account_from_authority_dir_if_current(account, &dir)? {
            changed = true;
        }
    }
    Ok(changed)
}

fn sync_account_from_live_authority_sources(account: &mut CodexAccount) -> Result<bool, String> {
    let process_entries = crate::modules::process::collect_codex_process_entries();
    sync_account_from_live_authority_sources_with_entries(account, &process_entries)
}

fn sync_account_from_live_authority_sources_with_entries(
    account: &mut CodexAccount,
    process_entries: &[(u32, Option<String>)],
) -> Result<bool, String> {
    if process_entries.is_empty() {
        return Ok(false);
    }
    let default_home = get_codex_home();
    // An Electron --user-data-dir in the process list does not identify the
    // official auth store. Include the default home alongside explicit profiles.
    let mut dirs = vec![default_home];
    dirs.extend(
        process_entries
            .iter()
            .filter_map(|(_, runtime_home)| runtime_home.as_deref().map(PathBuf::from)),
    );
    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.to_string_lossy().to_string()));
    let changed = sync_account_from_runtime_authority_dirs(&account.id, &dirs)?;
    if changed {
        let account_id = account.id.clone();
        *account = load_account(&account_id)
            .ok_or_else(|| format!("同步运行态凭据后账号不存在: {}", account_id))?;
        logger::log_info(&format!(
            "Codex 已采用全部官方运行态中的最新 bearer token: account_id={}",
            account.id
        ));
    }
    Ok(changed)
}

async fn sync_active_official_account_before_switch() -> Result<bool, String> {
    let Some(current_account_id) = load_account_index().current_account_id else {
        return Ok(false);
    };
    let Some(current_account) = load_account(&current_account_id) else {
        return Ok(false);
    };

    let oauth_account_id = if current_account.is_api_key_auth() {
        let Some(bound_oauth_account_id) =
            normalize_optional_ref(current_account.bound_oauth_account_id.as_deref())
        else {
            return Ok(false);
        };
        bound_oauth_account_id
    } else {
        current_account_id
    };
    let Some(oauth_account) = load_account(&oauth_account_id) else {
        return Ok(false);
    };
    if oauth_account.is_api_key_auth()
        || oauth_account.is_agent_identity_auth()
        || oauth_account.is_web_session_auth()
    {
        return Ok(false);
    }
    let lock = codex_token_lock_for(&oauth_account_id);
    let _guard = lock.lock().await;
    let Some(_file_guard) =
        try_acquire_codex_token_refresh_file_lock(&oauth_account_id, "switch-current").await?
    else {
        return Ok(false);
    };
    // The default profile is about to be overwritten even if its client has
    // stopped or the previous access token is still usable after a rotation.
    let Some(mut oauth_account) = load_account(&oauth_account_id) else {
        return Ok(false);
    };
    let process_entries = if managed_account_tokens_need_refresh(&oauth_account)
        || oauth_account.requires_reauth
    {
        crate::modules::process::collect_codex_process_entries()
    } else {
        Vec::new()
    };
    let changed = if process_entries.is_empty() {
        sync_account_from_runtime_authority_dirs(&oauth_account_id, &[get_codex_home()])?
    } else {
        sync_account_from_live_authority_sources_with_entries(&mut oauth_account, &process_entries)?
    };
    if changed {
        logger::log_info(&format!(
            "[Codex切号] 覆盖前已保存最新官方凭证: account_id={}",
            oauth_account.id
        ));
    }
    Ok(changed)
}

fn sync_account_from_auth_dir_if_current(
    account: &mut CodexAccount,
    base_dir: &Path,
) -> Result<(), String> {
    let snapshot = load_local_oauth_snapshot_from_official_store(base_dir)
        .ok_or_else(|| OAUTH_WORKSPACE_UNVERIFIED.to_string())?;

    if !local_oauth_snapshot_matches_account(&snapshot, account) {
        return Err(OAUTH_WORKSPACE_MISMATCH.into());
    }

    if apply_local_oauth_snapshot(account, &snapshot) {
        *account = save_account_preserving_egress_proxy(account)?;
        logger::log_info(&format!(
            "Codex 账号已从官方凭证源同步最新 Token: account_id={}, source_dir={}",
            account.id,
            base_dir.display()
        ));
    }
    persist_managed_projection_credential_owner_best_effort(
        base_dir,
        account,
        "explicit-auth-sync",
    );

    Ok(())
}

/// 显式导入/同步入口：只在用户主动选择从官方目录回读时使用，业务主路径禁止自动调用。
pub fn sync_current_official_account_from_dir(
    base_dir: &Path,
) -> Result<Option<CodexAccount>, String> {
    let Some(snapshot) = load_local_oauth_snapshot_from_official_store(base_dir) else {
        return Ok(None);
    };

    for mut account in list_accounts() {
        if account.is_api_key_auth() {
            continue;
        }
        if !local_oauth_snapshot_matches_account(&snapshot, &account) {
            continue;
        }

        if apply_local_oauth_snapshot(&mut account, &snapshot) {
            account = save_account_preserving_egress_proxy(&account)?;
            logger::log_info(&format!(
                "Codex 当前官方凭证已同步回账号库: account_id={}, source_dir={}",
                account.id,
                base_dir.display()
            ));
        }
        persist_managed_projection_credential_owner_best_effort(
            base_dir,
            &account,
            "official-account-import",
        );
        return Ok(Some(account));
    }

    Ok(None)
}

/// 显式导入/同步入口：只在用户主动选择从指定目录回读时使用，业务主路径禁止自动调用。
pub fn sync_account_from_auth_dir(
    account_id: &str,
    base_dir: &Path,
) -> Result<CodexAccount, String> {
    let mut account =
        load_account(account_id).ok_or_else(|| format!("账号不存在: {}", account_id))?;
    if account.is_api_key_auth() || account.is_agent_identity_auth() {
        return Ok(account);
    }

    sync_account_from_auth_dir_if_current(&mut account, base_dir)?;
    Ok(account)
}

pub fn sync_managed_projection_from_auth_dir(
    account_id: &str,
    base_dir: &Path,
) -> Result<CodexAccount, String> {
    let mut projection = read_managed_projection_from_dir(base_dir)
        .ok_or_else(|| "目标目录不是 Cockpit 受管 Codex 投影，已拒绝反向同步".to_string())?;

    let mut account =
        load_account(account_id).ok_or_else(|| format!("账号不存在: {}", account_id))?;
    if account.is_api_key_auth() || account.is_agent_identity_auth() {
        return Ok(account);
    }

    let snapshot = load_local_oauth_snapshot_from_official_store(base_dir)
        .ok_or_else(|| "受管投影缺少可同步的 OAuth Token".to_string())?;
    if !local_oauth_snapshot_matches_account(&snapshot, &account) {
        return Err("受管投影 Token 与账号不匹配，已拒绝反向同步".to_string());
    }

    if let Some(credential_account_id) = projection.credential_account_id.as_deref() {
        if credential_account_id != account_id {
            return Err(format!(
                "受管投影凭据账号不匹配: expected={}, actual={}",
                account_id, credential_account_id
            ));
        }
    } else if projection.account_id == account_id {
        // v1 普通 OAuth 投影只有 account_id/token_generation。
        if account.token_generation != projection.token_generation {
            return Err(format!(
                "受管投影版本已过期，跳过反向同步: account_id={}, store_generation={}, projection_generation={}",
                account_id, account.token_generation, projection.token_generation
            ));
        }
    }

    if let Some(projection_generation) = projection.credential_token_generation {
        if account.token_generation != projection_generation {
            return Err(format!(
                "受管投影凭据版本已过期，跳过反向同步: account_id={}, store_generation={}, projection_generation={}",
                account_id, account.token_generation, projection_generation
            ));
        }
    }

    let token_changed = apply_local_oauth_snapshot(&mut account, &snapshot);
    if token_changed {
        account = save_account_preserving_egress_proxy(&account)?;
    }

    let projection_owner_changed = projection.version < CODEX_AUTH_PROJECTION_VERSION
        || projection.credential_account_id.as_deref() != Some(account.id.as_str())
        || projection.credential_email.as_deref() != Some(account.email.as_str())
        || projection.credential_token_generation != Some(account.token_generation);
    if projection_owner_changed {
        projection.version = CODEX_AUTH_PROJECTION_VERSION;
        projection.credential_account_id = Some(account.id.clone());
        projection.credential_email = Some(account.email.clone());
        projection.credential_token_generation = Some(account.token_generation);
        projection.written_at = now_timestamp();
        write_managed_projection_value_to_dir(base_dir, &projection)?;
    }

    if token_changed {
        // 最新凭据只写回 Cockpit 账号库及 API Service sidecar；其它官方 profile
        // 保留当前运行态，并在下次显式启动/切换时投影最新凭据。
        sync_managed_account_sidecar(&account);
        logger::log_info(&format!(
            "Codex 受管投影已同步回账号库: account_id={}, generation={}, source_dir={}",
            account.id,
            account.token_generation,
            base_dir.display()
        ));
    }

    Ok(account)
}

/// Local API Service / loopback client URLs must not overwrite a stored real upstream.
fn is_loopback_or_local_gateway_base_url(raw: Option<&str>) -> bool {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    let Ok(parsed) = reqwest::Url::parse(raw) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]"
    )
}

fn is_loopback_http_base_url(raw: Option<&str>) -> bool {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    let Ok(parsed) = reqwest::Url::parse(raw) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("localhost.")
        }
        None => false,
    }
}

fn sync_api_key_account_from_local_state(
    account: &mut CodexAccount,
    base_dir: &Path,
) -> Result<(), String> {
    let auth_path = base_dir.join("auth.json");
    if !account.is_api_key_auth() || !auth_path.exists() {
        return Ok(());
    }

    let content = fs::read_to_string(&auth_path)
        .map_err(|error| format!("读取本地 API Key 登录状态失败: {error}"))?;
    let auth_file = serde_json::from_str::<CodexAuthFile>(&content)
        .map_err(|_| "解析本地 API Key 登录状态失败".to_string())?;
    let is_apikey_mode = is_auth_mode_apikey(auth_file.auth_mode.as_deref());
    let local_api_key = extract_api_key_from_auth_file(&auth_file);
    if !(is_apikey_mode || (auth_file.tokens.is_none() && local_api_key.is_some())) {
        return Ok(());
    }

    let Some(local_api_key) = normalize_optional_ref(local_api_key.as_deref()) else {
        return Ok(());
    };
    let Some(account_api_key) = normalize_optional_ref(account.openai_api_key.as_deref()) else {
        return Ok(());
    };
    if local_api_key != account_api_key {
        return Ok(());
    }

    let config_provider = read_api_provider_from_config_toml(base_dir);
    // Local access / provider gateway profiles rewrite client base_url to loopback.
    // Never treat that runtime endpoint as the account's real upstream provider URL,
    // or sidecar codex-api-key base-url will form a self-proxy loop after switch.
    let using_runtime_local_provider = config_provider.provider_id.as_deref()
        == Some(CODEX_RUNTIME_MODEL_PROVIDER_ID)
        || is_loopback_http_base_url(config_provider.base_url.as_deref());
    if using_runtime_local_provider {
        return Ok(());
    }

    let resolved_base_url = extract_api_base_url_from_auth_file(&auth_file)
        .or_else(|| config_provider.base_url.clone());
    if is_loopback_http_base_url(resolved_base_url.as_deref()) {
        return Ok(());
    }
    let account_provider = infer_api_provider_config(
        account.api_base_url.as_deref(),
        Some(account.api_provider_mode.clone()),
        account.api_provider_id.as_deref(),
        account.api_provider_name.as_deref(),
    );
    let preserve_account_provider_identity = should_preserve_account_provider_identity(
        &account_provider,
        &config_provider,
        resolved_base_url.as_deref(),
    );
    let provider_mode = if preserve_account_provider_identity {
        account.api_provider_mode.clone()
    } else {
        config_provider.mode.clone()
    };
    let provider_id = if preserve_account_provider_identity {
        account.api_provider_id.as_deref()
    } else {
        config_provider.provider_id.as_deref()
    };
    let provider_name = if preserve_account_provider_identity {
        account.api_provider_name.as_deref()
    } else {
        config_provider.provider_name.as_deref()
    };
    let current_provider = infer_api_provider_config(
        resolved_base_url.as_deref(),
        Some(provider_mode),
        provider_id,
        provider_name,
    );

    if account_provider == current_provider {
        return Ok(());
    }

    // Profile after local API attach uses localhost as the *client* Base URL.
    // Never write that back as the account's real upstream (breaks sidecar).
    if is_loopback_or_local_gateway_base_url(current_provider.base_url.as_deref()) {
        return Ok(());
    }

    account.api_base_url = current_provider.base_url.clone();
    account.api_provider_mode = current_provider.mode.clone();
    account.api_provider_id = current_provider.provider_id.clone();
    account.api_provider_name = current_provider.provider_name.clone();
    *account = save_account_preserving_egress_proxy(account)?;
    Ok(())
}

#[cfg(test)]
pub(super) mod workspace_fixtures {
    use super::*;

    pub const EMAIL: &str = "same-user@example.test";
    pub const BUSINESS: &str = "fixture-business-workspace";
    pub const PRO: &str = "fixture-pro-workspace";
    pub const BUSINESS_ORG: &str = "fixture-business-org";

    pub fn token(workspace: Option<&str>, organization: Option<&str>, expiry: i64) -> String {
        let mut auth = serde_json::json!({"chatgpt_user_id": "fixture-user"});
        if let Some(workspace) = workspace {
            auth["chatgpt_account_id"] = workspace.into();
        }
        if let Some(organization) = organization {
            auth["organization_id"] = organization.into();
        }
        let payload = serde_json::json!({
            "email": EMAIL, "exp": expiry, "https://api.openai.com/auth": auth,
        });
        format!(
            "fixture.{}.synthetic",
            URL_SAFE_NO_PAD.encode(payload.to_string())
        )
    }
}

#[cfg(test)]
mod oauth_workspace_authority_tests {
    use super::workspace_fixtures::*;
    use super::*;

    fn business() -> CodexAccount {
        let mut account = CodexAccount::new(
            build_account_storage_id(EMAIL, Some(BUSINESS), Some(BUSINESS_ORG)),
            EMAIL.into(),
            CodexTokens {
                access_token: token(Some(BUSINESS), Some(BUSINESS_ORG), 4_000_000_000),
                id_token: token(Some(BUSINESS), Some(BUSINESS_ORG), 4_000_000_000),
                refresh_token: Some("business-fixture-refresh".into()),
            },
        );
        account.account_id = Some(BUSINESS.into());
        account.organization_id = Some(BUSINESS_ORG.into());
        account
    }

    #[test]
    fn same_email_reauth_rejects_foreign_workspace() {
        let Some(_) = isolated_account_store() else { return };
        let pending = create_pending_oauth_account(EMAIL.into(), Default::default()).unwrap();
        let target = upsert_account_for_reauth(business().tokens, &pending.id).unwrap();
        assert_eq!(target.id, pending.id);
        assert_eq!(target.account_id.as_deref(), Some(BUSINESS));

        let mut tokens = target.tokens.clone();
        tokens.access_token = token(Some(PRO), None, 4_100_000_000);
        tokens.id_token = tokens.access_token.clone();
        assert_eq!(
            upsert_account_for_reauth(tokens, &target.id).err().as_deref(),
            Some(reauth_identity::MISMATCH)
        );
        let stored = load_account(&target.id).unwrap();
        assert_eq!(stored.tokens.access_token, target.tokens.access_token);
        assert_eq!(stored.token_generation, target.token_generation);
        let mut rotated = target.tokens.clone();
        rotated.access_token = token(None, None, 4_100_000_000);
        assert_eq!(
            upsert_account_for_reauth(rotated.clone(), &target.id).err().as_deref(),
            Some(OAUTH_WORKSPACE_UNVERIFIED)
        );
        rotated.access_token = token(Some(BUSINESS), None, 4_100_000_000);
        rotated.id_token = rotated.access_token.clone();
        rotated.refresh_token = Some("new-refresh".into());
        let updated = upsert_account_for_reauth(rotated, &target.id).unwrap();
        assert_eq!(updated.id, target.id);
        assert_eq!(updated.organization_id.as_deref(), Some(BUSINESS_ORG));
        assert_eq!(updated.tokens.refresh_token.as_deref(), Some("new-refresh"));
    }

    #[test]
    fn refresh_persists_organization_only_from_the_access_token() {
        let Some(_) = isolated_account_store() else { return };

        let mut account = business();
        account.organization_id = None;
        account.tokens.access_token = token(Some(BUSINESS), None, 4_000_000_000);
        account.tokens.id_token = token(Some(BUSINESS), None, 4_000_000_000);
        save_account(&account).unwrap();

        let mixed = CodexTokens {
            access_token: token(Some(BUSINESS), None, 4_100_000_000),
            id_token: token(None, Some("fixture-pro-org"), 4_100_000_000),
            refresh_token: Some("mixed-fixture-refresh".into()),
        };
        assert!(persist_refreshed_account(&account, mixed).unwrap().1);
        let saved = load_account(&account.id).unwrap();
        assert_eq!(saved.organization_id, None);
        assert_eq!(saved.account_id.as_deref(), Some(BUSINESS));

        let confirmed = CodexTokens {
            access_token: token(Some(BUSINESS), Some(BUSINESS_ORG), 4_200_000_000),
            id_token: token(Some(BUSINESS), None, 4_200_000_000),
            refresh_token: Some("confirmed-fixture-refresh".into()),
        };
        assert!(persist_refreshed_account(&saved, confirmed).unwrap().1);
        let saved = load_account(&account.id).unwrap();
        assert_eq!(saved.organization_id.as_deref(), Some(BUSINESS_ORG));
        assert_eq!(
            saved.tokens.refresh_token.as_deref(),
            Some("confirmed-fixture-refresh"),
        );
    }

    #[test]
    fn restore_legacy_backup_keeps_rotated_credentials_for_the_same_workspace() {
        let Some(_) = isolated_account_store() else { return };

        let auth = |access_workspace, id_workspace, declared_workspace: Option<&str>, refresh| {
            serde_json::json!({
                "auth_mode": "chatgpt",
                "account_id": declared_workspace,
                "tokens": {
                    "access_token": token(access_workspace, None, 4_100_000_000),
                    "id_token": token(Some(id_workspace), None, 4_100_000_000),
                    "account_id": declared_workspace,
                    "refresh_token": refresh,
                }
            })
            .to_string()
        };
        let current_business = auth(Some(BUSINESS), BUSINESS, Some(BUSINESS), "rotated");
        let current_pro = auth(Some(PRO), PRO, Some(PRO), "unrelated");
        let current_id_only = auth(None, BUSINESS, None, "unverified");

        for declared_workspace in [None, Some(BUSINESS)] {
            let backup = auth(None, BUSINESS, declared_workspace, "already-rotated");
            assert_eq!(
                resolve_oauth_auth_backup_for_restore(&backup, Some(&current_business)).unwrap(),
                current_business,
            );
            assert_eq!(
                resolve_oauth_auth_backup_for_restore(&backup, Some(&current_pro)).unwrap(),
                backup,
            );
            assert_eq!(
                resolve_oauth_auth_backup_for_restore(&backup, Some(&current_id_only)).unwrap(),
                backup,
            );
        }
    }

    #[test]
    fn restore_legacy_org_only_backup_keeps_verified_current_credentials() {
        let Some(_) = isolated_account_store() else { return };

        let auth = |access_org, id_org, refresh| {
            serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": token(None, access_org, 4_100_000_000),
                    "id_token": token(None, id_org, 4_100_000_000),
                    "refresh_token": refresh,
                }
            })
            .to_string()
        };
        let backup = auth(None, Some(BUSINESS_ORG), "already-rotated");
        let current = auth(Some(BUSINESS_ORG), Some(BUSINESS_ORG), "rotated-business");
        let other_org = auth(Some("fixture-pro-org"), Some("fixture-pro-org"), "unrelated");
        let id_only = auth(None, Some(BUSINESS_ORG), "unverified");

        assert_eq!(
            resolve_oauth_auth_backup_for_restore(&backup, Some(&current)).unwrap(),
            current,
        );
        for unrelated in [other_org, id_only] {
            assert_eq!(
                resolve_oauth_auth_backup_for_restore(&backup, Some(&unrelated)).unwrap(),
                backup,
            );
        }
    }

    #[test]
    fn restore_legacy_backup_after_api_key_takeover_uses_verified_account_store() {
        let Some(_) = isolated_account_store() else { return };

        let business = business();
        let mut pro = business.clone();
        pro.id = build_account_storage_id(EMAIL, Some(PRO), None);
        pro.account_id = Some(PRO.into());
        pro.organization_id = None;
        pro.tokens.access_token = token(Some(PRO), None, 4_200_000_000);
        pro.tokens.id_token = pro.tokens.access_token.clone();
        pro.tokens.refresh_token = Some("pro-fixture-refresh".into());
        let mut id_only = business.clone();
        id_only.id = "id-only-fixture".into();
        id_only.tokens.access_token = token(None, None, 4_200_000_000);
        id_only.tokens.refresh_token = Some("unverified-fixture-refresh".into());

        let api_key_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"takeover-fixture"}"#;
        let backups = [None, Some(BUSINESS)].map(|declared| {
            serde_json::json!({
                "auth_mode": "chatgpt",
                "account_id": declared,
                "tokens": {
                    "account_id": declared,
                    "access_token": token(None, None, 3_900_000_000),
                    "id_token": token(Some(BUSINESS), Some(BUSINESS_ORG), 3_900_000_000),
                    "refresh_token": "already-rotated",
                }
            })
            .to_string()
        });
        let mut index = CodexAccountIndex::new();
        for account in [&pro, &id_only] {
            save_account(account).unwrap();
            index.accounts.push(account_summary_from_account(account));
        }
        save_account_index(&index).unwrap();
        for backup in &backups {
            assert_eq!(
                resolve_oauth_auth_backup_for_restore(backup, Some(api_key_auth)).unwrap(),
                *backup,
            );
        }

        save_account(&business).unwrap();
        let mut index = load_account_index();
        index.accounts.push(account_summary_from_account(&business));
        save_account_index(&index).unwrap();
        for backup in &backups {
            let restored = resolve_oauth_auth_backup_for_restore(backup, Some(api_key_auth)).unwrap();
            let auth: serde_json::Value = serde_json::from_str(&restored).unwrap();
            assert_eq!(auth["auth_mode"], "chatgpt");
            assert_eq!(auth["tokens"]["account_id"], BUSINESS);
            assert_eq!(auth["tokens"]["refresh_token"], "business-fixture-refresh");
        }
    }

    #[test]
    fn restore_rejects_conflicting_oauth_backup_before_write() {
        let Some(_) = isolated_account_store() else { return };

        let api_key_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"takeover-fixture"}"#;
        for (access, id, outer, nested) in [
            (Some(PRO), Some(PRO), Some(BUSINESS), None),
            (Some(PRO), Some(PRO), None, Some(BUSINESS)),
            (Some(PRO), Some(BUSINESS), None, None),
            (None, Some(PRO), None, Some(BUSINESS)),
            (None, None, Some(BUSINESS), Some(PRO)),
        ] {
            let backup = serde_json::json!({
                "auth_mode": "chatgpt",
                "account_id": outer,
                "tokens": {
                    "account_id": nested,
                    "access_token": token(access, None, 3_900_000_000),
                    "id_token": token(id, None, 3_900_000_000),
                    "refresh_token": "fixture-refresh",
                },
            })
            .to_string();
            assert_eq!(
                resolve_oauth_auth_backup_for_restore(&backup, Some(api_key_auth)),
                Err(OAUTH_WORKSPACE_MISMATCH.into()),
            );
        }
        let mut partial = serde_json::json!({
            "account_id": BUSINESS,
            "tokens": { "access_token": token(Some(PRO), None, 3_900_000_000) },
        });
        assert_eq!(
            resolve_oauth_auth_backup_for_restore(&partial.to_string(), Some(api_key_auth)),
            Err(OAUTH_WORKSPACE_MISMATCH.into()),
        );
        partial["account_id"] = PRO.into();
        let matching = partial.to_string();
        assert_eq!(resolve_oauth_auth_backup_for_restore(&matching, None).unwrap(), matching);
        assert_eq!(
            resolve_oauth_auth_backup_for_restore(api_key_auth, None).unwrap(),
            api_key_auth,
        );
    }

    #[test]
    fn restore_checks_workspace_of_standalone_access_token_backup() {
        let Some(_) = isolated_account_store() else { return };

        let scoped_backup = |workspace| {
            serde_json::json!({
                "account_id": BUSINESS,
                "personal_access_token": token(Some(workspace), None, 3_900_000_000),
            })
            .to_string()
        };
        assert_eq!(
            resolve_oauth_auth_backup_for_restore(&scoped_backup(PRO), None),
            Err(OAUTH_WORKSPACE_MISMATCH.into()),
        );
        let matching = scoped_backup(BUSINESS);
        assert_eq!(
            resolve_oauth_auth_backup_for_restore(&matching, None).unwrap(),
            matching,
        );
        let opaque = r#"{"personal_access_token":"at-restore-fixture"}"#;
        assert_eq!(
            resolve_oauth_auth_backup_for_restore(opaque, None).unwrap(),
            opaque,
        );
    }

    #[test]
    fn restore_verified_backup_requires_matching_access_token_from_account_store() {
        let Some(_) = isolated_account_store() else { return };

        let api_key_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"takeover-fixture"}"#;
        let backup_token = token(Some(BUSINESS), Some(BUSINESS_ORG), 3_900_000_000);
        let backup = serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": BUSINESS,
                "access_token": backup_token,
                "id_token": backup_token,
                "refresh_token": "backup-business-refresh",
            },
        })
        .to_string();

        let business = business();
        let mut index = CodexAccountIndex::new();
        for workspace in [PRO, BUSINESS] {
            let mut polluted = business.clone();
            polluted.id = format!("restore-polluted-{workspace}");
            polluted.organization_id = None;
            polluted.tokens.access_token =
                token(Some(workspace), Some("fixture-pro-org"), 4_200_000_000);
            polluted.tokens.id_token = polluted.tokens.access_token.clone();
            polluted.tokens.refresh_token = Some("polluted-refresh".into());
            save_account(&polluted).unwrap();
            index.accounts.push(account_summary_from_account(&polluted));
        }
        save_account_index(&index).unwrap();
        assert_eq!(
            resolve_oauth_auth_backup_for_restore(&backup, Some(api_key_auth)).unwrap(),
            backup,
        );

        save_account(&business).unwrap();
        let mut index = load_account_index();
        index.accounts.push(account_summary_from_account(&business));
        save_account_index(&index).unwrap();
        let restored = resolve_oauth_auth_backup_for_restore(&backup, Some(api_key_auth)).unwrap();
        let auth: serde_json::Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(auth["tokens"]["access_token"], business.tokens.access_token);
        assert_eq!(auth["tokens"]["refresh_token"], "business-fixture-refresh");
    }

    #[test]
    fn runtime_authority_rejects_same_email_pro_before_overwriting_business() {
        let Some(root) = isolated_account_store() else { return };

        let account = business();
        save_account(&account).unwrap();
        let profile = root.join("profile");
        fs::create_dir_all(&profile).unwrap();
        let path = profile.join("auth.json");
        let pro_access = token(Some(PRO), None, 4_200_000_000);
        let business_access = token(Some(BUSINESS), None, 4_100_000_000);
        let business_id = token(Some(BUSINESS), None, 4_100_000_000);
        let pro_id = token(Some(PRO), None, 4_200_000_000);
        let refreshed_pro = CodexTokens {
            access_token: pro_access.clone(),
            id_token: pro_id.clone(),
            refresh_token: Some("foreign-refresh".into()),
        };
        let error = persist_refreshed_account(&account, refreshed_pro).unwrap_err();
        assert_eq!(error, OAUTH_WORKSPACE_MISMATCH);
        assert_eq!(
            load_account(&account.id).unwrap().tokens.access_token,
            account.tokens.access_token
        );
        for (access, id, envelope, root_id) in [
            (&pro_access, &pro_id, Some(PRO), None),
            (&pro_access, &pro_id, Some(BUSINESS), None),
            (&pro_access, &pro_id, Some(" "), None),
            (&pro_access, &business_id, Some(BUSINESS), None),
            (&business_access, &business_id, Some(BUSINESS), Some(PRO)),
        ] {
            fs::write(
                &path,
                serde_json::json!({
                    "auth_mode": "chatgpt",
                    "account_id": root_id,
                    "last_refresh": 4_000_000_000_i64,
                    "tokens": {
                        "account_id": envelope,
                        "access_token": access,
                        "id_token": id,
                        "refresh_token": "candidate-refresh",
                    },
                })
                .to_string(),
            )
            .unwrap();
            assert!(
                !sync_account_from_runtime_authority_dirs(&account.id, &[profile.clone()]).unwrap()
            );
            let saved = load_account(&account.id).unwrap();
            assert_eq!(saved.tokens.access_token, account.tokens.access_token);
            assert_eq!(saved.tokens.refresh_token, account.tokens.refresh_token);
            assert_eq!(saved.token_generation, account.token_generation);
        }

        fs::write(
            path,
            serde_json::json!({
                "auth_mode": "chatgpt",
                "last_refresh": 4_000_000_000_i64,
                "tokens": {
                    "account_id": BUSINESS,
                    "access_token": business_access,
                    "id_token": business_id,
                    "refresh_token": "same-workspace-rotation",
                },
            })
            .to_string(),
        )
        .unwrap();
        assert!(sync_account_from_runtime_authority_dirs(&account.id, &[profile.clone()]).unwrap());
        let saved = load_account(&account.id).unwrap();
        assert_eq!(saved.tokens.access_token, business_access);
        assert_eq!(saved.account_id.as_deref(), Some(BUSINESS));
        assert_eq!(saved.organization_id.as_deref(), Some(BUSINESS_ORG));

        // A legacy record knows its organization but has never identified an
        // account/workspace ID. An unrelated access token must not supply one.
        let mut org_only = business();
        org_only.id = build_account_storage_id(EMAIL, None, Some(BUSINESS_ORG));
        org_only.account_id = None;
        org_only.tokens.access_token = token(None, Some(BUSINESS_ORG), 4_000_000_000);
        org_only.tokens.id_token = token(None, Some(BUSINESS_ORG), 4_000_000_000);
        save_account(&org_only).unwrap();
        let org_id_token = token(None, Some(BUSINESS_ORG), 4_100_000_000);
        let write_candidate = |access_token: &str| {
            fs::write(
                profile.join("auth.json"),
                serde_json::json!({
                    "auth_mode": "chatgpt",
                    "last_refresh": 4_000_000_000_i64,
                    "tokens": {
                        "access_token": access_token,
                        "id_token": org_id_token,
                        "refresh_token": "legacy-profile-rotation",
                    },
                })
                .to_string(),
            )
            .unwrap();
        };
        for foreign in [
            pro_access,
            token(Some(PRO), Some(BUSINESS_ORG), 4_200_000_000),
        ] {
            write_candidate(&foreign);
            assert!(
                !sync_account_from_runtime_authority_dirs(&org_only.id, &[profile.clone()]).unwrap()
            );
            let saved = load_account(&org_only.id).unwrap();
            assert_eq!(saved.tokens.access_token, org_only.tokens.access_token);
            assert_eq!(saved.token_generation, org_only.token_generation);
            assert_eq!(saved.account_id, None);
        }
        let rotated = token(None, Some(BUSINESS_ORG), 4_100_000_000);
        write_candidate(&rotated);
        assert!(sync_account_from_runtime_authority_dirs(&org_only.id, &[profile]).unwrap());
        assert_eq!(load_account(&org_only.id).unwrap().tokens.access_token, rotated);
    }

    #[test]
    fn workspace_validation_preserves_the_account_id_after_email_changes() {
        let mut account = business();
        account.id =
            build_account_storage_id("previous@example.test", Some(BUSINESS), Some(BUSINESS_ORG));
        assert!(validate_account_oauth_workspace(&account).is_ok());
    }

    #[test]
    fn id_token_alone_cannot_verify_the_access_token_workspace() {
        let mut account = business();
        account.tokens.access_token = token(None, None, 4_200_000_000);
        assert_eq!(
            validate_account_oauth_workspace(&account),
            Err(OAUTH_WORKSPACE_UNVERIFIED.into()),
        );
    }

    #[test]
    fn opaque_personal_access_token_can_use_its_saved_routing_hint_but_cannot_be_adopted() {
        let mut account = business();
        account.tokens = CodexTokens {
            access_token: "at-offline-fixture".into(),
            id_token: String::new(),
            refresh_token: None,
        };
        assert!(validate_account_oauth_workspace(&account).is_ok());
        let mut unrelated = account.tokens.clone();
        unrelated.access_token = "at-other-fixture".into();
        assert_eq!(
            validate_oauth_tokens_for_account(&account, &unrelated),
            Err(OAUTH_WORKSPACE_UNVERIFIED.into()),
        );
    }
}
