//! Minimal GUI launcher for Warp.
//!
//! Shows a simple window where the user can:
//! - Pick a previous session (up to 10) to restore.
//! - Select a target: `Local` or a host from the saved SSH list (#411).
//! - Enter model, API URL, and API key.
//!
//! **Security:** Sensitive data (API keys, SSH passwords) is stored in the
//! OS credential manager (Windows Credential Manager, macOS Keychain, Linux
//! Secret Service) — NEVER in plain-text files. Non-sensitive data (host,
//! port, user, model, API URL) is saved in `settings.json`.
//!
//! The API key is always saved to the credential store after the first launch.
//! SSH passwords are saved only when the user checks "Save password" for that
//! SSH slot.
//!
//! On "Launch", returns a [`LaunchConfig`] that `main.rs` uses to start the TUI.

use eframe::egui;
use serde::{Deserialize, Serialize};

use filar_core::{Config, SessionMeta, SessionStore};
use filar_transport::ClusterApi as _;

/// Current SSH host-list format version (#411).
///
/// Version 0 (the field absent from `settings.json`) is the pre-#411 fixed
/// layout: exactly five slots, where a nameless host's display name — and its
/// keyring key — came from its position (`SSH{slot+1}`). Version 1 is the
/// open-ended host list where every real host carries its own alias.
const SSH_LIST_VERSION: u32 = 1;

/// Service name used for the OS credential store.
const CRED_SERVICE: &str = "filar";

/// Caption of a "move up" order button (#754): U+2B06, present in egui's
/// default proportional fonts, the same glyph the Hosts tab uses.
const MOVE_UP_GLYPH: &str = "\u{2B06}";

/// Caption of a "move down" order button (#754): U+2B07, see
/// [`MOVE_UP_GLYPH`].
const MOVE_DOWN_GLYPH: &str = "\u{2B07}";

// ---------------------------------------------------------------------------
// Credential store helpers (OS keyring / Credential Manager)
// ---------------------------------------------------------------------------

/// Normalize clipboard / pasteboard text for API keys and SSH passwords.
///
/// macOS Keychain and browsers typically copy a trailing newline (and sometimes
/// a UTF-8 BOM or zero-width chars). egui 0.29 single-line `TextEdit` then
/// replaces `\n`/`\r` with a **space**, so the secret becomes `"token "` and
/// LLM auth / SSH login fail — while typing the same value by hand works (#312).
fn sanitize_secret_clipboard(raw: &str) -> String {
    let s = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let first = s.split(['\n', '\r']).next().unwrap_or("");
    first
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}')
        })
        .collect()
}

/// If a secret field is focused, consume `Event::Paste` before `TextEdit` can
/// turn a trailing newline into a trailing space, and assign the sanitized value.
fn apply_focused_secret_paste(ui: &mut egui::Ui, id: egui::Id, value: &mut String) {
    if !ui.memory(|m| m.has_focus(id)) {
        return;
    }
    let mut paste = None;
    ui.input(|i| {
        for ev in &i.events {
            if let egui::Event::Paste(s) = ev {
                paste = Some(s.clone());
                break;
            }
        }
    });
    let Some(raw) = paste else {
        return;
    };
    ui.input_mut(|i| {
        i.events.retain(|e| !matches!(e, egui::Event::Paste(_)));
    });
    let clean = sanitize_secret_clipboard(&raw);
    if !clean.is_empty() {
        *value = clean;
    }
}

/// Masked (or plain) single-line secret editor with paste sanitization.
fn secret_text_edit(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    value: &mut String,
    show: bool,
) -> egui::Response {
    let id = ui.id().with(id_salt);
    apply_focused_secret_paste(ui, id, value);
    ui.add(egui::TextEdit::singleline(value).password(!show).id(id))
}

/// Save a secret to the OS credential store.
///
/// A no-op in unit tests, like [`load_secret`] and [`delete_secret`]: host
/// list tests use ordinary aliases, and must never touch the developer's
/// real credential store.
fn save_secret(username: &str, secret: &str) {
    if let Err(e) = try_save_secret(username, secret) {
        tracing::warn!(error = %e, "failed to save secret to credential store");
    }
}

/// Like [`save_secret`] but reports a store failure to the caller, for
/// credentials whose absence would break the session (#695 review). The
/// error never carries the secret value.
fn try_save_secret(username: &str, secret: &str) -> Result<(), String> {
    if cfg!(test) {
        return Ok(());
    }
    let secret = sanitize_secret_clipboard(secret);
    if secret.is_empty() {
        delete_secret(username);
        return Ok(());
    }
    let entry = keyring::Entry::new(CRED_SERVICE, username)
        .map_err(|e| format!("credential entry: {e}"))?;
    entry.set_password(&secret).map_err(|e| e.to_string())
}

/// Load a secret from the OS credential store. Returns empty string if not found.
fn load_secret(username: &str) -> String {
    if cfg!(test) {
        return String::new();
    }
    let raw = match keyring::Entry::new(CRED_SERVICE, username) {
        Ok(entry) => entry.get_password().unwrap_or_default(),
        Err(_) => String::new(),
    };
    sanitize_secret_clipboard(&raw)
}

/// Delete a secret from the OS credential store.
fn delete_secret(username: &str) {
    if cfg!(test) {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(CRED_SERVICE, username) {
        let _ = entry.delete_credential();
    }
}

/// Credential key for the API key.
fn api_key_cred_name() -> &'static str {
    "api_key"
}

/// Try to load the API key for a profile from the OS credential store.
fn load_secret_for_profile(profile: &filar_core::LlmProfile) -> String {
    load_secret(&profile.key_env)
}

/// Parse the compaction threshold typed in the launcher.
///
/// An empty or unparseable field falls back to the built-in default rather
/// than to `0`, because `0` means "compaction disabled" and silently disabling
/// a feature because someone left a box blank would be the wrong default.
/// Validation rejects genuinely malformed input before Launch.
fn parse_compact_at_tokens(raw: &str) -> u64 {
    let text = raw.trim();
    if text.is_empty() {
        return filar_core::DEFAULT_COMPACT_AT_TOKENS;
    }
    text.parse().unwrap_or(filar_core::DEFAULT_COMPACT_AT_TOKENS)
}

/// Parse the reply-length cap typed in the launcher.
///
/// An empty or unparseable field falls back to the built-in default, as does
/// `0`: the API reads `max_tokens = 0` as "produce nothing", so it is never a
/// meaningful thing to save. Validation rejects malformed input before Launch.
fn parse_max_tokens(raw: &str) -> u32 {
    match raw.trim().parse::<u32>() {
        Ok(n) if n > 0 => n,
        _ => filar_core::DEFAULT_MAX_TOKENS,
    }
}

/// Validate the numeric and JSON fields of one profile as typed.
///
/// Returns the message to show, or `Ok(())` when every field either parses or
/// is empty (empty means "use the default" for each of them).
///
/// These are exactly the fields [`LlmProfileData::to_profile`] converts with a
/// fallback: an unparseable value there becomes `None` or a built-in default
/// with no error, which is how a typo in one profile used to be swallowed on
/// save (#385). Keep the two in step — a field that gains a fallback in
/// `to_profile` needs a check here, or it will silently reset again.
fn validate_profile_fields(p: &LlmProfileData) -> Result<(), String> {
    if !p.temperature.trim().is_empty()
        && !matches!(p.temperature.trim().parse::<f32>(), Ok(t) if t.is_finite() && (0.0..=2.0).contains(&t))
    {
        return Err(format!(
            "Invalid temperature: '{}'. Expected [0.0, 2.0].",
            p.temperature
        ));
    }
    if !p.max_tokens.trim().is_empty()
        && !matches!(p.max_tokens.trim().parse::<u32>(), Ok(n) if n > 0)
    {
        return Err(format!(
            "Invalid max tokens: '{}'. Expected a whole number above 0.",
            p.max_tokens
        ));
    }
    if !p.top_p.trim().is_empty()
        && !matches!(p.top_p.trim().parse::<f32>(), Ok(t) if t.is_finite() && t > 0.0 && t <= 1.0)
    {
        return Err(format!("Invalid top_p: '{}'. Expected (0.0, 1.0].", p.top_p));
    }
    if !p.compact_at_tokens.trim().is_empty() && p.compact_at_tokens.trim().parse::<u64>().is_err() {
        return Err(format!(
            "Invalid compaction threshold: '{}'. Expected a whole number of tokens (0 = off).",
            p.compact_at_tokens
        ));
    }
    if !p.extra_body.trim().is_empty()
        && serde_json::from_str::<serde_json::Value>(&p.extra_body).is_err()
    {
        return Err("Invalid extra body JSON.".to_string());
    }
    Ok(())
}

/// Validate every profile, not just the selected one, naming the offender.
///
/// Every persistence path converts the whole list through
/// [`LlmProfileData::to_profile`], so checking only the selected profile left
/// the others free to be rewritten with defaults (#385).
fn validate_all_profile_fields<'a>(
    profiles: impl IntoIterator<Item = &'a LlmProfileData>,
) -> Result<(), String> {
    for p in profiles {
        if let Err(msg) = validate_profile_fields(p) {
            return Err(format!("Profile \"{}\": {msg}", p.name));
        }
    }
    Ok(())
}

/// Generate a unique profile name with the given prefix.
/// Finds the first free number (profile-1, profile-2, ...) not already in use.
fn unique_profile_name(existing: &[LlmProfileData], prefix: &str) -> String {
    let mut n = 1;
    loop {
        let candidate = format!("{prefix}-{n}");
        if !existing.iter().any(|p| p.name == candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Credential key for SSH slot N. Uses the same naming convention as
/// the TUI runner: `ssh_target:{name}` where name is the alias (or
/// `SSH{slot+1}` if no alias is set).
///
/// **Contract:** the `name` produced here MUST match the `target.name`
/// field in `build_ssh_targets_from_profiles`, because the runner looks
/// up the password under `format!("ssh_target:{}", target.name)`.
/// Both functions use `SSH{slot+1}` as the fallback for empty alias.
fn ssh_cred_name(slot: usize, alias: &str) -> String {
    filar_core::ssh_cred_name(slot, alias)
}

/// Migration: fix duplicate profile names and key_env entries in a loaded list.
fn deduplicate_profiles(profiles: &mut Vec<LlmProfileData>) {
    let mut seen_names = std::collections::BTreeSet::new();
    for p in profiles.iter_mut() {
        let mut name = p.name.clone();
        while seen_names.contains(&name) {
            name = format!("{name}_dup");
        }
        if name != p.name {
            tracing::warn!(old = %p.name, new = %name, "deduplicated colliding profile name on load");
            p.name = name;
        }
        seen_names.insert(p.name.clone());
    }
    // Fix key_env collisions: ensure each *non-empty* key_env is unique.
    // Empty key_env is allowed on multiple profiles (keyless local servers).
    let mut seen_envs = std::collections::BTreeSet::new();
    for p in profiles.iter_mut() {
        if p.key_env.trim().is_empty() {
            p.key_env.clear();
            continue;
        }
        let mut env = p.key_env.clone();
        while seen_envs.contains(&env) {
            env = format!("api_key_{env}");
        }
        if env != p.key_env {
            tracing::warn!(old = %p.key_env, new = %env, profile = %p.name, "deduplicated colliding key_env on load");
            p.key_env = env;
        }
        seen_envs.insert(p.key_env.clone());
    }
}

/// Migrate the pre-#411 fixed-slot layout to the open-ended host list.
///
/// Unnamed hosts get their positional display name (`SSH{slot+1}`) as a real
/// alias: names do not change, so the keyring keys (`ssh_target:SSH3`) stay
/// valid and no saved password is orphaned (#411). Blank placeholder slots —
/// the old layout always carried exactly five — are dropped *after* the alias
/// pass, so the survivors keep the positions they were named from. Returns
/// `true` when anything changed.
fn migrate_ssh_profiles(profiles: &mut Vec<SshProfile>) -> bool {
    let mut changed = false;

    // Aliases first, while the positions are still those of the old list.
    for (i, p) in profiles.iter_mut().enumerate() {
        if p.host.trim().is_empty() || !p.alias.trim().is_empty() {
            continue;
        }
        p.alias = format!("SSH{}", i + 1);
        changed = true;
    }

    // A blank entry was a placeholder, not a host.
    let before = profiles.len();
    profiles.retain(|p| !p.host.trim().is_empty());
    changed |= profiles.len() != before;

    // The alias names the keyring entry, the Ctrl+O list and the per-target
    // export folder; a duplicate silently hides one of two hosts, so rename.
    let mut seen = std::collections::HashSet::new();
    for p in profiles.iter_mut() {
        let mut alias = p.alias.trim().to_string();
        while !seen.insert(alias.clone()) {
            alias = format!("{alias}_dup");
        }
        if alias != p.alias {
            tracing::warn!(old = %p.alias, new = %alias, "renamed colliding SSH host alias on load");
            p.alias = alias;
            changed = true;
        }
    }

    changed
}

/// Re-encode the pre-#411 `last_ssh` from a padded-list slot index into the
/// 1-based persisted position used by the open-ended list (#411).
///
/// The old encoding could not tell "Local" from the first slot (both `0`)
/// and knew nothing about the blank placeholders the migration drops. A
/// selected placeholder — or an index that names nothing — has no host to
/// restore: `0`.
fn migrate_last_ssh(last_ssh: usize, profiles: &[SshProfile]) -> usize {
    if last_ssh == 0 || last_ssh >= profiles.len() {
        return 0;
    }
    if profiles[last_ssh].host.trim().is_empty() {
        return 0;
    }
    profiles[..last_ssh]
        .iter()
        .filter(|p| !p.host.trim().is_empty())
        .count()
        + 1
}

// ---------------------------------------------------------------------------
// LaunchConfig — returned to main.rs
// ---------------------------------------------------------------------------

/// The user's choices from the launcher GUI.
///
/// Secrets (API key, SSH passwords) are NOT serialized — they go through
/// the OS credential store. See `filar_core::secrets::KeyringSecretProvider`.
#[derive(Serialize, Deserialize)]
pub struct LaunchConfig {
    /// Session label: `"local"` for local launches, otherwise the SSH
    /// target's display name — the alias, or `SSH{n}` when the alias is
    /// empty (#406). Never infer the transport from this string: use
    /// `ssh.is_some()` — an alias may even be `"local"`.
    pub target: String,
    /// SSH connection details; `Some` identifies an SSH launch and drives
    /// the executor choice in `main` (#406).
    pub ssh: Option<SshConnection>,
    /// Kubernetes tab to open. Transport selection is explicit, never inferred
    /// from the display label.
    #[serde(default)]
    pub kube: Option<filar_core::KubeSessionSnapshot>,
    /// Cluster definitions as edited in the launcher. `None` in an old handoff
    /// means "not said" and preserves the config-file fallback.
    #[serde(default)]
    pub kube_clusters: Option<Vec<filar_core::KubeCluster>>,
    /// WinRM tab to open (#711): the name of a `[[winrm_targets]]` entry in
    /// `config.toml`. Only the name crosses the handoff; the endpoint,
    /// account and password source are read from the config, the password
    /// from its source, when the tab connects.
    #[serde(default)]
    pub winrm: Option<String>,
    /// Network-device tab to open (#717): the name of a `[[net_targets]]`
    /// entry in `config.toml`. Only the name crosses the handoff.
    #[serde(default)]
    pub net: Option<String>,
    /// Database tab to open (#724): the name of a `[[db_targets]]` entry in
    /// `config.toml`. Only the name crosses the handoff.
    #[serde(default)]
    pub db: Option<String>,
    /// Model name (e.g. `"deepseek-chat"`).
    pub model: String,
    /// API base URL.
    pub api_base_url: String,
    /// API key entered by the user — NEVER written to disk.
    #[serde(skip, default)]
    pub api_key: String,
    /// Session ID to restore, if the user picked a previous session.
    pub session_id: Option<String>,
    /// Temperature as text (empty = provider default).
    #[serde(default)]
    pub temperature: String,
    /// Extra body JSON as text (empty = none).
    #[serde(default)]
    pub extra_body: String,
    /// Selected profile name (if using the Models tab).
    #[serde(default)]
    pub selected_profile: Option<String>,
    /// Env var / credential name for the API key.
    #[serde(default = "filar_core::config::default_llm_key_env")]
    pub key_env: String,
    /// Directory for Ctrl+S session exports (`None` = CWD).
    #[serde(default)]
    pub save_dir: Option<std::path::PathBuf>,
    /// Full LLM profile list (for Ctrl+L cycling in the TUI).
    #[serde(default)]
    pub profiles: Vec<filar_core::LlmProfile>,
    /// Full SSH target list (for Ctrl+O cycling in the TUI).
    #[serde(default)]
    pub ssh_targets: Vec<filar_core::SshTarget>,
    /// Optional arbiter LLM profile name (`None` = same as session profile).
    /// Carried through pending_launch so the TUI does not depend on CWD config.toml (#360).
    #[serde(default)]
    pub arbiter_profile: Option<String>,
    /// Host groups as the launcher's Groups tab left them (#501): the
    /// session started by this launch uses them instead of the snapshot of
    /// `config.toml` read before the launcher opened. `Some(vec![])` means
    /// every group was removed; `None` (a file written before #501) means
    /// "not said" and the session keeps what `config.toml` holds.
    #[serde(default)]
    pub host_groups: Option<Vec<filar_core::HostGroup>>,
    /// The command safety scorer as the launcher left it (#552): `On` with
    /// its settings, or `Off`. `None` (a file written before #552) means
    /// "not said" and the session keeps `config.toml`'s `[risk_scorer]`.
    /// Never carries the key — only `key_env`, the name it is stored under.
    #[serde(default)]
    pub risk_scorer: Option<RiskScorerLaunch>,
    /// `[[log_sources]]` as the launcher left them (#584): `Some(vec![])`
    /// means every source was removed; `None` (a file from before #584)
    /// means "not said" and the session keeps `config.toml`'s. Never carries
    /// a key — only `key_env`, the name it is stored under.
    #[serde(default)]
    pub log_sources: Option<Vec<filar_core::LogSourceConfig>>,
    /// The secret provider chain as the launcher left it (#695): `On` with
    /// its settings, or `Off`. `None` (a file written before #695) means
    /// "not said" and the session keeps `config.toml`'s `[secret_provider]`.
    /// Never carries a secret — only references and entry names.
    #[serde(default)]
    pub secret_provider: Option<SecretProviderLaunch>,
    /// The audit journal as the launcher left it (#699): the `[audit]`
    /// section, which holds no secret. `None` (a file written before #699)
    /// means "not said" and the session keeps `config.toml`'s `[audit]`.
    #[serde(default)]
    pub audit: Option<filar_core::AuditConfig>,
}

/// The launcher's choice for the command safety scorer (#552).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum RiskScorerLaunch {
    /// No scorer for this session.
    Off,
    /// Rate commands with this scorer.
    On {
        /// The `[risk_scorer]` settings (no secret in them).
        config: filar_core::RiskScorerConfig,
    },
}

/// The launcher's choice for the secret provider chain (#695).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum SecretProviderLaunch {
    /// No chain for this session: the legacy order (OS store → env).
    Off,
    /// Resolve secrets through this chain.
    On {
        /// The `[secret_provider]` settings (no secret in them).
        config: filar_core::SecretProviderConfig,
    },
}

/// How the launcher logs in to an SSH host (#489).
///
/// Mirrors the three [`filar_core::SshAuth`] variants without their secrets:
/// a password or key passphrase lives only in the OS credential store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlotAuth {
    /// Password, typed or saved in the OS credential store.
    Password,
    /// A private key file, optionally passphrase-protected.
    Key,
    /// Keys of the running SSH agent — the default, like `SshAuth::default()`.
    #[default]
    Agent,
}

impl SlotAuth {
    /// The auth of a slot saved before #489, when the launcher could only
    /// log in by password: whatever `save_password` said, Launch always
    /// built password auth.
    fn legacy() -> Self {
        Self::Password
    }

    /// The `auth = { type = "…" }` name used by `config.toml` and the host
    /// list import/export.
    fn type_name(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Key => "key",
            Self::Agent => "agent",
        }
    }
}

/// SSH connection details from the GUI.
///
/// The password is NEVER serialized — it goes through the OS credential store.
/// So does a key passphrase, which is not even carried here: the session
/// reads it from the store under [`filar_core::ssh_key_passphrase_name`].
#[derive(Clone, Serialize, Deserialize)]
pub struct SshConnection {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Password — NEVER written to disk.
    #[serde(skip, default)]
    pub password: String,
    /// Login method (#489). A handoff file written before it had none and
    /// was always password login.
    #[serde(default = "SlotAuth::legacy")]
    pub auth: SlotAuth,
    /// Key file for [`SlotAuth::Key`]; `None` = the default key
    /// (`~/.ssh/id_ed25519`, then `id_rsa`). Not a secret.
    #[serde(default)]
    pub key_path: Option<std::path::PathBuf>,
    /// Slot index for saving/loading the password from the OS credential store.
    /// Not a secret — must be persisted so resume picks the correct keyring entry.
    #[serde(default)]
    pub slot: usize,
    /// Optional alias for the slot (empty → `SSH{slot+1}`). Not a secret —
    /// persisted so GUI→TUI handoff can rebuild the keyring key via
    /// [`filar_core::ssh_cred_name`].
    #[serde(default)]
    pub alias: String,
    /// Tags of the target the launcher connected with (#413). Not a secret —
    /// persisted so the TUI can show them in the status bar.
    #[serde(default)]
    pub tags: Vec<String>,
}

// ---------------------------------------------------------------------------
// Pending launch — used when GUI runs as a subprocess
// ---------------------------------------------------------------------------

fn pending_launch_path() -> Option<std::path::PathBuf> {
    let base = filar_core::session::default_base_dir().ok()?;
    Some(base.join("filar").join("pending_launch.json"))
}

pub fn save_pending_launch(cfg: &LaunchConfig) {
    if let Some(p) = pending_launch_path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(data) = serde_json::to_string(cfg) {
            let _ = std::fs::write(p, data);
        }
    }
}

pub fn load_pending_launch() -> Option<LaunchConfig> {
    let p = pending_launch_path()?;
    if !p.exists() {
        return None;
    }
    let data = std::fs::read_to_string(&p).ok()?;

    // Check for old-format files that still contain plaintext secrets.
    // Users upgrading from 0.6.x may have these on disk; delete them
    // and return None so the GUI re-launches with the new clean format.
    if data.contains("\"api_key\":") || data.contains("\"password\":") {
        let _ = std::fs::remove_file(&p);
        tracing::info!("deleted old-format pending_launch.json with plaintext secrets");
        return None;
    }

    let _ = std::fs::remove_file(&p);
    serde_json::from_str(&data).ok()
}

// ---------------------------------------------------------------------------
// Settings — saved between launches (NO secrets, only non-sensitive data)
// ---------------------------------------------------------------------------

/// A saved SSH profile (host/port/user only — NO password).
#[derive(Serialize, Deserialize, Default, Clone)]
struct SshProfile {
    host: String,
    port: String,
    user: String,
    /// Optional alias shown in the target selector instead of `SSHn`.
    #[serde(default)]
    alias: String,
    /// Comma-separated free-form tags (e.g. `"prod, web"`) — shown in the
    /// TUI status bar and usable for per-tag policies (#413).
    #[serde(default)]
    tags: String,
    /// Whether the user checked "Save password" for this slot.
    #[serde(default)]
    save_password: bool,
    /// Login method (#489). `None` in files saved before it: those slots
    /// migrate to [`SlotAuth::legacy`] on load.
    #[serde(default)]
    auth: Option<SlotAuth>,
    /// Key file for key login; empty = the default key. Not a secret.
    #[serde(default)]
    key_path: String,
    /// Whether the user checked "Save passphrase" for the key (#489).
    #[serde(default)]
    save_passphrase: bool,
}

/// Persistent settings saved between launches.
#[derive(Serialize, Deserialize, Default)]
struct Settings {
    model: String,
    api_base_url: String,
    #[serde(default)]
    ssh_profiles: Vec<SshProfile>,
    /// Kubernetes targets as last saved by the launcher. These contain only
    /// target metadata, never kubeconfig contents or credentials.
    #[serde(default)]
    kube_profiles: Vec<filar_core::KubeCluster>,
    /// Name of the last selected cluster; `None` restores `last_ssh` instead.
    #[serde(default)]
    last_kube: Option<String>,
    /// SSH host-list format version (#411). Absent in pre-#411 files, which
    /// is what triggers the one-time migration in [`Settings::load`].
    #[serde(default)]
    ssh_list_version: u32,
    /// Last selected SSH target: 1 + its position in `ssh_profiles`
    /// (0 = Local). Pre-#411 files store the raw slot index here; the
    /// one-time migration re-encodes it (#411).
    #[serde(default)]
    last_ssh: usize,
    #[serde(default)]
    temperature: String,
    #[serde(default)]
    extra_body: String,
    /// Named LLM profiles (for Models tab).
    #[serde(default)]
    profiles: Vec<filar_core::LlmProfile>,
    /// Index of the default (last-selected) profile.
    #[serde(default)]
    selected_profile: usize,
    /// Directory for Ctrl+S session exports (`None` = CWD).
    #[serde(default)]
    save_dir: Option<std::path::PathBuf>,
    /// Optional LLM profile name for the command arbiter (`None` = session profile).
    #[serde(default)]
    arbiter_profile: Option<String>,
}

impl Settings {
    fn path() -> Option<std::path::PathBuf> {
        let base = filar_core::session::default_base_dir().ok()?;
        Some(base.join("filar").join("settings.json"))
    }

    fn load() -> Self {
        Self::load_from(Self::path())
    }

    /// Load from an explicit path (tests pass a temp file; production uses
    /// [`Self::path`]).
    ///
    /// A corrupt or unreadable file falls back to `Default` *in memory only*
    /// and the migration save is skipped for it: a parse failure would
    /// otherwise read as "version 0, empty list" and overwrite the file —
    /// the only copy of the host list and LLM profiles — with defaults.
    fn load_from(path: Option<std::path::PathBuf>) -> Self {
        let parsed = path
            .as_ref()
            .filter(|p| p.exists())
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|data| serde_json::from_str::<Self>(&data).ok());
        let parsed_ok = parsed.is_some();
        let mut settings = parsed.unwrap_or_default();
        if parsed_ok && settings.apply_ssh_list_migration() {
            // Persist right away so the migration happens once, not on every
            // start (the same pattern as the profile-dedup repair in
            // `run_launcher`). Only a successfully parsed file is rewritten.
            if let Some(p) = path.as_ref() {
                settings.save_to(p);
            }
        }
        settings
    }

    /// Bring a loaded host list up to the current format (#411).
    ///
    /// Returns `true` when the settings file must be re-saved: the version
    /// marker itself is the durable part — a repeated alias pass is only ever
    /// wrong to run, never wrong to skip. Also re-encodes the pre-#411
    /// `last_ssh` slot index ([`migrate_last_ssh`]).
    fn apply_ssh_list_migration(&mut self) -> bool {
        if self.ssh_list_version >= SSH_LIST_VERSION {
            return false;
        }
        self.last_ssh = migrate_last_ssh(self.last_ssh, &self.ssh_profiles);
        let migrated = migrate_ssh_profiles(&mut self.ssh_profiles);
        self.ssh_list_version = SSH_LIST_VERSION;
        tracing::info!(migrated, "SSH host list migrated to the open-ended format");
        true
    }

    fn save(&self) {
        if let Some(p) = Self::path() {
            self.save_to(&p);
        }
    }

    /// Write to an explicit path; the parent directory is created first.
    fn save_to(&self, path: &std::path::Path) {
        // Ensure parent directory exists before writing.
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(data) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, data);
        }
    }
}

// ---------------------------------------------------------------------------
// SSH target merge
// ---------------------------------------------------------------------------

/// Clean one tag: strip control characters and surrounding whitespace (#413).
///
/// Control characters are filtered here and again at the TUI render sink:
/// the tags segment reaches the terminal verbatim, and a launcher value must
/// not be able to inject escape sequences.
fn clean_tag(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Split the launcher's comma-separated tag field into tags (#413).
///
/// Empty items are dropped; order is preserved.
fn parse_tags(raw: &str) -> Vec<String> {
    raw.split(',').map(clean_tag).filter(|t| !t.is_empty()).collect()
}

/// The key file typed in a slot: `None` for a blank field (the default key).
fn slot_key_path(key_path: &str) -> Option<std::path::PathBuf> {
    let trimmed = key_path.trim();
    (!trimmed.is_empty()).then(|| std::path::PathBuf::from(trimmed))
}

/// The secret-free [`filar_core::SshAuth`] of a launcher slot (#489). The
/// password and passphrase stay in the OS credential store; the session
/// resolves them by target name.
fn slot_ssh_auth(auth: SlotAuth, key_path: &str) -> filar_core::SshAuth {
    match auth {
        SlotAuth::Password => filar_core::SshAuth::Password { password: None },
        SlotAuth::Key => filar_core::SshAuth::Key {
            path: slot_key_path(key_path),
            passphrase: None,
        },
        SlotAuth::Agent => filar_core::SshAuth::Agent,
    }
}

/// Build the launcher-owned part of the SSH target list from its profiles.
///
/// A full rebuild of the launcher's own records: each non-empty profile
/// produces one `SshTarget`, empty slots are skipped, and nothing of the
/// previous launcher list survives — renaming an alias or clearing a host
/// must drop the stale entry (#222).
///
/// Manual `[[ssh_targets]]` entries live in `config.toml` and are merged on
/// top by [`merge_manual_ssh_targets`] (#412).
fn build_ssh_targets_from_profiles(profiles: &[SshProfile]) -> Vec<filar_core::SshTarget> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut targets: Vec<filar_core::SshTarget> = Vec::new();
    for (i, profile) in profiles.iter().enumerate() {
        if profile.host.is_empty() { continue; }
        let name = filar_core::ssh_target_display_name(i, &profile.alias);
        if seen.contains(&name) { continue; }
        seen.insert(name.clone());
        let port: u16 = profile.port.parse().unwrap_or_else(|_| {
            tracing::warn!(port = %profile.port, slot = i + 1, "invalid SSH port — using 22");
            22
        });
        let port = if port == 0 { 22 } else { port };
        targets.push(filar_core::SshTarget {
            name,
            host: profile.host.clone(),
            port,
            user: profile.user.clone(),
            auth: slot_ssh_auth(
                profile.auth.unwrap_or_else(SlotAuth::legacy),
                &profile.key_path,
            ),
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: parse_tags(&profile.tags),
        });
    }
    targets
}

/// Merge the launcher's rebuilt targets with the manual `[[ssh_targets]]`
/// entries from `config.toml` (#412).
///
/// The launcher owns its profiles and nothing else: its targets are rebuilt
/// from settings on every launch ([`build_ssh_targets_from_profiles`]), while
/// manual entries pass through untouched — in `config.toml` order, after the
/// launcher's. That way `config.toml`, which may be generated by a script or
/// kept in git, stops losing hosts the moment the GUI is used as the entry
/// point.
///
/// A manual entry whose name equals a launcher target's is dropped: the
/// keyring lookup is keyed by target name (`ssh_target:{name}`), and the
/// entry the user configured in the GUI is the one that connects.
fn merge_manual_ssh_targets(
    launcher: Vec<filar_core::SshTarget>,
    manual: &[filar_core::SshTarget],
) -> Vec<filar_core::SshTarget> {
    let mut merged = launcher;
    for target in manual {
        if merged.iter().any(|t| t.name == target.name) {
            continue;
        }
        merged.push(target.clone());
    }
    merged
}

/// Drop passwords from the launcher's copy of the manual `[[ssh_targets]]`
/// (#412).
///
/// `pending_launch.json` is a plain-text handoff and must never carry
/// secrets (#255) — [`load_pending_launch`] even refuses a file that
/// contains a `"password"` key. A password hand-written into `config.toml`
/// stays in the user's file, but it is not copied into the launch payload:
/// the entry keeps its `Password` auth with the value removed, so the
/// session resolves the credential from the keyring or the password prompt,
/// exactly like a launcher target.
fn strip_manual_ssh_passwords(targets: &[filar_core::SshTarget]) -> Vec<filar_core::SshTarget> {
    targets
        .iter()
        .cloned()
        .map(|mut target| {
            if let filar_core::SshAuth::Password { .. } = target.auth {
                target.auth = filar_core::SshAuth::Password { password: None };
            }
            target
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Host list import (#416)
// ---------------------------------------------------------------------------

/// How an import resolves a name that already exists in the host list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CollisionPolicy {
    /// Keep the existing host, drop the imported one.
    Skip,
    /// Replace the existing entry in place: connection fields, tags, and
    /// — when the file carries one — the auth type (#417).
    Overwrite,
    /// Import under a free `name-N` alias.
    Rename,
}

/// Counters of one applied import, for the launcher's status line.
#[derive(Debug, Default, PartialEq, Eq)]
struct ImportOutcome {
    added: usize,
    overwritten: usize,
    renamed: usize,
    skipped: usize,
    kube_skipped: usize,
}

/// The outcome of staging an import file (#416).
#[derive(Debug)]
enum ImportStaged {
    /// No collisions: the rows were already applied (the policy is a no-op
    /// when nothing collides).
    Applied(ImportOutcome),
    /// Colliding names found — the user must pick a policy first.
    NeedsDecision {
        rows: Vec<ImportRow>,
        collisions: Vec<String>,
        kube_skipped: usize,
    },
}

/// The login method an import file gave a host (#417, #489).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportAuth {
    kind: SlotAuth,
    /// The key `path` of `type = "key"`; empty = the default key.
    key_path: String,
}

/// One parsed import row: the candidate slot plus the auth the file
/// specified, if any (#417).
#[derive(Debug)]
struct ImportRow {
    slot: SshSlot,
    /// `None` — the file did not say, so an overwrite keeps the existing
    /// host's auth.
    auth: Option<ImportAuth>,
}

/// Clean a list of imported tags like the launcher's own field does (#413).
fn clean_tags(tags: &[String]) -> Vec<String> {
    tags.iter()
        .map(|t| clean_tag(t))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Build one launcher row from an imported entry, validating it.
///
/// `where_` labels the offending entry in error messages (`line 3`,
/// `host entry #2`). The alias is stored in the same truncated form
/// [`SshSlot::to_profile`] persists, so collision checks and the 32-char
/// uniqueness rule ([`LauncherApp::validate_ssh_slots`]) see exactly what
/// would be saved. `auth` is the file's auth, if it had one (#417); a new
/// host without one gets the default, agent login (#489).
fn make_import_slot(
    where_: &str,
    name: &str,
    host: &str,
    port: u16,
    user: &str,
    tags: &[String],
    auth: Option<&ImportAuth>,
) -> Result<SshSlot, String> {
    // The alias is rendered in the TUI status bar verbatim; `clean_tag`
    // keeps imported control characters out, like the tag fields do
    // (#416 review).
    let alias: String = clean_tag(name).chars().take(32).collect();
    if alias.is_empty() {
        return Err(format!("{where_}: name must not be empty"));
    }
    let host = host.trim();
    if host.is_empty() {
        return Err(format!("{where_}: host must not be empty"));
    }
    if port == 0 {
        return Err(format!("{where_}: invalid port 0"));
    }
    Ok(SshSlot {
        host: host.to_string(),
        port: port.to_string(),
        user: user.trim().to_string(),
        alias,
        tags: clean_tags(tags).join(", "),
        auth: auth.map(|a| a.kind).unwrap_or_default(),
        key_path: auth.map(|a| a.key_path.clone()).unwrap_or_default(),
        ..SshSlot::blank()
    })
}

/// A duplicate alias would silently hide one of two hosts on launch
/// (`validate_ssh_slots` refuses it), so the import file is rejected as a
/// whole rather than half-applied (#416).
fn ensure_unique_aliases(rows: &[ImportRow]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        if !seen.insert(row.slot.alias.clone()) {
            return Err(format!(
                "duplicate host name \"{}\" in the import file",
                row.slot.alias
            ));
        }
    }
    Ok(())
}

/// Parse a TOML host list — the same `[[ssh_targets]]` shape `config.toml`
/// uses. Unknown keys (`host_key_policy`, other sections) are ignored.
///
/// `auth` contributes its `type` (#417) and, for `key`, the key file `path`
/// (#489) — a location, not a secret. An inline `password` is never read:
/// secrets stay in the keyring (invariant #3).
#[cfg(test)]
fn parse_import_toml(text: &str) -> Result<Vec<ImportRow>, String> {
    Ok(parse_import_toml_details(text)?.rows)
}

struct ParsedImport {
    rows: Vec<ImportRow>,
    kube_skipped: usize,
}

fn parse_import_toml_details(text: &str) -> Result<ParsedImport, String> {
    #[derive(serde::Deserialize)]
    struct File {
        #[serde(default)]
        ssh_targets: Vec<Entry>,
        #[serde(default)]
        kube_clusters: Vec<serde::de::IgnoredAny>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
        host: String,
        #[serde(default = "default_import_port")]
        port: u16,
        #[serde(default)]
        user: String,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        auth: Option<Auth>,
    }
    /// The config's `auth = { type = "…" }` table. A `password` field is
    /// not declared, so it is dropped unread (invariant #3).
    #[derive(serde::Deserialize)]
    struct Auth {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        path: Option<String>,
    }
    fn default_import_port() -> u16 {
        22
    }

    let file: File = toml::from_str(text).map_err(|e| format!("not valid TOML: {e}"))?;
    if file.ssh_targets.is_empty() && file.kube_clusters.is_empty() {
        return Err("no [[ssh_targets]] or [[kube_clusters]] entries found".to_string());
    }
    let mut rows = Vec::with_capacity(file.ssh_targets.len());
    for (i, entry) in file.ssh_targets.iter().enumerate() {
        let where_ = format!("host entry #{}", i + 1);
        let auth = match entry.auth.as_ref() {
            None => None,
            Some(a) => {
                let kind = match a.kind.as_str() {
                    "password" => SlotAuth::Password,
                    "key" => SlotAuth::Key,
                    "agent" => SlotAuth::Agent,
                    other => return Err(format!("{where_}: unknown auth type \"{other}\"")),
                };
                let key_path = match kind {
                    SlotAuth::Key => a.path.as_deref().unwrap_or("").trim().to_string(),
                    _ => String::new(),
                };
                Some(ImportAuth { kind, key_path })
            }
        };
        rows.push(ImportRow {
            slot: make_import_slot(
                &where_,
                &entry.name,
                &entry.host,
                entry.port,
                &entry.user,
                &entry.tags,
                auth.as_ref(),
            )?,
            auth,
        });
    }
    ensure_unique_aliases(&rows)?;
    Ok(ParsedImport {
        rows,
        kube_skipped: file.kube_clusters.len(),
    })
}

/// Split CSV text into rows of fields (RFC 4180: quoted fields, doubled
/// quotes inside them, `\n` or `\r\n` line endings). A leading UTF-8 BOM is
/// dropped. An unterminated quoted field is an error, so a malformed
/// inventory cannot be half-read silently.
fn split_csv_rows(text: &str) -> Result<Vec<Vec<String>>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => in_quotes = false,
                other => field.push(other),
            }
        } else {
            match c {
                '"' => in_quotes = true,
                ',' => row.push(std::mem::take(&mut field)),
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                other => field.push(other),
            }
        }
    }
    if in_quotes {
        return Err("unterminated quoted field".to_string());
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

/// Parse a CSV host list for foreign inventories (#416): a header row with
/// `name` and `host` columns (case-insensitive, any order), optional `port`,
/// `user` and `tags` columns. Tags are `;`-separated — `,` is the CSV
/// separator itself. Auth types are a TOML-only field (#417); CSV rows
/// default to agent login (#489).
fn parse_import_csv(text: &str) -> Result<Vec<ImportRow>, String> {
    let all_rows = split_csv_rows(text)?;
    let is_blank = |r: &Vec<String>| r.len() == 1 && r[0].trim().is_empty();
    // The header is the first non-blank row. Blank lines keep their place in
    // the numbering below, so an error carries the file's own line number
    // even when the file has gaps (#416 review).
    let header_idx = all_rows
        .iter()
        .position(|r| !is_blank(r))
        .ok_or("empty CSV file")?;
    let header = &all_rows[header_idx];
    let column = |name: &str| header.iter().position(|h| h.trim().eq_ignore_ascii_case(name));
    let name_col = column("name").ok_or("CSV header must include a \"name\" column")?;
    let host_col = column("host").ok_or("CSV header must include a \"host\" column")?;
    let port_col = column("port");
    let user_col = column("user");
    let tags_col = column("tags");

    let mut out = Vec::new();
    for (idx, row) in all_rows.iter().enumerate().skip(header_idx + 1) {
        if is_blank(row) {
            continue;
        }
        // 1-based: the number the user's editor shows.
        let line = idx + 1;
        let field = |col: Option<usize>| {
            col.and_then(|c| row.get(c)).map(String::as_str).unwrap_or("")
        };
        let port = match field(port_col).trim() {
            "" => 22,
            v => v
                .parse::<u16>()
                .map_err(|_| format!("line {line}: invalid port \"{v}\""))?,
        };
        let tags: Vec<String> = field(tags_col).split(';').map(str::to_string).collect();
        out.push(ImportRow {
            slot: make_import_slot(
                &format!("line {line}"),
                field(Some(name_col)),
                field(Some(host_col)),
                port,
                field(user_col),
                &tags,
                None,
            )?,
            auth: None,
        });
    }
    ensure_unique_aliases(&out)?;
    Ok(out)
}

/// Read and parse an import file. The format follows the extension: `.csv`
/// → CSV, anything else → TOML (#416). Nothing is applied here — a parse
/// failure leaves every existing host untouched.
fn parse_import_file(path: &std::path::Path) -> Result<ParsedImport, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let is_csv = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv"));
    if is_csv {
        Ok(ParsedImport {
            rows: parse_import_csv(&text)?,
            kube_skipped: 0,
        })
    } else {
        parse_import_toml_details(&text)
    }
}

/// Imported names that already belong to a persisted host. Blank scratch
/// rows do not count: they are dropped before anything is saved (#411), so
/// an alias typed into one is not a name on disk yet.
fn find_import_collisions(existing: &[SshSlot], imported: &[ImportRow]) -> Vec<String> {
    let mut collisions = Vec::new();
    for row in imported {
        let collides = existing
            .iter()
            .any(|e| !e.host.trim().is_empty() && e.alias == row.slot.alias);
        if collides && !collisions.contains(&row.slot.alias) {
            collisions.push(row.slot.alias.clone());
        }
    }
    collisions
}

/// First free `{base}-N` name not held by a persisted host, kept within the
/// 32-char stored alias limit.
fn unique_alias(existing: &[SshSlot], base: &str) -> String {
    let mut n = 2u32;
    loop {
        let suffix = format!("-{n}");
        let stem: String = base
            .chars()
            .take(32usize.saturating_sub(suffix.chars().count()))
            .collect();
        let candidate = format!("{stem}{suffix}");
        if !existing
            .iter()
            .any(|s| !s.host.trim().is_empty() && s.alias == candidate)
        {
            return candidate;
        }
        n += 1;
    }
}

/// Apply parsed rows to the launcher's host list under the chosen policy.
///
/// The policy only affects colliding rows; fresh names are appended.
/// Overwrite replaces the connection fields in place. The file's auth wins
/// when it carries one; without it the host keeps its own (#417, #489).
/// A saved password or key passphrase survives only while it still belongs
/// to the host: same identity (host, port, user), the same login method,
/// and for a passphrase the same key file — a credential of another
/// machine or another key must not linger (#416/#417 reviews).
fn apply_import(
    existing: &mut Vec<SshSlot>,
    imported: Vec<ImportRow>,
    policy: CollisionPolicy,
) -> ImportOutcome {
    let mut outcome = ImportOutcome::default();
    for row in imported {
        let mut candidate = row.slot;
        let collision = existing
            .iter()
            .position(|e| !e.host.trim().is_empty() && e.alias == candidate.alias);
        match (collision, policy) {
            (None, _) => {
                outcome.added += 1;
                existing.push(candidate);
            }
            (Some(_), CollisionPolicy::Skip) => outcome.skipped += 1,
            (Some(i), CollisionPolicy::Overwrite) => {
                let slot = &mut existing[i];
                let identity_changed = slot.host.trim() != candidate.host.trim()
                    || slot.port.trim() != candidate.port.trim()
                    || slot.user.trim() != candidate.user.trim();
                let (auth, key_path) = match row.auth {
                    Some(a) => (a.kind, a.key_path),
                    None => (slot.auth, slot.key_path.clone()),
                };
                // The launch path deletes the keyring entry of a cleared
                // credential, so a secret for another machine does not
                // silently follow the alias (and TOFU may not warn).
                if identity_changed || auth != SlotAuth::Password {
                    slot.password.clear();
                    slot.save_password = false;
                }
                if identity_changed || auth != SlotAuth::Key || key_path.trim() != slot.key_path.trim() {
                    slot.passphrase.clear();
                    slot.save_passphrase = false;
                }
                slot.auth = auth;
                slot.key_path = key_path;
                slot.host = candidate.host;
                slot.port = candidate.port;
                slot.user = candidate.user;
                slot.tags = candidate.tags;
                outcome.overwritten += 1;
            }
            (Some(_), CollisionPolicy::Rename) => {
                candidate.alias = unique_alias(existing, &candidate.alias);
                outcome.renamed += 1;
                existing.push(candidate);
            }
        }
    }
    outcome
}

/// Parse an import file and either apply it (no collisions) or hand the
/// rows back for the user's collision choice (#416). Mutates nothing when
/// the file cannot be parsed.
fn stage_import(slots: &mut Vec<SshSlot>, path: &std::path::Path) -> Result<ImportStaged, String> {
    let ParsedImport { rows, kube_skipped } = parse_import_file(path)?;
    let collisions = find_import_collisions(slots, &rows);
    if collisions.is_empty() {
        let mut outcome = apply_import(slots, rows, CollisionPolicy::Skip);
        outcome.kube_skipped = kube_skipped;
        Ok(ImportStaged::Applied(outcome))
    } else {
        Ok(ImportStaged::NeedsDecision {
            rows,
            collisions,
            kube_skipped,
        })
    }
}

/// One-line import result for the launcher (#416).
fn import_status_line(outcome: &ImportOutcome) -> String {
    let mut line = format!(
        "Import: {} added, {} overwritten, {} renamed, {} skipped",
        outcome.added, outcome.overwritten, outcome.renamed, outcome.skipped
    );
    if outcome.kube_skipped > 0 {
        line.push_str(&format!("; {} Kubernetes cluster(s) skipped", outcome.kube_skipped));
    }
    line
}

fn export_status_line(count: usize, kube_skipped: usize, path: &std::path::Path) -> String {
    let mut line = format!("Export: {count} hosts → {}", path.display());
    if kube_skipped > 0 {
        line.push_str(&format!("; {kube_skipped} Kubernetes cluster(s) skipped"));
    }
    line
}

/// Serialize a host list to the import format (#417) — one `[[ssh_targets]]`
/// entry per host, shaped exactly like the launcher's `Import…` and
/// `config.toml` read it, so the file can be committed, shared, and
/// imported back as-is.
///
/// Secrets are never written (invariant #3): the auth block carries its
/// `type` and, for key login, the key file `path` (#489) — a location, not
/// a key. Passwords and passphrases have no representation in the format.
fn export_hosts_toml(slots: &[&SshSlot]) -> Result<String, String> {
    #[derive(serde::Serialize)]
    struct File {
        ssh_targets: Vec<Entry>,
    }
    #[derive(serde::Serialize)]
    struct Entry {
        name: String,
        host: String,
        port: u16,
        user: String,
        tags: Vec<String>,
        auth: Auth,
    }
    #[derive(serde::Serialize)]
    struct Auth {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    }
    let file = File {
        ssh_targets: slots
            .iter()
            .enumerate()
            .map(|(i, slot)| {
                let port = slot.port.trim().parse::<u16>().unwrap_or(22);
                Entry {
                    name: filar_core::ssh_target_display_name(i, &slot.alias),
                    host: slot.host.trim().to_string(),
                    port: if port == 0 { 22 } else { port },
                    user: slot.user.trim().to_string(),
                    tags: parse_tags(&slot.tags),
                    auth: Auth {
                        kind: slot.auth.type_name(),
                        path: match slot.auth {
                            SlotAuth::Key => slot_key_path(&slot.key_path)
                                .map(|p| p.to_string_lossy().into_owned()),
                            _ => None,
                        },
                    },
                }
            })
            .collect(),
    };
    let body = toml::to_string(&file).map_err(|e| format!("cannot serialize host list: {e}"))?;
    Ok(format!(
        "# Filar host list — addresses, ports, users, tags and login methods.\n\
         # No passwords, passphrases or keys; key login lists the key file path.\n\
         # Import it back with the launcher's \"Import…\" button.\n\
         {body}"
    ))
}

/// Resolve the `config.toml` path Launch will write (#740): the same file
/// [`filar_core::Config::default_path`] resolves for the next read
/// (`FILAR_CONFIG` → local `./config.toml` → appdata → exe dir). When no
/// file is active anywhere, fall back to `{OS data dir}/filar/config.toml`
/// — the historical write location.
///
/// Split from [`config_write_path`] so the fallback is testable without
/// touching the process environment.
fn resolve_config_write_path(active: Option<std::path::PathBuf>) -> Result<std::path::PathBuf, String> {
    match active {
        Some(path) => Ok(path),
        None => {
            let base = filar_core::default_base_dir()
                .map_err(|e| format!("config directory unavailable: {e}"))?;
            Ok(base.join("filar").join("config.toml"))
        }
    }
}

/// The file [`save_config_toml`] writes to, honouring the read priority.
fn config_write_path() -> Result<std::path::PathBuf, String> {
    resolve_config_write_path(filar_core::Config::default_path())
}

/// Write the `[llm]` settings and the launcher-owned sections to the
/// `config.toml` the next launch will read (#740), so `filar` invoked
/// without the GUI launcher still picks them up.
///
/// If a `config.toml` already exists, unrelated sections are preserved.
fn save_config_toml(
    settings: &Settings,
    host_groups: &[filar_core::HostGroup],
    risk_scorer: Option<&filar_core::RiskScorerConfig>,
    log_sources: &[filar_core::LogSourceConfig],
    secret_provider: Option<&filar_core::SecretProviderConfig>,
    audit: &filar_core::AuditConfig,
) -> Result<(), String> {
    let path = config_write_path()?;
    save_config_toml_to(&path, settings, host_groups, risk_scorer, log_sources, secret_provider, audit)
}

/// [`save_config_toml`] against an explicit path — the testable core.
fn save_config_toml_to(
    path: &std::path::Path,
    settings: &Settings,
    host_groups: &[filar_core::HostGroup],
    risk_scorer: Option<&filar_core::RiskScorerConfig>,
    log_sources: &[filar_core::LogSourceConfig],
    secret_provider: Option<&filar_core::SecretProviderConfig>,
    audit: &filar_core::AuditConfig,
) -> Result<(), String> {
    // Load existing config to preserve non-LLM sections.
    let mut config: filar_core::Config = if path.exists() {
        match filar_core::Config::load(&path) {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "config.toml exists but is invalid, not overwriting");
                return Err(format!("config.toml exists but is invalid, not overwriting: {e}"));
            }
        }
    } else {
        filar_core::Config::default()
    };

    // Update primary LLM section (backward compat) only. Launch-specific
    // data (profiles, ssh_targets, save_dir) is passed to the TUI via
    // `pending_launch.json` (#255) — no longer duplicated into config.toml.
    if !settings.model.is_empty() {
        config.llm.model = settings.model.clone();
    }
    if !settings.api_base_url.is_empty() {
        config.llm.api_base_url = settings.api_base_url.clone();
    }
    if !settings.temperature.is_empty() {
        config.llm.temperature = settings.temperature.parse().ok();
    }
    if !settings.extra_body.is_empty() {
        config.llm.extra_body = serde_json::from_str(&settings.extra_body).ok();
    }
    config.arbiter_profile = settings.arbiter_profile.clone();
    // `[[host_groups]]` is written too (#418): the Groups tab owns the
    // definitions, so the section is replaced wholesale — a removed group
    // must stay removed. The launch-specific sections (llm_profiles,
    // ssh_targets, save_dir) are intentionally left untouched: the GUI
    // passes them via `pending_launch.json` (#255) and must NOT clear them,
    // because direct-TUI launches read them from config.toml as fallback.
    config.host_groups = host_groups.to_vec();
    // The launcher owns `[[kube_clusters]]` too (#566): replace the section
    // wholesale so a removed cluster stays removed. Only target metadata is
    // written; kubeconfig contents and credentials never enter this object.
    config.kube_clusters = settings.kube_profiles.clone();
    // `[risk_scorer]` likewise (#552): the launcher owns it, switched off =
    // no section. Never a key — only `key_env`.
    config.risk_scorer = risk_scorer.cloned();
    // `[[log_sources]]` likewise (#584): the Logs tab owns them; keys are
    // only named (`key_env`), never written.
    config.log_sources = log_sources.to_vec();
    // `[secret_provider]` likewise (#695): the Secrets tab owns it, switched
    // off = no section. Only references and entry names — never a secret.
    config.secret_provider = secret_provider.cloned();
    // `[audit]` likewise (#699): the launcher owns the on/off switch and the
    // directory; the section holds no secret. Written even when disabled so
    // an explicit "off" survives the next save.
    config.audit = audit.clone();

    // The active file may sit in a directory that does not exist yet
    // (FILAR_CONFIG pointing at a fresh path); a bare file name has no
    // parent to create.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(path = %parent.display(), error = %e, "failed to create config directory");
            return Err(format!("failed to create config directory: {e}"));
        }
    }
    match toml::to_string_pretty(&config) {
        Ok(data) => {
            // Atomic replace (#740 review): a partial in-place write (full
            // disk, I/O error) would leave a truncated config the next save
            // cannot parse — and the destination may now be the user's only
            // copy (FILAR_CONFIG / local ./config.toml). Write beside it,
            // then rename over it.
            let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
            // Resolve the file itself when it exists: a symlinked
            // config.toml must keep pointing at its target — renaming over
            // the link would replace it with a regular file (#740 review).
            // A fresh path keeps the directory canonicalized so a symlinked
            // parent still lands in the right place.
            let target = if path.exists() {
                std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
            } else {
                match dir {
                    Some(d) => {
                        let cd = std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf());
                        path.file_name().map(|n| cd.join(n)).unwrap_or_else(|| path.to_path_buf())
                    }
                    None => path.to_path_buf(),
                }
            };
            let file_name = path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "config.toml".to_string());
            // Pid suffix: two concurrent launchers must not share one temp.
            let tmp = target.with_file_name(format!("{file_name}.filar-tmp-{}", std::process::id()));
            // create_new refuses a pre-existing name — a planted symlink
            // must not be followed. On Unix the temp starts owner-only:
            // the user-owned config is treated as sensitive regardless of
            // its contents (#740 review).
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = match opts.open(&tmp) {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!(path = %tmp.display(), error = %e, "failed to create config.toml temp file");
                    return Err(format!("failed to save config.toml: {e}"));
                }
            };
            if let Err(e) = std::io::Write::write_all(&mut file, data.as_bytes()) {
                drop(file);
                let _ = std::fs::remove_file(&tmp);
                tracing::warn!(path = %tmp.display(), error = %e, "failed to write config.toml temp file");
                return Err(format!("failed to save config.toml: {e}"));
            }
            drop(file);
            // Keep the destination's permissions when the FS allows it.
            // Best effort: the temp is created owner-only on Unix, so a
            // failed chmod can only leave group/other access equal or
            // more restrictive — never wider. FAT/exFAT and foreign-owned
            // files reject chmod; failing the save there would be a
            // regression (#740 review).
            if let Ok(meta) = std::fs::metadata(&target) {
                if let Err(e) = std::fs::set_permissions(&tmp, meta.permissions()) {
                    tracing::warn!(path = %tmp.display(), error = %e, "failed to copy config.toml permissions to temp");
                }
            }
            if let Err(e) = std::fs::rename(&tmp, &target) {
                // On Windows the rename fails while another process holds
                // the destination open (an editor). The original file is
                // untouched; the launcher state is preserved so the user
                // can retry.
                let _ = std::fs::remove_file(&tmp);
                tracing::warn!(path = %target.display(), error = %e, "failed to replace config.toml");
                return Err(format!("failed to save config.toml: {e}"));
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to serialize config.toml");
            return Err(format!("failed to serialize config.toml: {e}"));
        }
    }
    Ok(())
}

/// Refuse the save when the resolved write destination moved since the
/// launcher started (#740 review): the drafts were loaded from the startup
/// file, and writing them into a different file would clobber that file's
/// launcher-owned sections while the panel still shows the old path.
fn ensure_config_destination(expected: &std::path::Path) -> Result<(), String> {
    let now = config_write_path()?;
    if same_config_path(&now, expected) {
        Ok(())
    } else {
        Err(format!(
            "config destination changed since the launcher started: {} -> {} — restart the launcher to reload",
            expected.display(),
            now.display()
        ))
    }
}

/// Path equality that survives Windows case differences (`C:\…` vs `c:\…`):
/// canonicalize both when they exist, fall back to literal equality for
/// fresh paths that cannot be resolved yet (#740 review).
fn same_config_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

// ---------------------------------------------------------------------------
// LauncherApp
// ---------------------------------------------------------------------------

/// Editable Kubernetes target. Only the kubeconfig path is held here; its
/// contents and credentials are read by the transport when needed.
#[derive(Clone, Debug)]
struct KubeSlot {
    id: u64,
    name: String,
    kubeconfig: String,
    context: String,
    contexts: Vec<String>,
    contexts_loaded_for: Option<String>,
    context_error: String,
    namespaces: String,
    default_namespace: String,
    timeout: String,
    tags: String,
    /// `reveal_configmaps` (#573), comma-separated `namespace/name`.
    reveal_configmaps: String,
    /// `reveal_env` (#573), comma-separated `namespace/pod/VARIABLE`.
    reveal_env: String,
    /// `debug_images` (#576, #618), comma-separated image references.
    debug_images: String,
    /// `diagnostic_ports` (#578, #618), comma-separated ports, as typed.
    diagnostic_ports: String,
    check_status: String,
    check_in_flight: bool,
}

impl KubeSlot {
    fn blank(id: u64) -> Self {
        Self {
            id,
            name: String::new(),
            kubeconfig: String::new(),
            context: String::new(),
            contexts: Vec::new(),
            contexts_loaded_for: None,
            context_error: String::new(),
            namespaces: String::new(),
            default_namespace: String::new(),
            timeout: filar_core::DEFAULT_KUBE_REQUEST_TIMEOUT_SECS.to_string(),
            tags: String::new(),
            reveal_configmaps: String::new(),
            reveal_env: String::new(),
            debug_images: String::new(),
            diagnostic_ports: String::new(),
            check_status: String::new(),
            check_in_flight: false,
        }
    }

    fn from_cluster(id: u64, cluster: &filar_core::KubeCluster) -> Self {
        Self {
            id,
            name: cluster.name.clone(),
            kubeconfig: cluster
                .kubeconfig
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            context: cluster.context.clone(),
            contexts: Vec::new(),
            contexts_loaded_for: None,
            context_error: String::new(),
            namespaces: cluster.namespaces.join(", "),
            default_namespace: cluster.default_namespace.clone().unwrap_or_default(),
            timeout: cluster.request_timeout_secs.to_string(),
            tags: cluster.tags.join(", "),
            reveal_configmaps: cluster.reveal_configmaps.join(", "),
            reveal_env: cluster.reveal_env.join(", "),
            debug_images: cluster.debug_images.join(", "),
            diagnostic_ports: cluster
                .diagnostic_ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            check_status: String::new(),
            check_in_flight: false,
        }
    }

    fn is_blank(&self) -> bool {
        self.name.trim().is_empty()
            && self.kubeconfig.trim().is_empty()
            && self.context.trim().is_empty()
            && self.namespaces.trim().is_empty()
            && self.default_namespace.trim().is_empty()
            && self.tags.trim().is_empty()
            && self.reveal_configmaps.trim().is_empty()
            && self.reveal_env.trim().is_empty()
            && self.debug_images.trim().is_empty()
            && self.diagnostic_ports.trim().is_empty()
    }

    /// `diagnostic_ports` as typed: comma- or space-separated ports 1–65535,
    /// or the first bad entry named with its field (#618).
    fn parse_diagnostic_ports(&self) -> Result<Vec<u16>, String> {
        self.diagnostic_ports
            .split([',', ' '])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| match p.parse::<u16>() {
                Ok(port) if port > 0 => Ok(port),
                _ => Err(format!(
                    "Kubernetes cluster '{}': Diagnostic ports: \"{p}\" is not a port from 1 to 65535",
                    self.name.trim()
                )),
            })
            .collect()
    }

    fn to_cluster(&self) -> Result<filar_core::KubeCluster, String> {
        let timeout = self.timeout.trim().parse::<u64>().map_err(|_| {
            format!(
                "Kubernetes cluster '{}': timeout must be a whole number from 1 to {}",
                self.name.trim(),
                filar_core::MAX_KUBE_REQUEST_TIMEOUT_SECS
            )
        })?;
        let cluster = filar_core::KubeCluster {
            name: self.name.trim().to_string(),
            context: self.context.trim().to_string(),
            kubeconfig: (!self.kubeconfig.trim().is_empty())
                .then(|| std::path::PathBuf::from(self.kubeconfig.trim())),
            namespaces: parse_tags(&self.namespaces),
            default_namespace: (!self.default_namespace.trim().is_empty())
                .then(|| self.default_namespace.trim().to_string()),
            request_timeout_secs: timeout,
            tags: parse_tags(&self.tags),
            reveal_configmaps: split_list(&self.reveal_configmaps),
            reveal_env: split_list(&self.reveal_env),
            debug_images: split_list(&self.debug_images),
            diagnostic_ports: self.parse_diagnostic_ports()?,
        };
        cluster.validate().map_err(|e| e.to_string())?;
        Ok(cluster)
    }

    /// Refresh the drop-down only after the path changes. This is a local file
    /// read; neither context discovery nor rendering contacts the API server.
    fn refresh_contexts(&mut self) {
        let path = self.kubeconfig.trim().to_string();
        if self.contexts_loaded_for.as_deref() == Some(path.as_str()) {
            return;
        }
        let explicit = (!path.is_empty()).then(|| std::path::PathBuf::from(&path));
        match filar_transport::KubeClusterApi::context_names(explicit.as_deref()) {
            Ok(contexts) => {
                self.contexts = contexts;
                self.context_error.clear();
            }
            Err(e) => {
                self.contexts.clear();
                self.context_error = e.to_string();
            }
        }
        self.contexts_loaded_for = Some(path);
    }
}

struct KubeCheckResult {
    slot_id: u64,
    target: filar_core::KubeCluster,
    result: Result<String, String>,
}

/// Perform the launcher's single Kubernetes API request. A namespaced pod
/// list avoids the cluster-wide RBAC fallback and cannot turn into retries.
async fn check_kubernetes_target(target: &filar_core::KubeCluster) -> Result<String, String> {
    let api = filar_transport::KubeClusterApi::connect(target)
        .await
        .map_err(|e| e.to_string())?;
    let namespace = target
        .default_namespace
        .as_deref()
        .or_else(|| target.namespaces.first().map(String::as_str))
        .unwrap_or("default");
    let pods = api
        .list_pods(Some(namespace), None, None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "Available: {} pod(s) in {namespace}",
        pods.len()
    ))
}

struct SshSlot {
    host: String,
    port: String,
    user: String,
    alias: String,
    /// Comma-separated tags as typed in the Tags field (#413).
    tags: String,
    /// Login method (#489).
    auth: SlotAuth,
    password: String,
    save_password: bool,
    /// Key file for key login, as typed; empty = the default key.
    key_path: String,
    /// Passphrase of an encrypted key — held in memory and the OS
    /// credential store only (#489).
    passphrase: String,
    save_passphrase: bool,
}

/// Redacts the password and the key passphrase: `Debug` output can reach a
/// test failure message via `ImportStaged`, and a slot must never print its
/// secrets (#416 review, #489).
impl std::fmt::Debug for SshSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSlot")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("alias", &self.alias)
            .field("tags", &self.tags)
            .field("auth", &self.auth)
            .field("password", &"<redacted>")
            .field("save_password", &self.save_password)
            .field("key_path", &self.key_path)
            .field("passphrase", &"<redacted>")
            .field("save_passphrase", &self.save_passphrase)
            .finish()
    }
}

impl SshSlot {
    fn from_profile(p: &SshProfile, slot_idx: usize) -> Self {
        let auth = p.auth.unwrap_or_else(SlotAuth::legacy);
        let password = if auth == SlotAuth::Password && p.save_password {
            load_secret(&ssh_cred_name(slot_idx, &p.alias))
        } else {
            String::new()
        };
        let passphrase = if auth == SlotAuth::Key && p.save_passphrase {
            load_secret(&slot_passphrase_cred_name(slot_idx, &p.alias))
        } else {
            String::new()
        };
        Self {
            host: p.host.clone(),
            port: if p.port.is_empty() {
                "22".to_string()
            } else {
                p.port.clone()
            },
            user: p.user.clone(),
            alias: p.alias.clone(),
            tags: p.tags.clone(),
            auth,
            password,
            save_password: p.save_password,
            key_path: p.key_path.clone(),
            passphrase,
            save_passphrase: p.save_passphrase,
        }
    }

    fn to_profile(&self) -> SshProfile {
        SshProfile {
            host: self.host.clone(),
            port: self.port.clone(),
            user: self.user.clone(),
            alias: self.alias.trim().chars().take(32).collect(),
            tags: self.tags.trim().to_string(),
            save_password: self.save_password,
            auth: Some(self.auth),
            key_path: self.key_path.trim().to_string(),
            save_passphrase: self.save_passphrase,
        }
    }

    /// A blank entry backing the "Add host" button. New hosts log in
    /// through the SSH agent, like `SshAuth::default()` (#489).
    fn blank() -> Self {
        Self {
            host: String::new(),
            port: "22".to_string(),
            user: String::new(),
            alias: String::new(),
            tags: String::new(),
            auth: SlotAuth::default(),
            password: String::new(),
            save_password: false,
            key_path: String::new(),
            passphrase: String::new(),
            save_passphrase: false,
        }
    }

    /// The key file this slot logs in with: the typed path, or the default
    /// key when the field is blank.
    fn resolved_key_path(&self) -> std::path::PathBuf {
        filar_transport::resolve_key_path(slot_key_path(&self.key_path).as_deref())
    }
}

/// OS credential-store name of a slot's key passphrase:
/// `ssh_key_passphrase:<name>`, the name the session looks up (#489).
fn slot_passphrase_cred_name(slot: usize, alias: &str) -> String {
    filar_core::ssh_key_passphrase_name(&filar_core::ssh_target_display_name(slot, alias))
}

/// Row actions from the SSH host list, applied after the render pass so the
/// list is not mutated while it is being drawn.
enum HostAction {
    Up(usize),
    Down(usize),
    Remove(usize),
}

/// Row actions from the Groups tab (#418), applied after the render pass
/// like [`HostAction`]: one pointer delivers at most one click per frame.
enum GroupAction {
    Up(usize),
    Down(usize),
    Remove(usize),
}

/// A staged host import waiting for the collision choice (#416).
struct ImportDialog {
    /// Parsed rows (colliding and fresh ones), auth type included (#417).
    rows: Vec<ImportRow>,
    /// Imported names that already exist in the host list.
    collisions: Vec<String>,
    /// Cluster entries are not part of the SSH inventory format (#566).
    kube_skipped: usize,
}

/// Session label for a GUI launch (#406).
///
/// `target_mode == 0` → `"local"`; an SSH slot → its display name via
/// [`filar_core::ssh_target_display_name`] (alias, or `SSH{n}` for an empty
/// one) — the same name as the keyring entry and the saved config target, so
/// the session line, `SessionMeta.target` and the per-target export folder
/// (#400) all read the alias. The transport literal `"ssh"` must never leak
/// into the label again.
fn launch_target_name(target_mode: usize, slots: &[SshSlot]) -> String {
    if target_mode == 0 {
        "local".to_string()
    } else {
        let idx = target_mode - 1;
        filar_core::ssh_target_display_name(idx, &slots[idx].alias)
    }
}

// ---------------------------------------------------------------------------
// Command safety scorer (#552)
// ---------------------------------------------------------------------------

/// Launcher working copy of `[risk_scorer]` (#552): the command safety
/// scorer, separate from the LLM profiles and the arbiter — its own address,
/// model and key. No `Debug`: it holds a typed key.
#[derive(Clone, PartialEq)]
struct RiskScorerDraft {
    enabled: bool,
    /// `true` = `chat-logprobs`, `false` = Decisions API.
    chat_logprobs: bool,
    base_url: String,
    model: String,
    /// The server needs no key (`key_env = ""`).
    keyless: bool,
    /// Name the key is stored under; kept when "no key" is toggled back.
    key_env: String,
    /// A newly typed key — saved to the OS store at launch, never to a file.
    key: String,
    /// A key is already stored under `key_checked_for` (checked at
    /// start-up and when the key name is edited, not on every frame).
    key_saved: bool,
    /// The key name `key_saved` was checked under.
    key_checked_for: String,
    warn_below: String,
    danger_below: String,
    /// Not edited in the launcher; carried over from `config.toml`.
    timeout_secs: u64,
    /// Show the threshold fields.
    advanced_open: bool,
}

/// Default Decisions API address offered when the field is empty.
const RISK_DECISIONS_BASE_URL: &str = "https://openrouter.ai/api/alpha";
/// Model suggested for the Decisions API.
const RISK_DECISIONS_MODEL_HINT: &str = "typesafe/jev-1.14";

impl RiskScorerDraft {
    /// From `config.toml`'s section; `key_saved` is filled in by the caller.
    fn from_config(cfg: Option<&filar_core::RiskScorerConfig>) -> Self {
        let d = filar_core::RiskScorerConfig::default();
        let c = cfg.unwrap_or(&d);
        Self {
            enabled: cfg.is_some(),
            chat_logprobs: filar_core::RiskScorerKind::parse(&c.kind)
                == Some(filar_core::RiskScorerKind::ChatLogprobs),
            base_url: c.base_url.clone(),
            model: c.model.clone(),
            keyless: cfg.is_some() && c.key_env.trim().is_empty(),
            key_env: if c.key_env.trim().is_empty() {
                filar_core::config::default_risk_key_env()
            } else {
                c.key_env.trim().to_string()
            },
            key: String::new(),
            key_saved: false,
            key_checked_for: String::new(),
            warn_below: c.warn_below.to_string(),
            danger_below: c.danger_below.to_string(),
            timeout_secs: c.timeout_secs,
            advanced_open: false,
        }
    }

    /// Switch the type. Leaving Decisions drops its auto-filled address, so
    /// a chat scorer is never pointed at the Decisions endpoint unnoticed;
    /// an address the user typed is kept.
    fn set_chat_logprobs(&mut self, chat: bool) {
        if chat && !self.chat_logprobs && self.base_url.trim() == RISK_DECISIONS_BASE_URL {
            self.base_url.clear();
        }
        self.chat_logprobs = chat;
    }

    /// Tick or untick "no key". Ticking drops a typed key (it must not be
    /// saved later); unticking reads the name's status if it was never
    /// checked (a keyless section skips the start-up read).
    fn set_keyless(&mut self, keyless: bool) {
        self.keyless = keyless;
        if keyless {
            self.key.clear();
        } else if self.key_env.trim() != self.key_checked_for {
            self.refresh_key_saved();
        }
    }

    /// Whether a key is stored under the name as it reads now. A name not
    /// checked yet (being edited) reads as "not set" until it is.
    fn key_saved_now(&self) -> bool {
        self.key_saved && self.key_env.trim() == self.key_checked_for
    }

    /// Look the key name up in the OS store once (no-op in unit tests).
    fn refresh_key_saved(&mut self) {
        let name = self.key_env.trim().to_string();
        self.key_saved = !name.is_empty() && !load_secret(&name).is_empty();
        self.key_checked_for = name;
    }

    /// The `key_env` the section gets: empty for a keyless server.
    fn effective_key_env(&self) -> String {
        if self.keyless {
            String::new()
        } else {
            self.key_env.trim().to_string()
        }
    }

    /// The section to write and launch with — `None` when switched off —
    /// or the first problem, worded for the launcher. Never contains a key.
    fn to_config(&self) -> Result<Option<filar_core::RiskScorerConfig>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let percent = |raw: &str, name: &str| -> Result<u8, String> {
            raw.trim()
                .parse::<u8>()
                .ok()
                .filter(|v| *v <= 100)
                .ok_or_else(|| format!("Command safety: {name} must be a whole number from 0 to 100"))
        };
        let cfg = filar_core::RiskScorerConfig {
            kind: if self.chat_logprobs { "chat-logprobs" } else { "decisions" }.to_string(),
            base_url: self.base_url.trim().to_string(),
            model: self.model.trim().to_string(),
            key_env: self.effective_key_env(),
            timeout_secs: self.timeout_secs,
            warn_below: percent(&self.warn_below, "warn below")?,
            danger_below: percent(&self.danger_below, "danger below")?,
        };
        if cfg.base_url.is_empty() {
            return Err("Command safety: enter the address".into());
        }
        if !(cfg.base_url.starts_with("http://") || cfg.base_url.starts_with("https://")) {
            return Err("Command safety: the address must start with http:// or https://".into());
        }
        if cfg.model.is_empty() {
            return Err("Command safety: enter the model".into());
        }
        if !self.keyless && cfg.key_env.is_empty() {
            return Err("Command safety: enter the key name, or tick \"no key\"".into());
        }
        cfg.validate()
            .map_err(|e| format!("Command safety: {}", e.to_string().trim_start_matches("config error: ")))?;
        Ok(Some(cfg))
    }

    /// What pending_launch carries for this draft (it is validated first).
    fn to_launch(&self) -> Result<RiskScorerLaunch, String> {
        Ok(match self.to_config()? {
            Some(config) => RiskScorerLaunch::On { config },
            None => RiskScorerLaunch::Off,
        })
    }

    /// A key to store at launch: `(key_env, key)` when one was typed.
    fn key_to_save(&self) -> Option<(String, String)> {
        let key = sanitize_secret_clipboard(&self.key);
        let env = self.effective_key_env();
        (self.enabled && !env.is_empty() && !key.is_empty()).then_some((env, key))
    }
}

// ---------------------------------------------------------------------------
// Audit journal (#699)
// ---------------------------------------------------------------------------

/// Launcher working copy of `[audit]` (#699): the local command journal.
/// No secret lives here — only the directory and the writer's shape. The
/// retention, rollover size and hash-chain flag are carried over from
/// `config.toml` untouched; the launcher edits only the on/off switch and
/// the directory.
#[derive(Clone, PartialEq)]
struct AuditDraft {
    enabled: bool,
    /// Journal directory as typed; empty = the OS local data directory.
    path: String,
    /// Not edited in the launcher; carried over from `config.toml`.
    retention_days: u32,
    /// Not edited in the launcher; carried over from `config.toml`.
    max_file_mb: u32,
    /// Not edited in the launcher; carried over from `config.toml`.
    hash_chain: bool,
    /// OS default directory for the hint, resolved once at construction
    /// (#699 review) — not on every rendered frame.
    default_hint: String,
}

impl AuditDraft {
    /// From `config.toml`'s section (always present, defaulted off).
    fn from_config(cfg: &filar_core::AuditConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            path: cfg
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            retention_days: cfg.retention_days,
            max_file_mb: cfg.max_file_mb,
            hash_chain: cfg.hash_chain,
            default_hint: filar_core::audit::default_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "the OS local data directory".to_string()),
        }
    }

    /// The section to write and launch with, or the first problem worded
    /// for the launcher. Never contains a secret.
    fn to_config(&self) -> Result<filar_core::AuditConfig, String> {
        let path = self.path.trim();
        let cfg = filar_core::AuditConfig {
            enabled: self.enabled,
            path: if path.is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(path))
            },
            retention_days: self.retention_days,
            max_file_mb: self.max_file_mb,
            hash_chain: self.hash_chain,
        };
        cfg.validate().map_err(|e| {
            format!(
                "Audit journal: {}",
                e.to_string().trim_start_matches("config error: ")
            )
        })?;
        Ok(cfg)
    }
}

/// Retention sentence of the launcher hint (#699 review): zero disables
/// pruning — it does not mean "older than 0 days are removed".
fn audit_retention_hint(days: u32) -> String {
    if days == 0 {
        "Retention is disabled; journal files are kept.".to_string()
    } else {
        format!(
            "Files older than {days} days are removed at start-up; \
             today's file is never deleted."
        )
    }
}

// ---------------------------------------------------------------------------
// Log sources (#584)
// ---------------------------------------------------------------------------

/// Launcher working copy of one `[[log_sources]]` entry (#584). Numbers and
/// lists are kept as typed text, like the other launcher fields. No `Debug`:
/// it holds a typed key.
#[derive(Clone, PartialEq)]
struct LogSourceDraft {
    /// Stable id of the row (for check results).
    id: u64,
    name: String,
    kind: filar_core::LogSourceKind,
    url: String,
    auth: filar_core::LogAuth,
    /// Name the key is stored under (OS store / environment).
    key_env: String,
    /// A newly typed key — saved to the OS store at launch, never to a file.
    key: String,
    /// A key is already stored under `key_checked_for`.
    key_saved: bool,
    /// The key name `key_saved` was checked under.
    key_checked_for: String,
    user: String,
    tenant: String,
    index: String,
    /// `k8s_fields` preset name; empty = the usual one for the kind.
    k8s_fields: String,
    max_window_hours: String,
    max_lines: String,
    timeout_secs: String,
    /// Comma-separated `[[kube_clusters]]` names.
    clusters: String,
    /// Comma-separated tags.
    tags: String,
    /// Fields the launcher does not edit (`time_field`, `fields`, `ca_file`,
    /// byte caps), carried over from `config.toml`.
    base: filar_core::LogSourceConfig,
    /// Result of the last Check.
    check_status: String,
    check_in_flight: bool,
}

/// A log-source problem worded so the user knows where to look (#616):
/// `Logs tab: log source …`.
fn logs_tab_error(message: &str) -> String {
    let rest = message.strip_prefix("Log source").unwrap_or(message);
    if rest.len() == message.len() {
        format!("Logs tab: {message}")
    } else {
        format!("Logs tab: log source{rest}")
    }
}

/// What a debug image is for, next to the field (#618): the same trace
/// warning the Ctrl+B confirmation gives (#576).
const DEBUG_IMAGES_HINT: &str = "Images Ctrl+B may add to a pod as an ephemeral debug container. \
The container stays in the pod spec until the pod is recreated and cannot be removed. \
Empty = the action is unavailable.";

// ── Field hints (#632) ───────────────────────────────────────────────
//
// The grey hint inside a field is only a short example of a value. What
// the field means — "comma-separated", what an empty value does — lives in
// the hover text of the label and the field, and, where it matters without
// hovering, in a short grey line under the field. A hint is never cut: the
// field is at least as wide as its hint needs at the current font and scale.

/// Explanations moved out of the field hints (#632). Same meaning as the
/// old in-field text.
mod hint {
    pub const SSH_TAGS: &str =
        "Comma-separated tags. They select hosts for groups and feed [[tag_policies]].";
    pub const KUBECONFIG: &str = "Empty = $KUBECONFIG / ~/.kube/config.";
    pub const NAMESPACES: &str =
        "Comma-separated namespaces Ctrl+O offers. Empty = discover them from the cluster.";
    pub const DEFAULT_NAMESPACE: &str = "Namespace a new tab opens in. Empty = default.";
    pub const KUBE_TAGS: &str =
        "Comma-separated tags. They feed [[tag_policies]] exactly like SSH tags.";
    pub const DEBUG_IMAGES_EMPTY: &str = "Empty = Ctrl+B unavailable.";
    pub const DIAGNOSTIC_PORTS: &str =
        "Comma-separated pod ports pod_http_get may read besides those declared in the container spec.";
    pub const REVEAL_CONFIGMAPS: &str =
        "ConfigMaps shown without secret redaction, as namespace/name, comma-separated. Empty = redact all.";
    pub const REVEAL_ENV: &str =
        "Pod environment values shown without redaction, as namespace/pod/VARIABLE, \
comma-separated. Empty = redact all.";
    pub const SELECTOR: &str = "Label selector of the pods; their ready pods are the members. \
Empty = no pod discovery: each cluster/namespace is one member.";
    pub const MATCH_TAGS: &str = "Comma-separated tags; a host must have all of them.";
    pub const KEY_ENV: &str =
        "Environment variable / OS store entry the key is kept under. Empty = no key (local).";
}

/// Inner horizontal margin of a single-line `TextEdit` (egui's default
/// `Margin::symmetric(4.0, 2.0)`), both sides, plus room for the cursor.
const FIELD_PADDING: f32 = 2.0 * 4.0 + 4.0;

/// Width a single-line field needs to show `hint` uncut at the current font
/// and scale.
fn hint_width(ui: &egui::Ui, hint: &str) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let text = ui.fonts(|f| {
        f.layout_no_wrap(hint.to_owned(), font, egui::Color32::PLACEHOLDER)
            .size()
            .x
    });
    text + FIELD_PADDING
}

/// A single-line field with a short example `hint`: `min_width` wide, wider
/// when the hint needs it, so the hint is not cut as long as the row has
/// room for it (egui clamps a field to the row's width) (#632).
fn example_field<'t>(
    ui: &egui::Ui,
    text: &'t mut String,
    hint: &str,
    min_width: f32,
) -> egui::TextEdit<'t> {
    let width = min_width.max(hint_width(ui, hint));
    egui::TextEdit::singleline(text)
        .hint_text(hint)
        .desired_width(width)
}

/// A single-line field for a list of images, paths or ports (#632): it
/// takes the rest of the row, at least `min_width`, and is never narrower than
/// its hint while the row has room for it.
fn list_field<'t>(
    ui: &egui::Ui,
    text: &'t mut String,
    hint: &str,
    min_width: f32,
) -> egui::TextEdit<'t> {
    // Stop short of a vertical scroll bar the row may run under (egui's
    // bars float over the content, so they take no width of their own).
    let scroll = &ui.spacing().scroll;
    let room = ui.available_width() - (scroll.bar_width + scroll.bar_outer_margin);
    let width = room.max(min_width).max(hint_width(ui, hint));
    egui::TextEdit::singleline(text)
        .hint_text(hint)
        .desired_width(width)
}

/// A short grey note under a field, in a two-column grid: an explanation
/// that matters without hovering (#632). It is a row of its own — call it
/// after the field's row has ended; it ends its own row.
fn grid_note(ui: &mut egui::Ui, note: &str) {
    ui.label("");
    ui.label(egui::RichText::new(note).small().weak());
    ui.end_row();
}

/// The key name suggested for a source: `FILAR_LOGS_<NAME>`.
fn suggested_log_key_env(name: &str) -> String {
    let upper: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect();
    format!("FILAR_LOGS_{}", if upper.is_empty() { "SOURCE".into() } else { upper })
}

fn split_list(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

impl LogSourceDraft {
    /// A new, empty VictoriaLogs row.
    fn blank(id: u64) -> Self {
        let mut d = Self::from_config(
            &filar_core::LogSourceConfig {
                kind: "victorialogs".into(),
                ..Default::default()
            },
            id,
        );
        d.key_env.clear();
        d
    }

    /// From a `config.toml` entry; `key_saved` is filled in by the caller.
    fn from_config(cfg: &filar_core::LogSourceConfig, id: u64) -> Self {
        Self {
            id,
            name: cfg.name.clone(),
            kind: cfg.source_kind().unwrap_or(filar_core::LogSourceKind::VictoriaLogs),
            url: cfg.url.clone(),
            auth: cfg.auth_kind().unwrap_or(filar_core::LogAuth::None),
            key_env: cfg.key_env.clone(),
            key: String::new(),
            key_saved: false,
            key_checked_for: String::new(),
            user: cfg.user.clone().unwrap_or_default(),
            tenant: cfg.tenant.clone().unwrap_or_default(),
            index: cfg.index.clone().unwrap_or_default(),
            k8s_fields: cfg.k8s_fields.clone().unwrap_or_default(),
            max_window_hours: cfg.max_window_hours.to_string(),
            max_lines: cfg.max_lines.to_string(),
            timeout_secs: cfg.timeout_secs.to_string(),
            clusters: cfg.clusters.join(", "),
            tags: cfg.tags.join(", "),
            base: cfg.clone(),
            check_status: String::new(),
            check_in_flight: false,
        }
    }

    /// A row nobody has filled in — what Add source leaves behind (#616).
    /// Like a blank host or group row (#411/#418) it is an in-UI scratch
    /// entry: not validated, not written to `config.toml`. Kind and auth are
    /// picked from lists and carry no typed value, so they do not count. The
    /// numeric limits come pre-filled: only one changed from its starting
    /// value is input — a typo there must be reported, not dropped.
    fn is_blank(&self) -> bool {
        let limits_untouched = self.max_window_hours.trim() == self.base.max_window_hours.to_string()
            && self.max_lines.trim() == self.base.max_lines.to_string()
            && self.timeout_secs.trim() == self.base.timeout_secs.to_string();
        limits_untouched
            && [
            &self.name,
            &self.url,
            &self.key_env,
            &self.key,
            &self.user,
            &self.tenant,
            &self.index,
            &self.k8s_fields,
            &self.clusters,
            &self.tags,
        ]
        .iter()
        .all(|field| field.trim().is_empty())
    }

    /// Whether a key is stored under the name as it reads now.
    fn key_saved_now(&self) -> bool {
        self.key_saved && self.key_env.trim() == self.key_checked_for
    }

    /// Look the key name up in the OS store once (no-op in unit tests).
    fn refresh_key_saved(&mut self) {
        let name = self.key_env.trim().to_string();
        self.key_saved = !name.is_empty() && !load_secret(&name).is_empty();
        self.key_checked_for = name;
    }

    /// The entry to write and launch with, or the first problem, worded for
    /// the launcher. Never contains a key.
    fn to_config(&self) -> Result<filar_core::LogSourceConfig, String> {
        let label = if self.name.trim().is_empty() { "new source".to_string() } else { self.name.trim().to_string() };
        let number = |raw: &str, field: &str| -> Result<u64, String> {
            raw.trim()
                .parse::<u64>()
                .map_err(|_| format!("Log source {label}: {field} must be a whole number"))
        };
        let opt = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        let search = matches!(self.kind, filar_core::LogSourceKind::OpenSearch | filar_core::LogSourceKind::Elasticsearch);
        let cfg = filar_core::LogSourceConfig {
            name: self.name.trim().to_string(),
            kind: self.kind.as_str().to_string(),
            url: self.url.trim().to_string(),
            auth: self.auth.as_str().to_string(),
            key_env: if self.auth.needs_key() { self.key_env.trim().to_string() } else { String::new() },
            user: if self.auth == filar_core::LogAuth::Basic { opt(&self.user) } else { None },
            tenant: if search { None } else { opt(&self.tenant) },
            index: if search { opt(&self.index) } else { None },
            k8s_fields: opt(&self.k8s_fields),
            max_window_hours: number(&self.max_window_hours, "max window (hours)")?,
            max_lines: number(&self.max_lines, "max lines")? as usize,
            timeout_secs: number(&self.timeout_secs, "timeout (s)")?,
            clusters: split_list(&self.clusters),
            tags: split_list(&self.tags),
            time_field: if search { self.base.time_field.clone() } else { None },
            fields: if search { self.base.fields.clone() } else { Vec::new() },
            ..self.base.clone()
        };
        cfg.validate()
            .map_err(|e| format!("Log source {label}: {}", e.to_string().trim_start_matches("config error: ").trim_start_matches("log_sources: ")))?;
        Ok(cfg)
    }

    /// A key to store at launch: `(key_env, key)` when one was typed.
    fn key_to_save(&self) -> Option<(String, String)> {
        let key = sanitize_secret_clipboard(&self.key);
        let env = self.key_env.trim().to_string();
        (self.auth.needs_key() && !env.is_empty() && !key.is_empty()).then_some((env, key))
    }

    /// The key for a Check: the typed one, else the stored one, else the
    /// environment. Empty when the source needs none.
    fn key_for_check(&self) -> String {
        if !self.auth.needs_key() {
            return String::new();
        }
        let typed = sanitize_secret_clipboard(&self.key);
        if !typed.is_empty() {
            return typed;
        }
        let name = self.key_env.trim();
        let stored = load_secret(name);
        if !stored.is_empty() {
            return stored;
        }
        std::env::var(name).unwrap_or_default()
    }
}

/// The query a Check sends: anything at all in the last 5 minutes.
fn log_check_query(cfg: &filar_core::LogSourceConfig) -> String {
    match cfg.source_kind() {
        Some(filar_core::LogSourceKind::Loki) => {
            let label = cfg.k8s_preset().map(|p| p.fields().namespace).unwrap_or("namespace");
            format!("{{{label}=~\".+\"}}")
        }
        _ => "*".to_string(),
    }
}

/// One Check of a log source: a query over the last 5 minutes with limit 1.
async fn check_log_source(cfg: &filar_core::LogSourceConfig, key: &str) -> Result<String, String> {
    let source = filar_agent::logs::build_log_source(cfg, key).map_err(|e| e.to_string())?;
    let end = chrono::Utc::now();
    let query = filar_agent::LogQuery {
        query: log_check_query(cfg),
        start: end - chrono::Duration::minutes(5),
        end,
        limit: 1,
    };
    let result = source.query(&query).await.map_err(|e| e.to_string())?;
    Ok(if result.lines.is_empty() && result.series.is_empty() {
        "Available, but no lines in the last 5 minutes.".to_string()
    } else {
        "Available, data found.".to_string()
    })
}

struct LogCheckResult {
    id: u64,
    config: filar_core::LogSourceConfig,
    result: Result<String, String>,
}

// ---------------------------------------------------------------------------
// Secret provider chain (#695)
// ---------------------------------------------------------------------------

/// The logical name the KeePassXC database password is stored under — the
/// same one `ChainSecretProvider::from_config` resolves at start-up.
const KEEPASSXC_DB_PASSWORD_NAME: &str = "FILAR_KEEPASSXC_DB_PASSWORD";

/// Launcher working copy of `[secret_provider]` (#695). Numbers and maps
/// are kept as typed text, like the other launcher fields. No `Debug`: it
/// holds a typed database password.
#[derive(Clone, PartialEq)]
struct SecretProviderDraft {
    enabled: bool,
    /// Provider kinds in resolution order.
    order: Vec<String>,
    cache_ttl_secs: String,
    /// One `logical name = op://vault/item/field` per line.
    onepassword_items: String,
    /// One `logical name = item id` per line.
    bitwarden_items: String,
    keepassxc_database: String,
    keepassxc_attribute: String,
    /// One `logical name = entry path` per line.
    keepassxc_entries: String,
    /// A newly typed database password — saved to the OS store at launch
    /// under [`KEEPASSXC_DB_PASSWORD_NAME`], never to a file.
    db_password: String,
    /// A password is already stored (checked at start-up, not per frame).
    db_password_saved: bool,
    /// Logical name the Check button resolves through the chain.
    check_name: String,
    /// Result of the last Check.
    check_status: String,
    check_in_flight: bool,
    /// Bumped whenever a Check input (name, typed database password) changes,
    /// so a finished Check for older inputs is never shown (#695 review).
    check_rev: u64,
}

/// Render a logical-name → reference map as the multiline field text:
/// one `name = reference` per line, sorted by name so the text is stable.
/// Names containing `=` (or quotes, backslashes, edge spaces) are quoted so
/// the round trip through `parse_item_lines` keeps them whole (#695 review).
fn format_item_lines(items: &std::collections::HashMap<String, String>) -> String {
    let mut names: Vec<&String> = items.keys().collect();
    names.sort();
    names
        .iter()
        .map(|name| {
            let needs_quotes = name.contains('=')
                || name.contains('"')
                || name.contains('\\')
                || name.trim() != name.as_str();
            let shown = if needs_quotes {
                format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                name.to_string()
            };
            format!("{shown} = {}", items[*name])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse a `name = reference` map from a multiline field (#695). Blank
/// lines and `#` comments are skipped; a line without `=`, without both
/// sides, or repeating a name is an error worded for the launcher. A name
/// in double quotes is unescaped verbatim, so names containing `=` survive.
fn parse_item_lines(
    text: &str,
    field: &str,
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut map = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, reference) = if let Some(rest) = line.strip_prefix('"') {
            let mut name = String::new();
            let mut chars = rest.chars();
            let mut closed = false;
            while let Some(c) = chars.next() {
                match c {
                    '\\' => match chars.next() {
                        Some(escaped) => name.push(escaped),
                        None => break,
                    },
                    '"' => {
                        closed = true;
                        break;
                    }
                    _ => name.push(c),
                }
            }
            let tail = chars.as_str().trim_start();
            if !closed || !tail.starts_with('=') {
                return Err(format!(
                    "Secret provider: {field}: line '{line}' must be 'name = reference'"
                ));
            }
            (name, tail[1..].trim().to_string())
        } else {
            let Some((name, reference)) = line.split_once('=') else {
                return Err(format!(
                    "Secret provider: {field}: line '{line}' must be 'name = reference'"
                ));
            };
            (name.trim().to_string(), reference.trim().to_string())
        };
        if name.is_empty() || reference.is_empty() {
            return Err(format!(
                "Secret provider: {field}: line '{line}' needs a name and a reference"
            ));
        }
        if map.insert(name.clone(), reference).is_some() {
            return Err(format!(
                "Secret provider: {field}: name '{name}' is listed twice"
            ));
        }
    }
    Ok(map)
}

impl SecretProviderDraft {
    /// From `config.toml`'s section; `db_password_saved` is filled in by the
    /// caller. With no section the draft starts disabled but pre-seeded with
    /// the legacy order, so ticking the checkbox gives a working chain.
    fn from_config(cfg: Option<&filar_core::SecretProviderConfig>) -> Self {
        let d = filar_core::SecretProviderConfig::default();
        let c = cfg.unwrap_or(&d);
        Self {
            enabled: cfg.is_some(),
            order: if cfg.is_some() {
                // Core trims kinds; keep the draft canonical so padded config
                // entries still show their fields (#695 review).
                c.order.iter().map(|k| k.trim().to_string()).collect()
            } else {
                vec!["keyring".into(), "env".into()]
            },
            cache_ttl_secs: c.cache_ttl_secs.to_string(),
            onepassword_items: format_item_lines(&c.onepassword.items),
            bitwarden_items: format_item_lines(&c.bitwarden.items),
            keepassxc_database: c
                .keepassxc
                .database
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            keepassxc_attribute: c.keepassxc.attribute.clone(),
            keepassxc_entries: format_item_lines(&c.keepassxc.entries),
            db_password: String::new(),
            db_password_saved: false,
            check_name: filar_core::config::default_llm_key_env(),
            check_status: String::new(),
            check_in_flight: false,
            check_rev: 0,
        }
    }

    /// Whether a provider kind is in the order right now.
    fn has_kind(&self, kind: &str) -> bool {
        self.order.iter().any(|k| k.trim() == kind)
    }

    /// Look the database password up in the OS store once (no-op in unit
    /// tests).
    fn refresh_db_password_saved(&mut self) {
        self.db_password_saved = !load_secret(KEEPASSXC_DB_PASSWORD_NAME).is_empty();
    }

    /// The section to write and launch with — `None` when switched off —
    /// or the first problem, worded for the launcher. Never contains a
    /// secret: the typed database password is not part of the section.
    fn to_config(&self) -> Result<Option<filar_core::SecretProviderConfig>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let cache_ttl_secs = if self.cache_ttl_secs.trim().is_empty() {
            filar_core::DEFAULT_SECRET_CACHE_TTL_SECS
        } else {
            let ttl = self.cache_ttl_secs.trim().parse::<u64>().map_err(|_| {
                "Secret provider: cache TTL must be a whole number of seconds".to_string()
            })?;
            // The TOML serializer only holds i64; a larger value would make
            // the config write fail after Launch (#695 review).
            if ttl > i64::MAX as u64 {
                return Err("Secret provider: cache TTL is too large to save".into());
            }
            ttl
        };
        let attribute = self.keepassxc_attribute.trim();
        // Hidden editors of removed providers must not block Launch: their
        // text stays in the draft but is only parsed while selected (#695 review).
        let empty = std::collections::HashMap::new();
        let cfg = filar_core::SecretProviderConfig {
            order: self.order.clone(),
            cache_ttl_secs,
            onepassword: filar_core::ProviderItemsConfig {
                items: if self.has_kind("onepassword") {
                    parse_item_lines(&self.onepassword_items, "1Password items")?
                } else {
                    empty.clone()
                },
            },
            bitwarden: filar_core::ProviderItemsConfig {
                items: if self.has_kind("bitwarden") {
                    parse_item_lines(&self.bitwarden_items, "Bitwarden items")?
                } else {
                    empty.clone()
                },
            },
            keepassxc: filar_core::KeePassXcProviderConfig {
                database: (self.has_kind("keepassxc")
                    && !self.keepassxc_database.trim().is_empty())
                    .then(|| std::path::PathBuf::from(self.keepassxc_database.trim())),
                attribute: if attribute.is_empty() { "password".into() } else { attribute.to_string() },
                entries: if self.has_kind("keepassxc") {
                    parse_item_lines(&self.keepassxc_entries, "KeePassXC entries")?
                } else {
                    empty
                },
            },
        };
        cfg.validate().map_err(|e| {
            format!(
                "Secret provider: {}",
                e.to_string()
                    .trim_start_matches("config error: ")
                    .trim_start_matches("secret_provider.")
            )
        })?;
        if self.has_kind("keepassxc") && cfg.keepassxc.database.is_none() {
            return Err("Secret provider: enter the KeePassXC database path".into());
        }
        Ok(Some(cfg))
    }

    /// What pending_launch carries for this draft (it is validated first).
    fn to_launch(&self) -> Result<SecretProviderLaunch, String> {
        Ok(match self.to_config()? {
            Some(config) => SecretProviderLaunch::On { config },
            None => SecretProviderLaunch::Off,
        })
    }

    /// A database password to store at launch: only when the chain uses
    /// KeePassXC and one was typed.
    fn db_password_to_save(&self) -> Option<String> {
        let pw = sanitize_secret_clipboard(&self.db_password);
        (self.enabled && self.has_kind("keepassxc") && !pw.is_empty()).then_some(pw)
    }
}

struct SecretCheckResult {
    config: filar_core::SecretProviderConfig,
    /// The logical name that was checked.
    name: String,
    /// The draft's Check-input revision when the worker started.
    rev: u64,
    /// Ok = a value was resolved. The value itself is dropped in the worker
    /// thread and never reaches the UI (#695).
    result: Result<(), String>,
}

/// The Check line shown under the button. Never contains the value — the
/// worker thread already dropped it; only the outcome travels here.
fn secret_check_status(name: &str, result: &Result<(), String>) -> String {
    match result {
        Ok(()) => format!("Check OK: {name} resolved (value not shown)."),
        Err(message) => format!("Check failed: {message}"),
    }
}

// ---------------------------------------------------------------------------
// Host groups (#418)
// ---------------------------------------------------------------------------

/// Editable host group in the Groups tab (#418).
///
/// Numeric limits are kept as typed strings, like the LLM profile fields: a
/// half-typed value must not be normalised to the default under the user's
/// fingers.
#[derive(Clone, Debug)]
struct HostGroupDraft {
    name: String,
    /// Comma-separated tags; a host must carry **all** of them to match.
    match_tags: String,
    policy: filar_core::HostGroupPolicy,
    /// Parallelism limit; empty = the built-in default.
    max_parallel: String,
    /// Per-host command deadline in seconds; empty = the built-in default.
    per_host_timeout_secs: String,
    /// The group selects Kubernetes pods (`kube`), not SSH hosts by tags
    /// (#615). `match` and `kube` are mutually exclusive.
    kube: bool,
    /// `kube.clusters`: `[[kube_clusters]]` names, in composition order.
    kube_clusters: Vec<String>,
    /// `kube.namespace`.
    kube_namespace: String,
    /// `kube.selector`; empty = every ready pod of the namespace.
    kube_selector: String,
    /// LLM profile name; empty = the session profile.
    llm_profile: String,
    /// Canary fields of a `policy = "canary"` group (#701), carried through
    /// unchanged: the tab does not edit them yet, but must not drop them.
    canary: filar_core::CanarySettings,
}

impl HostGroupDraft {
    /// Build an editable row from a persisted group: tags are joined with
    /// `, ` like the host tag fields, limits become their text form.
    fn from_group(group: &filar_core::HostGroup) -> Self {
        Self {
            name: group.name.clone(),
            match_tags: group.match_tags.join(", "),
            policy: group.policy,
            max_parallel: group.max_parallel.to_string(),
            per_host_timeout_secs: group.per_host_timeout_secs.to_string(),
            kube: group.kube.is_some(),
            kube_clusters: group.kube.as_ref().map(|k| k.clusters.clone()).unwrap_or_default(),
            kube_namespace: group.kube.as_ref().map(|k| k.namespace.clone()).unwrap_or_default(),
            kube_selector: group
                .kube
                .as_ref()
                .and_then(|k| k.selector.clone())
                .unwrap_or_default(),
            llm_profile: group.llm_profile.clone().unwrap_or_default(),
            canary: group.canary.clone(),
        }
    }

    /// Whether any Kubernetes selector field holds a value (#615).
    fn has_kube_selection(&self) -> bool {
        !self.kube_clusters.is_empty()
            || !self.kube_namespace.trim().is_empty()
            || !self.kube_selector.trim().is_empty()
    }

    /// A row with neither a name nor a rule is an in-UI scratch entry: it is
    /// not persisted, like a blank host row (#411/#418).
    fn is_blank(&self) -> bool {
        self.name.trim().is_empty() && self.match_tags.trim().is_empty() && !self.has_kube_selection()
    }

    /// The `kube` selection of a Kubernetes group, validated (#615), or
    /// `None` for an SSH group. Errors name the field.
    fn kube_group(&self) -> Result<Option<filar_core::KubeGroup>, String> {
        let match_tags = parse_tags(&self.match_tags);
        if !self.kube {
            if self.has_kube_selection() {
                return Err(
                    "Match tags and the Kubernetes selection are mutually exclusive: clear the Kubernetes clusters, namespace and selector"
                        .to_string(),
                );
            }
            return Ok(None);
        }
        if !match_tags.is_empty() {
            return Err(
                "Match tags and the Kubernetes selection are mutually exclusive: clear Match tags for a Kubernetes group"
                    .to_string(),
            );
        }
        if self.kube_clusters.is_empty() {
            return Err("Kubernetes clusters: pick at least one cluster".to_string());
        }
        let namespace = self.kube_namespace.trim();
        if namespace.is_empty() {
            return Err("Kubernetes namespace must not be empty".to_string());
        }
        let selector = self.kube_selector.trim();
        Ok(Some(filar_core::KubeGroup {
            clusters: self.kube_clusters.iter().map(|c| c.trim().to_string()).collect(),
            namespace: namespace.to_string(),
            selector: (!selector.is_empty()).then(|| selector.to_string()),
        }))
    }

    /// Convert into the config form, validating it (#418).
    ///
    /// Empty limit fields mean "use the default"; a typed value must be a
    /// positive integer — silently coercing a typo into a limit would be
    /// worse than refusing the launch.
    fn to_group(&self) -> Result<filar_core::HostGroup, String> {
        let defaults = filar_core::HostGroup::default();
        let name = clean_tag(&self.name);
        if name.is_empty() {
            return Err("name must not be empty".to_string());
        }
        let max_parallel = match parse_group_limit(&self.max_parallel, "max_parallel")? {
            None => defaults.max_parallel,
            Some(v) => u32::try_from(v).map_err(|_| "max_parallel is too large".to_string())?,
        };
        let per_host_timeout_secs =
            parse_group_limit(&self.per_host_timeout_secs, "per_host_timeout_secs")?
                .unwrap_or(defaults.per_host_timeout_secs);
        let llm_profile = clean_tag(&self.llm_profile);
        let kube = self.kube_group()?;
        let canary = if self.policy == filar_core::HostGroupPolicy::Canary {
            self.canary.clone()
        } else {
            filar_core::CanarySettings::default()
        };
        let group = filar_core::HostGroup {
            name,
            match_tags: parse_tags(&self.match_tags),
            policy: self.policy,
            max_parallel,
            per_host_timeout_secs,
            kube,
            llm_profile: if llm_profile.is_empty() {
                None
            } else {
                Some(llm_profile)
            },
            canary,
        };
        // The canary rules live in core (#701): the same message as a
        // hand-edited config, without the generic prefix.
        if group.policy == filar_core::HostGroupPolicy::Canary {
            group.validate().map_err(|e| {
                e.to_string()
                    .trim_start_matches("config error: ")
                    .to_string()
            })?;
        }
        Ok(group)
    }
}

/// Parse an optional positive limit from a Groups-tab text field (#418):
/// empty = the group default; a positive integer = the typed value; anything
/// else (zero included) is an error.
fn parse_group_limit(raw: &str, field: &str) -> Result<Option<u64>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    match t.parse::<u64>() {
        Ok(v) if v > 0 => Ok(Some(v)),
        _ => Err(format!("{field} must be a positive integer")),
    }
}

/// The composition preview shown under a group rule (#418): which hosts the
/// rule selects right now, against the same target list a launch would use.
///
/// An empty rule and a rule that matches nobody are stated explicitly, not
/// as errors — they are facts about the current tag picture, not mistakes.
/// An empty rule selects **nothing** (`select_hosts_for_group`): an
/// unfinished definition must never look like the whole fleet.
fn group_preview_line(match_tags: &str, targets: &[filar_core::SshTarget]) -> String {
    let tags = parse_tags(match_tags);
    if tags.is_empty() {
        return "Effective now: 0 hosts — the rule lists no tags yet.".to_string();
    }
    let group = filar_core::HostGroup {
        match_tags: tags,
        ..Default::default()
    };
    let matched = filar_core::select_hosts_for_group(&group, targets);
    if matched.is_empty() {
        return "Effective now: 0 hosts — no host carries all of these tags.".to_string();
    }
    let shown: Vec<&str> = matched.iter().map(|t| t.name.as_str()).take(6).collect();
    let mut line = format!(
        "Effective now: {} host(s) — {}",
        matched.len(),
        shown.join(", ")
    );
    if matched.len() > shown.len() {
        line.push_str(&format!(", +{} more", matched.len() - shown.len()));
    }
    line
}

/// The preview of a Kubernetes group (#615): what the selector covers, in
/// the words of Ctrl+O. Pods are discovered at entry, so the launcher shows
/// the scope rather than a count of hosts.
fn kube_group_preview_line(draft: &HostGroupDraft) -> String {
    if draft.kube_clusters.is_empty() {
        return "Effective now: no Kubernetes cluster picked yet.".to_string();
    }
    let namespace = draft.kube_namespace.trim();
    let namespace = if namespace.is_empty() { "(not set)" } else { namespace };
    let selector = draft.kube_selector.trim();
    let pods = if selector.is_empty() {
        "every ready pod".to_string()
    } else {
        format!("selector {selector}")
    };
    format!(
        "Effective now: {} cluster(s) ({}), namespace {namespace}, {pods}",
        draft.kube_clusters.len(),
        draft.kube_clusters.join(", ")
    )
}

/// Match tags of an SSH group that are tags of a Kubernetes cluster (#615):
/// `match` looks at SSH hosts only, so such a tag silently selects nothing
/// from the cluster.
fn cluster_tags_in_match(match_tags: &str, cluster_tags: &[String]) -> Vec<String> {
    parse_tags(match_tags)
        .into_iter()
        .filter(|tag| cluster_tags.iter().any(|t| t == tag))
        .collect()
}

struct LauncherApp {
    sessions: Vec<SessionMeta>,
    selected_session: Option<usize>,
    target_mode: usize,
    /// Selected Kubernetes row. When set, `target_mode` is only the remembered
    /// SSH selection and does not describe the launch target.
    selected_kube: Option<usize>,
    /// Selected `[[winrm_targets]]` entry (#711). While set, `target_mode`
    /// is 0 and `selected_kube` is `None`, so no SSH or cluster path applies.
    selected_winrm: Option<usize>,
    /// WinRM targets from `config.toml` (#711), listed read-only: the
    /// launcher does not edit them, only picks one to launch.
    winrm_targets: Vec<filar_core::WinrmTarget>,
    /// Selected `[[net_targets]]` entry (#717). While set, no SSH, cluster
    /// or WinRM selection applies.
    selected_net: Option<usize>,
    /// Network devices from `config.toml` (#717), listed read-only.
    net_targets: Vec<filar_core::NetTarget>,
    /// Selected `[[db_targets]]` entry (#724). While set, no other target
    /// selection applies.
    selected_db: Option<usize>,
    /// Databases from `config.toml` (#724), listed read-only.
    db_targets: Vec<filar_core::DbTarget>,
    ssh_slots: Vec<SshSlot>,
    kube_slots: Vec<KubeSlot>,
    next_kube_slot_id: u64,
    kube_check_tx: std::sync::mpsc::Sender<KubeCheckResult>,
    kube_check_rx: std::sync::mpsc::Receiver<KubeCheckResult>,
    /// Manual `[[ssh_targets]]` from the `config.toml` the GUI process
    /// loaded, passwords stripped ([`strip_manual_ssh_passwords`]) — merged
    /// after the launcher's own targets at launch (#412).
    manual_targets: Vec<filar_core::SshTarget>,
    /// All configured profiles.
    profiles: Vec<LlmProfileData>,
    /// Currently selected profile index.
    selected_profile: usize,
    validation_error: String,
    /// Whether `validation_error` currently holds a profile-field message.
    ///
    /// The slot is shared with the session/SSH-target warning, so a successful
    /// save clears only what profile validation itself put there instead of
    /// wiping an unrelated warning.
    profile_error_shown: bool,
    /// Directory for Ctrl+S session exports (`None` = CWD).
    save_dir: Option<std::path::PathBuf>,
    /// Reveal SSH password field (not persisted).
    show_ssh_password: bool,
    /// Reveal the key passphrase field — its own flag, so revealing a
    /// password never reveals a passphrase (#489 review). Not persisted.
    show_key_passphrase: bool,
    /// Reveal API key field (not persisted).
    show_api_key: bool,
    /// Arbiter profile selection (`None` = same as session profile).
    arbiter_profile: Option<String>,
    /// Command safety scorer settings (#552).
    risk_scorer: RiskScorerDraft,
    /// Audit journal settings (#699).
    audit: AuditDraft,
    /// Working copies of `[[log_sources]]` (#584).
    log_sources: Vec<LogSourceDraft>,
    next_log_source_id: u64,
    log_check_tx: std::sync::mpsc::Sender<LogCheckResult>,
    log_check_rx: std::sync::mpsc::Receiver<LogCheckResult>,
    /// Secret provider chain settings (#695).
    secret_provider: SecretProviderDraft,
    sp_check_tx: std::sync::mpsc::Sender<SecretCheckResult>,
    sp_check_rx: std::sync::mpsc::Receiver<SecretCheckResult>,
    /// Staged import waiting for the collision policy choice (#416).
    import_dialog: Option<ImportDialog>,
    /// Result of the last host-file operation — import or export (#416/#417),
    /// shown under the host list.
    file_status: String,
    /// Working copies of the `[[host_groups]]` definitions (#418).
    host_groups: Vec<HostGroupDraft>,
    /// Active central tab: 0 = session & hosts, 1 = groups (#418), 2 = log
    /// sources (#584), 3 = secret provider (#695).
    active_tab: usize,
    /// Last "is this key encrypted?" answer for the key login fields (#489).
    key_probe: Option<KeyProbe>,
    /// Absolute path of the `config.toml` Launch will write (#740), shown
    /// in the bottom panel. Empty in tests.
    config_target: String,
    /// The resolved write destination as resolved at start-up (#740
    /// review): Launch refuses to save if the resolution moved since.
    /// `None` in tests and when no path could be resolved.
    config_path: Option<std::path::PathBuf>,
}

/// Whether a key file needs a passphrase, cached per path so the launcher
/// does not re-read the file on every frame (#489).
struct KeyProbe {
    path: std::path::PathBuf,
    result: Result<filar_transport::KeyProtection, String>,
}

/// Local copy of an LLM profile for GUI editing.
#[derive(Clone)]
struct LlmProfileData {
    name: String,
    model: String,
    api_base_url: String,
    key_env: String,
    api_key: String,
    temperature: String,
    /// Upper bound on the length of one reply, as typed. Empty = the built-in
    /// default. A string like `temperature` so a half-typed value does not
    /// reset the field.
    max_tokens: String,
    /// Nucleus sampling probability, as typed. Empty = provider default.
    top_p: String,
    extra_body: String,
    /// Compaction threshold in prompt tokens, as typed. Empty = profile
    /// default; `0` disables compaction. Kept as a string like `temperature`
    /// so a half-typed value does not reset the field.
    compact_at_tokens: String,
}

impl LlmProfileData {
    /// Convert the edited fields into the profile stored in `settings.json`
    /// and handed to the TUI through `pending_launch.json`.
    ///
    /// A single conversion point on purpose. These lines used to be written
    /// out at four call sites, and a field missing from one of them was reset
    /// on every save without any error: that is how `max_tokens` and `top_p`
    /// were lost (#380).
    fn to_profile(&self) -> filar_core::LlmProfile {
        filar_core::LlmProfile {
            name: self.name.clone(),
            model: self.model.clone(),
            api_base_url: self.api_base_url.clone(),
            key_env: self.key_env.clone(),
            max_tokens: parse_max_tokens(&self.max_tokens),
            temperature: self.temperature.trim().parse().ok(),
            top_p: self.top_p.trim().parse().ok(),
            extra_body: serde_json::from_str(&self.extra_body).ok(),
            compact_at_tokens: parse_compact_at_tokens(&self.compact_at_tokens),
        }
    }

    /// Build the editor fields from a stored profile — the reverse of
    /// [`LlmProfileData::to_profile`].
    ///
    /// `api_key` is passed in because it lives in the OS credential store, not
    /// in the profile.
    fn from_profile(profile: &filar_core::LlmProfile, api_key: String) -> Self {
        Self {
            name: profile.name.clone(),
            model: profile.model.clone(),
            api_base_url: profile.api_base_url.clone(),
            key_env: profile.key_env.clone(),
            api_key,
            temperature: profile.temperature.map(|t| t.to_string()).unwrap_or_default(),
            max_tokens: profile.max_tokens.to_string(),
            top_p: profile.top_p.map(|t| t.to_string()).unwrap_or_default(),
            extra_body: profile
                .extra_body
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_default(),
            compact_at_tokens: profile.compact_at_tokens.to_string(),
        }
    }
}

/// Apply the dark theme, matching the TUI accent palette:
/// muted dark background, one accent colour (used for buttons and highlights),
/// readable grey scale for secondary text.
fn configure_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    // Accent — a teal/cyan that matches the TUI's mode colours.
    let accent = egui::Color32::from_rgb(0x3d, 0xb3, 0xb3);
    visuals.override_text_color = Some(egui::Color32::from_gray(0xe0));
    visuals.widgets.noninteractive.bg_fill = egui::Color32::from_gray(0x22);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_gray(0x2a);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_gray(0x38);
    visuals.widgets.active.bg_fill = accent;
    visuals.widgets.noninteractive.fg_stroke.color = egui::Color32::from_gray(0xc0);
    visuals.selection.bg_fill = accent.linear_multiply(0.3);
    ctx.set_visuals(visuals);
}

/// Parse `user@host[:port]` (the persisted `ssh_info` format) into
/// `(host, port)`. Supports bracketed IPv6 with an optional port.
fn parse_ssh_host_port(info: &str) -> Option<(String, u16)> {
    let (_, host_port) = info.split_once('@')?;
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            22
        } else {
            after.strip_prefix(':')?.parse().ok()?
        };
        (host.to_string(), port)
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (host_port.to_string(), 22),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

/// Fill a profile's model / API base URL fields from a session's launch
/// context (empty session values leave the profile untouched).
fn fill_profile_from_meta(p: &mut LlmProfileData, meta: &SessionMeta) {
    if let Some(model) = &meta.model {
        if !model.is_empty() {
            p.model = model.clone();
        }
    }
    if let Some(url) = &meta.api_base_url {
        if !url.is_empty() {
            p.api_base_url = url.clone();
        }
    }
}

/// A session preview cut for the launcher's one-row list: the stored one is
/// long enough for the two rows of the TUI's `F3` window (#812).
fn short_preview(preview: &str) -> String {
    const MAX_CHARS: usize = 65;
    if preview.chars().count() <= MAX_CHARS {
        return preview.to_string();
    }
    let cut: String = preview.chars().take(MAX_CHARS).collect();
    format!("{}…", cut.trim_end())
}

impl LauncherApp {
    fn render_session_list(&mut self, ui: &mut egui::Ui) {
        ui.label("Recent sessions:");
        if self.sessions.is_empty() {
            ui.label("  (no saved sessions yet)");
            return;
        }
        let new_selected = self.selected_session.is_none();
        if ui
            .selectable_label(new_selected, "  + Start new session")
            .clicked()
        {
            self.selected_session = None;
        }
        let mut clicked: Option<usize> = None;
        egui::ScrollArea::vertical()
            .max_height(100.0)
            .show(ui, |ui| {
                for (i, session) in self.sessions.iter().enumerate() {
                    let selected = self.selected_session == Some(i);
                    let host = session
                        .ssh_info
                        .clone()
                        .unwrap_or_else(|| session.target.clone());
                    let model = session
                        .model
                        .clone()
                        .or_else(|| session.llm_profile.clone())
                        .unwrap_or_default();
                    let text = format!(
                        "  {} | {} | {} | {}",
                        session.timestamp,
                        host,
                        model,
                        short_preview(&session.preview)
                    );
                    if ui.selectable_label(selected, &text).clicked() {
                        clicked = Some(i);
                    }
                }
            });
        if let Some(i) = clicked {
            self.on_session_selected(i);
        }
    }

    /// Select a saved session and auto-configure the launcher from its launch
    /// context: SSH target (matched by `ssh_info`), LLM profile (matched by
    /// name), and the model / API base URL fields.
    fn on_session_selected(&mut self, i: usize) {
        self.selected_session = Some(i);
        let Some(meta) = self.sessions.get(i).cloned() else {
            return;
        };

        // Auto-select the LLM profile by name and fill its model / API base
        // URL from the session launch context. Only the matched profile is
        // touched when a name is present; without a name, the flat model/URL
        // is restored into the current selection.
        match &meta.llm_profile {
            Some(name) => {
                if let Some(idx) = self.profiles.iter().position(|p| p.name == *name) {
                    self.selected_profile = idx;
                    fill_profile_from_meta(&mut self.profiles[idx], &meta);
                }
            }
            None => {
                if let Some(p) = self.profiles.get_mut(self.selected_profile) {
                    fill_profile_from_meta(p, &meta);
                }
            }
        }

        // Auto-select the SSH target by ssh_info.
        match meta.ssh_info.as_deref().and_then(parse_ssh_host_port) {
            Some((host, port)) => {
                if let Some(slot_idx) = self.ssh_slots.iter().position(|s| {
                    let trimmed = s.port.trim();
                    let slot_port = if trimmed.is_empty() {
                        Some(22)
                    } else {
                        trimmed.parse::<u16>().ok()
                    };
                    s.host == host && slot_port == Some(port)
                }) {
                    self.target_mode = slot_idx + 1;
                    self.selected_kube = None;
                    self.clear_error();
                } else {
                    self.target_mode = 0;
                    self.selected_kube = None;
                    self.set_other_error(format!(
                        "No SSH profile matches '{}'. Select a target manually.",
                        meta.ssh_info.as_deref().unwrap_or_default()
                    ));
                }
            }
            None => {
                self.target_mode = 0;
                self.selected_kube = None;
                self.clear_error();
            }
        }
        // A WinRM or network pick made before belongs to no saved session
        // (review of #711); a saved tab selects its own target again.
        self.selected_winrm = None;
        self.selected_net = None;
        self.selected_db = None;
        if let Some(name) = meta.db.as_deref() {
            match self.db_targets.iter().position(|t| t.name == name) {
                Some(i) => {
                    self.set_target_selection(0, None, None);
                    self.selected_db = Some(i);
                    self.clear_error();
                }
                None => self.set_other_error(format!(
                    "Database target '{name}' from this session is not in config.toml. Select a target manually."
                )),
            }
        }
        if let Some(name) = meta.net.as_deref() {
            match self.net_targets.iter().position(|t| t.name == name) {
                Some(i) => {
                    self.set_target_selection(0, None, None);
                    self.selected_net = Some(i);
                    self.clear_error();
                }
                None => self.set_other_error(format!(
                    "Network target '{name}' from this session is not in config.toml. Select a target manually."
                )),
            }
        }
        if let Some(name) = meta.winrm.as_deref() {
            match self.winrm_targets.iter().position(|t| t.name == name) {
                Some(i) => {
                    self.set_target_selection(0, None, Some(i));
                    self.clear_error();
                }
                None => self.set_other_error(format!(
                    "WinRM target '{name}' from this session is not in config.toml. Select a target manually."
                )),
            }
        }
    }

    fn render_target_selector(&mut self, ui: &mut egui::Ui) {
        ui.label("Target:");
        let mut mode = self.target_mode;
        let mut kube_mode = self.selected_kube;
        let mut winrm_mode = self.selected_winrm;
        let before = (self.target_mode, self.selected_kube, self.selected_winrm);
        let mut net_mode = self.selected_net;
        let mut db_mode = self.selected_db;
        let mut local_clicked = false;
        if ui
            .radio(
                kube_mode.is_none()
                    && mode == 0
                    && winrm_mode.is_none()
                    && net_mode.is_none()
                    && db_mode.is_none(),
                "Local",
            )
            .clicked()
        {
            mode = 0;
            kube_mode = None;
            winrm_mode = None;
            local_clicked = true;
        }

        // While the collision dialog is open the host list must not change
        // under it — a second import would replace the staged one and
        // `apply_import` matches rows by alias (#416 review).
        let editing_locked = self.import_dialog.is_some();

        ui.horizontal(|ui| {
            ui.label(format!("SSH hosts ({}):", self.ssh_slots.len()));
            if ui
                .add_enabled(!editing_locked, egui::Button::new("+ Add host"))
                .on_hover_text("Add a host to the list")
                .clicked()
            {
                self.add_host();
                mode = self.target_mode;
                kube_mode = None;
                winrm_mode = None;
            }
            if ui
                .add_enabled(!editing_locked, egui::Button::new("Import…"))
                .on_hover_text(
                    "Import addresses, ports, users, tags and auth types from a TOML or CSV file — secrets are never imported",
                )
                .clicked()
            {
                self.start_host_import();
            }
            let has_targets = self.ssh_slots.iter().any(|s| !s.host.trim().is_empty())
                || self.kube_slots.iter().any(|slot| !slot.is_blank());
            if ui
                .add_enabled(!editing_locked && has_targets, egui::Button::new("Export…"))
                .on_hover_text(
                    "Save SSH hosts to TOML; Kubernetes clusters are skipped with a notice",
                )
                .clicked()
            {
                self.start_host_export();
            }
        });
        if !self.file_status.is_empty() {
            ui.label(egui::RichText::new(&self.file_status).weak().small());
        }
        if self.ssh_slots.is_empty() {
            ui.label(egui::RichText::new("  (no saved hosts yet)").weak());
        } else {
            // One pointer delivers at most one click per frame, so a single
            // pending action is enough even when a row changes the indices.
            let mut action: Option<HostAction> = None;
            egui::ScrollArea::vertical()
                .id_salt("ssh_host_list")
                .max_height(140.0)
                .show(ui, |ui| {
                    for (i, slot) in self.ssh_slots.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui
                                .radio(kube_mode.is_none() && mode == i + 1, "")
                                .clicked()
                            {
                                mode = i + 1;
                                kube_mode = None;
                                winrm_mode = None;
                            }
                            let alias = slot.alias.trim();
                            let label = if alias.is_empty() {
                                egui::RichText::new("(no alias)").weak()
                            } else if alias.chars().count() > 32 {
                                egui::RichText::new(format!(
                                    "{}…",
                                    alias.chars().take(31).collect::<String>()
                                ))
                            } else {
                                egui::RichText::new(alias.to_string())
                            };
                            ui.label(label);
                            let host = slot.host.trim();
                            let detail = if host.is_empty() {
                                "(no address)".to_string()
                            } else if slot.user.trim().is_empty() {
                                host.to_string()
                            } else {
                                format!("{}@{}", slot.user.trim(), host)
                            };
                            ui.label(egui::RichText::new(detail).weak());
                            if ui
                                .add_enabled(
                                    !editing_locked && i > 0,
                                    egui::Button::new("⬆").small(),
                                )
                                .on_hover_text("Move up")
                                .clicked()
                            {
                                action = Some(HostAction::Up(i));
                            }
                            if ui
                                .add_enabled(
                                    !editing_locked && i + 1 < self.ssh_slots.len(),
                                    egui::Button::new("⬇").small(),
                                )
                                .on_hover_text("Move down")
                                .clicked()
                            {
                                action = Some(HostAction::Down(i));
                            }
                            if ui
                                .add_enabled(!editing_locked, egui::Button::new("X"))
                                .on_hover_text("Remove host")
                                .clicked()
                            {
                                action = Some(HostAction::Remove(i));
                            }
                        });
                    }
                });
            let had_action = action.is_some();
            match action {
                Some(HostAction::Up(i)) => self.move_host_up(i),
                Some(HostAction::Down(i)) => self.move_host_down(i),
                Some(HostAction::Remove(i)) => self.remove_host(i),
                None => {}
            }
            if had_action {
                mode = self.target_mode;
            }
        }

        ui.horizontal(|ui| {
            ui.label(format!("Kubernetes clusters ({}):", self.kube_slots.len()));
            if ui.button("+ Add cluster").clicked() {
                self.add_kube();
                kube_mode = self.selected_kube;
                winrm_mode = None;
            }
        });
        if self.kube_slots.is_empty() {
            ui.label(egui::RichText::new("  (no clusters yet)").weak());
        } else {
            let mut remove = None;
            for (i, slot) in self.kube_slots.iter().enumerate() {
                ui.horizontal(|ui| {
                    if ui.radio(kube_mode == Some(i), "").clicked() {
                        kube_mode = Some(i);
                        winrm_mode = None;
                    }
                    ui.label(if slot.name.trim().is_empty() {
                        "(no name)"
                    } else {
                        slot.name.trim()
                    });
                    ui.label(
                        egui::RichText::new(if slot.context.trim().is_empty() {
                            "(no context)"
                        } else {
                            slot.context.trim()
                        })
                        .weak(),
                    );
                    if ui.button("X").on_hover_text("Remove cluster").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                self.remove_kube(i);
                kube_mode = self.selected_kube;
            }
        }

        // WinRM targets (#711): picked here, edited in config.toml.
        ui.label(format!("Windows — WinRM ({}):", self.winrm_targets.len()));
        if self.winrm_targets.is_empty() {
            ui.label(
                egui::RichText::new("  (add [[winrm_targets]] to config.toml)").weak(),
            );
        }
        for (i, target) in self.winrm_targets.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.radio(winrm_mode == Some(i), "").clicked() {
                    winrm_mode = Some(i);
                }
                ui.label(target.name.as_str());
                ui.label(
                    egui::RichText::new(format!(
                        "{}@{}:{}",
                        target.username, target.host, target.port
                    ))
                    .weak(),
                );
            });
        }

        // Network devices (#717): picked here, edited in config.toml.
        ui.label(format!("Network devices ({}):", self.net_targets.len()));
        if self.net_targets.is_empty() {
            ui.label(egui::RichText::new("  (add [[net_targets]] to config.toml)").weak());
        }
        let mut net_clicked = false;
        for (i, target) in self.net_targets.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.radio(net_mode == Some(i), "").clicked() {
                    net_mode = Some(i);
                    net_clicked = true;
                }
                ui.label(target.name.as_str());
                ui.label(
                    egui::RichText::new(format!(
                        "{}@{}:{} ({})",
                        target.username,
                        target.host,
                        target.port,
                        target.vendor.as_str()
                    ))
                    .weak(),
                );
            });
        }

        // Databases (#724): picked here, edited in config.toml.
        ui.label(format!("Databases ({}):", self.db_targets.len()));
        if self.db_targets.is_empty() {
            ui.label(egui::RichText::new("  (add [[db_targets]] to config.toml)").weak());
        }
        let mut db_clicked = false;
        for (i, target) in self.db_targets.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.radio(db_mode == Some(i), "").clicked() {
                    db_mode = Some(i);
                    db_clicked = true;
                }
                ui.label(target.name.as_str());
                ui.label(
                    egui::RichText::new(format!(
                        "{}@{}:{}/{} via {} ({})",
                        target.user,
                        target.host,
                        target.port,
                        target.database.as_deref().unwrap_or("-"),
                        target.ssh_target,
                        target.engine.as_str()
                    ))
                    .weak(),
                );
            });
        }
        if db_clicked {
            self.set_target_selection(0, None, None);
            self.selected_net = None;
            self.selected_db = db_mode.filter(|i| *i < self.db_targets.len());
        } else if net_clicked {
            self.set_target_selection(0, None, None);
            self.selected_db = None;
            self.selected_net = net_mode.filter(|i| *i < self.net_targets.len());
        } else {
            let changed = (mode, kube_mode, winrm_mode) != before;
            self.set_target_selection(mode, kube_mode, winrm_mode);
            if changed || local_clicked {
                self.selected_net = None;
                self.selected_db = None;
            }
        }
    }

    /// Name of the selected database target (#724), if any.
    fn selected_db_name(&self) -> Option<String> {
        self.selected_db
            .and_then(|i| self.db_targets.get(i))
            .map(|target| target.name.clone())
    }

    /// Name of the selected network target (#717), if any.
    fn selected_net_name(&self) -> Option<String> {
        self.selected_net
            .and_then(|i| self.net_targets.get(i))
            .map(|target| target.name.clone())
    }

    /// Store the selector's choice, keeping the three kinds exclusive: a
    /// WinRM pick leaves no SSH or cluster selection behind (#711).
    fn set_target_selection(&mut self, mode: usize, kube: Option<usize>, winrm: Option<usize>) {
        let winrm = winrm.filter(|i| *i < self.winrm_targets.len());
        if winrm.is_some() {
            self.target_mode = 0;
            self.selected_kube = None;
        } else {
            self.target_mode = mode;
            self.selected_kube = kube;
        }
        self.selected_winrm = winrm;
    }

    /// Name of the selected WinRM target (#711), if any.
    fn selected_winrm_name(&self) -> Option<String> {
        self.selected_winrm
            .and_then(|i| self.winrm_targets.get(i))
            .map(|target| target.name.clone())
    }

    fn render_ssh_fields(&mut self, ui: &mut egui::Ui) {
        if self.selected_kube.is_some() || self.target_mode == 0 {
            return;
        }
        // Editing connection fields is also a host-list mutation: a renamed
        // alias would make `apply_import` match different rows than the ones
        // the dialog is asking about (#416 review).
        let locked = self.import_dialog.is_some();
        let idx = self.target_mode - 1;
        let mut show = self.show_ssh_password;
        ui.add_enabled_ui(!locked, |ui| {
            let slot = &mut self.ssh_slots[idx];
            egui::Grid::new("ssh_grid")
                .num_columns(2)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Host:");
                    ui.add(
                        egui::TextEdit::singleline(&mut slot.host)
                            .hint_text("192.168.1.100"),
                    );
                    ui.end_row();
                    ui.label("Port:");
                    ui.add(
                        egui::TextEdit::singleline(&mut slot.port)
                            .hint_text("22"),
                    );
                    ui.end_row();
                    ui.label("User:");
                    ui.add(
                        egui::TextEdit::singleline(&mut slot.user)
                            .hint_text("root"),
                    );
                    ui.end_row();
                    ui.label("Alias:");
                    ui.add(example_field(
                        ui,
                        &mut slot.alias,
                        "deploy (required)",
                        120.0,
                    ));
                    ui.end_row();
                    ui.label("Tags:").on_hover_text(hint::SSH_TAGS);
                    ui.add(list_field(ui, &mut slot.tags, "prod, web", 160.0))
                        .on_hover_text(hint::SSH_TAGS);
                    ui.end_row();
                    ui.label("Login:");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut slot.auth, SlotAuth::Agent, "SSH agent");
                        ui.radio_value(&mut slot.auth, SlotAuth::Key, "Key file");
                        ui.radio_value(&mut slot.auth, SlotAuth::Password, "Password");
                    });
                    ui.end_row();
                    match slot.auth {
                        SlotAuth::Password => {
                            ui.label("Password:");
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut show, "Show");
                                secret_text_edit(ui, "ssh_password", &mut slot.password, show);
                            });
                            ui.end_row();
                        }
                        SlotAuth::Key => {
                            let default_key = filar_transport::resolve_key_path(None);
                            // The default path can be longer than the window:
                            // the hint stays short, the path is on hover.
                            let explain =
                                format!("Empty = the default key: {}", default_key.display());
                            ui.label("Key file:").on_hover_text(&explain);
                            ui.add(list_field(ui, &mut slot.key_path, "default key", 240.0))
                                .on_hover_text(explain);
                            ui.end_row();
                        }
                        SlotAuth::Agent => {}
                    }
                });
        });
        // Probed after the fields: an edited path is re-read on the next
        // frame, and only when it actually changed.
        let key_status = self.refresh_key_probe(idx);
        let hint = egui::Color32::from_rgb(140, 140, 140);
        let mut show_passphrase = self.show_key_passphrase;
        ui.add_enabled_ui(!locked, |ui| {
            let slot = &mut self.ssh_slots[idx];
            match slot.auth {
                SlotAuth::Password => {
                    ui.checkbox(
                        &mut slot.save_password,
                        "Save password (encrypted in OS credential store)",
                    );
                }
                SlotAuth::Key => match key_status {
                    Some(Ok(filar_transport::KeyProtection::Encrypted)) => {
                        ui.checkbox(
                            &mut slot.save_passphrase,
                            "Save passphrase (encrypted in OS credential store)",
                        );
                        if slot.save_passphrase {
                            ui.horizontal(|ui| {
                                ui.label("Passphrase:");
                                ui.checkbox(&mut show_passphrase, "Show");
                                secret_text_edit(
                                    ui,
                                    "ssh_key_passphrase",
                                    &mut slot.passphrase,
                                    show_passphrase,
                                );
                            });
                        } else {
                            ui.colored_label(
                                hint,
                                "The key is encrypted: its passphrase is asked in the terminal at launch.",
                            );
                        }
                    }
                    Some(Ok(filar_transport::KeyProtection::Plain)) => {
                        ui.colored_label(hint, "The key has no passphrase.");
                    }
                    Some(Err(e)) => {
                        ui.colored_label(egui::Color32::from_rgb(220, 150, 60), e);
                    }
                    None => {}
                },
                SlotAuth::Agent => {
                    ui.colored_label(
                        hint,
                        "Uses the keys loaded into your SSH agent (ssh-add). On Windows: \
                         the \"OpenSSH Authentication Agent\" service or Pageant.",
                    );
                }
            }
        });
        self.show_ssh_password = show;
        self.show_key_passphrase = show_passphrase;
    }

    fn render_kube_fields(&mut self, ui: &mut egui::Ui) {
        let Some(idx) = self.selected_kube else {
            return;
        };
        let Some(slot) = self.kube_slots.get_mut(idx) else {
            return;
        };
        slot.refresh_contexts();
        let mut check = false;
        egui::Grid::new("kube_grid")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                ui.label("Name:");
                ui.add(example_field(
                    ui,
                    &mut slot.name,
                    "prod-eu (required)",
                    180.0,
                ));
                ui.end_row();
                ui.label("Kubeconfig:").on_hover_text(hint::KUBECONFIG);
                ui.horizontal(|ui| {
                    // Leave room for the Browse… button on the same row.
                    let browse = hint_width(ui, "Browse…") + ui.spacing().item_spacing.x + 8.0;
                    let width = (ui.available_width() - browse).max(220.0);
                    ui.add(example_field(
                        ui,
                        &mut slot.kubeconfig,
                        "~/.kube/config",
                        width,
                    ))
                    .on_hover_text(hint::KUBECONFIG);
                    if ui.button("Browse…").clicked() {
                        if let Some(path) = rfd::FileDialog::new().pick_file() {
                            slot.kubeconfig = path.to_string_lossy().into_owned();
                        }
                    }
                });
                ui.end_row();
                ui.label("Context:");
                let selected = if slot.context.is_empty() {
                    "Select context"
                } else {
                    slot.context.as_str()
                };
                egui::ComboBox::from_id_salt(("kube_context", slot.id))
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for context in &slot.contexts {
                            ui.selectable_value(&mut slot.context, context.clone(), context);
                        }
                    });
                ui.end_row();
                ui.label("Namespaces:").on_hover_text(hint::NAMESPACES);
                ui.add(list_field(ui, &mut slot.namespaces, "shop, pay", 200.0))
                    .on_hover_text(hint::NAMESPACES);
                ui.end_row();
                ui.label("Default namespace:")
                    .on_hover_text(hint::DEFAULT_NAMESPACE);
                ui.add(example_field(
                    ui,
                    &mut slot.default_namespace,
                    "shop",
                    160.0,
                ))
                .on_hover_text(hint::DEFAULT_NAMESPACE);
                ui.end_row();
                ui.label("Timeout, sec:");
                ui.add(egui::TextEdit::singleline(&mut slot.timeout).desired_width(60.0));
                ui.end_row();
                ui.label("Tags:").on_hover_text(hint::KUBE_TAGS);
                ui.add(list_field(ui, &mut slot.tags, "prod, k8s", 180.0))
                    .on_hover_text(hint::KUBE_TAGS);
                ui.end_row();
                // Fields that used to be config.toml-only (#618).
                ui.label("Debug images:").on_hover_text(DEBUG_IMAGES_HINT);
                ui.add(list_field(
                    ui,
                    &mut slot.debug_images,
                    "busybox:1.37",
                    220.0,
                ))
                .on_hover_text(DEBUG_IMAGES_HINT);
                ui.end_row();
                // What an empty list means matters without hovering.
                if slot.debug_images.trim().is_empty() {
                    grid_note(ui, hint::DEBUG_IMAGES_EMPTY);
                }
                ui.label("Diagnostic ports:")
                    .on_hover_text(hint::DIAGNOSTIC_PORTS);
                ui.add(list_field(
                    ui,
                    &mut slot.diagnostic_ports,
                    "8080, 6060",
                    180.0,
                ))
                .on_hover_text(hint::DIAGNOSTIC_PORTS);
                ui.end_row();
                ui.label("Reveal ConfigMaps:")
                    .on_hover_text(hint::REVEAL_CONFIGMAPS);
                ui.add(list_field(
                    ui,
                    &mut slot.reveal_configmaps,
                    "shop/app-config",
                    220.0,
                ))
                .on_hover_text(hint::REVEAL_CONFIGMAPS);
                ui.end_row();
                ui.label("Reveal env:").on_hover_text(hint::REVEAL_ENV);
                ui.add(list_field(
                    ui,
                    &mut slot.reveal_env,
                    "shop/web-1/LOG_LEVEL",
                    220.0,
                ))
                .on_hover_text(hint::REVEAL_ENV);
                ui.end_row();
                ui.label("Connection:");
                check = ui
                    .add_enabled(!slot.check_in_flight, egui::Button::new("Check"))
                    .on_hover_text("Make one read-only pod-list request")
                    .clicked();
                ui.end_row();
            });
        if !slot.context_error.is_empty() {
            ui.colored_label(egui::Color32::from_rgb(220, 150, 60), &slot.context_error);
        } else if slot.contexts.is_empty() {
            ui.label(egui::RichText::new("No contexts read from this kubeconfig.").weak());
        }
        if slot.check_in_flight {
            ui.label("Checking…");
        } else if !slot.check_status.is_empty() {
            ui.label(&slot.check_status);
        }
        if check {
            match slot.to_cluster() {
                Ok(target) => self.start_kube_check(idx, target),
                Err(msg) => self.set_other_error(msg),
            }
        }
    }

    fn start_kube_check(&mut self, idx: usize, target: filar_core::KubeCluster) {
        let Some(slot) = self.kube_slots.get_mut(idx) else {
            return;
        };
        slot.check_in_flight = true;
        slot.check_status.clear();
        let slot_id = slot.id;
        let tx = self.kube_check_tx.clone();
        std::thread::spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(check_kubernetes_target(&target)),
                Err(e) => Err(format!("cannot start the Kubernetes check runtime: {e}")),
            };
            let _ = tx.send(KubeCheckResult {
                slot_id,
                target,
                result,
            });
        });
    }

    fn poll_kube_checks(&mut self, ctx: &egui::Context) {
        while let Ok(done) = self.kube_check_rx.try_recv() {
            if let Some(slot) = self
                .kube_slots
                .iter_mut()
                .find(|slot| slot.id == done.slot_id)
            {
                slot.check_in_flight = false;
                slot.check_status = if slot.to_cluster().ok().as_ref() == Some(&done.target) {
                    match done.result {
                        Ok(message) => message,
                        Err(message) => format!("Check failed: {message}"),
                    }
                } else {
                    "Check result discarded: the cluster fields changed.".to_string()
                };
            }
            ctx.request_repaint();
        }
    }

    /// Whether the selected slot's key file is encrypted, re-read only when
    /// its path changed (#489). `None` unless the slot uses key login.
    fn refresh_key_probe(
        &mut self,
        idx: usize,
    ) -> Option<Result<filar_transport::KeyProtection, String>> {
        let slot = self.ssh_slots.get(idx)?;
        if slot.auth != SlotAuth::Key {
            return None;
        }
        let path = slot.resolved_key_path();
        if self.key_probe.as_ref().map(|p| &p.path) != Some(&path) {
            let result = filar_transport::key_protection(&path).map_err(|e| e.to_string());
            self.key_probe = Some(KeyProbe { path, result });
        }
        self.key_probe.as_ref().map(|p| p.result.clone())
    }

    fn render_llm_settings(&mut self, ui: &mut egui::Ui) {
        ui.heading("Models");
        let profile_names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        if profile_names.is_empty() {
            ui.label("No profiles defined. Click Add to create one.");
            if ui.button("Add Profile").clicked() {
                self.profiles.push(LlmProfileData {
                    name: "default".into(), model: String::new(),
                    api_base_url: String::new(),
                    key_env: filar_core::secrets::env_vars::LLM_API_KEY.into(),
                    api_key: String::new(), temperature: String::new(),
                    max_tokens: String::new(), top_p: String::new(),
                    extra_body: String::new(), compact_at_tokens: String::new(),
                });
                self.selected_profile = 0;
                self.save_profiles();
            }
            return;
        }
        ui.horizontal(|ui| {
            egui::ComboBox::from_label("Profile")
                .selected_text(&profile_names[self.selected_profile])
                .show_ui(ui, |ui| {
                    for (i, name) in profile_names.iter().enumerate() {
                        if ui.selectable_label(i == self.selected_profile, name).clicked() {
                            self.selected_profile = i;
                        }
                    }
                });
            if ui.button("+").on_hover_text("Add profile").clicked() {
                let name = unique_profile_name(&self.profiles, "profile");
                let key_env = format!("api_key_{name}");
                self.profiles.push(LlmProfileData {
                    name, key_env,
                    model: String::new(), api_base_url: String::new(),
                    api_key: String::new(), temperature: String::new(),
                    max_tokens: String::new(), top_p: String::new(),
                    extra_body: String::new(), compact_at_tokens: String::new(),
                });
                self.selected_profile = self.profiles.len() - 1;
                self.save_profiles();
            }
            if self.profiles.len() > 1 && ui.button("X").on_hover_text("Delete profile").clicked() {
                // Validate what the list *would* be before touching anything.
                // `delete_secret` is irreversible and `save_profiles` may now
                // refuse to write, which would strand the profile in
                // settings.json with its API key already gone from the OS store.
                let idx = self.selected_profile;
                let remaining = self
                    .profiles
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != idx)
                    .map(|(_, p)| p);
                match validate_all_profile_fields(remaining) {
                    Err(msg) => self.set_profile_error(msg),
                    Ok(()) => {
                        delete_secret(&self.profiles[idx].key_env);
                        self.profiles.remove(idx);
                        self.selected_profile = idx.min(self.profiles.len().saturating_sub(1));
                        self.save_profiles();
                    }
                }
            }
        });
        let mut show_api_key = self.show_api_key;
        {
            let p = &mut self.profiles[self.selected_profile];
            ui.horizontal(|ui| { ui.label("Name:"); ui.text_edit_singleline(&mut p.name); });
            ui.horizontal(|ui| { ui.label("Model:"); ui.text_edit_singleline(&mut p.model); });
            ui.horizontal(|ui| {
                ui.label("API URL:");
                ui.add(example_field(
                    ui,
                    &mut p.api_base_url,
                    "e.g. http://localhost:11434/v1",
                    280.0,
                ));
            });
            ui.horizontal(|ui| {
                ui.label("API key:");
                ui.checkbox(&mut show_api_key, "Show");
                secret_text_edit(
                    ui,
                    ("api_key", self.selected_profile),
                    &mut p.api_key,
                    show_api_key,
                );
            });
            ui.horizontal(|ui| {
                ui.label("Key env:").on_hover_text(hint::KEY_ENV);
                ui.add(example_field(ui, &mut p.key_env, "DEEPSEEK_API_KEY", 200.0))
                    .on_hover_text(hint::KEY_ENV);
            });
            if p.key_env.trim().is_empty() {
                let url = if p.api_base_url.trim().is_empty() {
                    "(set API URL above)".to_string()
                } else {
                    p.api_base_url.trim().to_string()
                };
                ui.colored_label(
                    egui::Color32::from_rgb(180, 180, 100),
                    format!(
                        "No API key — requests go only to {url} (local / air-gapped)."
                    ),
                );
            } else if p.api_key.trim().is_empty() {
                ui.colored_label(
                    egui::Color32::from_rgb(140, 140, 140),
                    "API key empty: loaded from OS store / env on Launch, or clear Key env for local models.",
                );
            }
            ui.horizontal(|ui| { ui.label("Temp:"); ui.text_edit_singleline(&mut p.temperature); });
            ui.horizontal(|ui| {
                let explain = "Upper bound on the length of a single reply, in tokens, \
                     reasoning included. A reply that hits it is retried with \
                     more; for reasoning models set 16384 or higher. Empty = the \
                     default shown in grey.";
                ui.label("Max tokens:").on_hover_text(explain);
                ui.add(example_field(
                    ui,
                    &mut p.max_tokens,
                    &filar_core::DEFAULT_MAX_TOKENS.to_string(),
                    160.0,
                ))
                .on_hover_text(explain);
            });
            ui.horizontal(|ui| {
                let explain = "Nucleus sampling: above 0.0 and up to 1.0. Empty = \
                     the provider decides.";
                ui.label("Top-p:").on_hover_text(explain);
                ui.add(example_field(ui, &mut p.top_p, "0.9", 160.0))
                    .on_hover_text(explain);
            });
            ui.horizontal(|ui| {
                let explain = "Prompt tokens at which the session history is compacted. \
                     Set below the model's context window. Empty = the default \
                     shown in grey; 0 = off for this profile.";
                ui.label("Compact at:").on_hover_text(explain);
                ui.add(example_field(
                    ui,
                    &mut p.compact_at_tokens,
                    &filar_core::DEFAULT_COMPACT_AT_TOKENS.to_string(),
                    160.0,
                ))
                .on_hover_text(explain);
            });
            ui.label("Extra body (JSON):");
            ui.add(egui::TextEdit::multiline(&mut p.extra_body)
                .hint_text("e.g. {\"thinking\":{\"type\":\"disabled\"}}")
                .desired_rows(2).desired_width(f32::INFINITY));
        }
        self.show_api_key = show_api_key;

        ui.separator();
        ui.label("Arbiter profile (optional — independent command audit before confirm):");
        let mut arbiter_choice = self.arbiter_profile.clone().unwrap_or_default();
        let same_label = "(same as session profile)";
        egui::ComboBox::from_label("Arbiter")
            .selected_text(if arbiter_choice.is_empty() {
                same_label
            } else {
                &arbiter_choice
            })
            .show_ui(ui, |ui| {
                if ui.selectable_label(arbiter_choice.is_empty(), same_label).clicked() {
                    arbiter_choice.clear();
                }
                for name in &profile_names {
                    if ui.selectable_label(arbiter_choice == *name, name).clicked() {
                        arbiter_choice = name.clone();
                    }
                }
            });
        self.arbiter_profile = if arbiter_choice.is_empty() {
            None
        } else {
            Some(arbiter_choice)
        };
        ui.label(
            egui::RichText::new(
                "Tip: a different vendor catches mismatches between command and explanation.",
            )
            .small()
            .weak(),
        );

        ui.separator();
        self.render_risk_scorer(ui);

        ui.separator();
        self.render_audit(ui);
    }

    /// Audit journal settings (#699): the local, append-only command
    /// journal. Off by default — writing commands to disk is opt-in.
    fn render_audit(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.audit;
        ui.checkbox(&mut d.enabled, "Audit journal")
            .on_hover_text(
                "Record every confirmed command to a local append-only JSONL journal: \
                 what ran, who decided, the safety rating and the arbiter verdict. \
                 Secret values are masked before a line is written. Nothing leaves \
                 this machine. Off by default.",
            );
        if !d.enabled {
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Directory:");
            ui.add(
                egui::TextEdit::singleline(&mut d.path)
                    .hint_text("(OS data directory)")
                    .desired_width(f32::INFINITY),
            );
        });
        ui.label(
            egui::RichText::new(format!(
                "Empty = {}. {}",
                d.default_hint,
                audit_retention_hint(d.retention_days)
            ))
            .small()
            .weak(),
        );
    }

    /// Command safety scorer settings (#552): a decision model that rates
    /// every command the agent proposes, 0–100% (100% = safe). Separate from
    /// the LLM profiles and the arbiter, with its own address and key.
    fn render_risk_scorer(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.risk_scorer;
        ui.checkbox(&mut d.enabled, "Command safety score")
            .on_hover_text(
                "A separate decision model rates every command the agent proposes: \
                 0–100%, 100% = safe. Shown in the confirmation dialog and next to \
                 the command. Advisory only — it never approves or blocks anything.",
            );
        if !d.enabled {
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Type:");
            if ui.radio(!d.chat_logprobs, "Decisions API").clicked() {
                d.set_chat_logprobs(false);
            }
            if ui
                .radio(d.chat_logprobs, "Chat + logprobs")
                .on_hover_text(
                    "Any OpenAI-compatible chat model whose server returns logprobs \
                     (e.g. a local llama.cpp or vLLM server).",
                )
                .clicked()
            {
                d.set_chat_logprobs(true);
            }
        });
        if !d.chat_logprobs && d.base_url.trim().is_empty() {
            d.base_url = RISK_DECISIONS_BASE_URL.to_string();
        }
        ui.horizontal(|ui| {
            ui.label("Address:");
            ui.add(
                egui::TextEdit::singleline(&mut d.base_url)
                    .hint_text(if d.chat_logprobs {
                        "http://127.0.0.1:8080/v1"
                    } else {
                        RISK_DECISIONS_BASE_URL
                    })
                    .desired_width(f32::INFINITY),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Model:");
            ui.add(
                egui::TextEdit::singleline(&mut d.model)
                    .hint_text(if d.chat_logprobs {
                        "local model name"
                    } else {
                        RISK_DECISIONS_MODEL_HINT
                    })
                    .desired_width(f32::INFINITY),
            );
        });
        let mut keyless = d.keyless;
        if ui.checkbox(&mut keyless, "No key (local server)").changed() {
            d.set_keyless(keyless);
        }
        if !d.keyless {
            ui.horizontal(|ui| {
                ui.label("Key name:");
                let resp = ui
                    .add(egui::TextEdit::singleline(&mut d.key_env).desired_width(180.0))
                    .on_hover_text("Environment variable / OS store entry the key is kept under.");
                // The "saved" status is for the name it was checked under:
                // re-check once the name is edited, not on every keystroke.
                if resp.lost_focus() && d.key_env.trim() != d.key_checked_for {
                    d.refresh_key_saved();
                }
            });
            let saved = d.key_saved_now();
            ui.horizontal(|ui| {
                ui.label("Key:");
                let id = ui.make_persistent_id("risk_scorer_key");
                apply_focused_secret_paste(ui, id, &mut d.key);
                ui.add(
                    egui::TextEdit::singleline(&mut d.key)
                        .id(id)
                        .password(true)
                        .hint_text(if saved { "saved — type to replace" } else { "not set" })
                        .desired_width(180.0),
                );
                ui.label(
                    egui::RichText::new(if saved { "saved" } else { "not set" })
                        .small()
                        .weak(),
                );
            });
        }
        egui::CollapsingHeader::new("Advanced")
            .id_salt("risk_scorer_advanced")
            .default_open(d.advanced_open)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Warn below %:");
                    ui.add(egui::TextEdit::singleline(&mut d.warn_below).desired_width(50.0));
                    ui.label("Danger below %:");
                    ui.add(egui::TextEdit::singleline(&mut d.danger_below).desired_width(50.0));
                });
                ui.label(
                    egui::RichText::new(
                        "Colours of the rating. Tune them to the model: probabilities differ between models.",
                    )
                    .small()
                    .weak(),
                );
            });
    }

    /// The Logs tab (#584): `[[log_sources]]` the agent may search with
    /// `query_logs`, each with a Check.
    fn render_log_sources(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Log sources").strong());
        ui.label(
            egui::RichText::new(
                "Centralised log stores the agent searches with query_logs (read-only). \
                 Keys go to the OS credential store at Launch, never to config.toml.",
            )
            .small()
            .weak(),
        );
        let mut remove = None;
        let mut check = None;
        let cluster_names: Vec<String> = self.kube_slots.iter().map(|k| k.name.clone()).collect();
        for (i, d) in self.log_sources.iter_mut().enumerate() {
            let title = format!(
                "{} ({})",
                if d.name.trim().is_empty() { "new source" } else { d.name.trim() },
                d.kind.as_str()
            );
            egui::CollapsingHeader::new(title)
                .id_salt(("log_source", d.id))
                .default_open(d.name.trim().is_empty())
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Name:");
                        let resp = ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(160.0));
                        if resp.lost_focus() && d.key_env.trim().is_empty() && d.auth.needs_key() {
                            d.key_env = suggested_log_key_env(&d.name);
                        }
                        ui.label("Kind:");
                        egui::ComboBox::from_id_salt(("log_kind", d.id))
                            .selected_text(d.kind.as_str())
                            .show_ui(ui, |ui| {
                                for kind in filar_core::LogSourceKind::ALL {
                                    ui.selectable_value(&mut d.kind, kind, kind.as_str());
                                }
                            });
                    });
                    if !d.kind.auths().contains(&d.auth) {
                        d.auth = filar_core::LogAuth::None;
                    }
                    ui.horizontal(|ui| {
                        ui.label("URL:");
                        ui.add(
                            egui::TextEdit::singleline(&mut d.url)
                                .hint_text("https://vlogs.example.com")
                                .desired_width(f32::INFINITY),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("Auth:");
                        egui::ComboBox::from_id_salt(("log_auth", d.id))
                            .selected_text(d.auth.as_str())
                            .show_ui(ui, |ui| {
                                for auth in d.kind.auths() {
                                    ui.selectable_value(&mut d.auth, *auth, auth.as_str());
                                }
                            });
                        if d.auth == filar_core::LogAuth::Basic {
                            ui.label("User:");
                            ui.add(egui::TextEdit::singleline(&mut d.user).desired_width(120.0));
                        }
                    });
                    if d.auth.needs_key() {
                        // Only once the source has a name: an early generic
                        // name would stay and two sources would share a key.
                        if d.key_env.trim().is_empty() && !d.name.trim().is_empty() {
                            d.key_env = suggested_log_key_env(&d.name);
                        }
                        ui.horizontal(|ui| {
                            ui.label("Key name:");
                            let resp = ui
                                .add(egui::TextEdit::singleline(&mut d.key_env).desired_width(200.0))
                                .on_hover_text("Environment variable / OS store entry the key is kept under.");
                            if resp.lost_focus() && d.key_env.trim() != d.key_checked_for {
                                d.refresh_key_saved();
                            }
                        });
                        let saved = d.key_saved_now();
                        ui.horizontal(|ui| {
                            ui.label("Key:");
                            let id = ui.make_persistent_id(("log_source_key", d.id));
                            apply_focused_secret_paste(ui, id, &mut d.key);
                            ui.add(
                                egui::TextEdit::singleline(&mut d.key)
                                    .id(id)
                                    .password(true)
                                    .hint_text(if saved { "saved — type to replace" } else { "not set" })
                                    .desired_width(200.0),
                            );
                            ui.label(egui::RichText::new(if saved { "saved" } else { "not set" }).small().weak());
                        });
                    }
                    ui.horizontal(|ui| match d.kind {
                        filar_core::LogSourceKind::VictoriaLogs => {
                            ui.label("Tenant:");
                            ui.add(egui::TextEdit::singleline(&mut d.tenant).hint_text("0:0").desired_width(80.0));
                        }
                        filar_core::LogSourceKind::Loki => {
                            ui.label("Tenant (X-Scope-OrgID):");
                            ui.add(egui::TextEdit::singleline(&mut d.tenant).desired_width(120.0));
                        }
                        filar_core::LogSourceKind::OpenSearch | filar_core::LogSourceKind::Elasticsearch => {
                            ui.label("Index:");
                            ui.add(egui::TextEdit::singleline(&mut d.index).hint_text("logs-*").desired_width(160.0));
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Kubernetes fields:");
                        let shown = if d.k8s_fields.is_empty() {
                            format!(
                                "default ({})",
                                filar_core::K8sFieldPreset::default_for(d.kind).as_str()
                            )
                        } else {
                            d.k8s_fields.clone()
                        };
                        egui::ComboBox::from_id_salt(("log_k8s", d.id))
                            .selected_text(shown)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut d.k8s_fields, String::new(), "default");
                                for preset in filar_core::K8sFieldPreset::ALL {
                                    ui.selectable_value(&mut d.k8s_fields, preset.as_str().to_string(), preset.as_str());
                                }
                            });
                    });
                    ui.horizontal(|ui| {
                        ui.label("Max window (h):");
                        ui.add(egui::TextEdit::singleline(&mut d.max_window_hours).desired_width(40.0));
                        ui.label("Max lines:");
                        ui.add(egui::TextEdit::singleline(&mut d.max_lines).desired_width(50.0));
                        ui.label("Timeout (s):");
                        ui.add(egui::TextEdit::singleline(&mut d.timeout_secs).desired_width(40.0));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Clusters:");
                        ui.add(example_field(ui, &mut d.clusters, &cluster_names.join(", "), 200.0))
                        .on_hover_text("[[kube_clusters]] whose logs this source holds — enables pod_logs_history there.");
                        ui.label("Tags:");
                        ui.add(egui::TextEdit::singleline(&mut d.tags).desired_width(120.0));
                    });
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!d.check_in_flight, egui::Button::new("Check"))
                            .on_hover_text("One query over the last 5 minutes with limit 1.")
                            .clicked()
                        {
                            check = Some(i);
                        }
                        if ui.button("Remove").clicked() {
                            remove = Some(i);
                        }
                        if d.check_in_flight {
                            ui.label(egui::RichText::new("checking…").small().weak());
                        } else if !d.check_status.is_empty() {
                            ui.label(egui::RichText::new(&d.check_status).small());
                        }
                    });
                });
        }
        if let Some(i) = check {
            self.start_log_check(i, ui.ctx().clone());
        }
        if let Some(i) = remove {
            self.log_sources.remove(i);
        }
        if ui.button("Add source").clicked() {
            let id = self.next_log_source_id;
            self.next_log_source_id += 1;
            self.log_sources.push(LogSourceDraft::blank(id));
        }
    }

    fn start_log_check(&mut self, idx: usize, ctx: egui::Context) {
        let Some(d) = self.log_sources.get_mut(idx) else {
            return;
        };
        let cfg = match d.to_config() {
            Ok(cfg) => cfg,
            Err(msg) => {
                d.check_status = msg;
                return;
            }
        };
        let key = d.key_for_check();
        if cfg.auth_kind().is_some_and(filar_core::LogAuth::needs_key) && key.is_empty() {
            d.check_status = format!("Check failed: no key under {} (type it above)", cfg.key_env);
            return;
        }
        d.check_in_flight = true;
        d.check_status.clear();
        let id = d.id;
        let tx = self.log_check_tx.clone();
        std::thread::spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(check_log_source(&cfg, &key)),
                Err(e) => Err(format!("cannot start the check runtime: {e}")),
            };
            let _ = tx.send(LogCheckResult { id, config: cfg, result });
            // Wake the UI: nothing else would until the next input event.
            ctx.request_repaint();
        });
    }

    fn poll_log_checks(&mut self, ctx: &egui::Context) {
        while let Ok(done) = self.log_check_rx.try_recv() {
            if let Some(d) = self.log_sources.iter_mut().find(|d| d.id == done.id) {
                d.check_in_flight = false;
                d.check_status = if d.to_config().ok().as_ref() == Some(&done.config) {
                    match done.result {
                        Ok(message) => message,
                        Err(message) => format!("Check failed: {message}"),
                    }
                } else {
                    "Check result discarded: the source fields changed.".to_string()
                };
            }
            ctx.request_repaint();
        }
    }

    /// The Secrets tab (#695): the `[secret_provider]` chain — password
    /// managers consulted for API keys, SSH passwords and key passphrases.
    fn render_secret_provider(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Secret provider").strong());
        ui.label(
            egui::RichText::new(
                "Password managers consulted for API keys, SSH passwords and key passphrases, \
                 in order — the first non-empty answer wins. Only references are written to \
                 config.toml, never a secret value.",
            )
            .small()
            .weak(),
        );
        let mut check = false;
        let d = &mut self.secret_provider;
        ui.checkbox(&mut d.enabled, "Use a secret provider chain");
        if !d.enabled {
            ui.label(
                egui::RichText::new(
                    "Off: secrets come from the OS credential store, then the environment.",
                )
                .small()
                .weak(),
            );
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Cache TTL (s):");
            ui.add(egui::TextEdit::singleline(&mut d.cache_ttl_secs).desired_width(60.0))
                .on_hover_text("How long a resolved value is cached. 0 disables caching.");
        });
        ui.label(egui::RichText::new("Order (first non-empty answer wins):").small());
        let mut remove = None;
        let mut move_up = None;
        let mut move_down = None;
        for (i, kind) in d.order.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(format!("{}.", i + 1));
                ui.label(kind.as_str());
                // ⬆/⬇ (U+2B06/U+2B07), like the Hosts tab: egui's default
                // proportional fonts carry these glyphs (NotoEmoji,
                // emoji-icon-font), unlike ↑/↓ (U+2191/U+2193), which drew
                // tofu boxes in #738 (#754).
                if ui
                    .add_enabled(i > 0, egui::Button::new(MOVE_UP_GLYPH).small())
                    .on_hover_text("Move up")
                    .clicked()
                {
                    move_up = Some(i);
                }
                if ui
                    .add_enabled(
                        i + 1 < d.order.len(),
                        egui::Button::new(MOVE_DOWN_GLYPH).small(),
                    )
                    .on_hover_text("Move down")
                    .clicked()
                {
                    move_down = Some(i);
                }
                if ui.button("Remove").clicked() {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = move_up {
            d.order.swap(i, i - 1);
        }
        if let Some(i) = move_down {
            d.order.swap(i, i + 1);
        }
        if let Some(i) = remove {
            d.order.remove(i);
        }
        ui.horizontal(|ui| {
            ui.label("Add:");
            for kind in ["keyring", "env", "onepassword", "bitwarden", "keepassxc"] {
                if !d.has_kind(kind) && ui.button(kind).clicked() {
                    d.order.push(kind.to_string());
                }
            }
        });
        if d.has_kind("onepassword") {
            ui.label(egui::RichText::new("1Password items").strong());
            ui.label(
                egui::RichText::new(
                    "One per line: logical name = op://vault/item/field. \
                     Needs the 1Password CLI (`op`), signed in.",
                )
                .small()
                .weak(),
            );
            ui.add(
                egui::TextEdit::multiline(&mut d.onepassword_items)
                    .hint_text("FILAR_LLM_API_KEY = op://Private/OpenRouter/credential")
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
        }
        if d.has_kind("bitwarden") {
            ui.label(egui::RichText::new("Bitwarden items").strong());
            ui.label(
                egui::RichText::new(
                    "One per line: logical name = item id. \
                     Needs the Bitwarden CLI (`bw`), unlocked (BW_SESSION).",
                )
                .small()
                .weak(),
            );
            ui.add(
                egui::TextEdit::multiline(&mut d.bitwarden_items)
                    .hint_text("FILAR_LLM_API_KEY = 4c8f9a2e-1b3d-4e5f-8a9b-0c1d2e3f4a5b")
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
        }
        if d.has_kind("keepassxc") {
            ui.label(egui::RichText::new("KeePassXC").strong());
            ui.horizontal(|ui| {
                ui.label("Database:");
                ui.add(
                    egui::TextEdit::singleline(&mut d.keepassxc_database)
                        .hint_text("C:\\Users\\me\\secrets.kdbx")
                        .desired_width(f32::INFINITY),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Attribute:");
                ui.add(egui::TextEdit::singleline(&mut d.keepassxc_attribute).desired_width(100.0))
                    .on_hover_text("Entry attribute to read (keepassxc-cli show -a). Empty = password.");
            });
            ui.label(
                egui::RichText::new(
                    "Entries, one per line: logical name = entry path. \
                     Needs the KeePassXC CLI (`keepassxc-cli`).",
                )
                .small()
                .weak(),
            );
            ui.add(
                egui::TextEdit::multiline(&mut d.keepassxc_entries)
                    .hint_text("FILAR_LLM_API_KEY = Servers/OpenRouter")
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
            let saved = d.db_password_saved;
            let password_before = d.db_password.clone();
            ui.horizontal(|ui| {
                ui.label("Database password:");
                let id = ui.make_persistent_id("keepassxc_db_password");
                apply_focused_secret_paste(ui, id, &mut d.db_password);
                ui.add(
                    egui::TextEdit::singleline(&mut d.db_password)
                        .id(id)
                        .password(true)
                        .hint_text(if saved { "saved — type to replace" } else { "not set" })
                        .desired_width(200.0),
                );
                ui.label(egui::RichText::new(if saved { "saved" } else { "not set" }).small().weak());
            });
            // A replaced password was never tested: drop the old Check line.
            if d.db_password != password_before {
                d.check_status.clear();
                d.check_rev += 1;
            }
            ui.label(
                egui::RichText::new(format!(
                    "Saved to the OS credential store at Launch under {KEEPASSXC_DB_PASSWORD_NAME} — never to a file.",
                ))
                .small()
                .weak(),
            );
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Check name:");
            let name_response =
                ui.add(egui::TextEdit::singleline(&mut d.check_name).desired_width(200.0))
                    .on_hover_text("Logical name to resolve, e.g. FILAR_LLM_API_KEY or ssh_target:<name>.");
            if name_response.changed() {
                d.check_status.clear();
                d.check_rev += 1;
            }
            if ui
                .add_enabled(!d.check_in_flight, egui::Button::new("Check"))
                .on_hover_text("Resolves one name through the chain. The value is never shown.")
                .clicked()
            {
                check = true;
            }
        });
        if d.check_in_flight {
            ui.label(egui::RichText::new("checking…").small().weak());
        } else if !d.check_status.is_empty() {
            ui.label(egui::RichText::new(&d.check_status).small());
        }
        if check {
            self.start_secret_check(ui.ctx().clone());
        }
    }

    fn start_secret_check(&mut self, ctx: egui::Context) {
        let d = &mut self.secret_provider;
        let cfg = match d.to_config() {
            Ok(Some(cfg)) => cfg,
            Ok(None) => {
                d.check_status = "Secret provider is switched off.".to_string();
                return;
            }
            Err(msg) => {
                d.check_status = msg;
                return;
            }
        };
        let name = d.check_name.trim().to_string();
        if name.is_empty() {
            d.check_status = "Enter the logical name to check.".to_string();
            return;
        }
        // A typed database password is used for the Check before it is saved.
        let db_password = {
            let typed = sanitize_secret_clipboard(&d.db_password);
            (!typed.is_empty()).then_some(typed)
        };
        d.check_in_flight = true;
        d.check_status.clear();
        let rev = d.check_rev;
        let tx = self.sp_check_tx.clone();
        let worker = std::thread::Builder::new()
            .name("secret-check".into())
            .spawn(move || {
                // Providers are synchronous (CLI calls with their own timeout):
                // a plain thread is enough, no async runtime.
                let result = filar_core::ChainSecretProvider::from_config_with_keepassxc_password(
                    &cfg,
                    db_password,
                )
                .map_err(|e| e.to_string())
                .and_then(|chain| {
                    // Drop the value right here: only "resolved" reaches the UI.
                    filar_core::SecretProvider::get(&chain, &name)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                });
                let _ = tx.send(SecretCheckResult { config: cfg, name, rev, result });
                // Wake the UI: nothing else would until the next input event.
                ctx.request_repaint();
            });
        if let Err(e) = worker {
            // The OS refused a thread: report it and let the user retry
            // instead of panicking in the UI callback (#695 review).
            d.check_in_flight = false;
            d.check_status = format!("Check failed: could not start the worker thread: {e}");
        }
    }

    fn poll_secret_checks(&mut self, ctx: &egui::Context) {
        while let Ok(done) = self.sp_check_rx.try_recv() {
            let d = &mut self.secret_provider;
            d.check_in_flight = false;
            d.check_status = if d.check_rev == done.rev
                && d.to_config().ok().flatten().as_ref() == Some(&done.config)
            {
                secret_check_status(&done.name, &done.result)
            } else {
                "Check result discarded: the provider fields changed.".to_string()
            };
            ctx.request_repaint();
        }
    }

    /// Every log source must be complete, uniquely named, and linked only to
    /// clusters the launcher knows (#584).
    fn validate_log_sources(&self) -> Result<Vec<filar_core::LogSourceConfig>, String> {
        // By name: a cluster row with other problems is reported by the
        // cluster validation itself, not as "not in the list" here.
        let known: std::collections::HashSet<String> = self
            .kube_slots
            .iter()
            .map(|k| k.name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for d in self.log_sources.iter().filter(|d| !d.is_blank()) {
            let cfg = d.to_config().map_err(|e| logs_tab_error(&e))?;
            if !seen.insert(cfg.name.clone()) {
                return Err(logs_tab_error(&format!("Log source {}: the name is used twice", cfg.name)));
            }
            if let Some(cluster) = cfg.clusters.iter().find(|c| !known.contains(*c)) {
                return Err(logs_tab_error(&format!(
                    "Log source {}: cluster {cluster} is not in the cluster list",
                    cfg.name
                )));
            }
            out.push(cfg);
        }
        Ok(out)
    }

    /// Folder picker for the Ctrl+S session export directory.
    fn render_save_dir_field(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Save directory:");
            let mut display = match &self.save_dir {
                Some(p) => p.display().to_string(),
                None => "CWD (where filar was launched)".to_string(),
            };
            ui.add(
                egui::TextEdit::singleline(&mut display)
                    .desired_width(240.0)
                    .interactive(false),
            );
            if ui.button("Browse…").clicked() {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.save_dir = Some(dir);
                }
            }
            if self.save_dir.is_some() && ui.button("Reset").clicked() {
                self.save_dir = None;
            }
        });
    }

    /// Import hosts from a file the user picks (#416): parse it, then either
    /// apply it directly or open the collision dialog. A failed parse shows
    /// an error and changes nothing.
    fn start_host_import(&mut self) {
        // Belt-and-braces: the Import button is disabled while a staged
        // decision is pending — a second file must not replace it (#416 review).
        if self.import_dialog.is_some() {
            return;
        }
        // The last file operation's verdict does not survive a new attempt.
        self.file_status.clear();
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Host list", &["toml", "csv"])
            .pick_file()
        else {
            return;
        };
        match stage_import(&mut self.ssh_slots, &path) {
            Err(msg) => self.set_other_error(format!("Import failed: {msg}")),
            Ok(ImportStaged::Applied(outcome)) => {
                self.clear_error();
                self.file_status = import_status_line(&outcome);
            }
            Ok(ImportStaged::NeedsDecision {
                rows,
                collisions,
                kube_skipped,
            }) => {
                self.import_dialog = Some(ImportDialog {
                    rows,
                    collisions,
                    kube_skipped,
                });
            }
        }
    }

    /// Export the host list to a TOML file the user picks (#417) — the very
    /// format `Import…` reads back, safe to commit and share. Secrets are
    /// never written (invariant #3).
    fn start_host_export(&mut self) {
        // The last file operation's verdict does not survive a new attempt.
        self.file_status.clear();
        // Serialize in its own scope: the borrow of `ssh_slots` must end
        // before the status fields are written.
        let prepared = {
            let rows: Vec<&SshSlot> = self
                .ssh_slots
                .iter()
                .filter(|s| !s.host.trim().is_empty())
                .collect();
            if rows.is_empty() {
                let kube_skipped = self.kube_slots.iter().filter(|slot| !slot.is_blank()).count();
                if kube_skipped > 0 {
                    self.clear_error();
                    self.file_status = format!(
                        "Export: no SSH hosts; {kube_skipped} Kubernetes cluster(s) skipped"
                    );
                }
                return;
            }
            export_hosts_toml(&rows).map(|text| (text, rows.len()))
        };
        let (text, count) = match prepared {
            Ok(prepared) => prepared,
            Err(msg) => {
                self.set_other_error(format!("Export failed: {msg}"));
                return;
            }
        };
        let kube_skipped = self
            .kube_slots
            .iter()
            .filter(|slot| !slot.is_blank())
            .count();
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Host list", &["toml"])
            .set_file_name("filar-hosts.toml")
            .save_file()
        else {
            return;
        };
        match std::fs::write(&path, text) {
            Ok(()) => {
                self.clear_error();
                self.file_status = export_status_line(count, kube_skipped, &path);
            }
            Err(e) => self.set_other_error(format!("Export failed: {e}")),
        }
    }

    /// Groups tab (#418): name, tag rule, policy, limits and a live preview
    /// of the current composition. The preview is the point — the blast
    /// radius must be visible while the rule is written, not at the first
    /// run.
    fn render_groups(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(format!("Groups ({}):", self.host_groups.len()));
            if ui
                .button("+ Add group")
                .on_hover_text("Define a group by tag intersection")
                .clicked()
            {
                self.add_group();
            }
        });
        ui.label(
            egui::RichText::new(
                "A group selects SSH hosts that carry all of its tags, or the pods of \
                 Kubernetes clusters. It carries the policy and limits for the fleet dialogue.",
            )
            .small()
            .weak(),
        );
        if self.host_groups.is_empty() {
            ui.label(egui::RichText::new("  (no groups yet)").weak());
            return;
        }
        // One pointer delivers at most one click per frame: a single pending
        // action applied after the loop, like the host list (#411).
        let mut action: Option<GroupAction> = None;
        // The preview reads the same merged list a launch would use, built
        // once before the loop — current tag edits included (#418).
        let targets = self.launch_ssh_targets();
        let profile_names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        // Kubernetes clusters a group can select (#615), and their tags for
        // the "this is a cluster tag" hint.
        let cluster_names: Vec<String> = self
            .kube_slots
            .iter()
            .map(|k| k.name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        let cluster_tags: Vec<String> = self
            .kube_slots
            .iter()
            .flat_map(|k| parse_tags(&k.tags))
            .collect();
        let count = self.host_groups.len();
        for i in 0..count {
            let draft = &mut self.host_groups[i];
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.name)
                            .hint_text("Work prod")
                            .desired_width(150.0),
                    );
                    if ui
                        .add_enabled(i > 0, egui::Button::new("⬆").small())
                        .on_hover_text("Move up")
                        .clicked()
                    {
                        action = Some(GroupAction::Up(i));
                    }
                    if ui
                        .add_enabled(i + 1 < count, egui::Button::new("⬇").small())
                        .on_hover_text("Move down")
                        .clicked()
                    {
                        action = Some(GroupAction::Down(i));
                    }
                    if ui.button("X").on_hover_text("Remove group").clicked() {
                        action = Some(GroupAction::Remove(i));
                    }
                });
                // SSH by tags or Kubernetes (#615): `match` and `kube` are
                // mutually exclusive, so a side with values cannot be left
                // for the other until it is cleared.
                ui.horizontal(|ui| {
                    ui.label("Selects:");
                    let ssh_free = !draft.has_kube_selection();
                    let kube_free = draft.match_tags.trim().is_empty();
                    if ui
                        .add_enabled(ssh_free || !draft.kube, egui::RadioButton::new(!draft.kube, "SSH hosts by tags"))
                        .on_disabled_hover_text("Clear the Kubernetes clusters, namespace and selector first")
                        .clicked()
                    {
                        draft.kube = false;
                    }
                    if ui
                        .add_enabled(kube_free || draft.kube, egui::RadioButton::new(draft.kube, "Kubernetes pods"))
                        .on_disabled_hover_text("Clear Match tags first")
                        .clicked()
                    {
                        draft.kube = true;
                    }
                });
                if draft.kube {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Clusters:");
                        let mut shown = cluster_names.clone();
                        for name in &draft.kube_clusters {
                            if !shown.contains(name) {
                                shown.push(name.clone());
                            }
                        }
                        if shown.is_empty() {
                            ui.label(
                                egui::RichText::new("add a cluster on the Hosts tab first").weak(),
                            );
                        }
                        for name in shown {
                            let mut on = draft.kube_clusters.contains(&name);
                            let label = if cluster_names.contains(&name) {
                                name.clone()
                            } else {
                                format!("{name} (not in the cluster list)")
                            };
                            if ui.checkbox(&mut on, label).changed() {
                                if on {
                                    draft.kube_clusters.push(name);
                                } else {
                                    draft.kube_clusters.retain(|c| *c != name);
                                }
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Namespace:");
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.kube_namespace)
                                .hint_text("shop")
                                .desired_width(140.0),
                        );
                        ui.label("Selector:").on_hover_text(hint::SELECTOR);
                        ui.add(list_field(ui, &mut draft.kube_selector, "app=web", 200.0))
                            .on_hover_text(hint::SELECTOR);
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.label("Match tags (all must match):")
                            .on_hover_text(hint::MATCH_TAGS);
                        ui.add(list_field(ui, &mut draft.match_tags, "work, prod", 200.0))
                            .on_hover_text(hint::MATCH_TAGS);
                    });
                    let cluster_only = cluster_tags_in_match(&draft.match_tags, &cluster_tags);
                    if !cluster_only.is_empty() {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} is a Kubernetes cluster tag: Match tags select SSH hosts only. \
                                 For a Kubernetes group choose \"Kubernetes pods\" above.",
                                cluster_only.join(", ")
                            ))
                            .color(egui::Color32::from_rgb(220, 160, 60))
                            .small(),
                        );
                    }
                }
                ui.horizontal(|ui| {
                    ui.label("Policy:");
                    egui::ComboBox::from_id_salt(format!("group_policy_{i}"))
                        .selected_text(draft.policy.as_str())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut draft.policy,
                                filar_core::HostGroupPolicy::ReadOnly,
                                "read-only",
                            );
                            // Canary (#701) is configured in config.toml —
                            // the tab cannot set canary_host yet, so it is
                            // offered only for a group that already has one.
                            if !draft.canary.is_empty() {
                                ui.selectable_value(
                                    &mut draft.policy,
                                    filar_core::HostGroupPolicy::Canary,
                                    "canary",
                                );
                            }
                        });
                    ui.label("Max parallel:");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.max_parallel).desired_width(40.0),
                    )
                    .on_hover_text("Upper bound on executors running at the same time");
                    ui.label("Per-host timeout (s):");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.per_host_timeout_secs)
                            .desired_width(48.0),
                    )
                    .on_hover_text("Deadline for one command on one host");
                });
                ui.horizontal(|ui| {
                    ui.label("LLM profile:");
                    egui::ComboBox::from_id_salt(format!("group_llm_{i}"))
                        .selected_text(if draft.llm_profile.trim().is_empty() {
                            "(session profile)"
                        } else {
                            draft.llm_profile.as_str()
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut draft.llm_profile,
                                String::new(),
                                "(session profile)",
                            );
                            for name in &profile_names {
                                ui.selectable_value(&mut draft.llm_profile, name.clone(), name);
                            }
                        });
                });
                // Live preview (#418): recomputed every frame, so a tag edit
                // in the Hosts tab shows up here immediately.
                let preview = if draft.kube {
                    kube_group_preview_line(draft)
                } else {
                    group_preview_line(&draft.match_tags, &targets)
                };
                ui.label(egui::RichText::new(preview).weak().small());
            });
            ui.add_space(4.0);
        }
        match action {
            Some(GroupAction::Up(i)) => self.move_group_up(i),
            Some(GroupAction::Down(i)) => self.move_group_down(i),
            Some(GroupAction::Remove(i)) => self.remove_group(i),
            None => {}
        }
    }

    /// Collision-choice window of a staged import (#416). Skip/overwrite/
    /// rename is the user's call — the launcher never decides silently.
    fn render_import_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.import_dialog.take() else {
            return;
        };
        enum Decision {
            Apply(CollisionPolicy),
            Cancel,
        }
        let mut open = true;
        let mut decision: Option<Decision> = None;
        egui::Window::new("Import host list")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} of {} imported hosts use a name that already exists:",
                    dialog.collisions.len(),
                    dialog.rows.len()
                ));
                egui::ScrollArea::vertical()
                    .id_salt("import_collisions")
                    .max_height(120.0)
                    .show(ui, |ui| {
                        for name in &dialog.collisions {
                            ui.label(format!("  {name}"));
                        }
                    });
                ui.separator();
                ui.label("For every colliding host:");
                ui.horizontal(|ui| {
                    if ui
                        .button("Skip")
                        .on_hover_text("Keep the existing host, drop the imported one")
                        .clicked()
                    {
                        decision = Some(Decision::Apply(CollisionPolicy::Skip));
                    }
                    if ui
                        .button("Overwrite")
                        .on_hover_text(
                            "Replace connection fields, tags and auth type of the existing entry",
                        )
                        .clicked()
                    {
                        decision = Some(Decision::Apply(CollisionPolicy::Overwrite));
                    }
                    if ui
                        .button("Rename")
                        .on_hover_text("Import under a free name like name-2")
                        .clicked()
                    {
                        decision = Some(Decision::Apply(CollisionPolicy::Rename));
                    }
                });
                ui.separator();
                if ui.button("Cancel import").clicked() {
                    decision = Some(Decision::Cancel);
                }
            });
        match decision {
            Some(Decision::Apply(policy)) => {
                let mut outcome = apply_import(&mut self.ssh_slots, dialog.rows, policy);
                outcome.kube_skipped = dialog.kube_skipped;
                self.clear_error();
                self.file_status = import_status_line(&outcome);
            }
            Some(Decision::Cancel) => {
                self.file_status = "Import cancelled.".to_string();
            }
            None if open => {
                // No choice yet — keep the window for the next frame.
                self.import_dialog = Some(dialog);
            }
            None => {
                // Closed with the X — same as Cancel.
                self.file_status = "Import cancelled.".to_string();
            }
        }
    }

    /// Show a profile-validation message and remember that it is ours.
    ///
    /// Every other write to `validation_error` must go through
    /// [`LauncherApp::set_other_error`] or [`LauncherApp::clear_error`], which
    /// drop the flag. Setting the text directly would leave the flag standing
    /// over someone else's message, and the next successful save would erase it.
    fn set_profile_error(&mut self, msg: String) {
        self.validation_error = msg;
        self.profile_error_shown = true;
    }

    /// Show a message that did not come from profile validation.
    fn set_other_error(&mut self, msg: String) {
        self.validation_error = msg;
        self.profile_error_shown = false;
    }

    /// Clear the slot whoever wrote it.
    fn clear_error(&mut self) {
        self.validation_error.clear();
        self.profile_error_shown = false;
    }

    /// Drop a previously shown profile-validation message, leaving any other
    /// warning (an unmatched SSH target, for one) on screen.
    fn clear_profile_error(&mut self) {
        if self.profile_error_shown {
            self.clear_error();
        }
    }

    /// Persist settings, refusing to write when any profile has a malformed
    /// field.
    ///
    /// The whole list goes through [`LlmProfileData::to_profile`] below, which
    /// converts with fallbacks, so *keeping* an invalid value is not an option:
    /// `settings.json` holds typed fields and `max_tokens = "abc"` has no
    /// representation there. The choice is between rewriting it as a default
    /// silently and refusing with a message; this refuses (#385).
    fn save_profiles(&mut self) {
        if let Err(msg) = validate_all_profile_fields(&self.profiles) {
            self.set_profile_error(msg);
            return;
        }
        self.clear_profile_error();
        let p = self.profiles.get(self.selected_profile);
        // Profile add/delete is independent of Kubernetes editing. Start
        // from the saved settings and leave both kube fields untouched: an
        // incomplete draft stays in memory, and Launch remains the operation
        // that validates and persists the current cluster list.
        let mut settings = Settings::load();
        settings.model = p.map_or_else(String::new, |x| x.model.clone());
        settings.api_base_url = p.map_or_else(String::new, |x| x.api_base_url.clone());
        settings.ssh_profiles = self.persistable_ssh_profiles();
        settings.ssh_list_version = SSH_LIST_VERSION;
        settings.last_ssh = self.persisted_last_ssh();
        settings.temperature = p.map_or_else(String::new, |x| x.temperature.clone());
        settings.extra_body = p.map_or_else(String::new, |x| x.extra_body.clone());
        settings.profiles = self.profiles.iter().map(LlmProfileData::to_profile).collect();
        settings.selected_profile = self.selected_profile;
        settings.save_dir = self.save_dir.clone();
        settings.arbiter_profile = self.arbiter_profile.clone();
        settings.save();
    }

    /// Refuse a launch where another typed credential would write the OS
    /// store name owned by the KeePassXC database password (#695 review):
    /// the later write would silently replace it with the wrong secret.
    fn validate_credential_names(&self) -> Result<(), String> {
        if self.secret_provider.db_password_to_save().is_none() {
            return Ok(());
        }
        let mut names: Vec<String> = Vec::new();
        if let Some((key_env, _)) = self.risk_scorer.key_to_save() {
            names.push(key_env);
        }
        for d in self.log_sources.iter().filter(|d| !d.is_blank()) {
            if let Some((key_env, _)) = d.key_to_save() {
                names.push(key_env);
            }
        }
        for prof in &self.profiles {
            if !prof.key_env.trim().is_empty() && !prof.api_key.is_empty() {
                names.push(prof.key_env.clone());
            }
        }
        for (key, password) in self
            .ssh_credential_ops()
            .into_iter()
            .chain(self.key_passphrase_ops())
        {
            if password.is_some() {
                names.push(key);
            }
        }
        if names.iter().any(|n| n == KEEPASSXC_DB_PASSWORD_NAME) {
            return Err(format!(
                "Secret provider: {KEEPASSXC_DB_PASSWORD_NAME} is reserved for the KeePassXC database password; rename the other credential's key env."
            ));
        }
        Ok(())
    }

    /// Check everything that must hold before a launch, reporting the first
    /// problem through `validation_error`.
    ///
    /// Split out of [`LauncherApp::do_launch`] so it can be tested: the rest of
    /// `do_launch` ends in `std::process::exit`, which would take the test
    /// harness with it — and, worse, exit `0`, so a lost check would look like
    /// a passing run.
    fn validate_launch(&mut self) -> bool {
        self.clear_error();
        // Field checks cover every profile, not just the selected one: a launch
        // writes the whole list to settings.json and pending_launch.json, so an
        // unnoticed typo elsewhere would be normalised away (#385).
        if let Err(msg) = validate_all_profile_fields(&self.profiles) {
            self.set_profile_error(msg);
            return false;
        }
        let Some(p) = self.profiles.get(self.selected_profile) else {
            self.set_other_error("No profile selected".to_string());
            return false;
        };
        // Validate unique names and non-empty name.
        if p.name.trim().is_empty() {
            self.set_other_error("Profile name must not be empty.".to_string());
            return false;
        }
        if p.key_env.trim().is_empty() && p.api_base_url.trim().is_empty() {
            self.set_other_error(
                "Keyless (local) profile needs an API URL (e.g. http://localhost:11434/v1)."
                    .to_string(),
            );
            return false;
        }
        let duplicate = self
            .profiles
            .iter()
            .enumerate()
            .any(|(i, other)| i != self.selected_profile && other.name == p.name);
        if duplicate {
            let name = p.name.clone();
            self.set_other_error(format!(
                "Duplicate profile name: \"{name}\". Names must be unique."
            ));
            return false;
        }
        if let Err(msg) = self.validate_ssh_slots() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.validate_selected_key() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.validate_kube_clusters() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.validate_host_groups() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.risk_scorer.to_config() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.audit.to_config() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.secret_provider.to_config() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.validate_credential_names() {
            self.set_other_error(msg);
            return false;
        }
        if let Err(msg) = self.validate_log_sources() {
            self.set_other_error(msg);
            return false;
        }
        true
    }

    /// Every configured host must be launchable as written (#411).
    ///
    /// A blank row is an in-UI scratch entry and may stay — only the selected
    /// target must be complete. A row with an address but no alias is not
    /// fine: the alias names the keyring entry and the per-target export
    /// folder, and a name shared by two hosts silently hides one of them
    /// from the Ctrl+O list.
    fn validate_ssh_slots(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for (i, slot) in self.ssh_slots.iter().enumerate() {
            let host = slot.host.trim();
            if host.is_empty() {
                if self.selected_kube.is_none() && self.target_mode == i + 1 {
                    return Err("Host is required for the selected SSH target.".to_string());
                }
                continue;
            }
            // Checked in the same truncated form `to_profile` persists: the
            // stored alias — not the typed one — names the keyring entry.
            let alias: String = slot.alias.trim().chars().take(32).collect();
            if alias.is_empty() {
                return Err(format!(
                    "SSH host '{host}' needs an alias — it names the keyring entry and the export folder."
                ));
            }
            if !seen.insert(alias.clone()) {
                return Err(format!(
                    "Duplicate SSH host alias \"{alias}\". Aliases must be unique."
                ));
            }
        }
        Ok(())
    }

    /// The selected host's key must be usable before the launcher closes
    /// (#489): the file readable as a private key and, for an encrypted key
    /// whose passphrase is to be saved, that passphrase checked locally —
    /// a wrong one is reported here, not as a failed login later. Only the
    /// selected host is checked: decrypting runs a deliberately slow KDF.
    fn validate_selected_key(&self) -> Result<(), String> {
        if self.selected_kube.is_some() {
            return Ok(());
        }
        let Some(slot) = self.target_mode.checked_sub(1).and_then(|i| self.ssh_slots.get(i)) else {
            return Ok(());
        };
        if slot.auth != SlotAuth::Key {
            return Ok(());
        }
        let path = slot.resolved_key_path();
        let protection = filar_transport::key_protection(&path).map_err(|e| e.to_string())?;
        if protection == filar_transport::KeyProtection::Encrypted && slot.save_passphrase {
            let passphrase = sanitize_secret_clipboard(&slot.passphrase);
            if passphrase.is_empty() {
                return Err(format!(
                    "Enter the passphrase of SSH key {} — or uncheck \"Save passphrase\" \
                     to be asked for it in the terminal.",
                    path.display()
                ));
            }
            if !filar_transport::key_passphrase_matches(&path, &passphrase) {
                return Err(format!("Wrong passphrase for SSH key {}.", path.display()));
            }
        }
        Ok(())
    }

    /// Every non-blank group must be definable as written (#418): a name, a
    /// well-formed limit, and a name nobody else uses — later features
    /// address groups by name.
    fn validate_host_groups(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for (i, draft) in self.host_groups.iter().enumerate() {
            if draft.is_blank() {
                continue;
            }
            let group = draft
                .to_group()
                .map_err(|e| format!("Group #{}: {e}", i + 1))?;
            if let Some(kube) = &group.kube {
                if let Some(missing) = kube
                    .clusters
                    .iter()
                    .find(|c| !self.kube_slots.iter().any(|k| k.name.trim() == c.as_str()))
                {
                    return Err(format!(
                        "Group \"{}\": Kubernetes cluster {missing} is not in the cluster list",
                        group.name
                    ));
                }
            }
            group
                .validate_canary_membership(&self.launch_ssh_targets())
                .map_err(|e| e.to_string().trim_start_matches("config error: ").to_string())?;
            if !seen.insert(group.name.clone()) {
                return Err(format!(
                    "Duplicate group name \"{}\". Names must be unique.",
                    group.name
                ));
            }
        }
        Ok(())
    }

    /// Group drafts worth the config file: blank scratch rows never reach
    /// `config.toml`, like blank host rows never reach `settings.json`
    /// (#418).
    fn persistable_host_groups(&self) -> Result<Vec<filar_core::HostGroup>, String> {
        self.host_groups
            .iter()
            .filter(|d| !d.is_blank())
            .map(HostGroupDraft::to_group)
            .collect()
    }

    /// SSH profiles worth persisting: blank scratch rows never reach the
    /// disk (#411) — the saved list holds real hosts only.
    fn persistable_ssh_profiles(&self) -> Vec<SshProfile> {
        self.ssh_slots
            .iter()
            .filter(|s| !s.host.trim().is_empty())
            .map(SshSlot::to_profile)
            .collect()
    }

    fn validate_kube_clusters(&self) -> Result<(), String> {
        self.persistable_kube_clusters().map(|_| ())
    }

    fn persistable_kube_clusters(&self) -> Result<Vec<filar_core::KubeCluster>, String> {
        let mut seen: std::collections::HashSet<String> = self
            .launch_ssh_targets()
            .into_iter()
            .map(|target| target.name)
            .collect();
        let mut clusters = Vec::new();
        for slot in self.kube_slots.iter().filter(|slot| !slot.is_blank()) {
            let cluster = slot.to_cluster()?;
            if !seen.insert(cluster.name.clone()) {
                return Err(format!(
                    "Duplicate target name \"{}\". SSH hosts and Kubernetes clusters share one namespace.",
                    cluster.name
                ));
            }
            clusters.push(cluster);
        }
        if let Some(selected) = self.selected_kube {
            if self
                .kube_slots
                .get(selected)
                .is_none_or(KubeSlot::is_blank)
            {
                return Err("Name and context are required for the selected Kubernetes cluster.".into());
            }
        }
        Ok(clusters)
    }

    fn selected_kube_name(&self) -> Option<String> {
        self.selected_kube
            .and_then(|idx| self.kube_slots.get(idx))
            .filter(|slot| !slot.is_blank())
            .map(|slot| slot.name.trim().to_string())
    }

    /// The merged SSH target list a launch hands to the TUI (#412): the
    /// launcher's profiles rebuilt from the current fields, plus the manual
    /// `[[ssh_targets]]` entries.
    ///
    /// The Groups tab previews over the same list (#418): the composition it
    /// shows is exactly what would launch, manual hosts included.
    fn launch_ssh_targets(&self) -> Vec<filar_core::SshTarget> {
        merge_manual_ssh_targets(
            build_ssh_targets_from_profiles(&self.persistable_ssh_profiles()),
            &self.manual_targets,
        )
    }

    /// The value to store as `Settings::last_ssh`: the selection encoded as
    /// 1 + its position in the persisted list (0 = Local, nothing to
    /// restore) (#411).
    ///
    /// A raw slot index is not stable across a save/load round trip: blank
    /// scratch rows are dropped from `ssh_profiles`, so a blank row *before*
    /// the selected host shifts every later position and a restart would
    /// preselect a different host (`run_launcher` maps `last_ssh` back
    /// against the saved list). The 1-based encoding keeps Local (`0`) apart
    /// from the first persisted host (`1`): every host, `SSH1` included,
    /// survives a restart. A selected blank row has no persisted counterpart
    /// and restores as Local, the same way `target_mode == 0` does.
    fn persisted_last_ssh(&self) -> usize {
        if self.selected_kube.is_some() || self.target_mode == 0 {
            return 0;
        }
        let idx = self.target_mode - 1;
        // Defensive: the add/remove/move invariants keep `target_mode` at
        // most `len()`. The early return is what guarantees `idx < len`
        // for the slice below.
        let Some(slot) = self.ssh_slots.get(idx) else {
            return 0;
        };
        if slot.host.trim().is_empty() {
            return 0;
        }
        self.ssh_slots[..idx]
            .iter()
            .filter(|s| !s.host.trim().is_empty())
            .count()
            + 1
    }

    /// The keyring operations `do_launch` performs for the SSH rows, as
    /// `(key, Some(password))` to save and `(key, None)` to clear (#411).
    ///
    /// Only persisted rows are touched: a blank scratch row has an empty
    /// alias, and `ssh_cred_name(i, "")` falls back to the index-derived
    /// `ssh_target:SSH{i+1}` — a name a migrated host may legitimately own
    /// (positional aliases survive the migration even when earlier blank
    /// slots are dropped). Deleting through that key would silently drop
    /// the host's saved password.
    fn ssh_credential_ops(&self) -> Vec<(String, Option<String>)> {
        self.ssh_slots
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.host.trim().is_empty() && !s.alias.trim().is_empty())
            .map(|(i, s)| {
                let key = ssh_cred_name(i, &s.alias);
                if s.auth == SlotAuth::Password && s.save_password && !s.password.is_empty() {
                    (key, Some(s.password.clone()))
                } else {
                    (key, None)
                }
            })
            .collect()
    }

    /// The same for key passphrases (#489): saved under
    /// `ssh_key_passphrase:<alias>` for a key-login host with "Save
    /// passphrase" checked, cleared otherwise — a host switched to another
    /// login method must not keep its old key's secret. Persisted rows only,
    /// for the reason [`Self::ssh_credential_ops`] gives.
    fn key_passphrase_ops(&self) -> Vec<(String, Option<String>)> {
        self.ssh_slots
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.host.trim().is_empty() && !s.alias.trim().is_empty())
            .map(|(i, s)| {
                let key = slot_passphrase_cred_name(i, &s.alias);
                if s.auth == SlotAuth::Key && s.save_passphrase && !s.passphrase.is_empty() {
                    (key, Some(s.passphrase.clone()))
                } else {
                    (key, None)
                }
            })
            .collect()
    }

    /// Append a blank host and select it, so its fields open below.
    fn add_host(&mut self) {
        self.ssh_slots.push(SshSlot::blank());
        self.target_mode = self.ssh_slots.len();
        self.selected_kube = None;
    }

    fn add_kube(&mut self) {
        let id = self.next_kube_slot_id;
        self.next_kube_slot_id = self.next_kube_slot_id.saturating_add(1);
        self.kube_slots.push(KubeSlot::blank(id));
        self.selected_kube = Some(self.kube_slots.len() - 1);
    }

    fn remove_kube(&mut self, idx: usize) {
        if idx >= self.kube_slots.len() {
            return;
        }
        self.kube_slots.remove(idx);
        match self.selected_kube {
            Some(selected) if selected == idx => self.selected_kube = None,
            Some(selected) if selected > idx => self.selected_kube = Some(selected - 1),
            _ => {}
        }
    }

    /// Remove a host; a saved password goes with it. The selection falls
    /// back to Local — never silently to another host.
    fn remove_host(&mut self, idx: usize) {
        if idx >= self.ssh_slots.len() {
            return;
        }
        let slot = self.ssh_slots.remove(idx);
        // Both entries go, whatever the save flags say now: a flag unchecked
        // since the last launch still leaves that launch's secret behind
        // (#489 review).
        if !slot.alias.trim().is_empty() {
            delete_secret(&ssh_cred_name(idx, &slot.alias));
            delete_secret(&slot_passphrase_cred_name(idx, &slot.alias));
        }
        if self.target_mode == idx + 1 {
            self.target_mode = 0;
        } else if self.target_mode > idx + 1 {
            self.target_mode -= 1;
        }
    }

    /// Move a host one row up, keeping the selection on the same host.
    fn move_host_up(&mut self, idx: usize) {
        if idx == 0 || idx >= self.ssh_slots.len() {
            return;
        }
        self.ssh_slots.swap(idx - 1, idx);
        if self.target_mode == idx + 1 {
            self.target_mode = idx;
        } else if self.target_mode == idx {
            self.target_mode = idx + 1;
        }
    }

    /// Move a host one row down, keeping the selection on the same host.
    fn move_host_down(&mut self, idx: usize) {
        if idx + 1 >= self.ssh_slots.len() {
            return;
        }
        self.ssh_slots.swap(idx, idx + 1);
        if self.target_mode == idx + 1 {
            self.target_mode = idx + 2;
        } else if self.target_mode == idx + 2 {
            self.target_mode = idx + 1;
        }
    }

    /// Add a blank group row and switch to the Groups tab so the new row is
    /// visible. Limits start at the built-in defaults, like a fresh host row
    /// starts at port 22.
    fn add_group(&mut self) {
        let defaults = filar_core::HostGroup::default();
        self.host_groups.push(HostGroupDraft {
            name: String::new(),
            match_tags: String::new(),
            policy: filar_core::HostGroupPolicy::default(),
            max_parallel: defaults.max_parallel.to_string(),
            per_host_timeout_secs: defaults.per_host_timeout_secs.to_string(),
            kube: false,
            kube_clusters: Vec::new(),
            kube_namespace: String::new(),
            kube_selector: String::new(),
            llm_profile: String::new(),
            canary: filar_core::CanarySettings::default(),
        });
        self.active_tab = 1;
    }

    /// Remove a group row by index; out-of-range indices are ignored.
    fn remove_group(&mut self, idx: usize) {
        if idx < self.host_groups.len() {
            self.host_groups.remove(idx);
        }
    }

    /// Move a group row one position up; the first row stays put.
    fn move_group_up(&mut self, idx: usize) {
        if idx > 0 && idx < self.host_groups.len() {
            self.host_groups.swap(idx - 1, idx);
        }
    }

    /// Move a group row one position down; the last row stays put.
    fn move_group_down(&mut self, idx: usize) {
        if idx + 1 < self.host_groups.len() {
            self.host_groups.swap(idx, idx + 1);
        }
    }

    fn do_launch(&mut self) {
        if !self.validate_launch() {
            return;
        }
        let Some(p) = self.profiles.get(self.selected_profile) else {
            return;
        };
        let mut target = launch_target_name(self.target_mode, &self.ssh_slots);
        let ssh = if self.selected_kube.is_none() && self.target_mode > 0 {
            let slot = &self.ssh_slots[self.target_mode - 1];
            Some(SshConnection {
                host: slot.host.clone(),
                port: slot.port.parse().unwrap_or(22),
                user: slot.user.clone(),
                password: sanitize_secret_clipboard(&slot.password),
                auth: slot.auth,
                key_path: slot_key_path(&slot.key_path),
                slot: self.target_mode.saturating_sub(1),
                alias: slot.alias.clone(),
                tags: parse_tags(&slot.tags),
            })
        } else { None };
        let kube_clusters = match self.persistable_kube_clusters() {
            Ok(clusters) => clusters,
            Err(msg) => {
                self.set_other_error(msg);
                return;
            }
        };
        let kube = self.selected_kube_name().and_then(|name| {
            kube_clusters
                .iter()
                .find(|cluster| cluster.name == name)
                .map(|cluster| filar_core::KubeSessionSnapshot {
                    target: cluster.name.clone(),
                    namespace: cluster.default_namespace.clone(),
                    pod: None,
                })
        });
        if let Some(snapshot) = &kube {
            target = snapshot.target.clone();
        }
        let winrm = self.selected_winrm_name();
        if let Some(name) = &winrm {
            target = name.clone();
        }
        let net = self.selected_net_name();
        if let Some(name) = &net {
            target = name.clone();
        }
        let db = self.selected_db_name();
        if let Some(name) = &db {
            target = name.clone();
        }

        let settings = Settings {
            model: p.model.clone(), api_base_url: p.api_base_url.clone(),
            ssh_profiles: self.persistable_ssh_profiles(),
            kube_profiles: kube_clusters.clone(),
            last_kube: self.selected_kube_name(),
            ssh_list_version: SSH_LIST_VERSION,
            last_ssh: self.persisted_last_ssh(),
            temperature: p.temperature.clone(), extra_body: p.extra_body.clone(),
            profiles: self.profiles.iter().map(LlmProfileData::to_profile).collect(),
            selected_profile: self.selected_profile,
            save_dir: self.save_dir.clone(),
            arbiter_profile: self.arbiter_profile.clone(),
        };
        let host_groups = match self.persistable_host_groups() {
            Ok(groups) => groups,
            // validate_launch already refused invalid rows; never write a
            // half-defined fleet.
            Err(msg) => {
                self.set_other_error(msg);
                return;
            }
        };
        let risk_scorer = match self.risk_scorer.to_launch() {
            Ok(choice) => choice,
            // validate_launch already refused it; never launch half-set.
            Err(msg) => {
                self.set_other_error(msg);
                return;
            }
        };
        let risk_section = match &risk_scorer {
            RiskScorerLaunch::On { config } => Some(config.clone()),
            RiskScorerLaunch::Off => None,
        };
        let log_sources = match self.validate_log_sources() {
            Ok(sources) => sources,
            // validate_launch already refused it; never launch half-set.
            Err(msg) => {
                self.set_other_error(msg);
                return;
            }
        };
        let secret_provider = match self.secret_provider.to_launch() {
            Ok(choice) => choice,
            // validate_launch already refused it; never launch half-set.
            Err(msg) => {
                self.set_other_error(msg);
                return;
            }
        };
        let secret_section = match &secret_provider {
            SecretProviderLaunch::On { config } => Some(config.clone()),
            SecretProviderLaunch::Off => None,
        };
        let audit_section = match self.audit.to_config() {
            Ok(section) => section,
            // validate_launch already refused it; never launch half-set.
            Err(msg) => {
                self.set_other_error(msg);
                return;
            }
        };
        // The database password owns its credential name and must survive the
        // launch: store it before any config/handoff write, and refuse Launch
        // if the OS store rejects it (#695 review). Blank = keep what is there.
        if let Some(pw) = self.secret_provider.db_password_to_save() {
            if let Err(e) = try_save_secret(KEEPASSXC_DB_PASSWORD_NAME, &pw) {
                self.set_other_error(format!(
                    "Could not save the KeePassXC database password to the OS credential store: {e}"
                ));
                return;
            }
        }
        settings.save();
        // The destination must still be the file the panel shows (#740
        // review): a higher-priority config appearing mid-session would
        // otherwise receive drafts loaded from a different file. The
        // checked path is passed straight into the write so no re-resolution
        // can slip in between the check and the save.
        let save_result = match &self.config_path {
            Some(expected) => {
                if let Err(msg) = ensure_config_destination(expected) {
                    self.set_other_error(msg);
                    return;
                }
                save_config_toml_to(expected, &settings, &host_groups, risk_section.as_ref(), &log_sources, secret_section.as_ref(), &audit_section)
            }
            None => save_config_toml(&settings, &host_groups, risk_section.as_ref(), &log_sources, secret_section.as_ref(), &audit_section),
        };
        if let Err(msg) = save_result {
            // A failed write would silently restore the old chain on the next
            // launch: keep the draft open for retry (#695 review).
            self.set_other_error(msg);
            return;
        }
        if let Some((key_env, key)) = self.risk_scorer.key_to_save() {
            save_secret(&key_env, &key);
        }
        for d in self.log_sources.iter().filter(|d| !d.is_blank()) {
            if let Some((key_env, key)) = d.key_to_save() {
                save_secret(&key_env, &key);
            }
        }
        for prof in &self.profiles {
            if !prof.key_env.trim().is_empty() && !prof.api_key.is_empty() {
                save_secret(&prof.key_env, &prof.api_key);
            }
        }
        for (key, password) in self
            .ssh_credential_ops()
            .into_iter()
            .chain(self.key_passphrase_ops())
        {
            match password {
                Some(p) => save_secret(&key, &p),
                None => delete_secret(&key),
            }
        }
        let session_id = self.selected_session.map(|i| self.sessions[i].id.clone());
        let ssh_targets = self.launch_ssh_targets();
        let cfg = LaunchConfig {
            target,
            ssh,
            kube,
            kube_clusters: Some(kube_clusters),
            winrm,
            net,
            db,
            model: p.model.clone(), api_base_url: p.api_base_url.clone(),
            api_key: sanitize_secret_clipboard(&p.api_key), session_id,
            temperature: p.temperature.clone(), extra_body: p.extra_body.clone(),
            selected_profile: Some(p.name.clone()), key_env: p.key_env.clone(),
            save_dir: self.save_dir.clone(),
            profiles: self.profiles.iter().map(LlmProfileData::to_profile).collect(),
            ssh_targets,
            arbiter_profile: self.arbiter_profile.clone(),
            host_groups: Some(host_groups),
            risk_scorer: Some(risk_scorer),
            log_sources: Some(log_sources),
            secret_provider: Some(secret_provider),
            audit: Some(audit_section),
        };
        save_pending_launch(&cfg);
        std::process::exit(0);
    }
}

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Dark theme matching the TUI accent palette.
        configure_theme(ctx);
        self.poll_kube_checks(ctx);
        self.poll_log_checks(ctx);
        self.poll_secret_checks(ctx);

        // Fixed bottom panel: Launch/Cancel always visible, regardless of
        // window height. The rest of the content scrolls above it.
        egui::TopBottomPanel::bottom("bottom_buttons")
            .resizable(false)
            .show(ctx, |ui| {
                // The file Launch will write (#740) — no surprises when
                // FILAR_CONFIG or a local ./config.toml is active.
                if !self.config_target.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("Config: {}", self.config_target))
                                .small()
                                .weak(),
                        )
                        .truncate(),
                    );
                }
                ui.horizontal(|ui| {
                    // A pending collision decision must be answered first:
                    // launching now would drop the staged import silently
                    // (#416 review).
                    if ui
                        .add_enabled(
                            self.import_dialog.is_none(),
                            egui::Button::new("Launch"),
                        )
                        .clicked()
                    {
                        self.do_launch();
                    }
                if ui.button("Cancel").clicked() {
                    std::process::exit(0);
                }
            });
            if !self.validation_error.is_empty() {
                ui.colored_label(egui::Color32::RED, &self.validation_error);
            }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(4.0);
                ui.heading("Filar");
                ui.label("Terminal with an AI agent over SSH");
                ui.separator();

                // Two tabs: the launch setup and the group definitions
                // (#418). The bottom Launch/Cancel panel stays outside, so
                // it is visible on both.
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.active_tab, 0, "Hosts");
                    ui.selectable_value(&mut self.active_tab, 1, "Groups");
                    ui.selectable_value(&mut self.active_tab, 2, "Logs");
                    ui.selectable_value(&mut self.active_tab, 3, "Secrets");
                });
                ui.separator();

                if self.active_tab == 1 {
                    self.render_groups(ui);
                } else if self.active_tab == 2 {
                    self.render_log_sources(ui);
                } else if self.active_tab == 3 {
                    self.render_secret_provider(ui);
                } else {
                    self.render_session_list(ui);
                    ui.separator();
                    self.render_target_selector(ui);
                    ui.separator();
                    self.render_ssh_fields(ui);
                    self.render_kube_fields(ui);
                    ui.separator();
                    self.render_llm_settings(ui);
                    ui.separator();
                    self.render_save_dir_field(ui);
                }
            });
        });

        // The collision-choice window floats over the panels; drawing it
        // last keeps it on top (#416).
        self.render_import_dialog(ctx);
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

pub fn run_launcher(config: &Config) {
    let sessions = SessionStore::with_default_dir()
        .ok()
        .and_then(|s| s.list().ok())
        .unwrap_or_default();

    let settings = Settings::load();

    tracing::info!(sessions = sessions.len(), "GUI launcher starting");

    let ssh_slots: Vec<SshSlot> = settings
        .ssh_profiles
        .iter()
        .enumerate()
        .map(|(i, p)| SshSlot::from_profile(p, i))
        .collect();
    // Settings are the launcher's latest edited list; config-only entries are
    // merged in so hand-written clusters remain editable. A launcher save
    // replaces both lists, so removed entries do not reappear.
    let mut kube_clusters = settings.kube_profiles.clone();
    for cluster in &config.kube_clusters {
        if !kube_clusters.iter().any(|saved| saved.name == cluster.name) {
            kube_clusters.push(cluster.clone());
        }
    }
    let kube_slots: Vec<KubeSlot> = kube_clusters
        .iter()
        .enumerate()
        .map(|(i, cluster)| KubeSlot::from_cluster(i as u64, cluster))
        .collect();
    let next_kube_slot_id = kube_slots.len() as u64;
    let selected_kube = settings.last_kube.as_ref().and_then(|name| {
        kube_slots.iter().position(|slot| slot.name == *name)
    });
    let (kube_check_tx, kube_check_rx) = std::sync::mpsc::channel();
    let (log_check_tx, log_check_rx) = std::sync::mpsc::channel();
    let (sp_check_tx, sp_check_rx) = std::sync::mpsc::channel();
    let log_sources: Vec<LogSourceDraft> = config
        .log_sources
        .iter()
        .enumerate()
        .map(|(i, cfg)| {
            let mut d = LogSourceDraft::from_config(cfg, i as u64);
            // One OS-store read per keyed source at start-up, not per frame.
            if d.auth.needs_key() {
                d.refresh_key_saved();
            }
            d
        })
        .collect();
    let next_log_source_id = log_sources.len() as u64;

    // Build profile list. Migrate old flat settings into a default profile
    // on first upgrade, preserving existing api_key.
    let mut profiles: Vec<LlmProfileData> = settings
        .profiles
        .iter()
        .map(|p| LlmProfileData::from_profile(p, load_secret_for_profile(p)))
        .collect();

    // If no profiles exist, create a default from flat fields / config.
    if profiles.is_empty() {
        let api_key = load_secret(api_key_cred_name());
        profiles.push(LlmProfileData {
            name: "default".into(),
            model: if settings.model.is_empty() { config.llm.model.clone() } else { settings.model.clone() },
            api_base_url: if settings.api_base_url.is_empty() { config.llm.api_base_url.clone() } else { settings.api_base_url.clone() },
            key_env: api_key_cred_name().to_string(),
            api_key,
            temperature: settings.temperature.clone(),
            // This profile stands in for the `[llm]` section, so it inherits
            // that section's values rather than resetting them to the default.
            max_tokens: config.llm.max_tokens.to_string(),
            top_p: config.llm.top_p.map(|t| t.to_string()).unwrap_or_default(),
            extra_body: settings.extra_body.clone(),
            compact_at_tokens: String::new(),
        });
    }

    // Repair any collisions that survived from v0.7.0 pre-fix code.
    let profiles_before = profiles
        .iter()
        .map(|p| (p.name.clone(), p.key_env.clone()))
        .collect::<Vec<_>>();
    deduplicate_profiles(&mut profiles);
    let profiles_after: Vec<_> = profiles
        .iter()
        .map(|p| (p.name.clone(), p.key_env.clone()))
        .collect();
    if profiles_before != profiles_after {
        // Persist the repaired config immediately so the migration survives.
        Settings {
            model: settings.model.clone(),
            api_base_url: settings.api_base_url.clone(),
            ssh_profiles: settings.ssh_profiles.clone(),
            kube_profiles: settings.kube_profiles.clone(),
            last_kube: settings.last_kube.clone(),
            ssh_list_version: SSH_LIST_VERSION,
            last_ssh: settings.last_ssh,
            temperature: settings.temperature.clone(),
            extra_body: settings.extra_body.clone(),
            profiles: profiles.iter().map(LlmProfileData::to_profile).collect(),
            selected_profile: settings.selected_profile.min(profiles.len().saturating_sub(1)),
            save_dir: settings.save_dir.clone(),
            arbiter_profile: settings.arbiter_profile.clone(),
        }.save();
        tracing::info!("persisted deduplicated profile config on startup");
    }

    let selected_profile = settings.selected_profile.min(profiles.len().saturating_sub(1));

    // Check defaults to the name Launch will actually resolve for the selected
    // profile — a different canonical name could pass Check and fail Launch
    // (#695 review). Keyless profiles keep the generic default.
    let default_check_name = profiles
        .get(selected_profile)
        .map(|p| p.key_env.clone())
        .filter(|k| !k.trim().is_empty());

    // Which file Launch will write (#740): the same read priority the next
    // direct TUI/CLI run uses. Shown in the bottom panel so a write into a
    // foreign local config is a conscious choice. Relative paths (local
    // ./config.toml, relative FILAR_CONFIG) are absolutized for display.
    let config_path = config_write_path();
    let config_target = match &config_path {
        Ok(p) => {
            let abs = if p.is_relative() {
                std::env::current_dir().map(|cwd| cwd.join(p)).unwrap_or_else(|_| p.clone())
            } else {
                p.clone()
            };
            abs.display().to_string()
        }
        Err(e) => format!("unavailable: {e}"),
    };
    let config_path = config_path.ok();

    let app = LauncherApp {
        sessions,
        selected_session: None,
        target_mode: if settings.last_ssh > 0 && settings.last_ssh <= ssh_slots.len() {
            settings.last_ssh
        } else {
            0
        },
        selected_kube,
        selected_winrm: None,
        winrm_targets: config.winrm_targets.clone(),
        selected_net: None,
        net_targets: config.net_targets.clone(),
        selected_db: None,
        db_targets: config.db_targets.clone(),
        ssh_slots,
        kube_slots,
        next_kube_slot_id,
        kube_check_tx,
        kube_check_rx,
        manual_targets: strip_manual_ssh_passwords(&config.ssh_targets),
        profiles,
        selected_profile,
        validation_error: String::new(),
        profile_error_shown: false,
        save_dir: settings.save_dir.clone(),
        show_ssh_password: false,
        show_key_passphrase: false,
        show_api_key: false,
        arbiter_profile: settings.arbiter_profile.clone(),
        risk_scorer: {
            let mut d = RiskScorerDraft::from_config(config.risk_scorer.as_ref());
            // One OS-store read at start-up, not one per frame — and none for
            // a keyless scorer, whose key name is not in use.
            if !d.keyless {
                d.refresh_key_saved();
            }
            d
        },
        audit: AuditDraft::from_config(&config.audit),
        log_sources,
        next_log_source_id,
        log_check_tx,
        log_check_rx,
        secret_provider: {
            let mut d = SecretProviderDraft::from_config(config.secret_provider.as_ref());
            if let Some(name) = default_check_name {
                d.check_name = name;
            }
            // One OS-store read at start-up, not one per frame — and none
            // when the chain does not use KeePassXC.
            if d.has_kind("keepassxc") {
                d.refresh_db_password_saved();
            }
            d
        },
        sp_check_tx,
        sp_check_rx,
        import_dialog: None,
        file_status: String::new(),
        host_groups: config.host_groups.iter().map(HostGroupDraft::from_group).collect(),
        active_tab: 0,
        key_probe: None,
        config_target,
        config_path,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 620.0])
            .with_min_inner_size([440.0, 300.0])
            .with_title("Filar — Launcher")
            .with_icon(std::sync::Arc::new(load_icon())),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "Filar",
        options,
        Box::new(|_cc| Ok(Box::new(app))),
    );
}

// ---------------------------------------------------------------------------
// Icon loading — embed PNG from pics/ folder at compile time
// ---------------------------------------------------------------------------

/// Load the window icon from the PNG file in `pics/filar_256.png`.
///
/// The PNG is embedded into the binary at compile time via `include_bytes!`,
/// then decoded to RGBA at runtime using the `image` crate.
fn load_icon() -> egui::IconData {
    let png_data = include_bytes!("../../../pics/filar_256.png");
    let img = image::load_from_memory(png_data)
        .expect("Failed to decode filar_256.png")
        .to_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_secret_clipboard_strips_pasteboard_artifacts() {
        assert_eq!(sanitize_secret_clipboard("sk-abc\n"), "sk-abc");
        assert_eq!(sanitize_secret_clipboard("sk-abc\r\n"), "sk-abc");
        assert_eq!(sanitize_secret_clipboard("\u{feff}sk-abc\n"), "sk-abc");
        // Surrounding ASCII spaces are kept (valid in some SSH passwords).
        // Paste intercept runs before egui can turn a trailing newline into a space.
        assert_eq!(sanitize_secret_clipboard("  sk-abc  \n"), "  sk-abc  ");
        assert_eq!(sanitize_secret_clipboard("sk-abc "), "sk-abc ");
        assert_eq!(sanitize_secret_clipboard("pass word"), "pass word");
        assert_eq!(sanitize_secret_clipboard("line1\nline2"), "line1");
        assert_eq!(sanitize_secret_clipboard("\n"), "");
        assert_eq!(sanitize_secret_clipboard("sk-\u{200b}abc"), "sk-abc");
    }

    #[test]
    fn launch_config_serialization_excludes_secrets() {
        let cfg = LaunchConfig { winrm: None, net: None, db: None,
            target: "ssh".into(),
            ssh: Some(SshConnection {
                host: "10.0.0.5".into(),
                port: 22,
                user: "root".into(),
                password: "supersecret".into(),
                auth: SlotAuth::Key,
                key_path: Some("/home/ops/.ssh/deploy".into()),
                slot: 0,
                alias: "prod".into(),
                tags: vec!["prod".into()],
            }),
            kube: None,
            kube_clusters: None,
            model: "glm".into(),
            api_base_url: "https://api.example.com".into(),
            api_key: "sk-test-key-12345".into(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: None,
            key_env: "GLM_API_KEY".into(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: None,
            log_sources: None,
            secret_provider: None,
            audit: None,
        };
        let json = serde_json::to_string_pretty(&cfg).unwrap();
        assert!(!json.contains("supersecret"));
        assert!(!json.contains("sk-test-key-12345"));
        assert!(json.contains("10.0.0.5"));
        assert!(json.contains("glm"));
        // Round-trip: non-secret fields survive serialize→deserialize.
        let loaded: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.target, "ssh");
        assert_eq!(loaded.model, "glm");
        assert!(loaded.ssh.is_some());
        assert_eq!(loaded.ssh.as_ref().unwrap().slot, 0);
        assert_eq!(loaded.ssh.as_ref().unwrap().alias, "prod");
        assert_eq!(loaded.ssh.as_ref().unwrap().tags, vec!["prod"]);
        // The login method and key file reach the session (#489) — and the
        // handoff still does not trip the plaintext-secret heuristic.
        assert_eq!(loaded.ssh.as_ref().unwrap().auth, SlotAuth::Key);
        assert_eq!(
            loaded.ssh.as_ref().unwrap().key_path.as_deref(),
            Some(std::path::Path::new("/home/ops/.ssh/deploy"))
        );
        assert!(!json.contains("\"password\":"), "got {json}");
        // Secrets must be absent after deserialization (serde(skip) → default).
        assert!(loaded.api_key.is_empty());
        assert!(loaded.ssh.as_ref().unwrap().password.is_empty());
    }

    #[test]
    fn kube_handoff_and_config_keep_only_the_kubeconfig_path() {
        let cluster = filar_core::KubeCluster {
            name: "prod-eu".into(),
            context: "kind-prod".into(),
            kubeconfig: Some("C:/ops/prod.kubeconfig".into()),
            namespaces: vec!["shop".into()],
            default_namespace: Some("shop".into()),
            ..filar_core::KubeCluster::default()
        };
        let cfg = LaunchConfig { winrm: None, net: None, db: None,
            target: "prod-eu".into(),
            ssh: None,
            kube: Some(filar_core::KubeSessionSnapshot {
                target: "prod-eu".into(),
                namespace: Some("shop".into()),
                pod: None,
            }),
            kube_clusters: Some(vec![cluster.clone()]),
            model: "local".into(),
            api_base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: String::new(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: None,
            key_env: String::new(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: None,
            log_sources: None,
            secret_provider: None,
            audit: None,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let loaded: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.kube.unwrap().namespace.as_deref(), Some("shop"));
        assert_eq!(loaded.kube_clusters.unwrap(), vec![cluster.clone()]);
        assert!(json.contains("C:/ops/prod.kubeconfig"));
        assert!(!json.contains("certificate-authority-data"));
        assert!(!json.contains("client-key-data"));
        let config = filar_core::Config {
            kube_clusters: vec![cluster],
            ..filar_core::Config::default()
        };
        let toml = toml::to_string(&config).unwrap();
        assert!(toml.contains("[[kube_clusters]]"));
        assert!(toml.contains("kubeconfig"));
        assert!(!toml.contains("certificate-authority-data"));
        assert!(!toml.contains("client-key-data"));
    }

    #[test]
    fn launch_target_name_uses_the_alias_or_slot_number_not_the_literal_ssh() {
        let slot = |alias: &str| SshSlot {
            host: "10.0.0.1".into(),
            user: "root".into(),
            alias: alias.into(),
            ..SshSlot::blank()
        };
        let slots = vec![slot("VPS DE"), slot("")];
        assert_eq!(launch_target_name(0, &slots), "local");
        assert_eq!(launch_target_name(1, &slots), "VPS DE");
        assert_eq!(launch_target_name(2, &slots), "SSH2");
        assert_ne!(launch_target_name(1, &slots), "ssh");
    }

    #[test]
    fn ssh_connection_serialization_excludes_password() {
        let conn = SshConnection {
            host: "host".into(),
            port: 22,
            user: "admin".into(),
            password: "p@ssw0rd".into(),
            auth: SlotAuth::Password,
            key_path: None,
            slot: 2,
            alias: String::new(),
            tags: Vec::new(),
        };
        let json = serde_json::to_string(&conn).unwrap();
        assert!(!json.contains("p@ssw0rd"));
        assert!(json.contains("host"));
        // Round-trip: non-secret fields survive, secret doesn't.
        let loaded: SshConnection = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.host, "host");
        assert_eq!(loaded.slot, 2);
        assert!(loaded.password.is_empty());
    }

    #[test]
    fn a_pre_489_handoff_file_means_password_login() {
        // A handoff written before the login method existed was always
        // password login; reading it must not switch to the agent (#489).
        let old = r#"{"host":"h","port":22,"user":"u","slot":0,"alias":"web-1"}"#;
        let conn: SshConnection = serde_json::from_str(old).unwrap();
        assert_eq!(conn.auth, SlotAuth::Password);
        assert!(conn.key_path.is_none());
    }

    #[test]
    fn ssh_connection_alias_survives_round_trip() {
        let conn = SshConnection {
            host: "h".into(),
            port: 22,
            user: "u".into(),
            password: "secret".into(),
            auth: SlotAuth::Password,
            key_path: None,
            slot: 1,
            alias: "VPS DE".into(),
            tags: Vec::new(),
        };
        let json = serde_json::to_string(&conn).unwrap();
        assert!(json.contains("VPS DE"));
        assert!(!json.contains("secret"));
        let loaded: SshConnection = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.alias, "VPS DE");
        assert_eq!(
            filar_core::ssh_cred_name(loaded.slot, &loaded.alias),
            "ssh_target:VPS DE"
        );
    }

    #[test]
    fn launch_config_serialization_omits_password_key() {
        // Regression: SshAuth::Password { password: None } must NOT emit a
        // `"password":` key, otherwise load_pending_launch() mistakes the file
        // for an old-format plaintext-secret payload and deletes it (#258).
        let cfg = LaunchConfig { winrm: None, net: None, db: None,
            target: "ssh".into(),
            ssh: None,
            kube: None,
            kube_clusters: None,
            model: "glm".into(),
            api_base_url: "https://api.example.com".into(),
            api_key: String::new(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: None,
            key_env: "GLM_API_KEY".into(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![filar_core::SshTarget {
                name: "srv".into(),
                host: "10.0.0.1".into(),
                port: 22,
                user: "root".into(),
                auth: filar_core::SshAuth::Password { password: None },
                host_key_policy: filar_core::HostKeyPolicy::Tofu,
                tags: Vec::new(),
            }],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: None,
            log_sources: None,
            secret_provider: None,
            audit: None,
        };
        let json = serde_json::to_string_pretty(&cfg).unwrap();
        assert!(!json.contains("\"password\":"), "must not emit password key when None, got: {json}");
        assert!(json.contains("10.0.0.1"), "ssh target must survive");
        // And the secret-detection heuristic in load_pending_launch must not trip.
        assert!(!json.contains("\"api_key\":"), "must not emit api_key");
    }

    /// A profile as edited in the launcher, with every optional field filled
    /// in with a non-default value. Anything a conversion drops shows up as a
    /// changed field on the way back.
    fn edited_profile() -> LlmProfileData {
        LlmProfileData {
            name: "glm".into(),
            model: "glm-5.1".into(),
            api_base_url: "https://example.invalid/v1".into(),
            key_env: "GLM_API_KEY".into(),
            api_key: String::new(),
            temperature: "0.3".into(),
            max_tokens: "32000".into(),
            top_p: "0.85".into(),
            extra_body: String::new(),
            compact_at_tokens: "120000".into(),
        }
    }

    #[test]
    fn compact_threshold_survives_the_launcher_round_trip() {
        // The launcher edits profiles through a flat string struct. A field
        // missing from the conversion is reset without any error — which is
        // exactly how `max_tokens` was lost (see #380).
        let edited = edited_profile();
        let stored = edited.to_profile();
        assert_eq!(stored.compact_at_tokens, 120_000);

        // …and back into the editor, unchanged.
        assert_eq!(stored.compact_at_tokens.to_string(), edited.compact_at_tokens);

        // The value must also survive serialisation into settings.json /
        // pending_launch.json.
        let json = serde_json::to_string(&stored).unwrap();
        let loaded: filar_core::LlmProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.compact_at_tokens, 120_000);
    }

    #[test]
    fn a_long_preview_is_cut_for_the_session_list() {
        assert_eq!(short_preview("You: hi"), "You: hi");
        let cut = short_preview(&format!("You: {}", "ж".repeat(400)));
        assert_eq!(cut.chars().count(), 66);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn max_tokens_and_top_p_survive_the_launcher_round_trip() {
        // Regression for #380: both fields were hard-coded in the conversion
        // (`max_tokens: 4096, top_p: None`), so every save reset them. On the
        // pre-fix code this test fails at the first assertion.
        let edited = edited_profile();
        let stored = edited.to_profile();

        assert_eq!(stored.max_tokens, 32_000, "max_tokens must not be reset");
        assert_eq!(stored.top_p, Some(0.85), "top_p must not be dropped");
        assert_eq!(stored.temperature, Some(0.3), "temperature must survive too");

        // Through settings.json / pending_launch.json…
        let json = serde_json::to_string(&stored).unwrap();
        let loaded: filar_core::LlmProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.max_tokens, 32_000);
        assert_eq!(loaded.top_p, Some(0.85));

        // …and back into the editor, so the next save keeps them as well.
        let reopened = LlmProfileData::from_profile(&loaded, String::new());
        assert_eq!(reopened.max_tokens, "32000");
        assert_eq!(reopened.top_p, "0.85");
        assert_eq!(reopened.to_profile().max_tokens, 32_000);
        assert_eq!(reopened.to_profile().top_p, Some(0.85));
    }

    #[test]
    fn pending_launch_carries_max_tokens_and_top_p_to_the_tui() {
        // The handoff file is what the TUI actually reads (#255), so the
        // values have to arrive there, not only in settings.json.
        let cfg = LaunchConfig { winrm: None, net: None, db: None,
            target: "local".into(),
            ssh: None,
            kube: None,
            kube_clusters: None,
            model: "glm-5.1".into(),
            api_base_url: "https://example.invalid/v1".into(),
            api_key: String::new(),
            session_id: None,
            temperature: "0.3".into(),
            extra_body: String::new(),
            selected_profile: Some("glm".into()),
            key_env: "GLM_API_KEY".into(),
            save_dir: None,
            profiles: vec![edited_profile().to_profile()],
            ssh_targets: vec![],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: None,
            log_sources: None,
            secret_provider: None,
            audit: None,
        };

        let json = serde_json::to_string(&cfg).unwrap();
        let loaded: LaunchConfig = serde_json::from_str(&json).unwrap();
        let profile = &loaded.profiles[0];
        assert_eq!(profile.max_tokens, 32_000, "must not arrive as the 4096 default");
        assert_eq!(profile.top_p, Some(0.85), "must not arrive as None");
    }

    #[test]
    fn blank_max_tokens_falls_back_to_the_default_and_blank_top_p_to_none() {
        assert_eq!(parse_max_tokens(""), filar_core::DEFAULT_MAX_TOKENS);
        assert_eq!(parse_max_tokens("   "), filar_core::DEFAULT_MAX_TOKENS);
        assert_eq!(parse_max_tokens("nonsense"), filar_core::DEFAULT_MAX_TOKENS);
        // `0` would mean "generate nothing", so it is never worth saving.
        assert_eq!(parse_max_tokens("0"), filar_core::DEFAULT_MAX_TOKENS);
        assert_eq!(parse_max_tokens(" 8192 "), 8_192);

        let blank = LlmProfileData {
            max_tokens: String::new(),
            top_p: String::new(),
            ..edited_profile()
        };
        let stored = blank.to_profile();
        assert_eq!(stored.max_tokens, filar_core::DEFAULT_MAX_TOKENS);
        assert_eq!(stored.top_p, None, "empty top_p means provider default");
    }

    #[test]
    fn blank_compact_threshold_falls_back_to_the_default_not_to_zero() {
        // `0` means "compaction disabled"; an empty box must not mean that.
        assert_eq!(
            parse_compact_at_tokens(""),
            filar_core::DEFAULT_COMPACT_AT_TOKENS
        );
        assert_eq!(
            parse_compact_at_tokens("  "),
            filar_core::DEFAULT_COMPACT_AT_TOKENS
        );
        assert_eq!(
            parse_compact_at_tokens("nonsense"),
            filar_core::DEFAULT_COMPACT_AT_TOKENS
        );
        assert_eq!(parse_compact_at_tokens("0"), 0, "an explicit 0 disables it");
        assert_eq!(parse_compact_at_tokens(" 65536 "), 65_536);
    }

    /// Build a launcher holding `profiles`, with the first one selected.
    fn app_with_profiles(profiles: Vec<LlmProfileData>) -> LauncherApp {
        let mut app = make_app(make_meta(None, None, None, None));
        app.profiles = profiles;
        app.selected_profile = 0;
        app
    }

    /// The four fields `to_profile` converts with a fallback, each with a value
    /// that fails to parse and the wording the message must carry.
    fn invalid_field_cases() -> Vec<(&'static str, LlmProfileData, &'static str)> {
        vec![
            (
                "temperature",
                LlmProfileData { name: "other".into(), temperature: "5".into(), ..edited_profile() },
                "Invalid temperature",
            ),
            (
                "max_tokens",
                LlmProfileData { name: "other".into(), max_tokens: "abc".into(), ..edited_profile() },
                "Invalid max tokens",
            ),
            (
                "top_p",
                LlmProfileData { name: "other".into(), top_p: "2.5".into(), ..edited_profile() },
                "Invalid top_p",
            ),
            (
                "compact_at_tokens",
                LlmProfileData { name: "other".into(), compact_at_tokens: "-1".into(), ..edited_profile() },
                "Invalid compaction threshold",
            ),
        ]
    }

    #[test]
    fn save_is_blocked_by_an_invalid_field_in_an_unselected_profile() {
        // The regression from #385: validation looked at the selected profile
        // only, so a typo left in another one was rewritten as a default by the
        // next save — adding a profile with "+" was enough to trigger it.
        for (field, bad, expected) in invalid_field_cases() {
            let selected = LlmProfileData { name: "selected".into(), ..edited_profile() };
            let mut app = app_with_profiles(vec![selected, bad]);

            app.save_profiles();

            assert!(
                app.validation_error.contains(expected),
                "{field}: message must name the field, got {:?}",
                app.validation_error
            );
            assert!(
                app.validation_error.contains("other"),
                "{field}: message must name the offending profile, got {:?}",
                app.validation_error
            );
            assert!(
                app.profile_error_shown,
                "{field}: the error must be marked as ours so a later save can clear it"
            );
        }
    }

    #[test]
    fn launch_is_blocked_by_an_invalid_field_in_an_unselected_profile() {
        // Launch writes every profile to settings.json and pending_launch.json
        // too, so it needs the same check. `validate_launch` is the part of
        // `do_launch` that can be called here — the rest exits the process.
        for (field, bad, expected) in invalid_field_cases() {
            let selected = LlmProfileData { name: "selected".into(), ..edited_profile() };
            let mut app = app_with_profiles(vec![selected, bad]);

            assert!(!app.validate_launch(), "{field}: launch must be refused");
            assert!(
                app.validation_error.contains(expected),
                "{field}: launch must report the field, got {:?}",
                app.validation_error
            );
            assert!(
                app.validation_error.contains("other"),
                "{field}: launch must name the offending profile, got {:?}",
                app.validation_error
            );
        }
    }

    #[test]
    fn launch_accepts_a_list_where_every_profile_is_valid() {
        let mut app = app_with_profiles(vec![
            LlmProfileData { name: "one".into(), ..edited_profile() },
            LlmProfileData { name: "two".into(), temperature: String::new(), ..edited_profile() },
        ]);
        assert!(app.validate_launch(), "got {:?}", app.validation_error);
    }

    #[test]
    fn valid_and_empty_fields_pass_validation() {
        let empty = LlmProfileData {
            name: "blank".into(),
            temperature: String::new(),
            max_tokens: String::new(),
            top_p: String::new(),
            compact_at_tokens: String::new(),
            extra_body: String::new(),
            ..edited_profile()
        };
        assert!(validate_all_profile_fields(&[edited_profile(), empty]).is_ok());
    }

    #[test]
    fn a_successful_save_leaves_an_unrelated_warning_alone() {
        // `validation_error` is one slot shared with the SSH-target warning
        // from session selection. Clearing a profile error must not take that
        // with it.
        let mut app = app_with_profiles(vec![edited_profile()]);
        app.set_other_error("No SSH profile matches 'root@10.0.0.9'.".into());

        app.clear_profile_error();

        assert_eq!(
            app.validation_error, "No SSH profile matches 'root@10.0.0.9'.",
            "an SSH warning is not ours to clear"
        );

        app.set_profile_error("Profile \"x\": Invalid top_p: '9'.".into());
        app.clear_profile_error();
        assert!(app.validation_error.is_empty(), "our own error must clear");
    }

    #[test]
    fn a_warning_arriving_after_a_profile_error_survives_the_next_save() {
        // The first version of the test above only covered a slot that was
        // never ours. The reachable case is the other order: a profile error is
        // shown, the user then clicks a session whose SSH target does not
        // match, and that warning overwrites the text. If the flag stayed set,
        // the next successful save would wipe the warning (review of #389).
        let mut app = app_with_profiles(vec![edited_profile()]);
        app.set_profile_error("Profile \"x\": Invalid top_p: '9'.".into());

        app.set_other_error("No SSH profile matches 'root@10.0.0.9'.".into());
        app.clear_profile_error();

        assert_eq!(
            app.validation_error, "No SSH profile matches 'root@10.0.0.9'.",
            "the warning that replaced our error is not ours to clear"
        );
    }

    #[test]
    fn deleting_a_profile_is_refused_before_the_credential_is_dropped() {
        // `delete_secret` cannot be undone and `save_profiles` can now refuse,
        // so the list has to be checked *without* the doomed profile before
        // anything is removed — otherwise settings.json keeps a profile whose
        // API key is already gone from the OS store (review of #389).
        let doomed = LlmProfileData { name: "doomed".into(), ..edited_profile() };
        let broken = LlmProfileData {
            name: "broken".into(),
            max_tokens: "abc".into(),
            ..edited_profile()
        };
        let profiles = vec![doomed, broken];

        // What the delete handler checks: everything except the selected entry.
        let remaining = profiles.iter().enumerate().filter(|(i, _)| *i != 0).map(|(_, p)| p);
        let verdict = validate_all_profile_fields(remaining);

        assert!(
            verdict.is_err(),
            "an invalid profile elsewhere must block the delete before delete_secret runs"
        );
        assert!(verdict.unwrap_err().contains("broken"));
    }

    #[test]
    fn deleting_a_profile_is_allowed_when_the_rest_are_valid() {
        let profiles = vec![
            LlmProfileData { name: "doomed".into(), ..edited_profile() },
            LlmProfileData { name: "fine".into(), ..edited_profile() },
        ];
        let remaining = profiles.iter().enumerate().filter(|(i, _)| *i != 0).map(|(_, p)| p);
        assert!(validate_all_profile_fields(remaining).is_ok());
    }

    #[test]
    fn launch_config_round_trips_arbiter_profile() {        let cfg = LaunchConfig { winrm: None, net: None, db: None,
            target: "local".into(),
            ssh: None,
            kube: None,
            kube_clusters: None,
            model: "glm".into(),
            api_base_url: "https://api.example.com".into(),
            api_key: String::new(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: Some("session-a".into()),
            key_env: "GLM_API_KEY".into(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![],
            arbiter_profile: Some("arbiter-b".into()),
            host_groups: None,
            risk_scorer: None,
            log_sources: None,
            secret_provider: None,
            audit: None,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let loaded: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.arbiter_profile.as_deref(), Some("arbiter-b"));
    }

    /// #501: the Groups tab travels with the launch; "all removed" and
    /// "not said" (a file from before #501) stay distinguishable.
    #[test]
    fn launch_config_carries_host_groups() {
        let json = r#"{"target":"local","ssh":null,"model":"m","api_base_url":"u","session_id":null}"#;
        let old: LaunchConfig = serde_json::from_str(json).unwrap();
        assert!(old.host_groups.is_none(), "a pre-#501 file says nothing about groups");

        let group: filar_core::HostGroup =
            toml::from_str("name = \"sim-all\"\nmatch = [\"sim\"]").unwrap();
        for groups in [vec![], vec![group]] {
            let mut cfg: LaunchConfig = serde_json::from_str(json).unwrap();
            cfg.host_groups = Some(groups.clone());
            let loaded: LaunchConfig =
                serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
            assert_eq!(loaded.host_groups, Some(groups));
        }
    }

    #[test]
    fn settings_save_pattern_preserves_data() {
        // Test the internal pattern: create_dir_all before write,
        // then write→read round-trip verifying data integrity.
        let dir = std::env::temp_dir().join(format!("filar_test_save_{}", std::process::id()));
        let file = dir.join("filar").join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!file.parent().unwrap().exists());
        // Replicate what Settings::save does: create_dir_all + write.
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let s = Settings {
            model: "test-model".into(), api_base_url: "https://example.com".into(),
            ssh_profiles: vec![], kube_profiles: vec![], last_kube: None,
            ssh_list_version: SSH_LIST_VERSION, last_ssh: 0, temperature: "0.5".into(),
            extra_body: String::new(),
            profiles: vec![],
            selected_profile: 0,
            save_dir: None,
            arbiter_profile: None,
        };
        std::fs::write(&file, serde_json::to_string_pretty(&s).unwrap()).unwrap();

        let loaded: Settings = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(loaded.model, "test-model");
        assert_eq!(loaded.temperature, "0.5");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_migrates_a_valid_pre_411_file_and_persists_it() {
        let dir = std::env::temp_dir().join(format!("filar_test_migrate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        // `model`/`api_base_url` are the only fields without serde defaults.
        let old = r#"{"model":"","api_base_url":"","ssh_profiles":[
            {"host":"10.0.0.11","port":"22","user":"root"},
            {"host":"","port":"22","user":""}
        ]}"#;
        std::fs::write(&file, old).unwrap();

        let settings = Settings::load_from(Some(file.clone()));
        assert_eq!(settings.ssh_profiles.len(), 1, "blank placeholder dropped");
        assert_eq!(settings.ssh_profiles[0].alias, "SSH1");

        // The migrated file is on disk right away, marker included.
        let reloaded: Settings =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(reloaded.ssh_list_version, SSH_LIST_VERSION);
        assert_eq!(reloaded.ssh_profiles[0].alias, "SSH1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_leaves_a_corrupt_settings_file_untouched() {
        let dir = std::env::temp_dir().join(format!("filar_test_corrupt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let corrupt = "{ this is not json";
        std::fs::write(&file, corrupt).unwrap();

        let settings = Settings::load_from(Some(file.clone()));
        assert!(settings.ssh_profiles.is_empty(), "fallback is in-memory only");
        // The bytes — the only copy of the user's host list and profiles — must stay.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), corrupt);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_preserves_existing_sections() {
        let dir = std::env::temp_dir().join(format!("filar_test_cfg_{}", std::process::id()));
        let app_dir = dir.join("filar");
        let path = app_dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);

        // Write a config with non-LLM sections that must survive.
        let existing = "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n\n[[ssh_targets]]\nname = \"dev\"\nhost = \"10.0.0.1\"\nuser = \"root\"\nauth = { type = \"agent\" }\n";
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(&path, existing).unwrap();

        // Simulate what save_config_toml does after loading the config.
        let mut config: filar_core::Config = filar_core::Config::load(&path).unwrap();
        config.llm.model = "new".into();
        let saved = toml::to_string_pretty(&config).unwrap();
        std::fs::write(&path, &saved).unwrap();

        let result = std::fs::read_to_string(&path).unwrap();
        assert!(result.contains("model = \"new\""), "model must be updated");
        assert!(result.contains("[[ssh_targets]]"), "ssh_targets must survive");
        assert!(result.contains("dev"), "ssh target name must survive");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── config write path follows the read priority (#740) ─────────────

    // Environment variables and the CWD are process-wide: every test that
    // touches FILAR_CONFIG or chdirs must hold this lock (same rule as the
    // FILAR_CONFIG test in filar_core).
    static CONFIG_PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct CfgEnvGuard { key: &'static str, old: Option<String> }
    impl Drop for CfgEnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
    struct CwdGuard(std::path::PathBuf);
    impl Drop for CwdGuard {
        fn drop(&mut self) { let _ = std::env::set_current_dir(&self.0); }
    }

    #[test]
    fn config_write_follows_filar_config() {
        let _lock = CONFIG_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("filar_test_envcfg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("custom.toml");
        std::fs::write(&path, "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n").unwrap();

        let old = std::env::var("FILAR_CONFIG").ok();
        std::env::set_var("FILAR_CONFIG", path.as_os_str());
        let _env = CfgEnvGuard { key: "FILAR_CONFIG", old };

        assert_eq!(config_write_path().unwrap(), path, "FILAR_CONFIG must win");
        let settings = Settings { model: "env-new".into(), ..Settings::default() };
        save_config_toml(&settings, &[], None, &[], None, &filar_core::AuditConfig::default()).unwrap();

        let result = std::fs::read_to_string(&path).unwrap();
        assert!(result.contains("model = \"env-new\""), "edits must land in the FILAR_CONFIG file");
        drop(_env);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_write_follows_local_config() {
        let _lock = CONFIG_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("filar_test_cwdcfg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n\n[[ssh_targets]]\nname = \"dev\"\nhost = \"10.0.0.1\"\nuser = \"root\"\nauth = { type = \"agent\" }\n").unwrap();

        let old = std::env::var("FILAR_CONFIG").ok();
        std::env::remove_var("FILAR_CONFIG");
        let _env = CfgEnvGuard { key: "FILAR_CONFIG", old };
        let cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let _cwd = CwdGuard(cwd);

        let settings = Settings { model: "cwd-new".into(), ..Settings::default() };
        save_config_toml(&settings, &[], None, &[], None, &filar_core::AuditConfig::default()).unwrap();

        let result = std::fs::read_to_string(&path).unwrap();
        assert!(result.contains("model = \"cwd-new\""), "edits must land in the local ./config.toml");
        assert!(result.contains("[[ssh_targets]]"), "foreign sections must survive");
        // Restore the CWD before deleting the dir — Windows cannot remove
        // the current directory of the process.
        drop(_cwd);
        drop(_env);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_write_falls_back_to_appdata() {
        // No active file anywhere → the historical appdata location.
        let expected = filar_core::default_base_dir().unwrap()
            .join("filar").join("config.toml");
        assert_eq!(resolve_config_write_path(None).unwrap(), expected);
        // An active file is honoured verbatim, existing or not.
        let p = std::path::PathBuf::from("elsewhere/custom.toml");
        assert_eq!(resolve_config_write_path(Some(p.clone())).unwrap(), p);
    }

    #[test]
    fn config_save_to_preserves_sections_and_omits_secrets() {
        let dir = std::env::temp_dir().join(format!("filar_test_cfgto_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n\n[[ssh_targets]]\nname = \"dev\"\nhost = \"10.0.0.1\"\nuser = \"root\"\nauth = { type = \"agent\" }\n").unwrap();

        // The launcher settings carry SSH slots marked "save password";
        // their credentials live in the OS store and must never be written.
        let settings = Settings {
            model: "new".into(),
            ssh_profiles: vec![SshProfile {
                host: "10.0.0.9".into(),
                save_password: true,
                ..SshProfile::default()
            }],
            ..Settings::default()
        };
        let sp: filar_core::SecretProviderConfig = toml::from_str(
            "order = [\"keepassxc\", \"env\"]\n\n[keepassxc]\ndatabase = \"C:/vaults/admin.kdbx\"\n\n[keepassxc.entries]\nFILAR_LLM_API_KEY = \"LLM/OpenRouter\"\n",
        ).unwrap();
        save_config_toml_to(&path, &settings, &[], None, &[], Some(&sp), &filar_core::AuditConfig::default()).unwrap();

        let result = std::fs::read_to_string(&path).unwrap();
        assert!(result.contains("model = \"new\""), "model must be updated");
        assert!(result.contains("[[ssh_targets]]"), "foreign sections must survive");
        assert!(result.contains("LLM/OpenRouter"), "provider references are written");
        assert!(result.contains("C:/vaults/admin.kdbx"), "database path is written");
        // Secrets invariant: only references and key_env names, never values.
        assert!(!result.contains("api_key ="), "no API key value in config.toml");
        assert!(!result.contains("password ="), "no password value in config.toml");
        assert!(!result.contains("passphrase ="), "no passphrase value in config.toml");
        // Launcher SSH slots go through pending_launch.json, not config.toml.
        assert!(!result.contains("10.0.0.9"), "launcher slots must not leak into config.toml");
        // The atomic replace must not leave its temp file behind (the name
        // carries a pid suffix, so scan the directory).
        let leftover = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".filar-tmp-"));
        assert!(!leftover, "temp file must be renamed away");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_to_preserves_symlink() {
        let dir = std::env::temp_dir().join(format!("filar_test_cfglink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.toml");
        let link = dir.join("config.toml");
        std::fs::write(&real, "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n").unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&real, &link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&real, &link);
        if made.is_err() {
            // Symlink creation needs privileges on Windows (developer mode);
            // skip rather than fail there.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let settings = Settings { model: "link-new".into(), ..Settings::default() };
        save_config_toml_to(&link, &settings, &[], None, &[], None, &filar_core::AuditConfig::default()).unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "the symlink itself must survive the atomic replace");
        let result = std::fs::read_to_string(&real).unwrap();
        assert!(result.contains("model = \"link-new\""), "edits must land in the symlink target");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn config_save_to_preserves_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("filar_test_cfgperm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let settings = Settings { model: "perm-new".into(), ..Settings::default() };
        save_config_toml_to(&path, &settings, &[], None, &[], None, &filar_core::AuditConfig::default()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the atomic replace must keep the destination's permissions");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn ensure_config_destination_accepts_case_difference() {
        let _lock = CONFIG_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("filar_test_destcase_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[llm]\nmodel = \"old\"\n").unwrap();
        // Same file, different letter case — Windows paths are
        // case-insensitive, the guard must not fire.
        let upper = std::path::PathBuf::from(path.to_string_lossy().to_uppercase());

        let old = std::env::var("FILAR_CONFIG").ok();
        std::env::set_var("FILAR_CONFIG", upper.as_os_str());
        let _env = CfgEnvGuard { key: "FILAR_CONFIG", old };

        assert!(ensure_config_destination(&path).is_ok(),
            "case-only difference on Windows is the same destination");
        drop(_env);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_to_creates_missing_parent() {
        // FILAR_CONFIG may point at a fresh path whose directory does not
        // exist yet — the save must create it, not fail (#740 review).
        let dir = std::env::temp_dir().join(format!("filar_test_cfgfresh_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("custom.toml");

        let settings = Settings { model: "fresh".into(), ..Settings::default() };
        save_config_toml_to(&path, &settings, &[], None, &[], None, &filar_core::AuditConfig::default()).unwrap();

        let result = std::fs::read_to_string(&path).unwrap();
        assert!(result.contains("model = \"fresh\""), "save must create the missing parent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_to_refuses_preexisting_temp() {
        // A pre-planted file (or symlink) at the temp name must not be
        // overwritten or followed — create_new refuses it (#740 review).
        let dir = std::env::temp_dir().join(format!("filar_test_cfgplant_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let original = "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n";
        std::fs::write(&path, original).unwrap();
        let planted = dir.join(format!("config.toml.filar-tmp-{}", std::process::id()));
        std::fs::write(&planted, "sentinel").unwrap();

        let settings = Settings { model: "new".into(), ..Settings::default() };
        assert!(save_config_toml_to(&path, &settings, &[], None, &[], None, &filar_core::AuditConfig::default()).is_err(),
            "a pre-existing temp name must abort the save");
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "sentinel", "planted file must be untouched");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "destination must be untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_to_writes_checked_path_after_resolution_change() {
        // do_launch passes the checked path straight into the save: even
        // if a higher-priority destination appears after the guard passed,
        // the write lands in the startup file and the new one is untouched
        // (#740 review).
        let _lock = CONFIG_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("filar_test_cfglate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.toml");
        let b = dir.join("b.toml");
        std::fs::write(&a, "[llm]\nmodel = \"old\"\napi_base_url = \"https://old.example.com\"\n").unwrap();
        let foreign = "[llm]\nmodel = \"foreign\"\n";
        std::fs::write(&b, foreign).unwrap();

        let old = std::env::var("FILAR_CONFIG").ok();
        std::env::set_var("FILAR_CONFIG", a.as_os_str());
        let _env = CfgEnvGuard { key: "FILAR_CONFIG", old };

        assert!(ensure_config_destination(&a).is_ok(), "startup destination passes the guard");
        // The resolution moves after the check — the save must still use
        // the checked path, exactly as do_launch does.
        std::env::set_var("FILAR_CONFIG", b.as_os_str());
        let settings = Settings { model: "late-new".into(), ..Settings::default() };
        save_config_toml_to(&a, &settings, &[], None, &[], None, &filar_core::AuditConfig::default()).unwrap();

        assert!(std::fs::read_to_string(&a).unwrap().contains("model = \"late-new\""),
            "the write must land in the checked startup file");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), foreign,
            "the newly resolved file must stay untouched");
        drop(_env);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_config_destination_detects_move() {
        let _lock = CONFIG_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("filar_test_dest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.toml");
        let b = dir.join("b.toml");
        std::fs::write(&b, "[llm]\nmodel = \"foreign\"\n").unwrap();

        let old = std::env::var("FILAR_CONFIG").ok();
        std::env::set_var("FILAR_CONFIG", a.as_os_str());
        let _env = CfgEnvGuard { key: "FILAR_CONFIG", old };

        assert!(ensure_config_destination(&a).is_ok(), "unchanged destination passes");
        let err = ensure_config_destination(&b).unwrap_err();
        assert!(err.contains(&a.display().to_string()), "error names the startup path: {err}");
        assert!(err.contains(&b.display().to_string()), "error names the current path: {err}");
        // The guard itself must never touch the newly resolved file —
        // do_launch aborts before any write (#740 review).
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "[llm]\nmodel = \"foreign\"\n",
            "the guard must leave the new destination untouched");
        drop(_env);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_save_writes_launcher_ssh_profiles() {
        let profiles = vec![
            SshProfile { host: "10.0.0.1".into(), port: "2222".into(), user: "admin".into(), alias: String::new(), tags: "  ".into(), auth: Some(SlotAuth::Key), key_path: " /home/ops/.ssh/deploy ".into(), ..SshProfile::default() },
            SshProfile { host: "10.0.0.2".into(), port: "22".into(), user: "root".into(), alias: "prod-web".into(), tags: "prod, web".into(), save_password: true, auth: Some(SlotAuth::Password), ..SshProfile::default() },
            SshProfile::default(), // empty slot — skipped
            SshProfile::default(),
            SshProfile::default(),
        ];
        let result = build_ssh_targets_from_profiles(&profiles);
        assert_eq!(result.len(), 2, "only non-empty profiles become targets");
        assert_eq!(result[0].name, "SSH1", "no alias → uses slot name");
        assert_eq!(result[0].host, "10.0.0.1");
        assert_eq!(result[0].port, 2222);
        assert_eq!(result[1].name, "prod-web", "alias overrides slot name");
        assert_eq!(result[1].host, "10.0.0.2");
        assert_eq!(result[1].port, 22);
        // Auth follows the slot's login method, key path included (#489).
        match &result[0].auth {
            filar_core::SshAuth::Key { path, passphrase } => {
                assert_eq!(path.as_deref(), Some(std::path::Path::new("/home/ops/.ssh/deploy")));
                assert!(passphrase.is_none(), "no secret in the synced target");
            }
            other => panic!("expected Key auth, got {other:?}"),
        }
        assert!(matches!(result[1].auth, filar_core::SshAuth::Password { password: None }));
        // Tags pass through the launcher profile → SshTarget conversion; a
        // whitespace-only tag field is simply empty (#413).
        assert!(result[0].tags.is_empty(), "blank tag field → no tags");
        assert_eq!(result[1].tags, vec!["prod", "web"]);
    }

    #[test]
    fn build_rewrites_all_targets_no_preservation() {
        let profiles = vec![
            SshProfile { host: "10.0.0.1".into(), port: "22".into(), user: "admin".into(), alias: String::new(), tags: String::new(), save_password: false, ..SshProfile::default() },
            SshProfile::default(), SshProfile::default(), SshProfile::default(), SshProfile::default(),
        ];
        let result = build_ssh_targets_from_profiles(&profiles);
        assert_eq!(result.len(), 1, "full rewrite only produces current profiles");
        assert_eq!(result[0].name, "SSH1");
    }

    #[test]
    fn build_removes_old_target_when_alias_changes() {
        let profiles = vec![
            SshProfile { host: "10.0.0.1".into(), port: "22".into(), user: "admin".into(), alias: "prod-api".into(), tags: String::new(), save_password: false, ..SshProfile::default() },
            SshProfile::default(), SshProfile::default(), SshProfile::default(), SshProfile::default(),
        ];
        let result = build_ssh_targets_from_profiles(&profiles);
        assert!(result.iter().any(|t| t.name == "prod-api"), "new alias target must be added");
        assert!(result.iter().all(|t| t.name != "prod-web"), "old alias target with matching host must be removed");
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn build_removes_old_target_by_host_match() {
        // Profile with no alias — uses slot name SSH1. Old stale target
        // with same host/port/user but different name must be removed.
        let profiles = vec![
            SshProfile { host: "10.0.0.1".into(), port: "22".into(), user: "admin".into(), alias: String::new(), tags: String::new(), save_password: false, ..SshProfile::default() },
            SshProfile::default(), SshProfile::default(), SshProfile::default(), SshProfile::default(),
        ];
        let result = build_ssh_targets_from_profiles(&profiles);
        assert_eq!(result.len(), 1, "only SSH1 must remain, stale target removed");
        assert_eq!(result[0].name, "SSH1");
    }

    #[test]
    fn build_clears_when_all_profiles_empty() {
        // All profiles cleared (empty).
        let profiles = vec![SshProfile::default(); 5];
        let result = build_ssh_targets_from_profiles(&profiles);
        assert!(result.is_empty(), "all launcher targets must be removed when slots are cleared");
    }

    #[test]
    fn sync_maps_every_login_method_and_old_profiles_to_password() {
        let profile = |auth: Option<SlotAuth>, save_password: bool| SshProfile {
            host: "10.0.0.1".into(),
            alias: "web-1".into(),
            save_password,
            auth,
            ..SshProfile::default()
        };
        let auth_of = |p: SshProfile| build_ssh_targets_from_profiles(&[p]).remove(0).auth;
        assert!(matches!(auth_of(profile(Some(SlotAuth::Agent), false)), filar_core::SshAuth::Agent));
        assert!(matches!(
            auth_of(profile(Some(SlotAuth::Key), false)),
            filar_core::SshAuth::Key { path: None, .. }
        ));
        // A pre-#489 slot logged in by password whatever its save flag said:
        // Launch always built password auth, so the migration keeps it.
        for save in [true, false] {
            assert!(matches!(
                auth_of(profile(None, save)),
                filar_core::SshAuth::Password { password: None }
            ));
        }
    }

    // ── Manual `[[ssh_targets]]` from config.toml (#412) ─────────────

    fn config_target(name: &str, host: &str) -> filar_core::SshTarget {
        filar_core::SshTarget {
            name: name.into(),
            host: host.into(),
            port: 22,
            user: "ops".into(),
            auth: filar_core::SshAuth::Agent,
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        }
    }

    #[test]
    fn a_manual_config_host_survives_a_launcher_save() {
        // A host written into config.toml by hand or by a script must be part
        // of the launch payload next to the launcher's own targets — not
        // shadowed by their full rebuild (#412).
        let mut fleet = config_target("fleet-01", "10.9.0.1");
        fleet.port = 2222;
        fleet.host_key_policy = filar_core::HostKeyPolicy::Strict;
        let merged = merge_manual_ssh_targets(
            build_ssh_targets_from_profiles(&[ssh_profile("10.0.0.11", "web-1")]),
            &[fleet],
        );
        assert_eq!(merged.len(), 2, "the manual host must not be dropped");
        assert_eq!(merged[0].name, "web-1", "launcher targets come first");
        assert_eq!(merged[1].name, "fleet-01", "manual entries follow");
        assert_eq!(merged[1].host, "10.9.0.1");
        assert_eq!(merged[1].port, 2222, "manual fields pass through untouched");
        assert_eq!(merged[1].host_key_policy, filar_core::HostKeyPolicy::Strict);
    }

    #[test]
    fn a_manual_host_never_shadows_a_launcher_target() {
        let merged = merge_manual_ssh_targets(
            build_ssh_targets_from_profiles(&[ssh_profile("10.0.0.11", "web-1")]),
            &[config_target("web-1", "10.9.0.1"), config_target("fleet-01", "10.9.0.2")],
        );
        let web_1: Vec<_> = merged.iter().filter(|t| t.name == "web-1").collect();
        assert_eq!(web_1.len(), 1, "one entry per name");
        assert_eq!(web_1[0].host, "10.0.0.11", "the launcher's host is the one that connects");
        assert!(
            merged.iter().any(|t| t.name == "fleet-01"),
            "the non-colliding manual host stays"
        );
    }

    #[test]
    fn a_host_removed_in_the_launcher_disappears_from_the_merged_list() {
        let manual = [config_target("fleet-01", "10.9.0.1")];
        let before = merge_manual_ssh_targets(
            build_ssh_targets_from_profiles(&[
                ssh_profile("10.0.0.11", "web-1"),
                ssh_profile("10.0.0.12", "web-2"),
            ]),
            &manual,
        );
        assert!(before.iter().any(|t| t.name == "web-1"));

        // The user removed web-1 in the launcher — its target must be gone,
        // while the manual host is unaffected.
        let after = merge_manual_ssh_targets(
            build_ssh_targets_from_profiles(&[ssh_profile("10.0.0.12", "web-2")]),
            &manual,
        );
        assert!(after.iter().all(|t| t.name != "web-1"), "removed launcher host must be gone");
        assert!(after.iter().any(|t| t.name == "web-2"));
        assert!(after.iter().any(|t| t.name == "fleet-01"), "the manual host stays");
    }

    #[test]
    fn a_manual_password_never_reaches_the_launch_payload() {
        let mut target = config_target("pw-host", "10.9.0.88");
        target.auth = filar_core::SshAuth::Password { password: Some("hunter2".into()) };
        let merged = merge_manual_ssh_targets(Vec::new(), &strip_manual_ssh_passwords(&[target]));

        // `pending_launch.json` is plain text and `load_pending_launch`
        // rejects any file that carries a password key — the secret must be
        // gone while the auth variant survives (the keyring/prompt resolves
        // the credential).
        let json = serde_json::to_string(&merged).expect("launch payload must serialize");
        assert!(!json.contains("\"password\":"), "no password key in the payload: {json}");
        assert!(!json.contains("hunter2"), "no password value in the payload: {json}");
        assert!(json.contains("\"type\":\"password\""), "password auth stays: {json}");
    }

    #[test]
    fn unique_profile_name_fills_gaps() {
        let existing = vec![
            LlmProfileData { name: "profile-1".into(), model: String::new(), api_base_url: String::new(), key_env: String::new(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
            LlmProfileData { name: "profile-3".into(), model: String::new(), api_base_url: String::new(), key_env: String::new(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
        ];
        let name = unique_profile_name(&existing, "profile");
        assert_eq!(name, "profile-2", "must find first free number, not len+1");
    }

    #[test]
    fn unique_profile_name_first_free() {
        let existing = vec![] as Vec<LlmProfileData>;
        let name = unique_profile_name(&existing, "profile");
        assert_eq!(name, "profile-1");
    }

    #[test]
    fn deduplicate_profiles_renames_collisions() {
        let mut profiles = vec![
            LlmProfileData { name: "dup".into(), model: String::new(), api_base_url: String::new(), key_env: "k1".into(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
            LlmProfileData { name: "dup".into(), model: String::new(), api_base_url: String::new(), key_env: "k2".into(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
        ];
        deduplicate_profiles(&mut profiles);
        assert_ne!(profiles[0].name, profiles[1].name, "names must differ after dedup");
    }

    #[test]
    fn deduplicate_three_identical_names_completes() {
        let mut profiles = vec![
            LlmProfileData { name: "x".into(), model: String::new(), api_base_url: String::new(), key_env: "k1".into(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
            LlmProfileData { name: "x".into(), model: String::new(), api_base_url: String::new(), key_env: "k2".into(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
            LlmProfileData { name: "x".into(), model: String::new(), api_base_url: String::new(), key_env: "k3".into(), api_key: String::new(), temperature: String::new(), max_tokens: String::new(), top_p: String::new(), extra_body: String::new(), compact_at_tokens: String::new() },
        ];
        deduplicate_profiles(&mut profiles);
        assert_ne!(profiles[0].name, profiles[1].name);
        assert_ne!(profiles[1].name, profiles[2].name);
        assert_ne!(profiles[0].name, profiles[2].name, "all three must be unique after dedup");
    }

    #[test]
    fn ssh_cred_name_empty_alias_uses_slot() {
        assert_eq!(ssh_cred_name(0, ""), "ssh_target:SSH1");
        assert_eq!(ssh_cred_name(4, ""), "ssh_target:SSH5");
    }

    #[test]
    fn ssh_cred_name_nonempty_alias_uses_alias() {
        assert_eq!(ssh_cred_name(0, "VPS DE"), "ssh_target:VPS DE");
        assert_eq!(ssh_cred_name(2, "prod-web"), "ssh_target:prod-web");
    }

    #[test]
    fn ssh_cred_name_special_chars_preserved() {
        assert_eq!(ssh_cred_name(0, "my server!"), "ssh_target:my server!");
        assert_eq!(ssh_cred_name(1, "сервер"), "ssh_target:сервер");
    }

    fn make_meta(ssh_info: Option<&str>, llm_profile: Option<&str>, model: Option<&str>, api_base_url: Option<&str>) -> SessionMeta {
        SessionMeta {
            id: "1".into(),
            timestamp: "2026-08-14 00:00:00".into(),
            target: "local".into(),
            llm_profile: llm_profile.map(str::to_string),
            ssh_info: ssh_info.map(str::to_string),
            model: model.map(str::to_string),
            api_base_url: api_base_url.map(str::to_string),
            preview: "hi".into(),
            fleet_group: None,
            winrm: None,
            net: None,
            db: None,
        }
    }

    fn make_app(meta: SessionMeta) -> LauncherApp {
        let (kube_check_tx, kube_check_rx) = std::sync::mpsc::channel();
        let (log_check_tx, log_check_rx) = std::sync::mpsc::channel();
        let (sp_check_tx, sp_check_rx) = std::sync::mpsc::channel();
        LauncherApp {
            selected_winrm: None,
            winrm_targets: Vec::new(),
            selected_net: None,
            net_targets: Vec::new(),
            selected_db: None,
            db_targets: Vec::new(),
            sessions: vec![meta],
            selected_session: None,
            target_mode: 0,
            selected_kube: None,
            ssh_slots: vec![SshSlot {
                host: "10.0.0.5".into(),
                user: "root".into(),
                alias: "SSH1".into(),
                auth: SlotAuth::Password,
                ..SshSlot::blank()
            }],
            kube_slots: Vec::new(),
            next_kube_slot_id: 0,
            kube_check_tx,
            kube_check_rx,
            manual_targets: Vec::new(),
            profiles: vec![LlmProfileData {
                name: "glm".into(),
                model: String::new(),
                api_base_url: String::new(),
                key_env: "GLM_API_KEY".into(),
                api_key: String::new(),
                temperature: String::new(),
                max_tokens: String::new(),
                top_p: String::new(),
                extra_body: String::new(),
                compact_at_tokens: String::new(),
            }],
            selected_profile: 0,
            validation_error: String::new(),
            profile_error_shown: false,
            save_dir: None,
            show_ssh_password: false,
            show_key_passphrase: false,
            show_api_key: false,
            arbiter_profile: None,
            risk_scorer: RiskScorerDraft::from_config(None),
            audit: AuditDraft::from_config(&filar_core::AuditConfig::default()),
            log_sources: Vec::new(),
            next_log_source_id: 0,
            log_check_tx,
            log_check_rx,
            secret_provider: SecretProviderDraft::from_config(None),
            sp_check_tx,
            sp_check_rx,
            import_dialog: None,
            file_status: String::new(),
            host_groups: Vec::new(),
            active_tab: 0,
            key_probe: None,
            config_target: String::new(),
            config_path: None,
        }
    }

    #[test]
    fn parse_ssh_host_port_parses_user_host_port() {
        assert_eq!(
            parse_ssh_host_port("root@10.0.0.5:22"),
            Some(("10.0.0.5".to_string(), 22))
        );
        assert_eq!(
            parse_ssh_host_port("admin@devbox"),
            Some(("devbox".to_string(), 22))
        );
        assert_eq!(
            parse_ssh_host_port("root@[::1]:2222"),
            Some(("::1".to_string(), 2222))
        );
        assert!(parse_ssh_host_port("no-at-sign").is_none());
    }

    #[test]
    fn session_click_autoselects_ssh_and_profile() {
        let meta = make_meta(
            Some("root@10.0.0.5:22"),
            Some("glm"),
            Some("glm-5.1"),
            Some("https://example.com"),
        );
        let mut app = make_app(meta);
        app.on_session_selected(0);
        assert_eq!(app.target_mode, 1, "matching SSH slot must be selected");
        assert_eq!(app.selected_profile, 0);
        assert_eq!(app.profiles[0].model, "glm-5.1");
        assert_eq!(app.profiles[0].api_base_url, "https://example.com");
        assert!(app.validation_error.is_empty());
    }

    #[test]
    fn session_click_without_ssh_info_stays_local() {
        let meta = make_meta(None, None, None, None);
        let mut app = make_app(meta);
        app.on_session_selected(0);
        assert_eq!(app.target_mode, 0, "no ssh_info → Local");
    }

    #[test]
    fn session_click_unmatched_ssh_warns_and_stays_local() {
        let meta = make_meta(Some("root@192.168.9.9:22"), None, None, None);
        let mut app = make_app(meta);
        app.on_session_selected(0);
        assert_eq!(app.target_mode, 0, "no matching slot → Local");
        assert!(
            app.validation_error.contains("No SSH profile matches"),
            "must warn about unmatched ssh_info"
        );
    }

    #[test]
    fn session_click_unknown_profile_does_not_overwrite() {
        let meta = make_meta(
            None,
            Some("nonexistent"),
            Some("other-model"),
            Some("https://other.example.com"),
        );
        let mut app = make_app(meta);
        app.profiles[0].model = "keep-me".into();
        app.profiles[0].api_base_url = "https://keep.example.com".into();
        app.on_session_selected(0);
        assert_eq!(app.selected_profile, 0, "no matching profile → keep current");
        assert_eq!(app.profiles[0].model, "keep-me", "unrelated profile must not be overwritten");
        assert_eq!(app.profiles[0].api_base_url, "https://keep.example.com");
    }

    #[test]
    fn session_click_matches_default_port_when_slot_empty() {
        let meta = make_meta(Some("root@10.0.0.5"), None, None, None);
        let mut app = make_app(meta);
        app.ssh_slots[0].port = String::new();
        app.on_session_selected(0);
        assert_eq!(app.target_mode, 1, "empty slot port must be treated as 22");
    }

    #[test]
    fn session_click_clears_stale_warning_on_local() {
        let meta = make_meta(None, None, None, None);
        let mut app = make_app(meta);
        app.validation_error = "stale warning".into();
        app.on_session_selected(0);
        assert!(app.validation_error.is_empty(), "Local selection must clear stale warning");
    }

    #[test]
    fn session_click_flat_model_fills_current_profile() {
        let meta = make_meta(None, None, Some("flat-model"), Some("https://flat.example.com"));
        let mut app = make_app(meta);
        app.on_session_selected(0);
        assert_eq!(app.selected_profile, 0);
        assert_eq!(app.profiles[0].model, "flat-model");
        assert_eq!(app.profiles[0].api_base_url, "https://flat.example.com");
    }

    #[test]
    fn session_click_invalid_slot_port_does_not_match() {
        let meta = make_meta(Some("root@10.0.0.5:22"), None, None, None);
        let mut app = make_app(meta);
        app.ssh_slots[0].port = "22abc".into();
        app.on_session_selected(0);
        assert_eq!(app.target_mode, 0, "invalid non-empty port must not match 22");
    }

    #[test]
    fn session_click_slot_port_with_spaces_matches() {
        let meta = make_meta(Some("root@10.0.0.5:22"), None, None, None);
        let mut app = make_app(meta);
        app.ssh_slots[0].port = " 22 ".into();
        app.on_session_selected(0);
        assert_eq!(app.target_mode, 1, "whitespace around port must be trimmed");
    }

    // ── SSH host list (#411) ─────────────────────────────────────────

    fn ssh_profile(host: &str, alias: &str) -> SshProfile {
        SshProfile {
            host: host.into(),
            port: "22".into(),
            user: "root".into(),
            alias: alias.into(),
            ..SshProfile::default()
        }
    }

    #[test]
    fn migration_gives_unnamed_slots_their_positional_aliases() {
        // The pre-#411 layout: five slots, all nameless. Each display name
        // must become a real alias unchanged — the keyring keys
        // (`ssh_target:SSH3`) rely on it, and an orphaned key silently
        // drops the saved password (#411).
        let mut profiles: Vec<SshProfile> = (1..=5)
            .map(|i| ssh_profile(&format!("10.0.0.1{i}"), ""))
            .collect();
        assert!(migrate_ssh_profiles(&mut profiles));
        assert_eq!(profiles.len(), 5);
        let aliases: Vec<&str> = profiles.iter().map(|p| p.alias.as_str()).collect();
        assert_eq!(aliases, ["SSH1", "SSH2", "SSH3", "SSH4", "SSH5"]);
        for (i, p) in profiles.iter().enumerate() {
            assert_eq!(
                ssh_cred_name(i, &p.alias),
                format!("ssh_target:SSH{}", i + 1),
                "slot {i} keyring key must not change"
            );
        }
    }

    #[test]
    fn migration_drops_blank_slots_and_keeps_positions_of_the_rest() {
        // The old layout padded to exactly five; blank entries were
        // placeholders, not hosts. Alias assignment must happen before the
        // drop, or the survivors would be renumbered.
        let mut profiles = vec![
            ssh_profile("10.0.0.11", ""),
            SshProfile::default(),
            ssh_profile("10.0.0.13", ""),
            ssh_profile("10.0.0.14", "prod-web"),
            SshProfile::default(),
        ];
        assert!(migrate_ssh_profiles(&mut profiles));
        assert_eq!(profiles.len(), 3);
        assert_eq!(profiles[0].alias, "SSH1");
        assert_eq!(profiles[1].alias, "SSH3", "the third slot keeps its name");
        assert_eq!(profiles[2].alias, "prod-web", "an explicit alias stays");
    }

    #[test]
    fn migration_renames_a_collision_and_the_second_run_is_a_no_op() {
        let mut profiles = vec![
            ssh_profile("10.0.0.11", ""),
            ssh_profile("10.0.0.12", "SSH1"),
        ];
        assert!(migrate_ssh_profiles(&mut profiles));
        assert_eq!(profiles[0].alias, "SSH1");
        assert_eq!(profiles[1].alias, "SSH1_dup", "a duplicate hides a host from Ctrl+O");
        assert!(!migrate_ssh_profiles(&mut profiles), "second run must change nothing");
    }

    #[test]
    fn the_version_marker_stops_a_second_migration() {
        let mut settings = Settings {
            ssh_profiles: vec![ssh_profile("10.0.0.11", "")],
            ..Settings::default()
        };
        assert!(settings.apply_ssh_list_migration());
        assert_eq!(settings.ssh_profiles[0].alias, "SSH1");
        assert_eq!(settings.ssh_list_version, SSH_LIST_VERSION);

        // A later load (marker present) must leave a new-format list alone —
        // even a host whose alias is temporarily empty while it is edited:
        // renumbering it would change its keyring key under the user's hands.
        settings.ssh_profiles = vec![ssh_profile("10.0.0.12", "")];
        assert!(!settings.apply_ssh_list_migration());
        assert_eq!(settings.ssh_profiles[0].alias, "");
    }

    // ── Tags (#413) ─────────────────────────────────────────────────

    #[test]
    fn parse_tags_splits_trims_and_drops_empties() {
        assert_eq!(parse_tags("prod, web"), vec!["prod", "web"]);
        assert_eq!(parse_tags(" prod ,web ,, "), vec!["prod", "web"]);
        assert_eq!(parse_tags(""), Vec::<String>::new());
        assert_eq!(parse_tags("  ,  "), Vec::<String>::new());
    }

    #[test]
    fn parse_tags_strips_control_characters() {
        // Escape sequences must not survive into the persisted field: the
        // tags are rendered verbatim in the TUI status bar (#413 review).
        assert_eq!(parse_tags("a\u{1b}b, c\u{7}d"), vec!["ab", "cd"]);
        // A tag that is nothing but control characters (or blanks) drops.
        assert_eq!(parse_tags("\u{1b}\u{7}, \u{1b}"), Vec::<String>::new());
    }

    #[test]
    fn ssh_profile_tags_survive_json_and_old_files_default_empty() {
        let profile = SshProfile {
            host: "10.0.0.5".into(),
            port: "22".into(),
            user: "root".into(),
            alias: "web-1".into(),
            tags: "prod, web".into(),
            ..SshProfile::default()
        };
        let json = serde_json::to_string(&profile).unwrap();
        assert!(json.contains("\"tags\":\"prod, web\""), "json: {json}");
        let back: SshProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.tags, "prod, web");

        // A pre-#413 settings file has no `tags` key — the field defaults.
        let old = r#"{"host":"10.0.0.11","port":"22","user":"root","alias":"SSH1"}"#;
        let back: SshProfile = serde_json::from_str(old).unwrap();
        assert!(back.tags.is_empty());
    }

    #[test]
    fn slot_round_trip_preserves_tags() {
        let mut slot = SshSlot::blank();
        slot.host = "10.0.0.5".into();
        slot.alias = "web-1".into();
        slot.tags = "prod, web".into();
        let profile = slot.to_profile();
        assert_eq!(profile.tags, "prod, web");
        let back = SshSlot::from_profile(&profile, 0);
        assert_eq!(back.tags, "prod, web");
    }

    fn app_with_hosts(hosts: &[(&str, &str)]) -> LauncherApp {
        let mut app = make_app(make_meta(None, None, None, None));
        app.ssh_slots = hosts
            .iter()
            // Password login, the method every pre-#489 host had: the
            // credential tests below are about the saved password.
            .map(|(host, alias)| SshSlot {
                host: (*host).into(),
                user: "root".into(),
                alias: (*alias).into(),
                auth: SlotAuth::Password,
                ..SshSlot::blank()
            })
            .collect();
        app.target_mode = 0;
        app
    }

    #[test]
    fn add_host_appends_a_blank_row_and_selects_it() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.add_host();
        assert_eq!(app.ssh_slots.len(), 2);
        assert_eq!(app.target_mode, 2, "the new row becomes the edited target");
        assert!(app.ssh_slots[1].host.is_empty());
        assert_eq!(app.ssh_slots[1].port, "22", "a fresh row defaults to port 22");
    }

    #[test]
    fn move_host_up_keeps_the_selection_on_the_moved_host() {
        let mut app = app_with_hosts(&[("a", "one"), ("b", "two"), ("c", "three")]);
        app.target_mode = 2; // "two"
        app.move_host_up(1);
        let aliases: Vec<&str> = app.ssh_slots.iter().map(|s| s.alias.as_str()).collect();
        assert_eq!(aliases, ["two", "one", "three"]);
        assert_eq!(app.target_mode, 1, "the selection must follow the host");
    }

    #[test]
    fn move_host_adjusts_the_selection_of_a_passed_over_row() {
        let mut app = app_with_hosts(&[("a", "one"), ("b", "two"), ("c", "three")]);
        app.target_mode = 3; // "three"
        app.move_host_down(1);
        let aliases: Vec<&str> = app.ssh_slots.iter().map(|s| s.alias.as_str()).collect();
        assert_eq!(aliases, ["one", "three", "two"]);
        assert_eq!(app.target_mode, 2, "the passed-over row moved one position up");
    }

    #[test]
    fn removing_the_selected_host_falls_back_to_local() {
        let mut app = app_with_hosts(&[("a", "one"), ("b", "two")]);
        app.target_mode = 2;
        app.remove_host(1);
        assert_eq!(app.ssh_slots.len(), 1);
        assert_eq!(app.target_mode, 0, "never silently switch to another host");
    }

    #[test]
    fn removing_an_earlier_host_shifts_the_selection() {
        let mut app = app_with_hosts(&[("a", "one"), ("b", "two"), ("c", "three")]);
        app.target_mode = 3;
        app.remove_host(0);
        let aliases: Vec<&str> = app.ssh_slots.iter().map(|s| s.alias.as_str()).collect();
        assert_eq!(aliases, ["two", "three"]);
        assert_eq!(app.target_mode, 2, "the selection still points at 'three'");
    }

    #[test]
    fn launch_refuses_a_host_without_an_alias() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1"), ("10.0.0.12", "")]);
        assert!(!app.validate_launch());
        assert!(
            app.validation_error.contains("needs an alias"),
            "got {:?}",
            app.validation_error
        );
    }

    #[test]
    fn launch_refuses_duplicate_host_aliases() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web"), ("10.0.0.12", "web")]);
        assert!(!app.validate_launch());
        assert!(
            app.validation_error.contains("Duplicate SSH host alias"),
            "got {:?}",
            app.validation_error
        );
    }

    #[test]
    fn launch_refuses_aliases_that_only_differ_after_the_stored_cutoff() {
        // `to_profile` stores at most 32 chars; two longer aliases sharing the
        // first 32 would persist as one keyring key, so they collide now.
        let long_a = format!("{}a", "x".repeat(32));
        let long_b = format!("{}b", "x".repeat(32));
        let mut app = app_with_hosts(&[("10.0.0.11", &long_a), ("10.0.0.12", &long_b)]);
        assert!(!app.validate_launch());
        assert!(
            app.validation_error.contains("Duplicate SSH host alias"),
            "got {:?}",
            app.validation_error
        );
    }

    #[test]
    fn a_blank_scratch_row_only_blocks_its_own_selection() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.add_host(); // blank row, selected
        assert!(!app.validate_launch());
        assert!(
            app.validation_error.contains("Host is required"),
            "got {:?}",
            app.validation_error
        );
        app.target_mode = 1; // deselect the blank row
        assert!(
            app.validate_launch(),
            "a blank scratch row must not block launching another target: {:?}",
            app.validation_error
        );
    }

    #[test]
    fn launch_accepts_a_full_host_list() {
        let hosts: Vec<(String, String)> = (1..=12)
            .map(|i| (format!("10.0.0.{i}"), format!("web-{i}")))
            .collect();
        let refs: Vec<(&str, &str)> = hosts
            .iter()
            .map(|(h, a)| (h.as_str(), a.as_str()))
            .collect();
        let mut app = app_with_hosts(&refs);
        assert!(app.validate_launch(), "got {:?}", app.validation_error);
        app.target_mode = 12;
        assert!(app.validate_launch(), "the last host must launch too");
    }

    #[test]
    fn blank_rows_are_not_persisted() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.add_host();
        let persisted = app.persistable_ssh_profiles();
        assert_eq!(persisted.len(), 1, "the scratch row must not reach settings.json");
        assert_eq!(persisted[0].alias, "web-1");
    }

    #[test]
    fn a_blank_scratch_row_never_touches_the_keyring() {
        // A migrated host can hold the positional alias `SSH2` at any index;
        // a blank row's empty alias would resolve to `ssh_target:SSH{i+1}`
        // and delete that host's password (#411).
        let mut app = app_with_hosts(&[("10.0.0.11", "SSH2")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        app.add_host(); // blank scratch row at index 1

        let ops = app.ssh_credential_ops();
        assert_eq!(ops.len(), 1, "only the persisted host may touch the keyring");
        assert_eq!(ops[0].0, "ssh_target:SSH2");
        assert_eq!(ops[0].1.as_deref(), Some("s3cret"));

        // Without the save flag the same host's key is cleared — still the
        // host's key, never the scratch row's index-derived one.
        app.ssh_slots[0].save_password = false;
        let ops = app.ssh_credential_ops();
        assert_eq!(ops, vec![("ssh_target:SSH2".to_string(), None)]);
    }

    #[test]
    fn a_password_is_saved_only_for_password_login() {
        // A host switched to key or agent login must not keep its old
        // password in the keyring (#489).
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        app.ssh_slots[0].auth = SlotAuth::Key;
        assert_eq!(app.ssh_credential_ops(), vec![("ssh_target:web-1".to_string(), None)]);
    }

    #[test]
    fn key_passphrase_ops_save_only_a_checked_key_passphrase() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.add_host(); // blank scratch row: never touches the keyring
        let slot = &mut app.ssh_slots[0];
        slot.auth = SlotAuth::Key;
        slot.passphrase = "correct horse".into();
        slot.save_passphrase = true;
        assert_eq!(
            app.key_passphrase_ops(),
            vec![("ssh_key_passphrase:web-1".to_string(), Some("correct horse".to_string()))]
        );
        // Unchecked, or another login method: the entry is cleared.
        app.ssh_slots[0].save_passphrase = false;
        assert_eq!(app.key_passphrase_ops(), vec![("ssh_key_passphrase:web-1".to_string(), None)]);
        app.ssh_slots[0].save_passphrase = true;
        app.ssh_slots[0].auth = SlotAuth::Agent;
        assert_eq!(app.key_passphrase_ops(), vec![("ssh_key_passphrase:web-1".to_string(), None)]);
    }

    #[test]
    fn the_passphrase_entry_is_the_one_the_session_reads() {
        // The session looks up `ssh_key_passphrase:<target name>`, and the
        // target name of a launcher host is its alias (#489).
        assert_eq!(
            slot_passphrase_cred_name(3, "prod-web"),
            filar_core::ssh_key_passphrase_name(&filar_core::ssh_target_display_name(3, "prod-web"))
        );
        assert_eq!(slot_passphrase_cred_name(3, "prod-web"), "ssh_key_passphrase:prod-web");
    }

    #[test]
    fn slot_debug_redacts_the_password_and_the_passphrase() {
        let mut slot = SshSlot::blank();
        slot.password = "s3cret".into();
        slot.passphrase = "correct horse".into();
        let debug = format!("{slot:?}");
        assert!(!debug.contains("s3cret") && !debug.contains("correct horse"), "{debug}");
    }

    #[test]
    fn profile_round_trip_keeps_the_login_method_and_never_a_passphrase() {
        let mut slot = SshSlot::blank();
        slot.host = "10.0.0.5".into();
        slot.alias = "web-1".into();
        slot.auth = SlotAuth::Key;
        slot.key_path = " /home/ops/.ssh/deploy ".into();
        slot.passphrase = "correct horse".into();
        slot.save_passphrase = false; // not saved → no keyring read on load
        let profile = slot.to_profile();
        let json = serde_json::to_string(&profile).unwrap();
        assert!(!json.contains("correct horse"), "{json}");
        assert!(json.contains("\"auth\":\"key\""), "{json}");
        let back = SshSlot::from_profile(&serde_json::from_str(&json).unwrap(), 0);
        assert_eq!(back.auth, SlotAuth::Key);
        assert_eq!(back.key_path, "/home/ops/.ssh/deploy");
        assert!(back.passphrase.is_empty());
    }

    #[test]
    fn a_pre_489_profile_migrates_to_password_login() {
        // Old settings files have no `auth`: Launch always built password
        // auth for them, so the migration keeps the login working.
        let old = r#"{"host":"10.0.0.11","port":"22","user":"root","alias":"web-1","save_password":false}"#;
        let profile: SshProfile = serde_json::from_str(old).unwrap();
        assert_eq!(profile.auth, None);
        let slot = SshSlot::from_profile(&profile, 0);
        assert_eq!(slot.auth, SlotAuth::Password);
        assert_eq!(slot.to_profile().auth, Some(SlotAuth::Password));
        assert_eq!(SshSlot::blank().auth, SlotAuth::Agent, "new hosts use the agent");
    }

    const KEY_PASSPHRASE: &str = "correct horse";

    /// A temp key file, removed when dropped — even when the test panics.
    struct TempKey(std::path::PathBuf);

    impl Drop for TempKey {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A throwaway ed25519 key, encrypted when `encrypted`. Deterministic
    /// seed, one bcrypt round; named by a counter so parallel tests never
    /// share a file.
    fn temp_key(encrypted: bool) -> TempKey {
        use russh::keys::ssh_key::private::Ed25519Keypair;
        use russh::keys::ssh_key::{Cipher, Kdf, LineEnding, PrivateKey};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[4u8; 32]));
        let key = if encrypted {
            key.encrypt_with(
                Cipher::Aes256Ctr,
                Kdf::Bcrypt { salt: [6u8; 16].to_vec(), rounds: 1 },
                11,
                KEY_PASSPHRASE,
            )
            .expect("encrypt")
        } else {
            key
        };
        let pem = key.to_openssh(LineEnding::LF).expect("encode");
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("filar-gui-key-{}-{n}", std::process::id()));
        std::fs::write(&path, pem.as_bytes()).expect("write");
        TempKey(path)
    }

    fn app_with_key_host(key: &TempKey) -> LauncherApp {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.target_mode = 1;
        app.ssh_slots[0].auth = SlotAuth::Key;
        app.ssh_slots[0].key_path = key.0.display().to_string();
        app
    }

    #[test]
    fn launch_checks_the_saved_passphrase_of_the_selected_key() {
        let key = temp_key(true);
        let mut app = app_with_key_host(&key);
        app.ssh_slots[0].save_passphrase = true;

        let err = app.validate_selected_key().unwrap_err();
        assert!(err.contains("Enter the passphrase"), "{err}");

        app.ssh_slots[0].passphrase = "battery staple".into();
        let err = app.validate_selected_key().unwrap_err();
        assert!(err.starts_with("Wrong passphrase for SSH key"), "{err}");
        assert!(!err.contains("battery staple"), "the error must not echo it: {err}");

        app.ssh_slots[0].passphrase = KEY_PASSPHRASE.into();
        assert_eq!(app.validate_selected_key(), Ok(()));

        // Not saved: nothing to check here, the terminal asks at launch.
        app.ssh_slots[0].passphrase.clear();
        app.ssh_slots[0].save_passphrase = false;
        assert_eq!(app.validate_selected_key(), Ok(()));
    }

    #[test]
    fn launch_accepts_a_plain_key_and_refuses_a_missing_one() {
        let key = temp_key(false);
        let mut app = app_with_key_host(&key);
        app.ssh_slots[0].save_passphrase = true; // irrelevant for a plain key
        assert_eq!(app.validate_selected_key(), Ok(()));
        assert_eq!(
            app.refresh_key_probe(0),
            Some(Ok(filar_transport::KeyProtection::Plain))
        );

        let missing = key.0.with_extension("missing");
        app.ssh_slots[0].key_path = missing.display().to_string();
        let err = app.validate_selected_key().unwrap_err();
        assert!(err.contains("failed to load SSH key"), "{err}");
        assert!(matches!(app.refresh_key_probe(0), Some(Err(_))));

        // Another login method, or Local: no key to check.
        app.ssh_slots[0].auth = SlotAuth::Agent;
        assert_eq!(app.validate_selected_key(), Ok(()));
        assert_eq!(app.refresh_key_probe(0), None);
    }

    #[test]
    fn the_key_probe_sees_an_encrypted_key() {
        let key = temp_key(true);
        let mut app = app_with_key_host(&key);
        assert_eq!(
            app.refresh_key_probe(0),
            Some(Ok(filar_transport::KeyProtection::Encrypted))
        );
    }

    #[test]
    fn last_ssh_is_one_plus_the_persisted_position() {
        // Blank scratch rows are dropped from the saved list (#411), so a
        // raw slot index would preselect a different host after a restart.
        // The 1-based encoding keeps Local (0) apart from the first
        // persisted host (1).
        let mut app =
            app_with_hosts(&[("", ""), ("10.0.0.11", "web-1"), ("10.0.0.12", "web-2")]);
        assert_eq!(app.persisted_last_ssh(), 0, "Local remembers no host");
        app.target_mode = 1; // the blank scratch row itself
        assert_eq!(app.persisted_last_ssh(), 0, "a blank row has no persisted counterpart");
        app.target_mode = 2; // web-1: first persisted position
        assert_eq!(app.persisted_last_ssh(), 1);
        app.target_mode = 3; // web-2: second persisted position
        assert_eq!(app.persisted_last_ssh(), 2);
    }

    #[test]
    fn the_selected_host_survives_a_save_load_round_trip_past_a_blank_row() {
        // Both hosts sit behind a blank row; the first one must not
        // degrade to Local and the second must not shift onto the first.
        for (slot, expected_mode, alias) in [(2usize, 1usize, "web-1"), (3, 2, "web-2")] {
            let mut app =
                app_with_hosts(&[("", ""), ("10.0.0.11", "web-1"), ("10.0.0.12", "web-2")]);
            app.target_mode = slot;
            let persisted = app.persistable_ssh_profiles();
            let last_ssh = app.persisted_last_ssh();

            // The restore side of `run_launcher`, against the saved list.
            let pairs: Vec<(&str, &str)> = persisted
                .iter()
                .map(|p| (p.host.as_str(), p.alias.as_str()))
                .collect();
            let restored = app_with_hosts(&pairs);
            let target_mode = if last_ssh > 0 && last_ssh <= restored.ssh_slots.len() {
                last_ssh
            } else {
                0
            };
            assert_eq!(target_mode, expected_mode, "mode for {alias}");
            assert_eq!(
                restored.ssh_slots[target_mode - 1].alias,
                alias,
                "the same host as before the restart"
            );
        }
    }

    #[test]
    fn migration_re_encodes_last_ssh_from_a_slot_index_to_a_persisted_position() {
        // Pre-#411 `last_ssh` was the raw slot index in the padded list and
        // shared 0 with Local. [A, B, C, blank, blank] with C selected
        // (slot 2) must become position 3: two hosts precede C.
        let mut settings = Settings {
            ssh_profiles: vec![
                ssh_profile("10.0.0.11", ""),
                ssh_profile("10.0.0.12", ""),
                ssh_profile("10.0.0.13", ""),
                SshProfile::default(),
                SshProfile::default(),
            ],
            last_ssh: 2,
            ..Settings::default()
        };
        assert!(settings.apply_ssh_list_migration());
        assert_eq!(settings.last_ssh, 3);

        // A selected placeholder slot has no host to restore: Local.
        let mut settings = Settings {
            ssh_profiles: vec![ssh_profile("10.0.0.11", ""), SshProfile::default()],
            last_ssh: 1,
            ..Settings::default()
        };
        assert!(settings.apply_ssh_list_migration());
        assert_eq!(settings.last_ssh, 0);
    }

    // ── Host list import (#416) ─────────────────────────────────────

    /// A TOML host list with `count` `[[ssh_targets]]` entries.
    fn import_toml_text(count: usize) -> String {
        let mut text = String::new();
        for i in 1..=count {
            text.push_str(&format!(
                "[[ssh_targets]]\nname = \"fleet-{i:02}\"\nhost = \"192.0.2.{i}\"\nport = 2222\nuser = \"admin\"\ntags = [\"prod\", \"fleet\"]\n\n"
            ));
        }
        text
    }

    #[test]
    fn import_toml_reads_twenty_hosts_in_one_file() {
        let rows = parse_import_toml(&import_toml_text(20)).unwrap();
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].slot.alias, "fleet-01");
        assert_eq!(rows[0].slot.host, "192.0.2.1");
        assert_eq!(rows[0].slot.port, "2222");
        assert_eq!(rows[0].slot.user, "admin");
        assert_eq!(rows[0].slot.tags, "prod, fleet");
        assert_eq!(rows[19].slot.alias, "fleet-20");
        assert_eq!(rows[19].slot.host, "192.0.2.20");
        // Secrets are never part of an import.
        assert!(rows.iter().all(|r| r.slot.password.is_empty() && !r.slot.save_password));
        // No auth table in the file — the rows carry no auth verdict (#417).
        assert!(rows.iter().all(|r| r.auth.is_none()));
    }

    #[test]
    fn import_toml_ignores_other_config_sections_and_keys() {
        let text = "[llm]\nmodel = \"glm-5.1\"\n\n\
                    [[ssh_targets]]
name = \"web-1\"
host = \"192.0.2.10\"
user = \"root\"
auth = { type = \"password\" }
host_key_policy = \"strict\"
";
        let rows = parse_import_toml(text).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].slot.port, "22", "an omitted port defaults to 22");
        assert_eq!(rows[0].slot.tags, "");
        assert_eq!(
            rows[0].auth.as_ref().map(|a| a.kind),
            Some(SlotAuth::Password),
            "the auth type is read (#417)"
        );
        assert!(
            rows[0].slot.auth == SlotAuth::Password
                && !rows[0].slot.save_password
                && rows[0].slot.password.is_empty(),
            "password auth means the connect prompt, never a stored secret"
        );
    }

    #[test]
    fn import_toml_rejects_a_file_without_targets() {
        let err = parse_import_toml("[llm]\nmodel = \"m\"\n").unwrap_err();
        assert!(err.contains("no [[ssh_targets]]"), "got {err}");
        let err = parse_import_toml("this is not toml {{{").unwrap_err();
        assert!(err.contains("not valid TOML"), "got {err}");
    }

    #[test]
    fn import_auth_must_not_take_the_inline_password() {
        // The file may carry a password (config.toml shape); it must be
        // dropped unread — secrets stay in the keyring (invariant #3).
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"192.0.2.1\"\nauth = { type = \"password\", password = \"hunter2\" }\n",
        )
        .unwrap();
        assert_eq!(rows[0].auth.as_ref().map(|a| a.kind), Some(SlotAuth::Password));
        assert!(
            rows[0].slot.password.is_empty(),
            "an inline secret must not be read"
        );
    }

    #[test]
    fn import_unknown_auth_type_is_rejected() {
        let err = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"192.0.2.1\"\nauth = { type = \"knock\" }\n",
        )
        .unwrap_err();
        assert!(err.contains("unknown auth type \"knock\""), "got {err}");
    }

    #[test]
    fn import_auth_key_keeps_the_key_path_and_export_writes_it_back() {
        // A key file path is a location, not a secret: the host keeps it,
        // and the export carries it so the round trip loses nothing (#489).
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"192.0.2.1\"\nauth = { type = \"key\", path = \" /root/.ssh/id_rsa \" }\n",
        )
        .unwrap();
        assert_eq!(
            rows[0].auth,
            Some(ImportAuth { kind: SlotAuth::Key, key_path: "/root/.ssh/id_rsa".into() })
        );
        assert_eq!(rows[0].slot.auth, SlotAuth::Key);
        assert_eq!(rows[0].slot.key_path, "/root/.ssh/id_rsa");
        let refs: Vec<&SshSlot> = rows.iter().map(|r| &r.slot).collect();
        let text = export_hosts_toml(&refs).unwrap();
        assert!(text.contains("type = \"key\""), "got {text}");
        assert!(text.contains("path = \"/root/.ssh/id_rsa\""), "got {text}");
    }

    #[test]
    fn import_agent_and_a_missing_auth_mean_agent_login() {
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"a\"\nhost = \"192.0.2.1\"\nauth = { type = \"agent\", path = \"/ignored\" }\n\n\
             [[ssh_targets]]\nname = \"b\"\nhost = \"192.0.2.2\"\n",
        )
        .unwrap();
        assert_eq!(rows[0].slot.auth, SlotAuth::Agent);
        assert!(rows[0].slot.key_path.is_empty(), "a path only belongs to key login");
        assert_eq!(rows[1].slot.auth, SlotAuth::Agent, "new hosts default to the agent");
        assert!(rows[1].auth.is_none());
    }

    #[test]
    fn import_rejects_invalid_or_duplicate_rows() {
        let err =
            parse_import_toml("[[ssh_targets]]\nname = \"\"\nhost = \"192.0.2.1\"\n").unwrap_err();
        assert!(err.contains("name must not be empty"), "got {err}");

        let err =
            parse_import_toml("[[ssh_targets]]\nname = \"web\"\nhost = \"\"\n").unwrap_err();
        assert!(err.contains("host must not be empty"), "got {err}");

        let err = parse_import_toml("[[ssh_targets]]\nname = \"web\"\nhost = \"h\"\nport = 0\n")
            .unwrap_err();
        assert!(err.contains("invalid port 0"), "got {err}");

        let duplicate = "[[ssh_targets]]\nname = \"web\"\nhost = \"192.0.2.1\"\n\n\
                         [[ssh_targets]]\nname = \"web\"\nhost = \"192.0.2.2\"\n";
        let err = parse_import_toml(duplicate).unwrap_err();
        assert!(err.contains("duplicate host name"), "got {err}");
    }

    #[test]
    fn csv_splitting_handles_quotes_and_crlf() {
        let rows = split_csv_rows("a,\"b\"\"c\",d\r\ne,f,g\r\n").unwrap();
        assert_eq!(
            rows,
            vec![
                vec!["a".to_string(), "b\"c".to_string(), "d".to_string()],
                vec!["e".to_string(), "f".to_string(), "g".to_string()],
            ]
        );
    }

    #[test]
    fn import_csv_reads_shuffled_case_insensitive_columns_and_quotes() {
        let csv = "Host,NAME,Port,User,Tags\n\
                   192.0.2.1,\"web,1\",2222,admin,prod;web\n\
                   192.0.2.2,db-1,,,\n";
        let rows = parse_import_csv(csv).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].slot.alias, "web,1");
        assert_eq!(rows[0].slot.host, "192.0.2.1");
        assert_eq!(rows[0].slot.port, "2222");
        assert_eq!(rows[0].slot.user, "admin");
        assert_eq!(rows[0].slot.tags, "prod, web");
        assert_eq!(rows[1].slot.alias, "db-1");
        assert_eq!(rows[1].slot.port, "22", "an empty port defaults to 22");
        assert_eq!(rows[1].slot.tags, "");
        // CSV has no auth column: rows default to key auth (#417).
        assert!(rows.iter().all(|r| r.auth.is_none() && !r.slot.save_password));
    }

    #[test]
    fn import_csv_rejects_bad_input_with_the_line_number() {
        let err = parse_import_csv("host,port\n192.0.2.1,22\n").unwrap_err();
        assert!(err.contains("\"name\" column"), "got {err}");

        let err = parse_import_csv("name,host,port\nweb-1,192.0.2.1,abc\n").unwrap_err();
        assert!(err.contains("line 2"), "got {err}");
        assert!(err.contains("invalid port"), "got {err}");

        let err = parse_import_csv("name,host\n\"web-1,192.0.2.1\n").unwrap_err();
        assert!(err.contains("unterminated quoted field"), "got {err}");

        let err = parse_import_csv("").unwrap_err();
        assert!(err.contains("empty CSV"), "got {err}");
    }

    #[test]
    fn import_csv_blank_lines_keep_the_file_line_number() {
        // The empty rows must not shift the number in the error message
        // (#416 review): "web-2" sits on file line 5.
        let csv = "name,host,port\n\nweb-1,192.0.2.1,22\n\nweb-2,192.0.2.2,notaport\n";
        let err = parse_import_csv(csv).unwrap_err();
        assert!(err.contains("line 5"), "got {err}");
        assert!(err.contains("invalid port"), "got {err}");
    }

    #[test]
    fn import_with_no_collisions_appends_all_rows() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        let rows =
            parse_import_toml("[[ssh_targets]]\nname = \"db-1\"\nhost = \"10.0.0.12\"\n")
                .unwrap();
        assert_eq!(
            find_import_collisions(&app.ssh_slots, &rows),
            Vec::<String>::new()
        );
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Skip);
        assert_eq!(outcome.added, 1);
        assert_eq!(app.ssh_slots.len(), 2);
        assert_eq!(app.ssh_slots[1].alias, "db-1");
    }

    #[test]
    fn import_skip_keeps_the_existing_host() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        let rows =
            parse_import_toml("[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.99\"\n")
                .unwrap();
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Skip);
        assert_eq!(
            outcome,
            ImportOutcome { added: 0, overwritten: 0, renamed: 0, skipped: 1, kube_skipped: 0 }
        );
        assert_eq!(app.ssh_slots.len(), 1);
        assert_eq!(app.ssh_slots[0].host, "10.0.0.11", "the existing host survives");
    }

    #[test]
    fn import_overwrite_keeps_the_password_when_the_identity_is_unchanged() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1"), ("10.0.0.12", "db-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.11\"\nport = 22\nuser = \"root\"\ntags = [\"prod\"]\n",
        )
        .unwrap();
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Overwrite);
        assert_eq!(outcome.overwritten, 1);
        assert_eq!(app.ssh_slots.len(), 2, "no new row appears");
        let slot = &app.ssh_slots[0];
        assert_eq!(slot.tags, "prod", "tags are still overwritten");
        assert!(
            slot.save_password && slot.password == "s3cret",
            "same host/port/user: the credential still belongs here"
        );
    }

    #[test]
    fn import_overwrite_clears_the_password_when_the_identity_changes() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1"), ("10.0.0.12", "db-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.99\"\nport = 2222\nuser = \"admin\"\ntags = [\"prod\"]\n",
        )
        .unwrap();
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Overwrite);
        assert_eq!(outcome.overwritten, 1);
        assert_eq!(app.ssh_slots.len(), 2, "no new row appears");
        let slot = &app.ssh_slots[0];
        assert_eq!(
            (slot.host.as_str(), slot.port.as_str(), slot.user.as_str()),
            ("10.0.0.99", "2222", "admin")
        );
        assert_eq!(slot.tags, "prod");
        assert!(
            !slot.save_password && slot.password.is_empty(),
            "a credential must not follow the alias to another machine"
        );
    }

    #[test]
    fn import_auth_key_switches_an_overwritten_host_to_key_auth() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.11\"\nport = 22\nuser = \"root\"\nauth = { type = \"key\" }\n",
        )
        .unwrap();
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Overwrite);
        assert_eq!(outcome.overwritten, 1);
        let slot = &app.ssh_slots[0];
        assert_eq!(slot.auth, SlotAuth::Key);
        assert!(
            !slot.save_password && slot.password.is_empty(),
            "the file says key auth: the stored password must not linger"
        );
    }

    #[test]
    fn import_overwrite_drops_the_passphrase_of_another_key() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        let slot = &mut app.ssh_slots[0];
        slot.auth = SlotAuth::Key;
        slot.key_path = "/keys/old".into();
        slot.save_passphrase = true;
        slot.passphrase = "correct horse".into();
        // Same key file: the passphrase still belongs to it.
        let same = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.11\"\nuser = \"root\"\nauth = { type = \"key\", path = \"/keys/old\" }\n",
        )
        .unwrap();
        apply_import(&mut app.ssh_slots, same, CollisionPolicy::Overwrite);
        assert!(app.ssh_slots[0].save_passphrase && app.ssh_slots[0].passphrase == "correct horse");
        // Another key file: the old passphrase must not follow it.
        let other = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.11\"\nuser = \"root\"\nauth = { type = \"key\", path = \"/keys/new\" }\n",
        )
        .unwrap();
        apply_import(&mut app.ssh_slots, other, CollisionPolicy::Overwrite);
        let slot = &app.ssh_slots[0];
        assert_eq!(slot.key_path, "/keys/new");
        assert!(!slot.save_passphrase && slot.passphrase.is_empty());
    }

    #[test]
    fn import_auth_password_after_an_identity_change_keeps_the_prompt() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.99\"\nport = 2222\nuser = \"admin\"\nauth = { type = \"password\" }\n",
        )
        .unwrap();
        apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Overwrite);
        let slot = &app.ssh_slots[0];
        assert!(
            slot.auth == SlotAuth::Password && !slot.save_password && slot.password.is_empty(),
            "the new machine keeps the prompt but not the old machine's secret"
        );
    }

    #[test]
    fn import_alias_strips_control_characters() {
        // The TOML escape decodes to a raw BEL (U+0007) inside the name.
        let rows = parse_import_toml(
            "[[ssh_targets]]\nname = \"web\\u0007-1\"\nhost = \"10.0.0.9\"\n",
        )
        .unwrap();
        assert_eq!(
            rows[0].slot.alias, "web-1",
            "a control character must not reach the TUI status bar"
        );
    }

    #[test]
    fn ssh_slot_debug_redacts_the_password() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        let rendered = format!("{:?}", app.ssh_slots[0]);
        assert!(rendered.contains("<redacted>"), "got {rendered}");
        assert!(!rendered.contains("s3cret"), "got {rendered}");
    }

    #[test]
    fn import_rename_uses_the_first_free_suffix() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1"), ("10.0.0.12", "web-1-2")]);
        let rows =
            parse_import_toml("[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.99\"\n")
                .unwrap();
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Rename);
        assert_eq!(outcome.renamed, 1);
        assert_eq!(app.ssh_slots.len(), 3);
        assert_eq!(app.ssh_slots[2].alias, "web-1-3", "web-1-2 was taken");
        assert_eq!(app.ssh_slots[2].host, "10.0.0.99");
    }

    #[test]
    fn import_collision_check_ignores_blank_scratch_rows() {
        let mut app = app_with_hosts(&[("", "web-1")]);
        let rows =
            parse_import_toml("[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.99\"\n")
                .unwrap();
        assert!(
            find_import_collisions(&app.ssh_slots, &rows).is_empty(),
            "blank rows are not saved hosts"
        );
        let outcome = apply_import(&mut app.ssh_slots, rows, CollisionPolicy::Skip);
        assert_eq!(outcome.added, 1);
    }

    #[test]
    fn a_broken_import_file_leaves_the_host_list_untouched() {
        let dir = std::env::temp_dir().join(format!("filar_test_import_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("broken.toml");
        std::fs::write(&bad, "this is not toml {{{").unwrap();

        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        let err = stage_import(&mut app.ssh_slots, &bad).unwrap_err();
        assert!(err.contains("not valid TOML"), "got {err}");
        assert_eq!(app.ssh_slots.len(), 1, "a broken file must not touch the host list");
        assert_eq!(app.ssh_slots[0].alias, "web-1");

        // A file that cannot be read is an error, not a silent no-op.
        let err = stage_import(&mut app.ssh_slots, &dir.join("missing.csv")).unwrap_err();
        assert!(err.contains("cannot read"), "got {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_a_colliding_import_defers_to_the_user() {
        let dir = std::env::temp_dir().join(format!("filar_test_import2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hosts.toml");
        std::fs::write(&path, "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.99\"\n")
            .unwrap();

        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        match stage_import(&mut app.ssh_slots, &path).unwrap() {
            ImportStaged::NeedsDecision { rows, collisions, .. } => {
                assert_eq!(collisions, vec!["web-1".to_string()]);
                assert_eq!(rows.len(), 1);
            }
            ImportStaged::Applied(_) => panic!("a collision must not be applied silently"),
        }
        assert_eq!(app.ssh_slots.len(), 1, "nothing is applied before the choice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_file_format_follows_the_extension() {
        let dir = std::env::temp_dir().join(format!("filar_test_import3_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let csv = dir.join("hosts.csv");
        std::fs::write(&csv, "name,host\nweb-1,10.0.0.11\n").unwrap();
        let parsed = parse_import_file(&csv).unwrap();
        assert_eq!(parsed.rows[0].slot.alias, "web-1");

        // TOML content under a .csv name fails as CSV (explicit, not guessed).
        let lying = dir.join("lying.csv");
        std::fs::write(&lying, "[[ssh_targets]]\nname = \"w\"\nhost = \"h\"\n").unwrap();
        assert!(parse_import_file(&lying).is_err());

        let toml = dir.join("hosts.toml");
        std::fs::write(&toml, "[[ssh_targets]]\nname = \"web-1\"\nhost = \"10.0.0.11\"\n")
            .unwrap();
        assert_eq!(parse_import_file(&toml).unwrap().rows.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_status_line_counts_every_decision() {
        let line = import_status_line(&ImportOutcome {
            added: 3,
            overwritten: 1,
            renamed: 2,
            skipped: 4,
            kube_skipped: 0,
        });
        assert_eq!(line, "Import: 3 added, 1 overwritten, 2 renamed, 4 skipped");
    }

    #[test]
    fn import_and_export_explicitly_report_skipped_kubernetes_clusters() {
        let parsed = parse_import_toml_details(
            "[[kube_clusters]]\nname = \"prod-eu\"\ncontext = \"kind-prod\"\n",
        )
        .unwrap();
        assert!(parsed.rows.is_empty());
        assert_eq!(parsed.kube_skipped, 1);
        let outcome = ImportOutcome {
            kube_skipped: parsed.kube_skipped,
            ..ImportOutcome::default()
        };
        assert!(
            import_status_line(&outcome).contains("1 Kubernetes cluster(s) skipped")
        );
        let line = export_status_line(2, 1, std::path::Path::new("hosts.toml"));
        assert!(line.contains("2 hosts"));
        assert!(line.contains("1 Kubernetes cluster(s) skipped"));
    }

    // ── Host list export (#417) ─────────────────────────────────────

    #[test]
    fn export_never_writes_secrets_or_key_paths() {
        let mut app = app_with_hosts(&[("10.0.0.11", "web-1")]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        let refs: Vec<&SshSlot> = app.ssh_slots.iter().collect();
        let text = export_hosts_toml(&refs).unwrap();
        assert!(!text.contains("s3cret"), "got {text}");
        assert!(!text.contains("password = "), "got {text}");
        assert!(!text.contains("path = "), "got {text}");
        // The auth *type* is the only credential-related field in the file.
        assert!(text.contains("type = \"password\""), "got {text}");
    }

    #[test]
    fn export_import_round_trip_restores_the_fleet() {
        let mut app = app_with_hosts(&[
            ("10.0.0.11", "web-1"),
            ("10.0.0.12", "db-1"),
            ("10.0.0.13", "ci-1"),
        ]);
        app.ssh_slots[0].save_password = true;
        app.ssh_slots[0].password = "s3cret".into();
        app.ssh_slots[0].port = "2222".into();
        app.ssh_slots[0].user = "admin".into();
        app.ssh_slots[0].tags = "prod, fleet".into();
        app.ssh_slots[1].auth = SlotAuth::Key;
        app.ssh_slots[1].key_path = "/home/ops/.ssh/deploy".into();
        app.ssh_slots[1].save_passphrase = true;
        app.ssh_slots[1].passphrase = "correct horse".into();
        app.ssh_slots[2].auth = SlotAuth::Agent;
        let refs: Vec<&SshSlot> = app.ssh_slots.iter().collect();
        let text = export_hosts_toml(&refs).unwrap();
        assert!(!text.contains("s3cret") && !text.contains("correct horse"), "got {text}");

        let rows = parse_import_toml(&text).expect("the export must parse as an import");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].slot.alias, "web-1");
        assert_eq!(rows[0].slot.host, "10.0.0.11");
        assert_eq!(rows[0].slot.port, "2222");
        assert_eq!(rows[0].slot.user, "admin");
        assert_eq!(rows[0].slot.tags, "prod, fleet");
        let kind = |i: usize| rows[i].auth.as_ref().map(|a| a.kind);
        assert_eq!(kind(0), Some(SlotAuth::Password), "password auth survives the trip");
        assert_eq!(rows[1].slot.alias, "db-1");
        assert_eq!(kind(1), Some(SlotAuth::Key), "key auth survives the trip");
        assert_eq!(rows[1].slot.key_path, "/home/ops/.ssh/deploy", "and so does its path");
        assert_eq!(kind(2), Some(SlotAuth::Agent), "agent auth survives the trip");

        // A clean machine gets the very same fleet back.
        let mut clean = app_with_hosts(&[]);
        let outcome = apply_import(&mut clean.ssh_slots, rows, CollisionPolicy::Skip);
        assert_eq!(outcome.added, 3);
        assert_eq!(clean.ssh_slots.len(), 3);
        assert_eq!(clean.ssh_slots[0].host, "10.0.0.11");
        assert_eq!(clean.ssh_slots[0].auth, SlotAuth::Password);
        assert_eq!(clean.ssh_slots[1].auth, SlotAuth::Key);
        assert_eq!(clean.ssh_slots[2].auth, SlotAuth::Agent);
        assert!(
            clean.ssh_slots[0].password.is_empty() && clean.ssh_slots[1].passphrase.is_empty(),
            "the round trip restores the prompt, not the secret"
        );
    }

    #[test]
    fn export_skips_blank_scratch_rows() {
        // start_host_export passes only rows with a host to the serializer —
        // a scratch row must not reach the file (#411).
        let app = app_with_hosts(&[("10.0.0.11", "web-1"), ("", "scratch")]);
        let refs: Vec<&SshSlot> = app
            .ssh_slots
            .iter()
            .filter(|s| !s.host.trim().is_empty())
            .collect();
        let text = export_hosts_toml(&refs).unwrap();
        assert!(!text.contains("scratch"), "got {text}");
        assert!(text.contains("web-1"), "got {text}");
    }

    // ── Kubernetes cluster fields once config-only (#618) ──────

    #[test]
    fn debug_images_and_diagnostic_ports_survive_launch() {
        let cluster = filar_core::KubeCluster {
            name: "kind-filar-k8s".into(),
            context: "kind-filar-k8s".into(),
            reveal_configmaps: vec!["shop/app-config".into()],
            reveal_env: vec!["shop/web-1/LOG_LEVEL".into()],
            debug_images: vec!["busybox:1.37".into(), "nicolaka/netshoot:v0.13".into()],
            diagnostic_ports: vec![8080, 6060],
            ..filar_core::KubeCluster::default()
        };
        let slot = KubeSlot::from_cluster(1, &cluster);
        assert_eq!(slot.debug_images, "busybox:1.37, nicolaka/netshoot:v0.13");
        assert_eq!(slot.diagnostic_ports, "8080, 6060");
        assert_eq!(slot.to_cluster().unwrap(), cluster);
    }

    #[test]
    fn debug_images_typed_in_the_launcher_reach_the_cluster() {
        let mut slot = KubeSlot::blank(1);
        slot.name = "kind".into();
        slot.context = "kind".into();
        slot.debug_images = " busybox:1.37 ,, ".into();
        slot.diagnostic_ports = "8080 6060,".into();
        let cluster = slot.to_cluster().unwrap();
        assert_eq!(cluster.debug_images, vec!["busybox:1.37".to_string()]);
        assert_eq!(cluster.diagnostic_ports, vec![8080, 6060]);
        // Emptied again: the action is unavailable, which is valid.
        slot.debug_images.clear();
        slot.diagnostic_ports.clear();
        let cluster = slot.to_cluster().unwrap();
        assert!(cluster.debug_images.is_empty() && cluster.diagnostic_ports.is_empty());
    }

    #[test]
    fn a_bad_diagnostic_port_is_refused_naming_the_field() {
        let mut slot = KubeSlot::blank(1);
        slot.name = "kind".into();
        slot.context = "kind".into();
        for bad in ["0", "65536", "http", "-1"] {
            slot.diagnostic_ports = format!("8080, {bad}");
            let error = slot.to_cluster().unwrap_err();
            assert!(error.contains("Diagnostic ports") && error.contains(bad), "{error}");
        }
    }

    #[test]
    fn a_debug_image_alone_is_not_a_blank_cluster_row() {
        let mut slot = KubeSlot::blank(1);
        assert!(slot.is_blank());
        slot.debug_images = "busybox:1.37".into();
        assert!(!slot.is_blank());
    }

    // ── Host groups (#418) ─────────────────────────────────────

    fn group_draft(name: &str, match_tags: &str) -> HostGroupDraft {
        HostGroupDraft {
            name: name.into(),
            match_tags: match_tags.into(),
            policy: filar_core::HostGroupPolicy::ReadOnly,
            max_parallel: "3".into(),
            per_host_timeout_secs: "30".into(),
            kube: false,
            kube_clusters: Vec::new(),
            kube_namespace: String::new(),
            kube_selector: String::new(),
            llm_profile: String::new(),
            canary: filar_core::CanarySettings::default(),
        }
    }

    #[test]
    fn group_draft_round_trips_a_definition() {
        let group = filar_core::HostGroup {
            name: "Рабочий прод".into(),
            match_tags: vec!["work".into(), "prod".into()],
            policy: filar_core::HostGroupPolicy::ReadOnly,
            max_parallel: 5,
            per_host_timeout_secs: 45,
            kube: None,
            llm_profile: Some("glm".into()),
            canary: filar_core::CanarySettings::default(),
        };
        let draft = HostGroupDraft::from_group(&group);
        assert_eq!(draft.match_tags, "work, prod");
        assert_eq!(draft.to_group().unwrap(), group);
    }

    #[test]
    fn group_draft_preserves_kubernetes_selection() {
        let group = filar_core::HostGroup {
            name: "web-prod".into(),
            match_tags: Vec::new(),
            policy: filar_core::HostGroupPolicy::ReadOnly,
            max_parallel: 5,
            per_host_timeout_secs: 45,
            kube: Some(filar_core::KubeGroup {
                clusters: vec!["prod-eu".into(), "prod-us".into()],
                namespace: "shop".into(),
                selector: Some("app=web".into()),
            }),
            llm_profile: None,
            canary: filar_core::CanarySettings::default(),
        };
        assert_eq!(HostGroupDraft::from_group(&group).to_group().unwrap(), group);
    }

    #[test]
    fn group_draft_keeps_canary_settings() {
        // The tab does not edit canary fields yet (#701), but a save must
        // not drop them — a canary group without canary_host fails to load.
        let group = filar_core::HostGroup {
            name: "prod".into(),
            match_tags: vec!["prod".into()],
            policy: filar_core::HostGroupPolicy::Canary,
            canary: filar_core::CanarySettings {
                canary_host: Some("web-1".into()),
                canary_requires: Some(vec![filar_core::CanaryRequirement::ExitZero]),
                stage_confirm: Some(true),
            },
            ..filar_core::HostGroup::default()
        };
        let draft = HostGroupDraft::from_group(&group);
        assert_eq!(draft.to_group().unwrap(), group);

        // Switching such a group to read-only drops the canary fields
        // instead of writing a config core would reject.
        let mut read_only = draft.clone();
        read_only.policy = filar_core::HostGroupPolicy::ReadOnly;
        assert!(read_only.to_group().unwrap().canary.is_empty());

        // An invalid canary definition is refused with core's message.
        let mut broken = draft;
        broken.canary.stage_confirm = Some(false);
        let err = broken.to_group().unwrap_err();
        assert!(err.contains("stage_confirm = false is not allowed"), "{err}");
        assert!(!err.starts_with("config error"), "{err}");
    }

    // ── Kubernetes groups in the launcher (#615) ───────────────

    fn kube_group_draft(name: &str, clusters: &[&str], namespace: &str, selector: &str) -> HostGroupDraft {
        HostGroupDraft {
            kube: true,
            kube_clusters: clusters.iter().map(|c| (*c).to_string()).collect(),
            kube_namespace: namespace.into(),
            kube_selector: selector.into(),
            ..group_draft(name, "")
        }
    }

    fn app_with_cluster(name: &str, tags: &str) -> LauncherApp {
        let mut app = make_app(make_meta(None, None, None, None));
        let mut slot = KubeSlot::blank(1);
        slot.name = name.into();
        slot.tags = tags.into();
        app.kube_slots = vec![slot];
        app
    }

    #[test]
    fn a_kube_group_made_in_the_launcher_survives_launch() {
        let mut app = app_with_cluster("kind-filar-k8s", "k8s, kind");
        app.host_groups = vec![kube_group_draft("k8s-pods", &[" kind-filar-k8s "], " filar-k8s ", "app=filar-k8s")];
        assert_eq!(app.validate_host_groups(), Ok(()));
        let groups = app.persistable_host_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert!(groups[0].match_tags.is_empty());
        assert_eq!(
            groups[0].kube,
            Some(filar_core::KubeGroup {
                clusters: vec!["kind-filar-k8s".into()],
                namespace: "filar-k8s".into(),
                selector: Some("app=filar-k8s".into()),
            })
        );
        // What the config file gets back passes the core rule (`match` xor `kube`).
        assert_eq!(groups[0].validate().map_err(|e| e.to_string()), Ok(()));
        // And the reloaded draft is the same Kubernetes group.
        let again = HostGroupDraft::from_group(&groups[0]);
        assert!(again.kube);
        assert_eq!(again.to_group().unwrap(), groups[0]);
    }

    #[test]
    fn a_kube_group_preview_shows_its_scope_not_zero_hosts() {
        let draft = kube_group_draft("k8s-pods", &["kind-filar-k8s"], "filar-k8s", "app=filar-k8s");
        assert_eq!(
            kube_group_preview_line(&draft),
            "Effective now: 1 cluster(s) (kind-filar-k8s), namespace filar-k8s, selector app=filar-k8s"
        );
        let all = kube_group_draft("all", &["a", "b"], "shop", "");
        assert_eq!(
            kube_group_preview_line(&all),
            "Effective now: 2 cluster(s) (a, b), namespace shop, every ready pod"
        );
        let none = kube_group_draft("x", &[], "", "");
        assert!(kube_group_preview_line(&none).contains("no Kubernetes cluster picked"));
        assert!(!kube_group_preview_line(&draft).contains("0 hosts"));
    }

    #[test]
    fn match_and_kube_together_are_refused_naming_the_field() {
        let mut both = kube_group_draft("k8s-pods", &["kind-filar-k8s"], "filar-k8s", "");
        both.match_tags = "k8s".into();
        assert!(both.to_group().unwrap_err().contains("clear Match tags"));
        let mut ssh = group_draft("prod", "prod");
        ssh.kube_namespace = "shop".into();
        assert!(ssh.to_group().unwrap_err().contains("clear the Kubernetes clusters, namespace and selector"));
    }

    #[test]
    fn an_incomplete_or_unknown_kube_selection_is_refused() {
        assert!(kube_group_draft("g", &[], "shop", "").to_group().unwrap_err().contains("Kubernetes clusters"));
        assert!(kube_group_draft("g", &["c"], "  ", "").to_group().unwrap_err().contains("namespace"));
        let mut app = app_with_cluster("kind-filar-k8s", "");
        app.host_groups = vec![kube_group_draft("g", &["prod-eu"], "shop", "")];
        let error = app.validate_host_groups().unwrap_err();
        assert!(error.contains("prod-eu is not in the cluster list"), "{error}");
        // A kube selection alone is not a blank scratch row.
        assert!(!kube_group_draft("", &["c"], "", "").is_blank());
    }

    #[test]
    fn a_cluster_tag_in_match_is_pointed_out() {
        let tags = vec!["k8s".to_string(), "kind".to_string()];
        assert_eq!(cluster_tags_in_match("k8s", &tags), vec!["k8s".to_string()]);
        assert!(cluster_tags_in_match("work, prod", &tags).is_empty());
    }

    #[test]
    fn group_draft_empty_limits_fall_back_to_defaults() {
        let mut draft = group_draft("prod", "prod");
        draft.max_parallel = String::new();
        draft.per_host_timeout_secs = String::new();
        let group = draft.to_group().unwrap();
        assert_eq!(group.max_parallel, 3);
        assert_eq!(group.per_host_timeout_secs, 30);
        assert_eq!(
            group.llm_profile, None,
            "an empty profile means the session one"
        );
    }

    #[test]
    fn group_draft_refuses_a_malformed_or_zero_limit() {
        for bad in ["0", "abc", "-1"] {
            let mut draft = group_draft("prod", "prod");
            draft.max_parallel = bad.into();
            let err = draft.to_group().unwrap_err();
            assert!(err.contains("max_parallel"), "{bad}: {err}");
            let mut draft = group_draft("prod", "prod");
            draft.per_host_timeout_secs = bad.into();
            let err = draft.to_group().unwrap_err();
            assert!(err.contains("per_host_timeout_secs"), "{bad}: {err}");
        }
        let mut draft = group_draft("prod", "prod");
        draft.name = "   ".into();
        assert!(draft.to_group().is_err(), "a named group may not lose its name");
    }

    #[test]
    fn blank_group_rows_are_not_persisted() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.host_groups = vec![
            group_draft("prod", "prod"),
            // A scratch row: no name, no rule.
            group_draft("", ""),
        ];
        let groups = app.persistable_host_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "prod");
    }

    #[test]
    fn winrm_selection_excludes_ssh_and_clusters() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.winrm_targets = vec![filar_core::WinrmTarget {
            name: "dc01".into(),
            host: "dc01.corp".into(),
            username: "admin".into(),
            ..filar_core::WinrmTarget::default()
        }];
        app.set_target_selection(1, Some(0), Some(0));
        assert_eq!(app.selected_winrm_name().as_deref(), Some("dc01"));
        assert_eq!(app.target_mode, 0, "no SSH host is launched with a WinRM pick");
        assert_eq!(app.selected_kube, None, "no cluster is launched with a WinRM pick");

        app.set_target_selection(1, None, None);
        assert_eq!(app.selected_winrm_name(), None);
        assert_eq!(app.target_mode, 1);

        app.set_target_selection(0, None, Some(5));
        assert_eq!(app.selected_winrm, None, "an out-of-range row selects nothing");
    }

    #[test]
    fn saved_database_session_selects_its_database_alone() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.db_targets = vec![filar_core::DbTarget::new(
            "shop-db",
            filar_core::DbEngine::Postgres,
            "db.internal",
            "reader",
            "bastion",
        )];
        app.selected_net = Some(0);
        app.sessions[0].db = Some("shop-db".into());
        app.on_session_selected(0);
        assert_eq!(app.selected_db_name().as_deref(), Some("shop-db"));
        assert_eq!(app.selected_net, None);
        assert_eq!(app.target_mode, 0);
        assert_eq!(app.selected_kube, None);
        assert_eq!(app.selected_winrm, None);
        app.sessions[0].db = None;
        app.on_session_selected(0);
        assert_eq!(app.selected_db, None);
        app.sessions[0].db = Some("gone".into());
        app.on_session_selected(0);
        assert_eq!(app.selected_db, None);
    }

    #[test]
    fn saved_network_session_selects_its_device_alone() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.net_targets = vec![filar_core::NetTarget::new(
            "core-sw1",
            "10.0.0.2",
            filar_core::NetVendor::Iosxe,
            "netops",
        )];
        app.set_target_selection(0, None, None);
        app.sessions[0].net = Some("core-sw1".into());
        app.on_session_selected(0);
        assert_eq!(app.selected_net_name().as_deref(), Some("core-sw1"));
        assert_eq!(app.target_mode, 0);
        assert_eq!(app.selected_kube, None);
        assert_eq!(app.selected_winrm, None);
        // A local session drops the earlier network pick.
        app.sessions[0].net = None;
        app.on_session_selected(0);
        assert_eq!(app.selected_net, None);
        // A device gone from the config is reported, nothing selected.
        app.sessions[0].net = Some("gone".into());
        app.on_session_selected(0);
        assert_eq!(app.selected_net, None);
    }

    #[test]
    fn selecting_a_saved_session_replaces_a_previous_winrm_pick() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.winrm_targets = vec![
            filar_core::WinrmTarget { name: "dc01".into(), host: "dc01".into(), username: "a".into(), ..Default::default() },
            filar_core::WinrmTarget { name: "fs01".into(), host: "fs01".into(), username: "a".into(), ..Default::default() },
        ];
        app.set_target_selection(0, None, Some(0));
        // A local session: the earlier WinRM pick must not ride along.
        app.on_session_selected(0);
        assert_eq!(app.selected_winrm, None);
        // A WinRM session selects its own target.
        app.sessions[0].winrm = Some("fs01".into());
        app.on_session_selected(0);
        assert_eq!(app.selected_winrm_name().as_deref(), Some("fs01"));
        assert_eq!(app.target_mode, 0);
    }

    #[test]
    fn launch_config_without_winrm_field_still_loads() {
        let cfg = LaunchConfig { winrm: Some("dc01".into()), net: None, db: None,
            target: "dc01".into(), ssh: None, kube: None, kube_clusters: None,
            model: String::new(), api_base_url: String::new(), api_key: String::new(),
            session_id: None, temperature: String::new(), extra_body: String::new(),
            selected_profile: None, key_env: String::new(), save_dir: None,
            profiles: Vec::new(), ssh_targets: Vec::new(), arbiter_profile: None,
            host_groups: None, risk_scorer: None, log_sources: None,
            secret_provider: None, audit: None,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.winrm.as_deref(), Some("dc01"));
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value.as_object_mut().unwrap().remove("winrm");
        let old: LaunchConfig = serde_json::from_value(value).unwrap();
        assert_eq!(old.winrm, None, "a pre-#711 handoff is not a WinRM launch");
    }

    #[test]
    fn validate_launch_refuses_duplicate_group_names() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.host_groups = vec![group_draft("prod", "prod"), group_draft("prod", "work")];
        assert!(!app.validate_launch());
        assert!(
            app.validation_error.contains("Duplicate group name"),
            "{}",
            app.validation_error
        );
    }

    #[test]
    fn group_preview_follows_tag_edits() {
        let mut app = app_with_hosts(&[("10.0.0.1", "web-1"), ("10.0.0.2", "db-1")]);
        let targets = app.launch_ssh_targets();
        // Nobody carries "prod" yet: the preview says so, weakly.
        assert!(group_preview_line("prod", &targets).contains("0 hosts"));
        // Tag web-1 in the Hosts tab — the preview recalculates.
        app.ssh_slots[0].tags = "work, prod".into();
        let targets = app.launch_ssh_targets();
        let line = group_preview_line("prod", &targets);
        assert!(line.contains("1 host(s)") && line.contains("web-1"), "{line}");
        // db-1 joins once it carries every tag of the rule...
        app.ssh_slots[1].tags = "work, prod".into();
        let targets = app.launch_ssh_targets();
        let line = group_preview_line("work, prod", &targets);
        assert!(
            line.contains("2 host(s)") && line.contains("web-1") && line.contains("db-1"),
            "{line}"
        );
        // ...and leaves again when a tag is removed.
        app.ssh_slots[0].tags = "work".into();
        let targets = app.launch_ssh_targets();
        let line = group_preview_line("work, prod", &targets);
        assert!(line.contains("1 host(s)") && line.contains("db-1"), "{line}");
    }

    #[test]
    fn group_preview_states_an_empty_rule_explicitly() {
        let app = app_with_hosts(&[("10.0.0.1", "web-1")]);
        let targets = app.launch_ssh_targets();
        let line = group_preview_line("", &targets);
        assert!(line.contains("0 hosts") && line.contains("no tags"), "{line}");
    }

    // ── Command safety scorer (#552) ─────────────────────────────────

    fn enabled_draft() -> RiskScorerDraft {
        let mut d = RiskScorerDraft::from_config(None);
        d.enabled = true;
        d.base_url = RISK_DECISIONS_BASE_URL.into();
        d.model = RISK_DECISIONS_MODEL_HINT.into();
        d
    }

    #[test]
    fn risk_draft_off_writes_no_section() {
        let d = RiskScorerDraft::from_config(None);
        assert!(!d.enabled);
        assert_eq!(d.to_config(), Ok(None));
        assert_eq!(d.to_launch(), Ok(RiskScorerLaunch::Off));
        assert_eq!(d.key_to_save(), None);
    }

    #[test]
    fn risk_draft_round_trips_a_config_section() {
        let cfg = filar_core::RiskScorerConfig {
            kind: "chat-logprobs".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "qwen".into(),
            key_env: String::new(),
            timeout_secs: 12,
            warn_below: 60,
            danger_below: 30,
        };
        let d = RiskScorerDraft::from_config(Some(&cfg));
        assert!(d.enabled && d.chat_logprobs && d.keyless);
        assert_eq!(d.to_config(), Ok(Some(cfg)), "timeout carried over untouched");
    }

    #[test]
    fn risk_draft_uses_its_own_key_name_and_never_the_key() {
        let mut d = enabled_draft();
        assert_eq!(d.key_env, filar_core::secrets::env_vars::RISK_API_KEY);
        d.key = "sk-or-SECRET\n".into();
        let cfg = d.to_config().unwrap().unwrap();
        assert_eq!(cfg.key_env, "FILAR_RISK_API_KEY");
        assert_eq!(cfg.kind, "decisions");
        // The key is stored in the OS store under key_env, sanitised...
        assert_eq!(d.key_to_save(), Some(("FILAR_RISK_API_KEY".into(), "sk-or-SECRET".into())));
        // ...and appears in neither config.toml nor pending_launch.json.
        let toml_text = toml::to_string_pretty(&filar_core::Config {
            risk_scorer: Some(cfg),
            ..Default::default()
        })
        .unwrap();
        assert!(toml_text.contains("[risk_scorer]") && !toml_text.contains("SECRET"), "{toml_text}");
        let launch = LaunchConfig { winrm: None, net: None, db: None,
            target: "local".into(),
            ssh: None,
            kube: None,
            kube_clusters: None,
            model: "m".into(),
            api_base_url: "http://x".into(),
            api_key: String::new(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: None,
            key_env: String::new(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: Some(d.to_launch().unwrap()),
            log_sources: None,
            secret_provider: None,
            audit: None,
        };
        let json = serde_json::to_string(&launch).unwrap();
        assert!(!json.contains("SECRET"), "{json}");
        let back: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.risk_scorer, launch.risk_scorer);
    }

    #[test]
    fn risk_draft_no_key_means_empty_key_env_and_nothing_to_store() {
        let mut d = enabled_draft();
        d.keyless = true;
        d.key = "typed anyway".into();
        assert_eq!(d.to_config().unwrap().unwrap().key_env, "");
        assert_eq!(d.key_to_save(), None);
        // Unticking brings the remembered name back.
        d.set_keyless(true);
        assert!(d.key.is_empty(), "ticking \"no key\" drops the typed key");
        d.set_keyless(false);
        assert_eq!(d.key_checked_for, "FILAR_RISK_API_KEY", "status read on unticking");
        assert_eq!(d.to_config().unwrap().unwrap().key_env, "FILAR_RISK_API_KEY");
    }

    #[test]
    fn risk_draft_validation() {
        let check = |f: fn(&mut RiskScorerDraft), needle: &str| {
            let mut d = enabled_draft();
            f(&mut d);
            let err = d.to_config().unwrap_err();
            assert!(err.contains(needle), "{err}");
        };
        check(|d| d.model.clear(), "model");
        check(|d| d.base_url.clear(), "address");
        check(|d| d.base_url = "openrouter.ai".into(), "http");
        check(|d| d.warn_below = "abc".into(), "warn below");
        check(|d| d.danger_below = "101".into(), "danger below");
        check(|d| { d.warn_below = "30".into(); d.danger_below = "50".into(); }, "danger_below");
        check(|d| d.key_env = "  ".into(), "key name");
    }

    #[test]
    fn a_pending_launch_from_before_552_says_nothing_about_the_scorer() {
        let json = r#"{"target":"local","ssh":null,"model":"m","api_base_url":"u","session_id":null}"#;
        let cfg: LaunchConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.risk_scorer, None);
    }

    #[test]
    fn risk_key_status_belongs_to_the_name_it_was_checked_under() {
        let mut d = enabled_draft();
        d.key_saved = true;
        d.key_checked_for = d.key_env.clone();
        assert!(d.key_saved_now());
        d.key_env = "OTHER_KEY".into();
        assert!(!d.key_saved_now(), "a renamed key is not shown as saved until checked");
        d.refresh_key_saved(); // load_secret is a no-op in tests
        assert_eq!(d.key_checked_for, "OTHER_KEY");
        assert!(!d.key_saved_now());
    }

    #[test]
    fn switching_to_chat_drops_only_the_auto_filled_decisions_address() {
        let mut d = enabled_draft();
        assert_eq!(d.base_url, RISK_DECISIONS_BASE_URL);
        d.set_chat_logprobs(true);
        assert!(d.base_url.is_empty(), "the Decisions default does not follow into chat");
        d.base_url = "https://my-proxy.example/v1".into();
        d.set_chat_logprobs(false);
        d.set_chat_logprobs(true);
        assert_eq!(d.base_url, "https://my-proxy.example/v1", "a typed address is kept");
    }

    // ── Log sources (#584) ───────────────────────────────────────────

    fn vlogs_draft() -> LogSourceDraft {
        let mut d = LogSourceDraft::blank(1);
        d.name = "vlogs-prod".into();
        d.url = "https://vlogs.example.com".into();
        d.auth = filar_core::LogAuth::Bearer;
        d.key_env = "FILAR_LOGS_VLOGS_PROD".into();
        d.key = "SECRET-LOG-KEY".into();
        d
    }

    #[test]
    fn a_log_source_draft_round_trips_without_its_key() {
        let d = vlogs_draft();
        let cfg = d.to_config().unwrap();
        assert_eq!(cfg.key_env, "FILAR_LOGS_VLOGS_PROD");
        assert_eq!(d.key_to_save(), Some(("FILAR_LOGS_VLOGS_PROD".into(), "SECRET-LOG-KEY".into())));
        let back = LogSourceDraft::from_config(&cfg, 7);
        assert_eq!(back.to_config().unwrap(), cfg);
        assert!(back.key.is_empty());

        let config = filar_core::Config {
            log_sources: vec![cfg.clone()],
            ..Default::default()
        };
        let toml_text = toml::to_string_pretty(&config).unwrap();
        assert!(toml_text.contains("[[log_sources]]") && !toml_text.contains("SECRET-LOG-KEY"), "{toml_text}");
        let launch = LaunchConfig { winrm: None, net: None, db: None,
            target: "local".into(),
            ssh: None,
            kube: None,
            kube_clusters: None,
            model: "m".into(),
            api_base_url: String::new(),
            api_key: String::new(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: None,
            key_env: String::new(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: None,
            log_sources: Some(vec![cfg]),
            secret_provider: None,
            audit: None,
        };
        let json = serde_json::to_string(&launch).unwrap();
        assert!(json.contains("vlogs-prod") && !json.contains("SECRET-LOG-KEY"), "{json}");
        let read: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(read.log_sources, launch.log_sources);
    }

    #[test]
    fn log_source_drafts_are_validated_like_the_config() {
        let mut d = vlogs_draft();
        d.url = "vlogs.example.com".into();
        assert!(d.to_config().unwrap_err().contains("url"));
        let mut d = vlogs_draft();
        d.max_lines = "many".into();
        assert!(d.to_config().unwrap_err().contains("max lines"));
        let mut d = vlogs_draft();
        d.kind = filar_core::LogSourceKind::OpenSearch;
        assert!(d.to_config().unwrap_err().contains("needs index"));
        d.index = "logs-*".into();
        d.tenant = "0:0".into();
        assert!(d.to_config().unwrap().tenant.is_none(), "a tenant field of another kind is dropped");
        let mut d = vlogs_draft();
        d.auth = filar_core::LogAuth::None;
        assert_eq!(d.to_config().unwrap().key_env, "", "no key name without a keyed auth");
        assert_eq!(d.key_to_save(), None);
    }

    #[test]
    fn launch_refuses_log_sources_linked_to_unknown_clusters_or_named_twice() {
        let mut app = make_app(make_meta(None, None, None, None));
        let mut d = vlogs_draft();
        d.clusters = "prod-eu".into();
        app.log_sources = vec![d.clone()];
        assert!(app.validate_log_sources().unwrap_err().contains("cluster prod-eu is not in the cluster list"));
        d.clusters.clear();
        let mut twin = d.clone();
        twin.id = 2;
        app.log_sources = vec![d, twin];
        assert!(app.validate_log_sources().unwrap_err().contains("used twice"));
    }

    #[test]
    fn a_blank_log_source_row_neither_blocks_launch_nor_reaches_the_config() {
        let mut app = app_with_profiles(vec![LlmProfileData { name: "one".into(), ..edited_profile() }]);
        app.log_sources = vec![LogSourceDraft::blank(7)];
        assert!(app.log_sources[0].is_blank());
        assert!(app.validate_launch(), "got {:?}", app.validation_error);
        assert_eq!(app.validate_log_sources().unwrap(), Vec::new(), "nothing to write to config.toml");

        // Next to a real source the blank row is skipped, the real one kept.
        app.log_sources.push(vlogs_draft());
        let written = app.validate_log_sources().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].name, vlogs_draft().name.trim());
    }

    #[test]
    fn a_partly_filled_log_source_still_blocks_launch_and_names_the_logs_tab() {
        let mut app = app_with_profiles(vec![LlmProfileData { name: "one".into(), ..edited_profile() }]);
        let mut d = LogSourceDraft::blank(7);
        d.url = "http://vlogs:9428".into();
        assert!(!d.is_blank());
        app.log_sources = vec![d];
        assert!(!app.validate_launch());
        assert!(
            app.validation_error.starts_with("Logs tab: log source new source:"),
            "{:?}",
            app.validation_error
        );
        for typed in [
            |d: &mut LogSourceDraft| d.tags = "prod".into(),
            |d: &mut LogSourceDraft| d.key = "k".into(),
            |d: &mut LogSourceDraft| d.clusters = "c".into(),
            |d: &mut LogSourceDraft| d.index = "logs-*".into(),
        ] {
            let mut d = LogSourceDraft::blank(1);
            typed(&mut d);
            assert!(!d.is_blank(), "a typed field makes the row real");
        }
        let mut d = LogSourceDraft::blank(1);
        d.kind = filar_core::LogSourceKind::Loki;
        d.auth = filar_core::LogAuth::Bearer;
        assert!(d.is_blank(), "kind and auth picked from lists are not input");
        let default_lines = d.max_lines.clone();
        d.max_lines = "many".into();
        assert!(!d.is_blank(), "a changed limit is input");
        d.max_lines = format!(" {default_lines} ");
        assert!(d.is_blank(), "the starting value back is not");
    }

    #[test]
    fn suggested_key_names_and_check_queries() {
        assert_eq!(suggested_log_key_env("vlogs-prod"), "FILAR_LOGS_VLOGS_PROD");
        assert_eq!(suggested_log_key_env(""), "FILAR_LOGS_SOURCE");
        let loki = filar_core::LogSourceConfig {
            kind: "loki".into(),
            ..Default::default()
        };
        assert_eq!(log_check_query(&loki), r#"{namespace=~".+"}"#);
        assert_eq!(log_check_query(&vlogs_draft().to_config().unwrap()), "*");
    }

    // ── Field hints (#632) ─────────────────────────────────────────────

    /// Every literal example hint of the launcher fields (the default key
    /// path, the defaults of Max tokens and Compact at and the cluster names
    /// of a log source are computed at run time).
    const EXAMPLE_HINTS: &[&str] = &[
        "e.g. http://localhost:11434/v1",
        "shop/web-1/LOG_LEVEL",
        "deploy (required)",
        "prod-eu (required)",
        "DEEPSEEK_API_KEY",
        "shop/app-config",
        "~/.kube/config",
        "busybox:1.37",
        "8080, 6060",
        "prod, web",
        "prod, k8s",
        "shop, pay",
        "work, prod",
        "app=web",
        "default key",
        "shop",
        "0.9",
    ];

    /// egui's inner margin of a single-line `TextEdit`, both sides: the
    /// least a field needs around its hint text.
    const TEXT_EDIT_MARGIN: f32 = 2.0 * 4.0;

    /// Lay out one frame of a panel `width` points wide at `scale` and run
    /// `check` inside it.
    fn in_panel(scale: f32, width: f32, check: impl Fn(&mut egui::Ui)) {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(scale);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| check(ui));
        });
    }

    fn text_width(ui: &egui::Ui, text: &str) -> f32 {
        let font = egui::TextStyle::Body.resolve(ui.style());
        ui.fonts(|f| {
            f.layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE)
                .size()
                .x
        })
    }

    /// #754 (after #738): the order buttons' glyphs exist in egui's default
    /// proportional fonts — no tofu — while the ↑/↓ that #738 replaced do not.
    #[test]
    fn order_button_glyphs_render_with_the_default_fonts() {
        in_panel(1.0, 460.0, |ui| {
            let font = egui::TextStyle::Button.resolve(ui.style());
            ui.fonts(|f| {
                assert!(f.has_glyphs(&font, MOVE_UP_GLYPH), "⬆ missing");
                assert!(f.has_glyphs(&font, MOVE_DOWN_GLYPH), "⬇ missing");
                assert!(
                    !f.has_glyphs(&font, "\u{2191}\u{2193}"),
                    "↑/↓ are expected to be missing (that was #738)"
                );
            });
        });
    }

    #[test]
    fn a_field_is_wide_enough_for_its_hint_at_100_and_150_percent() {
        for scale in [1.0, 1.5] {
            in_panel(scale, 460.0, |ui| {
                for hint in EXAMPLE_HINTS {
                    let mut value = String::new();
                    // A minimum far below what the hint needs.
                    let field = ui.add(example_field(ui, &mut value, hint, 20.0));
                    assert!(
                        field.rect.width() >= text_width(ui, hint) + TEXT_EDIT_MARGIN,
                        "{scale}: {hint:?} gets {} for {}",
                        field.rect.width(),
                        text_width(ui, hint)
                    );
                    let list = ui.add(list_field(ui, &mut value, hint, 20.0));
                    assert!(
                        list.rect.width() >= text_width(ui, hint) + TEXT_EDIT_MARGIN,
                        "{scale}: {hint:?}"
                    );
                }
            });
        }
    }

    #[test]
    fn a_list_field_takes_the_row_but_not_the_scroll_bar() {
        in_panel(1.0, 460.0, |ui| {
            let mut value = String::new();
            let room = ui.available_width();
            let field = ui.add(list_field(ui, &mut value, "busybox:1.37", 220.0));
            assert!(
                field.rect.width() > 300.0,
                "stretches: {} of {room}",
                field.rect.width()
            );
            assert!(
                field.rect.right() <= ui.max_rect().right(),
                "stays inside the row"
            );
        });
    }

    #[test]
    fn hints_are_examples_and_explanations_moved_to_hover() {
        for hint in EXAMPLE_HINTS {
            for word in ["empty", "comma-separated", "besides", "default when"] {
                assert!(
                    !hint.to_lowercase().contains(word),
                    "{hint:?} explains instead of showing"
                );
            }
        }
        // The old in-field explanations, same meaning, now on hover.
        for (text, says) in [
            (hint::DEBUG_IMAGES_EMPTY, "Ctrl+B unavailable"),
            (hint::DIAGNOSTIC_PORTS, "besides those declared"),
            (hint::REVEAL_CONFIGMAPS, "Empty = redact all"),
            (hint::REVEAL_ENV, "Empty = redact all"),
            (hint::NAMESPACES, "Empty = discover"),
            (hint::DEFAULT_NAMESPACE, "Empty = default"),
            (hint::KUBECONFIG, "$KUBECONFIG / ~/.kube/config"),
            (hint::SELECTOR, "each cluster/namespace is one member"),
            (hint::SSH_TAGS, "Comma-separated"),
            (hint::KUBE_TAGS, "Comma-separated"),
            (hint::MATCH_TAGS, "Comma-separated"),
            (hint::KEY_ENV, "Empty = no key (local)"),
        ] {
            assert!(text.contains(says), "{text:?}");
        }
        assert!(DEBUG_IMAGES_HINT.contains("Empty = the action is unavailable"));
    }

    // ── Secret provider chain (#695) ───────────────────────────────

    /// A draft with all three password managers configured and a typed
    /// database password that must never reach a file.
    fn secret_draft() -> SecretProviderDraft {
        let mut d = SecretProviderDraft::from_config(None);
        d.enabled = true;
        d.order = vec!["onepassword".into(), "bitwarden".into(), "keepassxc".into(), "env".into()];
        d.onepassword_items =
            "# comment\n\nFILAR_LLM_API_KEY = op://Private/OpenRouter/credential\nssh_target:prod = op://Private/prod/password".into();
        d.bitwarden_items = "FILAR_LLM_API_KEY = 4c8f9a2e".into();
        d.keepassxc_database = "C:/ops/secrets.kdbx".into();
        d.keepassxc_entries = "FILAR_LLM_API_KEY = Servers/OpenRouter".into();
        d.db_password = "SECRET-DB-PASS-695".into();
        d
    }

    #[test]
    fn a_secret_provider_draft_round_trips_without_the_database_password() {
        let d = secret_draft();
        let cfg = d.to_config().unwrap().unwrap();
        assert_eq!(cfg.onepassword.items.len(), 2, "comments and blank lines are skipped");
        assert_eq!(cfg.onepassword.items["FILAR_LLM_API_KEY"], "op://Private/OpenRouter/credential");
        assert_eq!(cfg.bitwarden.items["FILAR_LLM_API_KEY"], "4c8f9a2e");
        assert_eq!(cfg.keepassxc.entries["FILAR_LLM_API_KEY"], "Servers/OpenRouter");
        assert_eq!(cfg.keepassxc.attribute, "password");
        assert_eq!(d.db_password_to_save(), Some("SECRET-DB-PASS-695".to_string()));
        let back = SecretProviderDraft::from_config(Some(&cfg));
        assert_eq!(back.to_config().unwrap(), Some(cfg.clone()));
        assert!(back.db_password.is_empty());

        // config.toml: references yes, the typed password never.
        let config = filar_core::Config {
            secret_provider: Some(cfg.clone()),
            ..Default::default()
        };
        let toml_text = toml::to_string_pretty(&config).unwrap();
        assert!(toml_text.contains("[secret_provider]"), "{toml_text}");
        assert!(!toml_text.contains("SECRET-DB-PASS-695"), "{toml_text}");

        // pending_launch: the choice travels, the password does not.
        let launch = d.to_launch().unwrap();
        let json = serde_json::to_string(&launch).unwrap();
        assert!(json.contains("\"state\":\"on\""), "{json}");
        assert!(json.contains("op://Private/OpenRouter/credential"), "{json}");
        assert!(!json.contains("SECRET-DB-PASS-695"), "{json}");
        let read: SecretProviderLaunch = serde_json::from_str(&json).unwrap();
        assert_eq!(read, launch);
        let off = serde_json::to_string(&SecretProviderLaunch::Off).unwrap();
        assert_eq!(off, "{\"state\":\"off\"}");
    }

    #[test]
    fn pending_launch_carries_the_secret_provider_choice_without_secrets() {
        let choice = secret_draft().to_launch().unwrap();
        let launch = LaunchConfig { winrm: None, net: None, db: None,
            target: "local".into(),
            ssh: None,
            kube: None,
            kube_clusters: None,
            model: "m".into(),
            api_base_url: String::new(),
            api_key: String::new(),
            session_id: None,
            temperature: String::new(),
            extra_body: String::new(),
            selected_profile: None,
            key_env: String::new(),
            save_dir: None,
            profiles: vec![],
            ssh_targets: vec![],
            arbiter_profile: None,
            host_groups: None,
            risk_scorer: None,
            log_sources: None,
            secret_provider: Some(choice),
            audit: None,
        };
        let json = serde_json::to_string(&launch).unwrap();
        assert!(json.contains("keepassxc") && !json.contains("SECRET-DB-PASS-695"), "{json}");
        // The handoff must not trip the plaintext-secret heuristic.
        assert!(!json.contains("\"password\":"), "{json}");
        let read: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(read.secret_provider, launch.secret_provider);
        // A file written before #695 means "not said".
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value.as_object_mut().unwrap().remove("secret_provider");
        let old: LaunchConfig = serde_json::from_value(value).unwrap();
        assert!(old.secret_provider.is_none());
    }

    #[test]
    fn secret_provider_drafts_are_validated_like_the_config() {
        let mut d = secret_draft();
        d.enabled = false;
        assert_eq!(d.to_config().unwrap(), None);
        assert_eq!(d.to_launch().unwrap(), SecretProviderLaunch::Off);
        assert_eq!(d.db_password_to_save(), None, "a disabled chain saves nothing");
        let mut d = secret_draft();
        d.order.clear();
        assert!(d.to_config().unwrap_err().contains("at least one provider"));
        let mut d = secret_draft();
        d.order = vec!["vault".into()];
        assert!(d.to_config().unwrap_err().contains("unknown kind"));
        let mut d = secret_draft();
        d.onepassword_items = "no-equals-sign".into();
        assert!(d.to_config().unwrap_err().contains("must be 'name = reference'"));
        let mut d = secret_draft();
        d.bitwarden_items = "A = 1\nA = 2".into();
        assert!(d.to_config().unwrap_err().contains("listed twice"));
        let mut d = secret_draft();
        d.keepassxc_database.clear();
        assert!(d.to_config().unwrap_err().contains("database path"));
        let mut d = secret_draft();
        d.cache_ttl_secs = "soon".into();
        assert!(d.to_config().unwrap_err().contains("whole number"));
        let mut d = secret_draft();
        d.cache_ttl_secs = " ".into();
        assert_eq!(d.to_config().unwrap().unwrap().cache_ttl_secs, filar_core::DEFAULT_SECRET_CACHE_TTL_SECS);
        // A typed password without KeePassXC in the order is not saved.
        let mut d = secret_draft();
        d.order = vec!["env".into()];
        assert_eq!(d.db_password_to_save(), None);
    }

    #[test]
    fn a_fresh_secret_provider_draft_starts_disabled_with_the_legacy_order() {
        let d = SecretProviderDraft::from_config(None);
        assert!(!d.enabled);
        assert_eq!(d.order, vec!["keyring".to_string(), "env".to_string()]);
        assert_eq!(d.to_config().unwrap(), None);
        assert_eq!(d.check_name, filar_core::config::default_llm_key_env());
    }

    #[test]
    fn launch_refuses_a_half_set_secret_provider() {
        let mut app = app_with_profiles(vec![LlmProfileData { name: "one".into(), ..edited_profile() }]);
        let mut d = secret_draft();
        d.keepassxc_database.clear();
        app.secret_provider = d;
        assert!(!app.validate_launch());
        assert!(app.validation_error.starts_with("Secret provider:"), "{:?}", app.validation_error);
        app.secret_provider = secret_draft();
        assert!(app.validate_launch(), "got {:?}", app.validation_error);
    }

    #[test]
    fn the_secret_check_line_never_shows_a_value() {
        // The worker thread drops the value before sending: only the
        // outcome reaches this formatter, so no value can leak through it.
        let ok = secret_check_status("FILAR_LLM_API_KEY", &Ok(()));
        assert!(ok.contains("FILAR_LLM_API_KEY") && ok.contains("not shown"), "{ok}");
        let err = secret_check_status("FILAR_LLM_API_KEY", &Err("op CLI not found".into()));
        assert_eq!(err, "Check failed: op CLI not found");
    }

    #[test]
    fn item_lines_format_sorted_and_parse_back() {
        let mut items = std::collections::HashMap::new();
        items.insert("b".to_string(), "ref-b".to_string());
        items.insert("a".to_string(), "op://v/i/f".to_string());
        let text = format_item_lines(&items);
        assert_eq!(text, "a = op://v/i/f\nb = ref-b");
        assert_eq!(parse_item_lines(&text, "items").unwrap(), items);
        assert!(parse_item_lines("  \n# only a comment", "items").unwrap().is_empty());
        assert!(parse_item_lines("= ref", "items").unwrap_err().contains("needs a name"));
        assert!(parse_item_lines("name =", "items").unwrap_err().contains("needs a name"));
    }

    #[test]
    fn item_lines_round_trip_keeps_names_with_equals() {
        let mut items = std::collections::HashMap::new();
        items.insert("ssh_target:db=blue".to_string(), "op://v/i/f".to_string());
        items.insert("plain".to_string(), "ref".to_string());
        items.insert("weird \"name\" \\ x".to_string(), "ref2".to_string());
        let text = format_item_lines(&items);
        assert_eq!(parse_item_lines(&text, "items").unwrap(), items);
    }

    #[test]
    fn cache_ttl_above_i64_max_is_refused_before_launch() {
        let mut d = secret_draft();
        d.cache_ttl_secs = (i64::MAX as u64 + 1).to_string();
        assert!(d.to_config().unwrap_err().contains("too large"));
    }

    #[test]
    fn removed_provider_hidden_text_does_not_block_launch() {
        let mut d = secret_draft();
        d.order = vec!["env".into()];
        d.bitwarden_items = "broken line without equals".into();
        d.keepassxc_entries = "also broken".into();
        let cfg = d.to_config().unwrap().unwrap();
        assert!(cfg.bitwarden.items.is_empty());
        assert!(cfg.keepassxc.entries.is_empty());
        assert!(cfg.keepassxc.database.is_none());
    }

    #[test]
    fn padded_provider_kind_is_recognized() {
        let cfg = filar_core::SecretProviderConfig {
            order: vec![" keepassxc ".into()],
            keepassxc: filar_core::KeePassXcProviderConfig {
                database: Some("C:/vault.kdbx".into()),
                attribute: "password".into(),
                entries: std::collections::HashMap::new(),
            },
            ..Default::default()
        };
        let d = SecretProviderDraft::from_config(Some(&cfg));
        assert!(d.has_kind("keepassxc"));
        assert_eq!(d.order, vec!["keepassxc".to_string()]);
        assert!(d.to_config().is_ok());
    }

    #[test]
    fn check_result_for_older_inputs_is_discarded() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.secret_provider = secret_draft();
        let cfg = app.secret_provider.to_config().unwrap().unwrap();
        app.secret_provider.check_rev = 7;
        let ctx = egui::Context::default();
        app.sp_check_tx
            .send(SecretCheckResult { config: cfg.clone(), name: "X".into(), rev: 6, result: Ok(()) })
            .unwrap();
        app.poll_secret_checks(&ctx);
        assert!(app.secret_provider.check_status.contains("discarded"));
        app.sp_check_tx
            .send(SecretCheckResult { config: cfg, name: "X".into(), rev: 7, result: Ok(()) })
            .unwrap();
        app.poll_secret_checks(&ctx);
        assert!(app.secret_provider.check_status.starts_with("Check OK: X"));
    }

    #[test]
    fn reserved_credential_name_refuses_launch() {
        let mut app = make_app(make_meta(None, None, None, None));
        app.secret_provider = secret_draft();
        app.profiles[0].key_env = KEEPASSXC_DB_PASSWORD_NAME.into();
        app.profiles[0].api_key = "typed".into();
        assert!(!app.validate_launch());
        assert!(app.validation_error.contains("reserved"));
    }

    #[test]
    fn audit_draft_defaults_off_and_carries_the_section() {
        let d = AuditDraft::from_config(&filar_core::AuditConfig::default());
        assert!(!d.enabled);
        assert!(d.path.is_empty());
        assert!(!d.default_hint.is_empty(), "the OS default hint is resolved once, up front");
        assert_eq!(d.to_config().unwrap(), filar_core::AuditConfig::default());
        let mut d = d;
        d.enabled = true;
        d.path = "  /var/log/filar  ".into();
        let cfg = d.to_config().unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.path.as_deref(), Some(std::path::Path::new("/var/log/filar")));
        // Carried-over fields survive untouched.
        assert_eq!(cfg.retention_days, filar_core::DEFAULT_AUDIT_RETENTION_DAYS);
    }

    #[test]
    fn audit_draft_empty_path_means_os_default() {
        let mut d = AuditDraft::from_config(&filar_core::AuditConfig::default());
        d.enabled = true;
        d.path = "   ".into();
        assert!(d.to_config().unwrap().path.is_none());
    }

    #[test]
    fn audit_draft_rejects_zero_max_file_mb_by_name() {
        let mut d = AuditDraft::from_config(&filar_core::AuditConfig::default());
        d.max_file_mb = 0;
        let msg = d.to_config().unwrap_err();
        assert!(msg.contains("Audit journal"), "{msg}");
        assert!(msg.contains("max_file_mb"), "{msg}");
    }

    #[test]
    fn audit_retention_hint_zero_means_disabled() {
        // #699 review: zero disables pruning — the hint must not claim
        // that files "older than 0 days" are removed.
        let zero = audit_retention_hint(0);
        assert!(zero.contains("disabled"), "{zero}");
        assert!(!zero.contains("older than"), "{zero}");
        let month = audit_retention_hint(30);
        assert!(month.contains("30 days"), "{month}");
        assert!(month.contains("never deleted"), "{month}");
    }

    #[test]
    fn audit_section_is_saved_and_handed_off_without_secrets() {
        let dir = std::env::temp_dir().join(format!("filar_test_audit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let settings = Settings { model: "m".into(), ..Settings::default() };
        let mut audit = filar_core::AuditConfig::default();
        audit.enabled = true;
        audit.path = Some(dir.join("journal"));
        save_config_toml_to(&path, &settings, &[], None, &[], None, &audit).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[audit]"), "{text}");
        assert!(text.contains("enabled = true"), "{text}");

        let launch = LaunchConfig { winrm: None, net: None, db: None,
            target: "local".into(),
            ssh: None, kube: None, kube_clusters: None,
            model: "m".into(), api_base_url: String::new(), api_key: String::new(),
            session_id: None, temperature: String::new(), extra_body: String::new(),
            selected_profile: None, key_env: String::new(), save_dir: None,
            profiles: vec![], ssh_targets: vec![], arbiter_profile: None,
            host_groups: None, risk_scorer: None, log_sources: None,
            secret_provider: None, audit: Some(audit.clone()),
        };
        let json = serde_json::to_string(&launch).unwrap();
        assert!(json.contains("\"audit\""), "{json}");
        let read: LaunchConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(read.audit, launch.audit);
        // A file written before #699 means "not said".
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value.as_object_mut().unwrap().remove("audit");
        let old: LaunchConfig = serde_json::from_value(value).unwrap();
        assert!(old.audit.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
