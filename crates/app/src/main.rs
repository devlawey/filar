//! `filar` — terminal with an AI agent over SSH.
//!
//! Entry point: initialise logging, load configuration, then either launch the
//! GUI launcher (no CLI args) or go straight to the TUI (with `--target`,
//! `--llm`, `--session` args).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use filar_agent::LlmClient;
use filar_agent::OpenAiCompatClient;
use filar_core::{
    default_base_dir, secrets, ChatBlock, Config, CoreError, SecretProvider, SessionStore,
    StaticSecretProvider,
};
use filar_transport::{LocalExecutor, SshExecutor, SshTransportConfig};
use filar_tui::TuiConfig;

mod audit_cli;
mod passphrase;
mod password;

// ---------------------------------------------------------------------------
// CLI argument parsing
// ---------------------------------------------------------------------------

/// Parsed CLI arguments.
#[derive(Default)]
struct Args {
    target: Option<String>,
    group: Option<String>,
    llm: Option<String>,
    session: Option<String>,
    gui_only: bool,
}

impl Args {
    /// Returns `true` if no arguments were provided (triggers GUI launcher).
    fn is_empty(&self) -> bool {
        self.target.is_none()
            && self.group.is_none()
            && self.llm.is_none()
            && self.session.is_none()
            && !self.gui_only
    }
}

/// Parse `--target`, `--group`, `--llm`, `--session` from `std::env::args`.
fn parse_args() -> Args {
    let mut args = Args::default();
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--target" => {
                args.target = iter.next();
            }
            "--group" => {
                args.group = iter.next();
            }
            "--llm" => {
                args.llm = iter.next();
            }
            "--session" => {
                args.session = iter.next();
            }
            "--gui-only" => {
                args.gui_only = true;
            }
            "--help" | "-h" => {
                eprintln!("Usage: filar [--target <name>] [--group <name>] [--llm <profile>] [--session <id>]");
                eprintln!("       filar audit verify [--path <file>]");
                eprintln!();
                eprintln!("With no arguments, launches the GUI launcher.");
                eprintln!();
                eprintln!("Options:");
                eprintln!(
                    "  --target <name>   Connect to 'local', an SSH target, winrm/<name>, net/<name> (network device), db/<name> (database), or a Kubernetes cluster (cluster[/namespace[/pod or selector]])"
                );
                eprintln!("  --group <name>    Open the fleet layer over this host group ([[host_groups]])");
                eprintln!(
                    "  --llm <profile>   Use this LLM profile ('default' or a name from config)"
                );
                eprintln!("  --session <id>    Restore a previous session by ID");
                eprintln!("  audit verify      Check the audit journal hash chain (read-only); --path limits it to one file");
                eprintln!("  -h, --help        Show this help message");
                std::process::exit(0);
            }
            other => {
                warn!(arg = other, "unknown argument, ignoring");
            }
        }
    }
    args
}

// ---------------------------------------------------------------------------
// Startup profile resolution
// ---------------------------------------------------------------------------

/// Resolve which LLM profile to use at startup.
///
/// Priority: CLI `--llm` flag > GUI launcher selection > first profile in config.
/// If the resolved profile doesn't exist in `profiles` (deleted/renamed), falls
/// back to the first available profile with a warning. With no profiles at
/// all (the `[llm]` section only) the answer is `default`, without one.
///
/// This is a free function so it can be unit-tested independently of `main`.
pub fn resolve_startup_profile(
    profiles: &[filar_core::LlmProfile],
    cli_llm: Option<&str>,
    gui_selected: Option<&str>,
) -> String {
    let first_in_config = profiles
        .first()
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "default".into());
    if profiles.is_empty() {
        // Only the `[llm]` section: its tab is `default`, not a missing
        // profile — no fallback warning in the feed (#675).
        return first_in_config;
    }
    let cli_profile = cli_llm.filter(|n| *n != "default");
    let candidate = cli_profile.or(gui_selected).unwrap_or(&first_in_config);
    if profiles.iter().any(|p| p.name == candidate) {
        candidate.to_string()
    } else {
        warn!(candidate = %candidate, "selected startup profile not found, falling back to first in config");
        first_in_config
    }
}

/// The LLM profile a CLI launch starts on (#490).
///
/// A name given with `--llm` (other than `default`) is kept as is, so an
/// unknown one fails with "profile not found" instead of silently running
/// on another provider. Otherwise, with any `[[llm_profiles]]` defined, the
/// first profile — the one the TUI shows. `None` (the `[llm]` section) only
/// when no profiles are defined.
pub fn cli_llm_selection(
    profiles: &[filar_core::LlmProfile],
    cli_llm: Option<&str>,
) -> Option<String> {
    match cli_llm.filter(|n| *n != "default") {
        Some(name) => Some(name.to_string()),
        None if profiles.is_empty() => None,
        None => Some(resolve_startup_profile(profiles, None, None)),
    }
}

/// The LLM profiles the TUI resolves its tabs against (#675).
///
/// Configured `[[llm_profiles]]` are passed as is. With none — a config that
/// has only the `[llm]` section — the start-up model itself becomes the one
/// profile, under the name the tabs already run on (`default_name`, see
/// [`resolve_startup_profile`]) and with the key variable the start-up client
/// was built with. Everything that builds its own client by profile name
/// (the Ctrl+S runbook, the replay plan, the arbiter, Ctrl+L) then finds the
/// tab's model instead of failing with `profile 'default' not found`.
///
/// Only the profile *name* `default_name` is added: a tab restored with
/// another, unknown profile still fails by name, as before.
pub fn tui_profiles(
    profiles: Vec<filar_core::LlmProfile>,
    default_name: &str,
    startup: &filar_core::LlmConfig,
    key_env: &str,
) -> Vec<filar_core::LlmProfile> {
    if !profiles.is_empty() {
        return profiles;
    }
    vec![filar_core::LlmProfile {
        name: default_name.to_string(),
        model: startup.model.clone(),
        api_base_url: startup.api_base_url.clone(),
        max_tokens: startup.max_tokens,
        key_env: key_env.to_string(),
        temperature: startup.temperature,
        top_p: startup.top_p,
        extra_body: startup.extra_body.clone(),
        compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
    }]
}

/// Build an [`SshTarget`](filar_core::SshTarget) from a GUI [`SshConnection`](filar_gui::SshConnection).
///
/// The auth follows the login method picked in the launcher (#489):
///
/// - **Password** — when the password is empty (normal after
///   `pending_launch.json` deserialize — it is `#[serde(skip)]`), it is read
///   from the `[secret_provider]` chain when configured (#694), else from
///   the OS keyring under [`filar_core::ssh_cred_name`], the same key
///   the launcher writes.
/// - **Key** — the key file only; the passphrase of an encrypted key is
///   filled afterwards by the `--target` passphrase step (keyring
///   `ssh_key_passphrase:{name}` → `SSH_KEY_PASSPHRASE` → terminal prompt).
/// - **Agent** — nothing to resolve.
///
/// Target `name` uses [`filar_core::ssh_target_display_name`] so later TUI
/// reconnects (`ssh_target:{name}`) hit the same entry.
///
/// # Sync keyring
///
/// `KeyringSecretProvider::get` is synchronous. Callers must invoke this
/// **once during startup**, before the TUI event loop is running (same
/// pattern as the GUI API-key lookup a few lines below). Do not call it from
/// a hot async path without `spawn_blocking`. The same holds for the
/// `[secret_provider]` chain (#694): a password-manager CLI may be spawned.
fn resolve_gui_ssh_target(
    s: &filar_gui::SshConnection,
    chain: Option<&dyn SecretProvider>,
) -> filar_core::SshTarget {
    let name = filar_core::ssh_target_display_name(s.slot, &s.alias);
    let auth = match s.auth {
        filar_gui::SlotAuth::Password => {
            let password = if s.password.is_empty() {
                let key = filar_core::ssh_cred_name(s.slot, &s.alias);
                let keyring = filar_core::KeyringSecretProvider::new();
                let provider: &dyn SecretProvider = chain.unwrap_or(&keyring);
                provider
                    .get(&key)
                    .inspect_err(
                        |e| tracing::debug!(error = %e, %key, "no saved SSH password in the secret sources"),
                    )
                    .ok()
            } else {
                Some(s.password.clone())
            };
            filar_core::SshAuth::Password { password }
        }
        filar_gui::SlotAuth::Key => filar_core::SshAuth::Key {
            path: s.key_path.clone(),
            passphrase: None,
        },
        filar_gui::SlotAuth::Agent => filar_core::SshAuth::Agent,
    };
    filar_core::SshTarget {
        name,
        host: s.host.clone(),
        port: s.port,
        user: s.user.clone(),
        auth,
        host_key_policy: filar_core::HostKeyPolicy::Tofu,
        tags: s.tags.clone(),
    }
}

/// Session label for a GUI launch (#406).
///
/// Prefers the name already resolved from the SSH slot
/// ([`resolve_gui_ssh_target`] → [`filar_core::ssh_target_display_name`]:
/// alias, or `SSH{n}` for an empty alias), falling back to the launcher's
/// own `target` string (plain `"local"`). Keeps the session label free of
/// the transport literal while the executor choice — keyed off the SSH
/// target itself — stays independent of it.
fn gui_launch_target_name(
    ssh_target: Option<&filar_core::SshTarget>,
    launch_target: &str,
) -> String {
    match ssh_target {
        Some(target) => target.name.clone(),
        None => launch_target.to_string(),
    }
}

enum CliTarget {
    Local,
    Ssh(filar_core::SshTarget),
    Kube(filar_core::KubeSessionSnapshot),
    /// A `[[winrm_targets]]` entry, by name (#711).
    Winrm(String),
    /// A `[[net_targets]]` entry, by name (#717).
    Net(String),
    /// A `[[db_targets]]` entry, by name (#724).
    Db(String),
}

/// Resolve `local`, an SSH target, `cluster[/namespace]`, or a WinRM target
/// (`winrm/<name>` or its bare name) for `--target`.
fn resolve_cli_target(config: &Config, value: &str) -> filar_core::Result<CliTarget> {
    if value == "local" {
        return Ok(CliTarget::Local);
    }
    // `winrm/<name>` names the transport explicitly (#711); target names are
    // unique across kinds, so the bare name below resolves the same target.
    // A cluster may itself be called `winrm`: without a WinRM target of that
    // name, `winrm/<namespace>` stays the cluster form (review of #711).
    if let Some(name) = value.strip_prefix("winrm/") {
        if let Some(target) = config.winrm_target(name) {
            return Ok(CliTarget::Winrm(target.name.clone()));
        }
        if config.kube_cluster("winrm").is_none() {
            return Err(CoreError::Other(format!(
                "WinRM target '{name}' not found in [[winrm_targets]]"
            )));
        }
    }
    // `net/<name>` names a network device (#717); as for `winrm/`, a
    // cluster called `net` keeps its `net/<namespace>` form.
    if let Some(name) = value.strip_prefix("net/") {
        if let Some(target) = config.net_target(name) {
            return Ok(CliTarget::Net(target.name.clone()));
        }
        if config.kube_cluster("net").is_none() {
            return Err(CoreError::Other(format!(
                "network target '{name}' not found in [[net_targets]]"
            )));
        }
    }
    // `db/<name>` names a database (#724); a cluster called `db` keeps its
    // `db/<namespace>` form.
    if let Some(name) = value.strip_prefix("db/") {
        if let Some(target) = config.db_target(name) {
            return Ok(CliTarget::Db(target.name.clone()));
        }
        if config.kube_cluster("db").is_none() {
            return Err(CoreError::Other(format!(
                "database target '{name}' not found in [[db_targets]]"
            )));
        }
    }
    if let Some(target) = config.ssh_target(value) {
        return Ok(CliTarget::Ssh(target.clone()));
    }
    if let Some(target) = config.winrm_target(value) {
        return Ok(CliTarget::Winrm(target.name.clone()));
    }
    if let Some(target) = config.net_target(value) {
        return Ok(CliTarget::Net(target.name.clone()));
    }
    if let Some(target) = config.db_target(value) {
        return Ok(CliTarget::Db(target.name.clone()));
    }
    // `cluster[/namespace[/pod-or-selector]]`; a pod part opens a pod tab
    // (#565): a name, or a label selector when it contains `=`.
    let mut parts = value.splitn(3, '/');
    let name = parts.next().unwrap_or(value);
    let explicit_namespace = parts.next();
    let pod_part = parts.next();
    if let Some(cluster) = config.kube_cluster(name) {
        if explicit_namespace.is_some_and(str::is_empty) {
            return Err(CoreError::Other(
                "Kubernetes namespace after '/' must not be empty".into(),
            ));
        }
        if let Some(namespace) = explicit_namespace {
            // `namespaces` is only the Ctrl+O selection list, not an RBAC
            // allow-list. Validate an explicit CLI value on its own instead.
            let mut probe = cluster.clone();
            probe.namespaces.clear();
            probe.default_namespace = Some(namespace.to_string());
            probe.validate()?;
        }
        let pod = match pod_part {
            None => None,
            Some(part) => match filar_tui::app::pod_tab::parse_pod_target(part) {
                Some(pod) => Some(filar_core::KubePodSnapshot {
                    pod,
                    container: None,
                    debug_target: None,
                }),
                None => {
                    return Err(CoreError::Other(
                        "Kubernetes pod after the second '/' must not be empty".into(),
                    ))
                }
            },
        };
        return Ok(CliTarget::Kube(filar_core::KubeSessionSnapshot {
            target: cluster.name.clone(),
            namespace: explicit_namespace
                .map(str::to_string)
                .or_else(|| cluster.default_namespace.clone()),
            pod,
        }));
    }
    Err(CoreError::Other(format!(
        "Target '{value}' not found in [[ssh_targets]], [[kube_clusters]], [[winrm_targets]], \
         [[net_targets]] or [[db_targets]]"
    )))
}

/// Launcher-provided clusters replace the stale startup snapshot; an old
/// handoff with no cluster field keeps the config-file fallback.
fn session_kube_clusters(
    launch: Option<Vec<filar_core::KubeCluster>>,
    config: &[filar_core::KubeCluster],
) -> Vec<filar_core::KubeCluster> {
    launch.unwrap_or_else(|| config.to_vec())
}

// ---------------------------------------------------------------------------
// LLM client factory
// ---------------------------------------------------------------------------

/// Build an `OpenAiCompatClient` from an LLM profile and secret provider.
///
/// Key resolution order: in-memory `StaticSecretProvider` → OS credential store
/// (keyring) → environment variable. On first keyring hit, the key is cached in
/// `sp` to avoid repeated OS credential store calls.
///
/// With `chain_mode` (#694) the key must already be in `sp`: the
/// `[secret_provider]` chain is consulted once at start-up
/// ([`prefetch_profile_keys`]), and the TUI event loop never calls the
/// chain, the keyring or env — a miss is reported, not retried synchronously.
///
/// An **empty** [`LlmProfile::key_env`] means the profile is keyless (local /
/// air-gapped OpenAI-compatible server): key resolution is skipped and the
/// client is created without an API key (no `Authorization` header).
///
/// This is a free function (not an inline closure) so that it can be
/// unit-tested independently from `main`.
pub fn build_llm_client_from_profile(
    profile: &filar_core::LlmProfile,
    sp: &filar_core::StaticSecretProvider,
    llm_timeout_secs: u64,
    chain_mode: bool,
) -> std::result::Result<Arc<dyn LlmClient>, CoreError> {
    let key = if !profile.requires_api_key() {
        String::new()
    } else {
        lookup_profile_api_key(profile, sp, chain_mode).ok_or_else(|| {
            filar_core::CoreError::Secret(format!("no API key found for profile {}", profile.name))
        })?
    };
    let llm_config: filar_core::LlmConfig = profile.into();
    Ok(Arc::new(
        OpenAiCompatClient::new_with_key(&llm_config, Duration::from_secs(llm_timeout_secs), &key)
            .inspect_err(|_| warn!("LLM client construction failed"))
            .map_err(|_| filar_core::CoreError::Other("failed to construct LLM client".into()))?,
    ))
}

/// Check whether an LLM profile has a resolvable API key (for `Ctrl+L`).
///
/// Returns `None` when the profile is usable (keyless or key found). Returns
/// `Some(message)` when a required key is missing.
fn check_profile_api_key(
    profile: &filar_core::LlmProfile,
    sp: &filar_core::StaticSecretProvider,
    chain_mode: bool,
) -> Option<String> {
    if !profile.requires_api_key() || lookup_profile_api_key(profile, sp, chain_mode).is_some() {
        return None;
    }
    if chain_mode {
        return Some(format!(
            "no API key found (the [secret_provider] chain did not resolve '{}' at start-up)",
            profile.key_env
        ));
    }
    Some(format!(
        "no API key found (checked memory, OS store, env '{}')",
        profile.key_env
    ))
}

/// `config` with the launcher's `[risk_scorer]` choice applied (#552): `On`
/// replaces the section (re-validated), `Off` removes it, `None` keeps what
/// `config.toml` holds.
fn config_with_launch_risk_scorer(
    mut config: filar_core::Config,
    launch: Option<filar_gui::RiskScorerLaunch>,
) -> filar_core::Config {
    match launch {
        None => return config,
        Some(filar_gui::RiskScorerLaunch::Off) => config.risk_scorer = None,
        Some(filar_gui::RiskScorerLaunch::On { config: rs }) => config.risk_scorer = Some(rs),
    }
    config.check_risk_scorer();
    config
}

/// `config` with the launcher's `[[log_sources]]` (#584) when it said
/// anything; `None` keeps `config.toml`'s.
fn config_with_launch_log_sources(
    mut config: filar_core::Config,
    launch: Option<Vec<filar_core::LogSourceConfig>>,
) -> filar_core::Config {
    if let Some(sources) = launch {
        config.log_sources = sources;
    }
    config
}

/// `config` with the launcher's `[audit]` section applied (#699) when it
/// said anything; `None` keeps `config.toml`'s. An invalid section is a
/// hard error naming the field — the journal must not silently disable.
fn config_with_launch_audit(
    mut config: filar_core::Config,
    launch: Option<filar_core::AuditConfig>,
) -> anyhow::Result<filar_core::Config> {
    if let Some(audit) = launch {
        audit.validate().map_err(|e| anyhow::anyhow!(e))?;
        config.audit = audit;
    }
    Ok(config)
}

/// `config` with the launcher's `[secret_provider]` choice applied (#695):
/// `On` replaces the section, `Off` removes it (the legacy order returns),
/// `None` keeps what `config.toml` holds. Applied before the chain is built:
/// the launcher's edit of `config.toml` is invisible to the config loaded
/// before the GUI subprocess ran.
fn config_with_launch_secret_provider(
    mut config: filar_core::Config,
    launch: Option<filar_gui::SecretProviderLaunch>,
) -> filar_core::Config {
    match launch {
        None => {}
        Some(filar_gui::SecretProviderLaunch::Off) => config.secret_provider = None,
        Some(filar_gui::SecretProviderLaunch::On { config: sp }) => config.secret_provider = Some(sp),
    }
    config
}

/// Build the secret resolution chain from `[secret_provider]` (#694).
/// `None` (no section) keeps the legacy order static → keyring → env. An
/// invalid section is a configuration error and stops start-up with a clear
/// message; a provider that fails to *resolve* a value only produces a note,
/// never a crash.
fn build_secret_chain(
    cfg: Option<&filar_core::SecretProviderConfig>,
) -> anyhow::Result<Option<Arc<filar_core::ChainSecretProvider>>> {
    match cfg {
        Some(cfg) => Ok(Some(Arc::new(
            filar_core::ChainSecretProvider::from_config(cfg)
                .map_err(|e| anyhow::anyhow!("[secret_provider]: {e}"))?,
        ))),
        None => Ok(None),
    }
}

/// The chain as a trait object for the resolution points, plus its inner
/// links for the audit masking union (#698 review): a first-wins chain
/// handle alone would mask only one value of a colliding name.
fn chain_and_links(
    chain: Option<Arc<filar_core::ChainSecretProvider>>,
) -> (Option<Arc<dyn SecretProvider>>, Vec<Arc<dyn SecretProvider>>) {
    match chain {
        Some(c) => {
            let links = c.links().to_vec();
            (Some(c), links)
        }
        None => (None, Vec::new()),
    }
}

/// The scorer, the display thresholds `(warn_below, danger_below)` and the
/// start-up note (if the scorer cannot be used).
type LaunchRiskScorer = (
    Option<Arc<dyn filar_agent::RiskScorer>>,
    (u8, u8),
    Option<String>,
);

/// The command safety scorer of `config` (#549/#551), with the note to show
/// at start-up when a configured scorer cannot be used.
///
/// The key is looked up like a profile's: in-memory `sp` → the
/// `[secret_provider]` chain when configured (#694), else OS credential
/// store → environment, under the section's own `key_env`, and cached in
/// `sp` (so command output that echoes it is masked). Called once during
/// start-up, before the TUI loop runs (the keyring and the chain are
/// synchronous). Neither the result nor the note ever carries the key.
fn build_risk_scorer_for_launch(
    config: &filar_core::Config,
    sp: &filar_core::StaticSecretProvider,
    chain: Option<&dyn SecretProvider>,
) -> LaunchRiskScorer {
    let default_thresholds = (
        filar_core::DEFAULT_RISK_WARN_BELOW,
        filar_core::DEFAULT_RISK_DANGER_BELOW,
    );
    if let Some(err) = &config.risk_scorer_error {
        return (
            None,
            default_thresholds,
            Some(format!("Safety rating off: {err}")),
        );
    }
    let Some(rs) = config.active_risk_scorer() else {
        return (None, default_thresholds, None);
    };
    let key_env = rs.key_env.trim();
    if !key_env.is_empty() {
        let non_empty = |k: filar_core::Result<String>| k.ok().filter(|k| !k.is_empty());
        let found = non_empty(sp.get(key_env)).or_else(|| match chain {
            Some(chain) => non_empty(chain.get(key_env)),
            None => non_empty(filar_core::KeyringSecretProvider::new().get(key_env))
                .or_else(|| non_empty(filar_core::EnvSecretProvider::new().get(key_env))),
        });
        match found {
            Some(key) => sp.insert(key_env, &key),
            None => {
                let checked = if chain.is_some() {
                    format!("the [secret_provider] chain did not resolve '{key_env}'")
                } else {
                    format!("checked memory, OS store, env '{key_env}'")
                };
                return (
                    None,
                    rs.thresholds(),
                    Some(format!(
                        "Safety rating off: no key found for the risk scorer ({checked})."
                    )),
                )
            }
        }
    }
    match filar_agent::build_risk_scorer(rs, sp) {
        Ok(scorer) => {
            info!(model = %rs.model, "risk scorer initialised");
            (Some(scorer), rs.thresholds(), None)
        }
        Err(e) => (
            None,
            rs.thresholds(),
            Some(format!("Safety rating off: {e}")),
        ),
    }
}

/// The log sources of `config` (#579), with one start-up note per source
/// that cannot be used.
///
/// Each key is looked up like the risk scorer's: in-memory `sp` → the
/// `[secret_provider]` chain when configured (#694), else OS credential
/// store → environment, under the source's own `key_env`, and cached in
/// `sp` so that output echoing it is masked. Neither the sources'
/// errors nor the notes ever carry a key.
fn build_log_sources_for_launch(
    config: &filar_core::Config,
    sp: &filar_core::StaticSecretProvider,
    chain: Option<&dyn SecretProvider>,
) -> (Option<std::sync::Arc<filar_agent::LogSources>>, Vec<String>) {
    use filar_core::SecretProvider;
    for source in &config.log_sources {
        let key_env = source.key_env.trim();
        let needs_key = source.auth_kind().is_some_and(filar_core::LogAuth::needs_key);
        if !needs_key || key_env.is_empty() {
            continue;
        }
        let non_empty = |k: filar_core::Result<String>| k.ok().filter(|k| !k.is_empty());
        let found = non_empty(sp.get(key_env)).or_else(|| match chain {
            Some(chain) => non_empty(chain.get(key_env)),
            None => non_empty(filar_core::KeyringSecretProvider::new().get(key_env))
                .or_else(|| non_empty(filar_core::EnvSecretProvider::new().get(key_env))),
        });
        if let Some(key) = found {
            sp.insert(key_env, &key);
        }
    }
    let (sources, notes) = filar_agent::build_log_sources(
        &config.log_sources,
        std::sync::Arc::new(sp.clone()),
        config.tag_policies.clone(),
    );
    if let Some(sources) = &sources {
        info!(sources = ?sources.names(), "log sources initialised");
    }
    (sources, notes)
}

/// The API key of `profile`: in-memory `sp` → OS credential store →
/// environment, each under [`secrets::llm_key_lookup_names`] of its
/// `key_env` (the default name falls back to its legacy one, #490). A key
/// found in the OS store is cached in `sp`.
///
/// With `chain_mode` (#694) only `sp` is consulted: the chain's keys were
/// prefetched at start-up ([`prefetch_profile_keys`]), and this function
/// runs inside the TUI event loop, where a synchronous provider call (a
/// password-manager CLI) is forbidden.
fn lookup_profile_api_key(
    profile: &filar_core::LlmProfile,
    sp: &filar_core::StaticSecretProvider,
    chain_mode: bool,
) -> Option<String> {
    let non_empty = |k: filar_core::Result<String>| k.ok().filter(|k| !k.is_empty());
    if let Some(key) = non_empty(secrets::llm_api_key(sp, &profile.key_env)) {
        return Some(key);
    }
    if chain_mode {
        return None;
    }
    let keyring = filar_core::KeyringSecretProvider::new();
    if let Some(key) = non_empty(secrets::llm_api_key(&keyring, &profile.key_env)) {
        sp.insert(&profile.key_env, &key);
        return Some(key);
    }
    non_empty(secrets::llm_api_key(
        &filar_core::EnvSecretProvider::new(),
        &profile.key_env,
    ))
}

/// Resolve every profile's API key through the `[secret_provider]` chain
/// into `sp`, once at start-up (#694). Runs inside `spawn_blocking`: a
/// password-manager CLI may be spawned per lookup.
///
/// Returns one note per profile whose key could not be resolved — the
/// profile name and the provider error, never a value. Keys already in
/// `sp` (the start-up profile's own) are left alone. A failed resolution
/// does not stop start-up: the note is shown in the chat and `Ctrl+L`
/// reports the missing key later.
fn prefetch_profile_keys(
    chain: &dyn SecretProvider,
    sp: &filar_core::StaticSecretProvider,
    profiles: &[filar_core::LlmProfile],
) -> Vec<String> {
    let mut notes = Vec::new();
    for profile in profiles {
        if !profile.requires_api_key() {
            continue;
        }
        if secrets::llm_api_key(sp, &profile.key_env).is_ok_and(|k| !k.is_empty()) {
            continue;
        }
        match secrets::llm_api_key(chain, &profile.key_env) {
            Ok(key) if !key.is_empty() => sp.insert(&profile.key_env, &key),
            Ok(_) => notes.push(format!(
                "LLM key for profile '{}' is empty in the [secret_provider] chain.",
                profile.name
            )),
            Err(e) => notes.push(format!(
                "LLM key for profile '{}' not resolved: {e}",
                profile.name
            )),
        }
    }
    notes
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    // `filar audit verify` is a read-only CLI check (#697): handle it
    // before any logging/GUI/TUI startup and exit with its own code.
    if let Some(code) = audit_cli::maybe_run() {
        std::process::exit(code);
    }
    match run().await {
        Ok(()) => {}
        Err(e) => {
            eprintln!("\n========================================");
            eprintln!("  ERROR: {e:#}");
            eprintln!("========================================\n");
            eprintln!("Press Enter to exit...");
            let mut input = String::new();
            let _ = std::io::stdin().read_line(&mut input);
            std::process::exit(1);
        }
    }
}

async fn run() -> anyhow::Result<()> {
    // ── Logging ────────────────────────────────────────────────────────
    // Logs always go to a rolling file. The *second* sink depends on the mode:
    //
    // - TUI path (default): the terminal is owned by the ratatui interface, so
    //   the subscriber must NOT write to it. Instead, WARN/ERROR records are
    //   mirrored into the chat as `System` blocks via a channel the runner
    //   polls. Startup/teardown errors still reach the terminal through
    //   explicit `eprintln!` (before raw mode / after teardown).
    // - `--gui-only` subprocess: there is no TUI here, so terminal output is
    //   fine and useful — this path keeps the stderr layer unchanged.
    let make_filter =
        || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Log directory: base/filar/logs (same base as SessionStore).
    let log_dir = default_base_dir()
        .ok()
        .map(|base| base.join("filar").join("logs"))
        .unwrap_or_else(|| {
            // Fallback: ./logs in the current directory.
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("logs")
        });

    // Create the log directory if it doesn't exist. Logging is best-effort, so
    // a failure here degrades gracefully (file sink may be inert) rather than
    // aborting startup — but it must not be swallowed silently.
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        eprintln!(
            "warning: could not create log directory {}: {e}",
            log_dir.display()
        );
    }

    // File appender (daily rotation), non-blocking writer.
    let file_appender = tracing_appender::rolling::daily(&log_dir, "filar.log");
    let (file_writer, guard) = tracing_appender::non_blocking(file_appender);
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false); // No ANSI colours in the log file.

    // Peek at `--gui-only` before parsing args in full: the subscriber is
    // global and installed once, so we must pick the right second sink now.
    let gui_only = std::env::args().any(|a| a == "--gui-only");
    let mut log_rx: Option<tokio::sync::mpsc::UnboundedReceiver<String>> = None;
    if gui_only {
        let stderr_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
        tracing_subscriber::registry()
            .with(make_filter())
            .with(file_layer)
            .with(stderr_layer)
            .init();
    } else {
        // Chat mirror layer for WARN/ERROR — the receiver is handed to the TUI.
        let (chat_log_layer, rx) = filar_tui::chat_log_layer();
        log_rx = Some(rx);
        tracing_subscriber::registry()
            .with(make_filter())
            .with(file_layer)
            .with(chat_log_layer)
            .init();
    }

    // Keep the guard alive for the entire program.
    let _guard = guard;

    info!(log_dir = %log_dir.display(), "filar starting up");

    // ── Config ─────────────────────────────────────────────────────────
    // FILAR_CONFIG env var → appdata → CWD → exe dir → built-in defaults.
    let mut config = Config::load_default().map_err(|e| anyhow::anyhow!(e))?;

    info!(
        model = %config.llm.model,
        targets = config.ssh_targets.len(),
        llm_profiles = config.llm_profiles.len(),
        confirm_mode = ?config.confirm_mode,
        "configuration loaded"
    );

    // ── Fleet check catalog (#424) ─────────────────────────────────────
    // Loaded at startup purely so a malformed user catalog is *reported*.
    // Validation that reaches nobody is not validation: the file is
    // hand-edited, a rejected entry silently disappears from the picker,
    // and the log is the only place that can say which entry and why until
    // the fleet UI exists (#431+).
    let fleet_catalog_path = filar_core::user_catalog_path();
    let fleet_checks = filar_core::FleetCheckCatalog::load(fleet_catalog_path.as_deref());
    info!(
        checks = fleet_checks.len(),
        rejected = fleet_checks.rejected().len(),
        path = ?fleet_catalog_path,
        "fleet check catalog loaded"
    );
    for rejected in fleet_checks.rejected() {
        tracing::warn!("fleet check rejected: {rejected}");
    }

    // ── Parse CLI args ─────────────────────────────────────────────────
    let args = parse_args();
    let cli_llm_name = args.llm.clone();
    let cli_group = args.group.clone();
    // An unknown group stops start-up, like an unknown target: silently
    // landing on an ordinary tab after asking for a fleet is a wrong-target
    // risk (#432 review).
    if let Some(ref group) = cli_group {
        if !config.host_groups.iter().any(|g| &g.name == group) {
            anyhow::bail!("Host group '{group}' not found in [[host_groups]].");
        }
    }

    // ── GUI-only mode (subprocess) ──────────────────────────────────
    if args.gui_only {
        info!("running in GUI-only mode (subprocess)");
        filar_gui::run_launcher(&config);
        return Ok(());
    }

    // ── Secret provider chain (#694) ─────────────────────────────────
    // Built once from `[secret_provider]` and passed to every resolution
    // point below. In GUI mode the build is deferred until the launcher's
    // choice (#695) is applied: an invalid section in the file must not stop
    // the launcher that could repair it (#695 review). CLI mode reports it
    // here, before any session starts.
    let (mut secret_chain, mut secret_chain_links) = if args.is_empty() {
        (None, Vec::new())
    } else {
        chain_and_links(build_secret_chain(config.secret_provider.as_ref())?)
    };

    // The launcher's command-safety choice (#552); `None` = not said (CLI
    // launch, or a pending_launch.json from before #552) → config.toml.
    let mut launch_risk_scorer: Option<filar_gui::RiskScorerLaunch> = None;
    // The launcher's `[[log_sources]]` (#584); `None` = not said → config.toml.
    let mut launch_log_sources: Option<Vec<filar_core::LogSourceConfig>> = None;
    // The launcher's `[audit]` section (#699); `None` = not said → config.toml.
    let mut launch_audit: Option<filar_core::AuditConfig> = None;
    // A WinRM target to open the first tab on (#711), from `--target` or
    // the launcher, by configured name. The tab starts on a local
    // placeholder executor; the TUI swaps in the WinRM one at start-up.
    let mut launch_winrm: Option<String> = None;
    // A network device to open the first tab on (#717), like `launch_winrm`.
    let mut launch_net: Option<String> = None;
    // A database to open the first tab on (#724), like `launch_net`.
    let mut launch_db: Option<String> = None;

    // ── Determine launch parameters ──────────────────────────────────
    // When no CLI args, check for pending launch from a previous GUI
    // session, or spawn the GUI as a subprocess.
    let (
        target_name,
        session_id,
        llm_config,
        api_key,
        key_env_name,
        mut ssh_target,
        launch_kube,
        gui_selected_profile,
        launch_profiles,
        launch_ssh_targets,
        launch_kube_clusters,
        launch_save_dir,
        launch_arbiter_profile,
        launch_host_groups,
    ) = if args.is_empty() {
        // Check if the GUI subprocess already saved a launch config.
        let launch = filar_gui::load_pending_launch().or_else(|| {
            // Spawn GUI subprocess.
            info!("spawning GUI subprocess");
            let exe = std::env::current_exe().ok()?;
            let status = std::process::Command::new(&exe)
                .arg("--gui-only")
                .status()
                .ok()?;

            if !status.success() {
                info!("GUI subprocess exited without success");
                return None;
            }

            // Read the pending launch config.
            filar_gui::load_pending_launch()
        });

        match launch {
            Some(launch) => {
                // The launcher's [secret_provider] choice (#695) must be
                // applied before the chain's first use below: config.toml
                // was loaded before the GUI subprocess ran, so its edit is
                // invisible here. `None` (an older handoff) keeps the file.
                if launch.secret_provider.is_some() {
                    config = config_with_launch_secret_provider(config, launch.secret_provider.clone());
                }
                // An older handoff without the field keeps the file's section;
                // an invalid one is reported here, after the launcher had its
                // chance to replace it (#695 review).
                (secret_chain, secret_chain_links) =
                    chain_and_links(build_secret_chain(config.secret_provider.as_ref())?);
                let temperature = if launch.temperature.trim().is_empty() {
                    None
                } else {
                    match launch.temperature.trim().parse::<f32>() {
                        Ok(t) => Some(t),
                        Err(_) => {
                            anyhow::bail!(
                                "Invalid temperature value: '{}'. Expected a number like 0.3.",
                                launch.temperature
                            );
                        }
                    }
                };
                let extra_body = if launch.extra_body.trim().is_empty() {
                    None
                } else {
                    match serde_json::from_str(&launch.extra_body) {
                        Ok(v) => Some(v),
                        Err(e) => {
                            anyhow::bail!("Invalid extra body JSON: {e}");
                        }
                    }
                };
                let llm_config = filar_core::LlmConfig {
                    model: launch.model,
                    api_base_url: launch.api_base_url,
                    max_tokens: config.llm.max_tokens,
                    temperature,
                    top_p: None,
                    extra_body,
                };
                llm_config.validate().map_err(|e| anyhow::anyhow!(e))?;

                // Build SshTarget if the user selected SSH in the GUI.
                // Read password from OS credential store if not passed in
                // (since the struct now excludes secrets from serialization).
                // Keyring key MUST match GUI/`ssh_cred_name` (#290), not legacy `ssh{slot}`.
                let ssh_target = launch
                    .ssh
                    .map(|s| resolve_gui_ssh_target(&s, secret_chain.as_deref()));
                let launch_kube = launch.kube;
                let launch_kube_clusters = launch.kube_clusters;
                // Session label: the alias (or SSH{n}) for SSH, the cluster
                // name for Kubernetes, `local` otherwise (#406/#566).
                let target_name = gui_launch_target_name(ssh_target.as_ref(), &launch.target);

                // Empty key_env = keyless local profile (#320): skip keyring lookup.
                let key_env_name = launch.key_env.clone();
                let api_key = if key_env_name.trim().is_empty() {
                    String::new()
                } else if launch.api_key.is_empty() {
                    let keyring = filar_core::KeyringSecretProvider::new();
                    let provider: &dyn SecretProvider =
                        secret_chain.as_deref().unwrap_or(&keyring);
                    secrets::llm_api_key(provider, &key_env_name)
                        .inspect_err(|e| tracing::warn!(error = %e, key_name = %key_env_name, "failed to read API key from the secret sources"))
                        .unwrap_or_default()
                } else {
                    launch.api_key
                };

                launch_risk_scorer = launch.risk_scorer.clone();
                launch_log_sources = launch.log_sources.clone();
                launch_audit = launch.audit.clone();
                launch_winrm = launch.winrm.clone();
                launch_net = launch.net.clone();
                launch_db = launch.db.clone();
                (
                    target_name,
                    launch.session_id,
                    llm_config,
                    api_key,
                    key_env_name,
                    ssh_target,
                    launch_kube,
                    launch.selected_profile,
                    launch.profiles,
                    launch.ssh_targets,
                    launch_kube_clusters,
                    launch.save_dir,
                    // Explicit `None` means "same as session" from the launcher —
                    // do not fall back to CWD/app-data config.toml (#360).
                    launch.arbiter_profile,
                    launch.host_groups,
                )
            }
            None => {
                info!("GUI launcher cancelled, exiting");
                return Ok(());
            }
        }
    } else {
        // CLI mode — use config profiles and env vars.
        let target = args.target.unwrap_or_else(|| "local".into());
        let profile = cli_llm_selection(&config.llm_profiles, args.llm.as_deref());
        let (llm_config, key_env) = config
            .select_llm(profile.as_deref())
            .map_err(|e| anyhow::anyhow!(e))?;
        let key = if key_env.trim().is_empty() {
            String::new()
        } else {
            let env = filar_core::EnvSecretProvider::new();
            let provider: &dyn SecretProvider = secret_chain.as_deref().unwrap_or(&env);
            secrets::llm_api_key(provider, &key_env).map_err(|e| {
                if secret_chain.is_some() {
                    anyhow::anyhow!(
                        "{e}. Check the [secret_provider] configuration and the password-manager CLI, or use the GUI launcher."
                    )
                } else {
                    anyhow::anyhow!(
                        "{e}. Set the {key_env} environment variable or use the GUI launcher."
                    )
                }
            })?
        };

        let (target_name, ssh_target, launch_kube) =
            match resolve_cli_target(&config, &target).map_err(|e| anyhow::anyhow!(e))? {
                CliTarget::Local => (target, None, None),
                CliTarget::Ssh(ssh) => (ssh.name.clone(), Some(ssh), None),
                CliTarget::Kube(snapshot) => (snapshot.target.clone(), None, Some(snapshot)),
                CliTarget::Winrm(name) => {
                    launch_winrm = Some(name.clone());
                    (name, None, None)
                }
                CliTarget::Net(name) => {
                    launch_net = Some(name.clone());
                    (name, None, None)
                }
                CliTarget::Db(name) => {
                    launch_db = Some(name.clone());
                    (name, None, None)
                }
            };

        (
            target_name,
            args.session,
            llm_config,
            key,
            key_env,
            ssh_target,
            launch_kube,
            None,
            config.llm_profiles.clone(),
            config.ssh_targets.clone(),
            None,
            config.save_dir.clone(),
            config.arbiter_profile.clone(),
            None,
        )
    };
    let host_groups = session_host_groups(launch_host_groups, &config.host_groups);
    // Canary groups (#701) are checked against the targets this session
    // really uses — the launcher's list, not necessarily config.toml's —
    // before anything connects.
    filar_core::validate_canary_hosts(&host_groups, &launch_ssh_targets)
        .map_err(|e| anyhow::anyhow!(e))?;
    let kube_clusters = session_kube_clusters(launch_kube_clusters, &config.kube_clusters);

    // Validate API key unless the profile is explicitly keyless (empty key_env).
    let requires_key = !key_env_name.trim().is_empty();
    if api_key.is_empty() && requires_key {
        if secret_chain.is_some() {
            anyhow::bail!("API key is required. The [secret_provider] chain did not resolve '{key_env_name}'. Check the password-manager CLI and its configuration, or enter the key in the GUI launcher. For local models, clear Key env on the profile.");
        }
        anyhow::bail!("API key is required. Enter it in the GUI launcher or set the {key_env_name} environment variable. For local models, clear Key env on the profile.");
    }

    // ── Create SecretProvider ──────────────────────────────────────────
    // The StaticSecretProvider holds the API key and will also hold dynamic
    // $FILAR_SECRET_N variables added at runtime (via Ctrl+P in the TUI).
    let secret_provider = Arc::new(StaticSecretProvider::new());
    // A non-empty key always comes with a non-empty key_env (keyless
    // profiles resolve no key), so the key is held under its own name.
    if !api_key.is_empty() {
        secret_provider.insert(&key_env_name, &api_key);
    }

    let llm: Arc<dyn LlmClient> = Arc::new(OpenAiCompatClient::new_with_key(
        &llm_config,
        Duration::from_secs(config.timeouts.llm_secs),
        &api_key,
    )?);

    info!(model = %llm_config.model, keyless = api_key.is_empty(), "LLM client initialised");

    // ── Create executor (local or SSH) ─────────────────────────────────
    // Executor selection keys off `ssh_target` first: the session label can
    // be an arbitrary alias (even `local`), so the transport must not be
    // chosen by name. The name check below only separates the local default
    // from an unknown CLI target, which still bails (#406).
    let command_timeout = Duration::from_secs(config.timeouts.command_secs);
    // An encrypted key needs its passphrase before the TUI takes the
    // terminal: store → SSH_KEY_PASSPHRASE → prompt without echo (#480).
    // A password target without a password gets the same: store
    // (`ssh_target:<name>`) → SSH_PASSWORD → prompt without echo (#495).
    // Key file reads, the KDF, the store and the terminal prompt all block:
    // off the runtime they go.
    let mut password_origin = password::PasswordOrigin::NotNeeded;
    if let Some(mut target) = ssh_target.take() {
        let chain = secret_chain.clone();
        let (target, resolved) = tokio::task::spawn_blocking(move || {
            let keyring = filar_core::KeyringSecretProvider::new();
            let env = filar_core::EnvSecretProvider::new();
            let resolved = passphrase::resolve_key_passphrase(
                &mut target,
                &passphrase::PassphraseSources {
                    keyring: &keyring,
                    env: &env,
                    chain: chain.as_deref(),
                },
                &mut passphrase::TerminalPrompt,
            )
            .and_then(|()| {
                password::resolve_ssh_password(
                    &mut target,
                    &password::PasswordSources {
                        keyring: &keyring,
                        env: &env,
                        chain: chain.as_deref(),
                    },
                    &mut password::TerminalPrompt,
                )
            });
            (target, resolved)
        })
        .await?;
        password_origin = resolved?;
        ssh_target = Some(target);
    }
    let mut initial_ssh_executor: Option<Arc<SshExecutor>> = None;
    let executor: Arc<dyn filar_transport::CommandExecutor> = if let Some(ref target) = ssh_target {
        info!(host = %target.host, port = target.port, user = %target.user, "connecting via SSH");
        let ssh = SshExecutor::connect_with_config(
            target,
            SshTransportConfig::default().with_command_timeout(command_timeout),
        )
        .await
        .map_err(|e| {
            warn!(error = %e, "SSH connection failed");
            anyhow::anyhow!(e)
        })?;
        // Logged in with a typed password: offer to keep it — asked, never
        // done silently (#495).
        if password_origin == password::PasswordOrigin::Typed {
            let target = target.clone();
            tokio::task::spawn_blocking(move || {
                password::offer_to_save_password(&target, &mut password::TerminalPrompt)
            })
            .await?;
        }
        let ssh = Arc::new(ssh);
        // The file panels open SFTP on this connection (#535).
        initial_ssh_executor = Some(ssh.clone());
        let ssh: Arc<dyn filar_transport::CommandExecutor> = ssh;
        // Read-only host groups (#419): the transport refuses every
        // non-allowlisted command before it reaches the wire.
        if filar_core::is_read_only_target(&host_groups, target) {
            Arc::new(filar_transport::ReadOnlyExecutor::new(ssh))
        } else {
            ssh
        }
    } else if target_name == "local" || launch_kube.is_some() || launch_winrm.is_some() || launch_net.is_some() || launch_db.is_some() {
        info!("initialising local command executor");
        Arc::new(
            LocalExecutor::with_timeout(command_timeout)
                .await
                .map_err(|e| {
                    warn!(error = %e, "failed to create local executor");
                    anyhow::anyhow!(e)
                })?,
        )
    } else {
        anyhow::bail!(
            "SSH target '{target_name}' not found. Use the GUI launcher to enter SSH connection details."
        );
    };

    // ── Load session if specified ──────────────────────────────────────
    #[derive(Default)]
    struct LoadedSession {
        messages: Vec<ChatBlock>,
        input_history: Vec<String>,
        llm_profile: Option<String>,
        tokens_in: u64,
        tokens_out: u64,
        cost_usd: Option<f64>,
        per_profile: HashMap<String, filar_core::ProfileUsage>,
        last_served_model: Option<String>,
        model_per_profile: HashMap<String, String>,
        ssh_info: Option<String>,
        confirm_mode: Option<filar_core::CommandConfirmMode>,
        /// A fleet dialogue reopens as the fleet layer, not as this tab (#442).
        fleet: Option<filar_core::Session>,
        /// Cluster identity is resolved again from the current configuration (#575).
        kube: Option<filar_core::KubeSessionSnapshot>,
        /// WinRM target name, resolved again from the configuration (#711).
        winrm: Option<String>,
        /// Network target name, resolved again from the configuration (#717).
        net: Option<String>,
        /// Database target name, resolved again from the configuration (#724).
        db: Option<String>,
    }
    let loaded = if let Some(ref sid) = session_id {
        info!(session_id = %sid, "loading session");
        match SessionStore::with_default_dir() {
            Ok(store) => match store.load(sid) {
                Ok(Some(session)) if session.fleet.is_some() => {
                    info!(messages = session.messages.len(), "fleet session loaded");
                    LoadedSession {
                        fleet: Some(session),
                        ..LoadedSession::default()
                    }
                }
                Ok(Some(session)) => {
                    info!(messages = session.messages.len(), "session loaded");
                    LoadedSession {
                        messages: session.messages,
                        input_history: session.input_history,
                        llm_profile: session.llm_profile,
                        tokens_in: session.tokens_in,
                        tokens_out: session.tokens_out,
                        cost_usd: session.cost_usd,
                        per_profile: session.per_profile,
                        last_served_model: session.last_served_model,
                        model_per_profile: session.model_per_profile,
                        ssh_info: session.ssh_info,
                        confirm_mode: session.confirm_mode,
                        fleet: None,
                        kube: session.kube,
                        winrm: session.winrm,
                        net: session.net,
                        db: session.db,
                    }
                }
                Ok(None) => {
                    warn!(session_id = %sid, "session not found");
                    LoadedSession::default()
                }
                Err(e) => {
                    warn!(error = %e, "failed to load session");
                    LoadedSession::default()
                }
            },
            Err(e) => {
                warn!(error = %e, "failed to initialise session store");
                LoadedSession::default()
            }
        }
    } else {
        LoadedSession::default()
    };

    // ── Command safety scorer (#549/#551) ──────────────────────────────
    let config = config_with_launch_risk_scorer(config, launch_risk_scorer);
    let (risk_scorer, risk_thresholds, risk_scorer_note) =
        build_risk_scorer_for_launch(&config, &secret_provider, secret_chain.as_deref());

    // ── Log sources (#579, #584) ───────────────────────────────────────
    let config = config_with_launch_log_sources(config, launch_log_sources);
    let (log_sources, log_source_notes) =
        build_log_sources_for_launch(&config, &secret_provider, secret_chain.as_deref());

    // ── Audit journal (#699) ───────────────────────────────────────
    let config = config_with_launch_audit(config, launch_audit)?;

    // ── Launch TUI ─────────────────────────────────────────────────────
    let default_profile_name = resolve_startup_profile(
        &launch_profiles,
        cli_llm_name.as_deref(),
        gui_selected_profile.as_deref(),
    );
    let launch_profiles = tui_profiles(
        launch_profiles,
        &default_profile_name,
        &llm_config,
        &key_env_name,
    );
    // ── Prefetch profile keys through the chain (#694) ───────────────
    // The TUI loop builds clients from `sp` only; the chain (which may
    // spawn a password-manager CLI) is consulted here, once, off the
    // runtime. A failed resolution becomes a chat note, not a crash.
    let mut secret_provider_notes: Vec<String> = Vec::new();
    if let Some(chain) = &secret_chain {
        let chain = chain.clone();
        let sp = secret_provider.clone();
        let profiles = launch_profiles.clone();
        let notes =
            tokio::task::spawn_blocking(move || prefetch_profile_keys(&*chain, &sp, &profiles))
                .await
                .map_err(|e| anyhow::anyhow!("secret prefetch task failed: {e}"))?;
        secret_provider_notes.extend(notes);
    }
    // A restored session's cluster or WinRM target opens only when the launch
    // named no remote target of its own (review of #711): `--target prod
    // --session <id>` stays on `prod`, `--session <id>` alone reconnects
    // where the session was. One remote transport is chosen at start-up.
    let launch_names_remote = ssh_target.is_some()
        || launch_kube.is_some()
        || launch_winrm.is_some()
        || launch_net.is_some()
        || launch_db.is_some();
    let (saved_kube, saved_winrm, saved_net, saved_db) = if launch_names_remote {
        (None, None, None, None)
    } else {
        (loaded.kube, loaded.winrm, loaded.net, loaded.db)
    };
    let tui_config = TuiConfig {
        target_name: target_name.clone(),
        confirm_mode: loaded.confirm_mode.unwrap_or(config.confirm_mode),
        // The global baseline for tag policies stays the config's own mode
        // even when a restored session overrides the starting tab's mode
        // (#414).
        global_confirm_mode: config.confirm_mode,
        tag_policies: config.tag_policies.clone(),
        slash_aliases: config.slash_aliases.clone(),
        host_groups,
        initial_group: cli_group,
        initial_fleet: loaded.fleet,
        initial_kube: launch_kube.or(saved_kube),
        winrm_targets: config.winrm_targets.clone(),
        initial_winrm: launch_winrm.or(saved_winrm),
        net_targets: config.net_targets.clone(),
        initial_net: launch_net.or(saved_net),
        db_targets: config.db_targets.clone(),
        initial_db: launch_db.or(saved_db),
        llm_profile: default_profile_name.clone(),
        initial_messages: loaded.messages,
        initial_input_history: loaded.input_history,
        initial_llm_profile: loaded.llm_profile,
        initial_tokens_in: loaded.tokens_in,
        initial_tokens_out: loaded.tokens_out,
        initial_cost_usd: loaded.cost_usd,
        initial_per_profile: loaded.per_profile,
        initial_last_served_model: loaded.last_served_model,
        initial_model_per_profile: loaded.model_per_profile,
        ssh_target: ssh_target.clone(),
        initial_ssh_executor,
        is_local: ssh_target.is_none(),
        initial_ssh_info: loaded.ssh_info,
        secret_provider: secret_provider.clone(),
        secret_chain: secret_chain.clone(),
        secret_chain_links: secret_chain_links.clone(),
        secret_provider_notes,
        log_rx,
        profiles: launch_profiles,
        default_profile_name,
        llm_factory: {
            let llm_timeout_secs = config.timeouts.llm_secs;
            let chain_mode = secret_chain.is_some();
            Arc::new(
                move |profile: &filar_core::LlmProfile, sp: &filar_core::StaticSecretProvider| {
                    build_llm_client_from_profile(profile, sp, llm_timeout_secs, chain_mode)
                },
            )
        },
        key_checker: {
            let key_checker_provider = secret_provider.clone();
            let chain_mode = secret_chain.is_some();
            Arc::new(move |profile: &filar_core::LlmProfile| {
                check_profile_api_key(profile, &key_checker_provider, chain_mode)
            })
        },
        ssh_targets: launch_ssh_targets,
        kube_clusters,
        save_dir: launch_save_dir,
        save_runbook: config.save_runbook,
        command_timeout,
        arbiter_enabled: config.arbiter_enabled,
        // GUI: from pending_launch (including explicit None = same as session).
        // CLI: from config.toml (see tuple construction above).
        arbiter_profile: launch_arbiter_profile,
        risk_scorer,
        risk_thresholds,
        risk_scorer_note,
        log_sources,
        log_source_notes,
        audit: config.audit.clone(),
    };

    info!("launching TUI");
    filar_tui::run(llm, executor, tui_config)
        .await
        .map_err(|e| {
            warn!(error = %e, "TUI error");
            anyhow::anyhow!(e)
        })?;

    info!("filar shutting down");
    Ok(())
}

/// Host groups of the session being started (#501).
///
/// A launch from the launcher carries the Groups tab as it was at Launch
/// (`Some`, possibly empty — a removed group stays removed); a direct start
/// (`--target`, `--group`) or a `pending_launch.json` written before #501
/// (`None`) uses what `config.toml` holds.
fn session_host_groups(
    launch: Option<Vec<filar_core::HostGroup>>,
    config: &[filar_core::HostGroup],
) -> Vec<filar_core::HostGroup> {
    launch.unwrap_or_else(|| config.to_vec())
}

#[cfg(test)]
mod tests {
    use filar_core::{LlmProfile, SecretProvider, StaticSecretProvider};

    use super::{
        build_llm_client_from_profile, build_risk_scorer_for_launch, build_secret_chain,
        check_profile_api_key, config_with_launch_secret_provider, gui_launch_target_name,
        lookup_profile_api_key, prefetch_profile_keys, resolve_cli_target, resolve_gui_ssh_target,
        session_host_groups, session_kube_clusters, CliTarget,
    };

    fn group(name: &str, tag: &str) -> filar_core::HostGroup {
        serde_json::from_value(serde_json::json!({ "name": name, "match": [tag] })).unwrap()
    }

    /// #501: the session uses the groups the launcher just saved, not the
    /// snapshot of config.toml read before the launcher opened.
    #[test]
    fn a_launch_brings_its_own_log_sources() {
        let source = |name: &str| filar_core::LogSourceConfig {
            name: name.into(),
            kind: "victorialogs".into(),
            url: "http://v".into(),
            ..Default::default()
        };
        let config = filar_core::Config {
            log_sources: vec![source("from-config")],
            ..Default::default()
        };
        let kept = super::config_with_launch_log_sources(config.clone(), None);
        assert_eq!(kept.log_sources, config.log_sources);
        let replaced = super::config_with_launch_log_sources(config.clone(), Some(vec![source("from-launcher")]));
        assert_eq!(replaced.log_sources[0].name, "from-launcher");
        assert!(super::config_with_launch_log_sources(config, Some(vec![])).log_sources.is_empty());
    }

    #[test]
    fn a_launch_brings_its_own_host_groups() {
        let stale = vec![group("old", "x")];
        // Created or edited in the launcher.
        let fresh = vec![group("sim-all", "sim"), group("sim-prod", "prod")];
        assert_eq!(session_host_groups(Some(fresh.clone()), &stale), fresh);
        // Created from nothing.
        assert_eq!(session_host_groups(Some(fresh.clone()), &[]), fresh);
        // Every group removed: none comes back from the snapshot.
        assert!(session_host_groups(Some(vec![]), &stale).is_empty());
    }

    /// Direct start (`--target`, `--group`) and a pending launch written
    /// before #501 read the groups from config.toml.
    #[test]
    fn without_a_launcher_the_groups_come_from_the_config() {
        let config = vec![group("prod", "prod")];
        assert_eq!(session_host_groups(None, &config), config);
    }

    fn cluster(name: &str, default_namespace: Option<&str>) -> filar_core::KubeCluster {
        filar_core::KubeCluster {
            name: name.into(),
            context: format!("kind-{name}"),
            namespaces: vec!["default".into(), "shop".into()],
            default_namespace: default_namespace.map(str::to_string),
            ..filar_core::KubeCluster::default()
        }
    }

    #[test]
    fn cli_target_resolves_a_cluster_and_an_optional_namespace() {
        let config = filar_core::Config {
            kube_clusters: vec![cluster("prod-eu", Some("default"))],
            ..filar_core::Config::default()
        };
        match resolve_cli_target(&config, "prod-eu").unwrap() {
            CliTarget::Kube(snapshot) => {
                assert_eq!(snapshot.target, "prod-eu");
                assert_eq!(snapshot.namespace.as_deref(), Some("default"));
            }
            _ => panic!("expected a Kubernetes target"),
        }
        match resolve_cli_target(&config, "prod-eu/shop").unwrap() {
            CliTarget::Kube(snapshot) => {
                assert_eq!(snapshot.target, "prod-eu");
                assert_eq!(snapshot.namespace.as_deref(), Some("shop"));
            }
            _ => panic!("expected a Kubernetes target"),
        }
        assert!(matches!(
            resolve_cli_target(&config, "local").unwrap(),
            CliTarget::Local
        ));
        match resolve_cli_target(&config, "prod-eu/kube-system").unwrap() {
            CliTarget::Kube(snapshot) => {
                assert_eq!(snapshot.namespace.as_deref(), Some("kube-system"));
            }
            _ => panic!("expected a Kubernetes target"),
        }
        assert!(resolve_cli_target(&config, "missing").is_err());
        assert!(resolve_cli_target(&config, "prod-eu/").is_err());
        assert!(resolve_cli_target(&config, "prod-eu/Shop").is_err());
    }

    /// `--target winrm/<name>` and the bare name both open a WinRM tab
    /// (#711); an unknown `winrm/` name is an error, not a cluster lookup.
    #[test]
    fn cli_target_resolves_a_winrm_target() {
        let config = filar_core::Config {
            winrm_targets: vec![filar_core::WinrmTarget {
                name: "dc01".into(),
                host: "dc01.corp".into(),
                username: "admin".into(),
                ..filar_core::WinrmTarget::default()
            }],
            ..filar_core::Config::default()
        };
        for value in ["winrm/dc01", "dc01"] {
            match resolve_cli_target(&config, value).unwrap() {
                CliTarget::Winrm(name) => assert_eq!(name, "dc01"),
                _ => panic!("expected a WinRM target for {value}"),
            }
        }
        let missing = resolve_cli_target(&config, "winrm/dc02")
            .err()
            .expect("an unknown WinRM name is an error");
        assert!(missing.to_string().contains("[[winrm_targets]]"), "{missing}");
    }

    /// `--target net/<name>` and the bare name open a network tab (#717); an
    /// unknown `net/` name is an error.
    #[test]
    fn cli_target_resolves_a_net_target() {
        let config = filar_core::Config {
            net_targets: vec![filar_core::NetTarget::new(
                "core-sw1",
                "10.0.0.2",
                filar_core::NetVendor::Iosxe,
                "netops",
            )],
            ..filar_core::Config::default()
        };
        for value in ["net/core-sw1", "core-sw1"] {
            match resolve_cli_target(&config, value).unwrap() {
                CliTarget::Net(name) => assert_eq!(name, "core-sw1"),
                _ => panic!("expected a network target for {value}"),
            }
        }
        let missing = resolve_cli_target(&config, "net/core-sw2")
            .err()
            .expect("an unknown network name is an error");
        assert!(missing.to_string().contains("[[net_targets]]"), "{missing}");
    }

    /// `--target db/<name>` and the bare name open a database tab (#724); an
    /// unknown `db/` name is an error.
    #[test]
    fn cli_target_resolves_a_db_target() {
        let config = filar_core::Config {
            db_targets: vec![filar_core::DbTarget::new(
                "shop-db",
                filar_core::DbEngine::Postgres,
                "db.internal",
                "reader",
                "bastion",
            )],
            ..filar_core::Config::default()
        };
        for value in ["db/shop-db", "shop-db"] {
            match resolve_cli_target(&config, value).unwrap() {
                CliTarget::Db(name) => assert_eq!(name, "shop-db"),
                _ => panic!("expected a database target for {value}"),
            }
        }
        let missing = resolve_cli_target(&config, "db/other")
            .err()
            .expect("an unknown database name is an error");
        assert!(missing.to_string().contains("[[db_targets]]"), "{missing}");
    }

    /// A cluster called `winrm` keeps its `winrm/<namespace>` form when no
    /// WinRM target matches the part after the slash (review of #711).
    #[test]
    fn winrm_prefix_falls_back_to_a_cluster_named_winrm() {
        let config = filar_core::Config {
            kube_clusters: vec![cluster("winrm", Some("default"))],
            ..filar_core::Config::default()
        };
        match resolve_cli_target(&config, "winrm/shop").unwrap() {
            CliTarget::Kube(snapshot) => {
                assert_eq!(snapshot.target, "winrm");
                assert_eq!(snapshot.namespace.as_deref(), Some("shop"));
            }
            _ => panic!("expected the cluster named winrm"),
        }
    }

    /// `cluster/namespace/pod` opens a pod tab; a part with `=` is a label
    /// selector (#565).
    #[test]
    fn cli_target_resolves_a_pod_by_name_or_selector() {
        let config = filar_core::Config {
            kube_clusters: vec![cluster("prod-eu", Some("default"))],
            ..filar_core::Config::default()
        };
        match resolve_cli_target(&config, "prod-eu/shop/web-7f9c4d5b8-x2k9p").unwrap() {
            CliTarget::Kube(snapshot) => {
                assert_eq!(snapshot.namespace.as_deref(), Some("shop"));
                let pod = snapshot.pod.expect("a pod tab");
                assert_eq!(pod.pod, filar_core::PodSelector::Name("web-7f9c4d5b8-x2k9p".into()));
                assert!(pod.container.is_none());
            }
            _ => panic!("expected a Kubernetes target"),
        }
        match resolve_cli_target(&config, "prod-eu/shop/app=web").unwrap() {
            CliTarget::Kube(snapshot) => assert_eq!(
                snapshot.pod.expect("a pod tab").pod,
                filar_core::PodSelector::Labels("app=web".into())
            ),
            _ => panic!("expected a Kubernetes target"),
        }
        match resolve_cli_target(&config, "prod-eu/shop").unwrap() {
            CliTarget::Kube(snapshot) => assert!(snapshot.pod.is_none(), "a cluster tab"),
            _ => panic!("expected a Kubernetes target"),
        }
        assert!(resolve_cli_target(&config, "prod-eu/shop/").is_err());
        assert!(resolve_cli_target(&config, "prod-eu//web-1").is_err());
    }

    #[test]
    fn a_launch_brings_its_own_clusters_and_an_old_handoff_uses_the_config() {
        let stale = vec![cluster("old", None)];
        let fresh = vec![cluster("prod-eu", Some("shop"))];
        assert_eq!(session_kube_clusters(Some(fresh.clone()), &stale), fresh);
        assert!(session_kube_clusters(Some(vec![]), &stale).is_empty());
        assert_eq!(session_kube_clusters(None, &stale), stale);
    }

    // ── GUI→TUI SSH keyring handoff (#290) ──────────────────────────────

    #[test]
    fn resolve_gui_ssh_uses_cred_name_not_legacy_ssh_slot() {
        // Empty password → keyring lookup uses ssh_target:…, never ssh{N}.
        let conn = filar_gui::SshConnection {
            host: "10.0.0.1".into(),
            port: 22,
            user: "root".into(),
            password: String::new(),
            auth: filar_gui::SlotAuth::Password,
            key_path: None,
            slot: 0,
            alias: String::new(),
            tags: Vec::new(),
        };
        let target = resolve_gui_ssh_target(&conn, None);
        assert_eq!(target.name, "SSH1", "empty alias → SSH{{slot+1}}");
        assert_eq!(
            filar_core::ssh_cred_name(conn.slot, &conn.alias),
            "ssh_target:SSH1",
            "keyring key must match GUI save contract"
        );
        // Legacy key `ssh0` must NOT be what we document/use.
        assert_ne!(
            filar_core::ssh_cred_name(conn.slot, &conn.alias),
            format!("ssh{}", conn.slot)
        );
    }

    #[test]
    fn resolve_gui_ssh_alias_sets_target_name_and_cred_key() {
        let conn = filar_gui::SshConnection {
            host: "example.com".into(),
            port: 2222,
            user: "admin".into(),
            password: "in-memory".into(),
            auth: filar_gui::SlotAuth::Password,
            key_path: None,
            slot: 2,
            alias: "prod-web".into(),
            tags: vec!["prod".into(), "web".into()],
        };
        let target = resolve_gui_ssh_target(&conn, None);
        assert_eq!(target.name, "prod-web");
        assert_eq!(target.host, "example.com");
        assert_eq!(target.port, 2222);
        assert_eq!(target.user, "admin");
        // Tags travel with the GUI→TUI handoff so the status bar can show
        // them on the very first frame (#413).
        assert_eq!(target.tags, vec!["prod", "web"]);
        assert_eq!(
            filar_core::ssh_cred_name(conn.slot, &conn.alias),
            "ssh_target:prod-web"
        );
        match target.auth {
            filar_core::SshAuth::Password { password: Some(p) } => {
                assert_eq!(p, "in-memory", "in-memory password must win over keyring");
            }
            other => panic!("expected Password auth, got {other:?}"),
        }
    }

    #[test]
    fn resolve_gui_ssh_follows_the_launcher_login_method() {
        // Key and agent login from the launcher reach the session as such,
        // not as password auth (#489). The key carries no passphrase here:
        // the passphrase step fills it from the keyring by target name.
        let mut conn = filar_gui::SshConnection {
            host: "10.0.0.1".into(),
            port: 22,
            user: "root".into(),
            password: String::new(),
            auth: filar_gui::SlotAuth::Key,
            key_path: Some("/home/ops/.ssh/deploy".into()),
            slot: 0,
            alias: "prod-web".into(),
            tags: Vec::new(),
        };
        match resolve_gui_ssh_target(&conn, None).auth {
            filar_core::SshAuth::Key { path, passphrase } => {
                assert_eq!(
                    path.as_deref(),
                    Some(std::path::Path::new("/home/ops/.ssh/deploy"))
                );
                assert!(passphrase.is_none());
            }
            other => panic!("expected Key auth, got {other:?}"),
        }
        conn.key_path = None;
        assert!(matches!(
            resolve_gui_ssh_target(&conn, None).auth,
            filar_core::SshAuth::Key { path: None, .. }
        ));
        conn.auth = filar_gui::SlotAuth::Agent;
        assert!(matches!(
            resolve_gui_ssh_target(&conn, None).auth,
            filar_core::SshAuth::Agent
        ));
    }

    #[test]
    fn gui_launch_target_name_prefers_the_resolved_target_name() {
        let aliased = filar_core::SshTarget {
            name: "VPS DE".into(),
            host: "10.0.0.1".into(),
            port: 22,
            user: "root".into(),
            auth: filar_core::SshAuth::Password { password: None },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        assert_eq!(gui_launch_target_name(Some(&aliased), "ssh"), "VPS DE");
        let numbered = filar_core::SshTarget {
            name: "SSH2".into(),
            ..aliased
        };
        assert_eq!(gui_launch_target_name(Some(&numbered), "ssh"), "SSH2");
        // Local launch keeps the launcher's own label.
        assert_eq!(gui_launch_target_name(None, "local"), "local");
    }

    // ── Key resolution tests ────────────────────────────────────────────

    #[test]
    fn key_resolve_prefers_in_memory() {
        let sp = StaticSecretProvider::new();
        sp.insert("MY_KEY", "mem-key");
        let result = resolve_test_key("MY_KEY", &sp, None);
        assert_eq!(result, "mem-key", "must prefer in-memory cache");
    }

    #[test]
    fn key_resolve_falls_back_to_env() {
        std::env::set_var("FILAR_TEST_KEY_171", "env-key");
        let sp = StaticSecretProvider::new();
        let result = resolve_test_key("FILAR_TEST_KEY_171", &sp, None);
        assert_eq!(result, "env-key", "must fall back to env var");
        std::env::remove_var("FILAR_TEST_KEY_171");
    }

    #[test]
    fn key_resolve_caches_keyring_result() {
        let sp = StaticSecretProvider::new();
        let result = resolve_test_key("KR_KEY_1", &sp, Some("kr-secret"));
        assert_eq!(result, "kr-secret");
        if !result.is_empty() {
            sp.insert("KR_KEY_1", &result);
        }
        let cached = sp.get("KR_KEY_1").unwrap_or_default();
        assert_eq!(
            cached, "kr-secret",
            "key must be cached after first keyring read"
        );
    }

    #[test]
    fn key_resolve_memory_overrides_keyring() {
        let sp = StaticSecretProvider::new();
        sp.insert("MY_KEY_2", "mem-val");
        let result = resolve_test_key("MY_KEY_2", &sp, Some("kr-val"));
        assert_eq!(
            result, "mem-val",
            "memory must take precedence over keyring"
        );
    }

    #[test]
    fn key_resolve_env_rejects_empty() {
        std::env::set_var("FILAR_TEST_EMPTY", "");
        let sp = StaticSecretProvider::new();
        let result = resolve_test_key("FILAR_TEST_EMPTY", &sp, None);
        assert!(
            result.is_empty(),
            "empty env var must be treated as missing"
        );
        std::env::remove_var("FILAR_TEST_EMPTY");
    }

    fn resolve_test_key(
        key_env: &str,
        sp: &StaticSecretProvider,
        keyring_value: Option<&str>,
    ) -> String {
        let key = sp.get(key_env).unwrap_or_default();
        if !key.is_empty() {
            return key;
        }
        if let Some(v) = keyring_value {
            if !v.is_empty() {
                return v.to_string();
            }
        }
        std::env::var(key_env).unwrap_or_default()
    }

    // ── Factory regression tests (#183) ─────────────────────────────────

    #[test]
    fn factory_with_valid_key_returns_ok() {
        let key_value = "sk-fake-key-for-testing-12345";
        let sp = StaticSecretProvider::new();
        sp.insert("TEST_KEY_ENV", key_value);
        let profile = LlmProfile {
            name: "test-profile".into(),
            model: "test-model".into(),
            api_base_url: "https://example.com/api".into(),
            max_tokens: 1024,
            key_env: "TEST_KEY_ENV".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        };
        let result = build_llm_client_from_profile(&profile, &sp, 60, false);
        assert!(result.is_ok(), "factory must succeed with a valid key");
    }

    #[test]
    fn factory_with_missing_key_returns_err() {
        let sp = StaticSecretProvider::new();
        let profile = LlmProfile {
            name: "no-key-profile".into(),
            model: "test-model".into(),
            api_base_url: "https://example.com/api".into(),
            max_tokens: 1024,
            key_env: "NONEXISTENT_KEY".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        };
        let result = build_llm_client_from_profile(&profile, &sp, 60, false);
        assert!(
            result.is_err(),
            "factory must fail when no key is available"
        );
    }

    #[test]
    fn factory_empty_key_env_is_keyless_ok() {
        let sp = StaticSecretProvider::new();
        let profile = LlmProfile {
            name: "ollama-local".into(),
            model: "llama3.1".into(),
            api_base_url: "http://localhost:11434/v1".into(),
            max_tokens: 1024,
            key_env: String::new(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        };
        let result = build_llm_client_from_profile(&profile, &sp, 60, false);
        assert!(
            result.is_ok(),
            "empty key_env must create a keyless client without error"
        );
    }

    #[test]
    fn key_checker_allows_empty_key_env() {
        let sp = StaticSecretProvider::new();
        let profile = LlmProfile {
            name: "local".into(),
            model: "m".into(),
            api_base_url: "http://127.0.0.1:11434/v1".into(),
            max_tokens: 1024,
            key_env: String::new(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        };
        assert!(
            check_profile_api_key(&profile, &sp, false).is_none(),
            "key_checker must accept keyless profiles"
        );
    }

    #[test]
    fn key_checker_rejects_missing_key_when_key_env_set() {
        let sp = StaticSecretProvider::new();
        let profile = LlmProfile {
            name: "cloud".into(),
            model: "m".into(),
            api_base_url: "https://example.com/v1".into(),
            max_tokens: 1024,
            key_env: "FILAR_TEST_MISSING_KEY_ENV_XYZ".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        };
        let msg = check_profile_api_key(&profile, &sp, false);
        assert!(
            msg.is_some(),
            "key_checker must fail when required key is missing"
        );
        assert!(
            msg.unwrap().contains("no API key found"),
            "message must mention missing key"
        );
    }

    #[test]
    fn factory_error_does_not_contain_key_value() {
        let key_value = "sk-or-v1-super-secret-key-that-must-not-leak";
        let sp = StaticSecretProvider::new();
        let profile = LlmProfile {
            name: "leak-test-profile".into(),
            model: "test-model".into(),
            api_base_url: "https://example.com/api".into(),
            max_tokens: 1024,
            key_env: "LEAK_TEST_KEY".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        };
        // Test 1: key is absent → error must NOT contain the test value.
        let result = build_llm_client_from_profile(&profile, &sp, 60, false);
        if let Err(ref e) = result {
            let msg = format!("{e}");
            assert!(
                !msg.contains(key_value),
                "error must NOT contain the key value '{key_value}', but got: {msg}"
            );
            assert!(
                msg.contains("no API key found"),
                "error must mention that the key is missing, got: {msg}"
            );
        }
        // Test 2: insert the key → factory must succeed (no error to check).
        sp.insert("LEAK_TEST_KEY", key_value);
        let result2 = build_llm_client_from_profile(&profile, &sp, 60, false);
        assert!(result2.is_ok(), "factory must succeed after inserting key");
    }

    // ── Startup profile tests (#194) ───────────────────────────────────

    use super::resolve_startup_profile;

    fn make_profile(name: &str) -> LlmProfile {
        LlmProfile {
            name: name.into(),
            model: name.into(),
            api_base_url: String::new(),
            max_tokens: 1024,
            key_env: String::new(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        }
    }

    #[test]
    fn startup_profile_uses_first_in_config_when_no_cli_or_gui() {
        let profiles = vec![make_profile("glm"), make_profile("deepseek")];
        let result = resolve_startup_profile(&profiles, None, None);
        assert_eq!(result, "glm");
    }

    #[test]
    fn startup_profile_uses_cli_over_gui() {
        let profiles = vec![make_profile("glm"), make_profile("deepseek")];
        let result = resolve_startup_profile(&profiles, Some("deepseek"), Some("glm"));
        assert_eq!(result, "deepseek");
    }

    #[test]
    fn startup_profile_uses_gui_when_no_cli() {
        let profiles = vec![make_profile("glm"), make_profile("deepseek")];
        let result = resolve_startup_profile(&profiles, None, Some("deepseek"));
        assert_eq!(result, "deepseek");
    }

    #[test]
    fn startup_profile_ignores_cli_default() {
        let profiles = vec![make_profile("glm"), make_profile("deepseek")];
        let result = resolve_startup_profile(&profiles, Some("default"), Some("deepseek"));
        assert_eq!(result, "deepseek");
    }

    #[test]
    fn startup_profile_falls_back_when_not_found() {
        let profiles = vec![make_profile("glm")];
        let result = resolve_startup_profile(&profiles, Some("deleted_profile"), None);
        assert_eq!(result, "glm");
    }

    #[test]
    fn startup_profile_empty_profiles_returns_default() {
        let profiles: Vec<LlmProfile> = vec![];
        let result = resolve_startup_profile(&profiles, None, None);
        assert_eq!(result, "default");
        // A stale launcher pick or `--llm` cannot leave `[llm]`'s tab nameless (#675).
        assert_eq!(resolve_startup_profile(&profiles, Some("glm"), Some("x")), "default");
    }

    // ── CLI profile selection (#490) ───────────────────────────────────

    use super::cli_llm_selection;

    #[test]
    fn cli_launch_runs_on_the_first_profile_not_the_llm_section() {
        let mut first = make_profile("openrouter");
        first.key_env = "OPENROUTER_API_KEY".into();
        let config = filar_core::Config {
            llm_profiles: vec![first, make_profile("local")],
            ..Default::default()
        };
        let selected = cli_llm_selection(&config.llm_profiles, None);
        assert_eq!(selected.as_deref(), Some("openrouter"));
        let (llm, key_env) = config.select_llm(selected.as_deref()).unwrap();
        assert_eq!(llm.model, "openrouter");
        assert_eq!(key_env, "OPENROUTER_API_KEY");
        // Naming the first profile, or `default`, lands on it too.
        assert_eq!(
            cli_llm_selection(&config.llm_profiles, Some("openrouter")).as_deref(),
            Some("openrouter")
        );
        assert_eq!(
            cli_llm_selection(&config.llm_profiles, Some("default")).as_deref(),
            Some("openrouter")
        );
    }

    #[test]
    fn an_unknown_explicit_profile_is_an_error_not_the_first_profile() {
        let config = filar_core::Config {
            llm_profiles: vec![make_profile("local")],
            ..Default::default()
        };
        let selected = cli_llm_selection(&config.llm_profiles, Some("openrouter"));
        assert_eq!(selected.as_deref(), Some("openrouter"));
        let msg = config
            .select_llm(selected.as_deref())
            .expect_err("unknown")
            .to_string();
        assert!(msg.contains("'openrouter' not found"), "{msg}");
    }

    #[test]
    fn a_keyless_first_profile_needs_no_key_on_a_cli_launch() {
        let config = filar_core::Config {
            llm_profiles: vec![make_profile("local")],
            ..Default::default()
        };
        let selected = cli_llm_selection(&config.llm_profiles, None);
        let (_, key_env) = config.select_llm(selected.as_deref()).unwrap();
        assert!(key_env.is_empty(), "keyless profile: {key_env}");
    }

    #[test]
    fn without_profiles_the_cli_uses_the_llm_section() {
        assert_eq!(cli_llm_selection(&[], None), None);
        assert_eq!(cli_llm_selection(&[], Some("default")), None);
    }

    #[test]
    fn without_profiles_an_explicit_profile_name_is_not_swapped_for_the_llm_section() {
        let config = filar_core::Config {
            llm: filar_core::LlmConfig {
                model: "m".into(),
                api_base_url: "u".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let selected = cli_llm_selection(&config.llm_profiles, Some("deepseek"));
        assert_eq!(selected.as_deref(), Some("deepseek"));
        let msg = config
            .select_llm(selected.as_deref())
            .expect_err("unknown profile")
            .to_string();
        assert!(msg.contains("'deepseek' not found"), "{msg}");
    }

    // ── TUI profiles with only the [llm] section (#675) ────────────────

    use super::tui_profiles;

    fn llm_section() -> filar_core::LlmConfig {
        filar_core::LlmConfig {
            model: "qwen".into(),
            api_base_url: "http://127.0.0.1:9/v1".into(),
            max_tokens: 2048,
            temperature: Some(0.2),
            top_p: Some(0.9),
            extra_body: Some(serde_json::json!({ "reasoning": { "enabled": false } })),
        }
    }

    #[test]
    fn llm_section_only_becomes_the_default_profile() {
        let config = filar_core::Config {
            llm: llm_section(),
            ..Default::default()
        };
        let default_name = resolve_startup_profile(&config.llm_profiles, None, None);
        let (startup, key_env) = config
            .select_llm(cli_llm_selection(&config.llm_profiles, None).as_deref())
            .expect("[llm] section");
        let profiles = tui_profiles(config.llm_profiles.clone(), &default_name, &startup, &key_env);

        assert_eq!(profiles.len(), 1);
        let p = &profiles[0];
        assert_eq!(p.name, "default");
        assert_eq!(p.name, default_name, "the tab's profile name resolves");
        assert_eq!(p.model, "qwen");
        assert_eq!(p.api_base_url, "http://127.0.0.1:9/v1");
        assert_eq!(p.max_tokens, 2048);
        assert_eq!(p.temperature, Some(0.2));
        assert_eq!(p.top_p, Some(0.9));
        assert_eq!(p.extra_body, startup.extra_body);
        assert_eq!(p.key_env, filar_core::config::default_llm_key_env());
        assert_eq!(p.compact_at_tokens, filar_core::DEFAULT_COMPACT_AT_TOKENS);
        let back: filar_core::LlmConfig = p.into();
        assert_eq!(back.model, startup.model, "a client built from it is the start-up one");
    }

    #[test]
    fn a_keyless_llm_section_stays_keyless() {
        let profiles = tui_profiles(Vec::new(), "default", &llm_section(), "");
        assert!(!profiles[0].requires_api_key());
    }

    #[test]
    fn configured_profiles_are_passed_unchanged() {
        let configured = vec![make_profile("glm"), make_profile("local")];
        let profiles = tui_profiles(configured.clone(), "glm", &llm_section(), "OTHER_KEY");
        let names: Vec<_> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["glm", "local"]);
        assert_eq!(profiles[0].model, configured[0].model, "not replaced by [llm]");
    }

    #[test]
    fn llm_section_only_still_has_no_other_profile_name() {
        let profiles = tui_profiles(Vec::new(), "default", &llm_section(), "K");
        assert!(
            !profiles.iter().any(|p| p.name == "deepseek"),
            "an unknown profile is still unknown"
        );
    }

    use super::config_with_launch_risk_scorer;

    fn risk_section(model: &str) -> filar_core::RiskScorerConfig {
        filar_core::RiskScorerConfig {
            base_url: "https://openrouter.ai/api/alpha".into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_launcher_choice_overrides_the_config_scorer() {
        let config = filar_core::Config {
            risk_scorer: Some(risk_section("from-config")),
            ..Default::default()
        };
        // Not said (CLI / old pending_launch): config.toml wins.
        let kept = config_with_launch_risk_scorer(config.clone(), None);
        assert_eq!(
            kept.active_risk_scorer().map(|r| r.model.as_str()),
            Some("from-config")
        );
        // Off: no scorer, no note.
        let off =
            config_with_launch_risk_scorer(config.clone(), Some(filar_gui::RiskScorerLaunch::Off));
        assert!(off.active_risk_scorer().is_none() && off.risk_scorer_error.is_none());
        // On: the launcher's settings.
        let on = config_with_launch_risk_scorer(
            config.clone(),
            Some(filar_gui::RiskScorerLaunch::On {
                config: risk_section("from-launcher"),
            }),
        );
        assert_eq!(
            on.active_risk_scorer().map(|r| r.model.as_str()),
            Some("from-launcher")
        );
        // On but invalid (hand-edited file): switched off with the reason.
        let bad = config_with_launch_risk_scorer(
            config,
            Some(filar_gui::RiskScorerLaunch::On {
                config: risk_section(""),
            }),
        );
        assert!(bad.active_risk_scorer().is_none());
        assert!(bad.risk_scorer_error.is_some());
    }

    // ── Secret provider chain wiring (#694) ────────────────────────────

    /// A one-provider chain over an in-memory store, standing in for the
    /// `[secret_provider]` chain in tests.
    fn chain_of(pairs: &[(&str, &str)]) -> filar_core::ChainSecretProvider {
        let store = StaticSecretProvider::new();
        for (name, value) in pairs {
            store.insert(*name, *value);
        }
        filar_core::ChainSecretProvider::new(
            vec![std::sync::Arc::new(store)],
            std::time::Duration::ZERO,
        )
        .expect("non-empty chain")
    }

    /// A provider that always fails, like a password-manager CLI that is
    /// not installed.
    struct FailingProvider;

    impl SecretProvider for FailingProvider {
        fn get(&self, _name: &str) -> filar_core::Result<String> {
            Err(filar_core::CoreError::Other("op CLI not found".into()))
        }
        fn secret_names(&self) -> Vec<String> {
            Vec::new()
        }
    }

    fn keyed_profile(name: &str, key_env: &str) -> LlmProfile {
        LlmProfile { key_env: key_env.into(), ..make_profile(name) }
    }

    /// Without a section the legacy order is unchanged: the real lookup
    /// still falls back to the environment.
    #[test]
    fn without_a_section_the_legacy_lookup_still_reads_env() {
        std::env::set_var("FILAR_TEST_694_LEGACY", "legacy-env-key");
        let sp = StaticSecretProvider::new();
        let profile = keyed_profile("legacy", "FILAR_TEST_694_LEGACY");
        assert_eq!(
            lookup_profile_api_key(&profile, &sp, false).as_deref(),
            Some("legacy-env-key")
        );
        std::env::remove_var("FILAR_TEST_694_LEGACY");
    }

    /// In chain mode the loop reads memory only: an env var with the same
    /// name is NOT consulted, a prefetched key is.
    #[test]
    fn chain_mode_reads_only_the_prefetched_memory() {
        std::env::set_var("FILAR_TEST_694_CHAIN", "env-must-not-win");
        let sp = StaticSecretProvider::new();
        let profile = keyed_profile("cloud", "FILAR_TEST_694_CHAIN");
        assert!(lookup_profile_api_key(&profile, &sp, true).is_none());
        let msg = check_profile_api_key(&profile, &sp, true).expect("missing");
        assert!(msg.contains("[secret_provider]"), "{msg}");
        sp.insert("FILAR_TEST_694_CHAIN", "chain-key");
        assert_eq!(
            lookup_profile_api_key(&profile, &sp, true).as_deref(),
            Some("chain-key")
        );
        assert!(check_profile_api_key(&profile, &sp, true).is_none());
        std::env::remove_var("FILAR_TEST_694_CHAIN");
    }

    /// The start-up prefetch brings every profile's key into memory and
    /// leaves keyless profiles and already-resolved keys alone.
    #[test]
    fn prefetch_brings_profile_keys_into_memory() {
        let chain = chain_of(&[("PREFETCH_694_A", "a-key")]);
        let sp = StaticSecretProvider::new();
        sp.insert("PREFETCH_694_B", "already-there");
        let profiles = vec![
            keyed_profile("a", "PREFETCH_694_A"),
            keyed_profile("b", "PREFETCH_694_B"),
            make_profile("keyless"),
        ];
        let notes = prefetch_profile_keys(&chain, &sp, &profiles);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(sp.get("PREFETCH_694_A").unwrap(), "a-key");
        assert_eq!(sp.get("PREFETCH_694_B").unwrap(), "already-there");
    }

    /// A provider error is a start-up note naming the profile, not a crash
    /// and not a leaked value.
    #[test]
    fn a_failing_provider_is_a_note_not_a_crash() {
        let chain = filar_core::ChainSecretProvider::new(
            vec![std::sync::Arc::new(FailingProvider)],
            std::time::Duration::ZERO,
        )
        .expect("non-empty chain");
        let sp = StaticSecretProvider::new();
        let profiles = vec![keyed_profile("broken", "MISSING_694_KEY")];
        let notes = prefetch_profile_keys(&chain, &sp, &profiles);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("broken"), "{}", notes[0]);
        assert!(notes[0].contains("not resolved"), "{}", notes[0]);
        assert!(sp.get("MISSING_694_KEY").is_err());
    }

    /// The GUI SSH password comes from the chain when one is configured.
    #[test]
    fn gui_ssh_password_comes_from_the_chain() {
        let chain = chain_of(&[("ssh_target:SSH1", "chain-pass")]);
        let conn = filar_gui::SshConnection {
            host: "10.0.0.1".into(),
            port: 22,
            user: "root".into(),
            password: String::new(),
            auth: filar_gui::SlotAuth::Password,
            key_path: None,
            slot: 0,
            alias: String::new(),
            tags: Vec::new(),
        };
        let target = resolve_gui_ssh_target(&conn, Some(&chain));
        match target.auth {
            filar_core::SshAuth::Password { password } => {
                assert_eq!(password.as_deref(), Some("chain-pass"));
            }
            other => panic!("expected Password auth, got {other:?}"),
        }
    }

    /// The risk scorer's key comes from the chain and is cached in `sp`
    /// for output masking; a miss is a note, not a crash.
    #[test]
    fn risk_scorer_key_comes_from_the_chain() {
        let chain = chain_of(&[("RS_694_KEY", "rs-chain-key")]);
        let mut rs = risk_section("scorer-model");
        rs.key_env = "RS_694_KEY".into();
        let config = filar_core::Config { risk_scorer: Some(rs), ..Default::default() };
        let sp = StaticSecretProvider::new();
        let (scorer, _, note) = build_risk_scorer_for_launch(&config, &sp, Some(&chain));
        assert!(scorer.is_some(), "note: {note:?}");
        assert!(note.is_none());
        assert_eq!(sp.get("RS_694_KEY").unwrap(), "rs-chain-key");

        // A chain that cannot resolve the key: scorer off, clear note.
        let empty = chain_of(&[]);
        let sp2 = StaticSecretProvider::new();
        let (scorer2, _, note2) = build_risk_scorer_for_launch(&config, &sp2, Some(&empty));
        assert!(scorer2.is_none());
        let note2 = note2.expect("a note");
        assert!(note2.contains("[secret_provider]"), "{note2}");
        assert!(note2.contains("RS_694_KEY"), "{note2}");
        assert!(!note2.contains("rs-chain-key"), "{note2}");
    }

    // ── Launcher secret provider choice (#695) ───────────────────────

    /// `Off` removes the section, `On` replaces it, `None` keeps the file.
    #[test]
    fn launch_secret_provider_choice_overrides_the_config_section() {
        let file_cfg = filar_core::SecretProviderConfig {
            order: vec!["env".into()],
            ..Default::default()
        };
        let config = filar_core::Config {
            secret_provider: Some(file_cfg.clone()),
            ..Default::default()
        };
        // None: an older handoff keeps config.toml's section.
        let kept = config_with_launch_secret_provider(config.clone(), None);
        assert_eq!(kept.secret_provider, Some(file_cfg));
        // Off: the legacy order returns.
        let off = config_with_launch_secret_provider(
            config.clone(),
            Some(filar_gui::SecretProviderLaunch::Off),
        );
        assert!(off.secret_provider.is_none());
        // On: the launcher's section wins.
        let launcher_cfg = filar_core::SecretProviderConfig {
            order: vec!["keyring".into(), "onepassword".into()],
            ..Default::default()
        };
        let on = config_with_launch_secret_provider(
            config,
            Some(filar_gui::SecretProviderLaunch::On { config: launcher_cfg.clone() }),
        );
        assert_eq!(on.secret_provider, Some(launcher_cfg));
    }

    /// The chain is rebuilt from the launcher's section; an invalid one is
    /// a start-up error naming the section, never a secret value.
    #[test]
    fn build_secret_chain_follows_the_section() {
        assert!(build_secret_chain(None).unwrap().is_none());
        let cfg = filar_core::SecretProviderConfig {
            order: vec!["env".into()],
            ..Default::default()
        };
        assert!(build_secret_chain(Some(&cfg)).unwrap().is_some());
        let bad = filar_core::SecretProviderConfig {
            order: vec!["vault".into()],
            ..Default::default()
        };
        let err = build_secret_chain(Some(&bad)).err().expect("invalid section").to_string();
        assert!(err.contains("[secret_provider]"), "{err}");
        assert!(err.contains("vault"), "{err}");
    }
}
