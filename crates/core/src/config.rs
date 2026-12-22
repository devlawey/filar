//! Configuration types and loading logic.
//!
//! Configuration is loaded from a TOML file ([`Config::load`]). Secrets such as
//! LLM API keys are **not** stored in the config file — they are read from
//! the environment via the [`crate::secrets`] module.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

// ---------------------------------------------------------------------------
// Top-level config
// ---------------------------------------------------------------------------

/// Root configuration object, deserialised from `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Named SSH targets the agent can connect to.
    #[serde(default)]
    pub ssh_targets: Vec<SshTarget>,

    /// Default LLM-related settings (backward compatibility).
    #[serde(default)]
    pub llm: LlmConfig,

    /// Named LLM profiles for multi-LLM support (optional).
    #[serde(default)]
    pub llm_profiles: Vec<LlmProfile>,

    /// Timeout settings (seconds).
    #[serde(default)]
    pub timeouts: TimeoutConfig,

    /// Command confirmation policy.
    #[serde(default)]
    pub confirm_mode: CommandConfirmMode,

    /// Tag-bound confirmation policies from `[[tag_policies]]` (#414). A
    /// policy may only **tighten** the effective mode of targets carrying the
    /// tag: whenever any policy matches, the floor is the strictest of the
    /// global mode and all matching policies — a tag can never open more than
    /// the global mode allows. Targets with no matching policy are unaffected.
    #[serde(default)]
    pub tag_policies: Vec<TagPolicy>,

    /// Slash-command aliases from `[[slash_aliases]]` (#727): a short name
    /// for one built-in TUI command with its arguments (`/web` →
    /// `/host web1`). Data only: an alias calls the same UI path as the
    /// command it names and nothing more.
    #[serde(default)]
    pub slash_aliases: Vec<SlashAlias>,

    /// Named host groups from `[[host_groups]]` (#418): a tag-intersection
    /// selection plus the policy, limits and LLM profile its members share.
    #[serde(default)]
    pub host_groups: Vec<HostGroup>,

    /// Directory where Ctrl+S session exports (`.md`) are written.
    /// `None` means the process working directory at startup.
    #[serde(default)]
    pub save_dir: Option<PathBuf>,

    /// When `true` (the default), an explicit Ctrl+S in the TUI also asks the
    /// session's LLM for a **runbook** — the session folded into a reusable
    /// procedure — written next to the export as `{stem}.runbook.md`. Set to
    /// `false` to keep Ctrl+S purely local: no network call, only the `.md`.
    /// The silent Explain-mode transcript save never generates runbooks,
    /// regardless of this setting (#401).
    #[serde(default = "default_save_runbook")]
    pub save_runbook: bool,

    /// Optional named LLM profile used as the command arbiter.
    /// When unset or invalid, the session profile is used instead.
    #[serde(default)]
    pub arbiter_profile: Option<String>,

    /// When `true`, run the independent command arbiter before each confirmation
    /// gate (`NeedsConfirmation`). Defaults to `true`; the arbiter only runs when
    /// a command actually needs confirmation (not in `Never` mode or allowlist
    /// auto-approve paths).
    #[serde(default = "default_arbiter_enabled")]
    pub arbiter_enabled: bool,

    /// Command safety scorer from `[risk_scorer]` (#549): a decision model
    /// that rates every command the agent proposes, 0–100 (100 = safe).
    /// Advisory only: it never touches the confirmation gate. The section is
    /// kept as written even when invalid, so saving the config does not drop
    /// it; use [`active_risk_scorer`](Self::active_risk_scorer) to get the one
    /// that may actually be used.
    #[serde(default)]
    pub risk_scorer: Option<RiskScorerConfig>,

    /// Why `[risk_scorer]` is switched off, if it is invalid.
    /// Never contains a secret — only the field that is wrong.
    #[serde(skip)]
    pub risk_scorer_error: Option<String>,

    /// Named Kubernetes clusters from `[[kube_clusters]]` (#562). A cluster
    /// shares the target namespace with [`ssh_targets`](Self::ssh_targets) and
    /// [`winrm_targets`](Self::winrm_targets): `--target` and Ctrl+O look names
    /// up in one space. Only the kubeconfig path and the context name live here
    /// — never its contents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kube_clusters: Vec<KubeCluster>,

    /// Named Windows Remote Management targets from `[[winrm_targets]]` (#707).
    /// They share the target namespace and tag-policy model with SSH and
    /// Kubernetes. Only password *sources* live here, never password values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub winrm_targets: Vec<WinrmTarget>,

    /// Named network devices from `[[net_targets]]` (#713): switches and
    /// routers with a vendor CLI. They share the target namespace and
    /// tag-policy model with the other target kinds. Only secret *sources*
    /// and secret *names* live here, never secret values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_targets: Vec<NetTarget>,

    /// Named databases from `[[db_targets]]` (#723), reached through an SSH
    /// tunnel. They share the target namespace and tag-policy model with
    /// the other target kinds. Only the password *source* lives here, never
    /// the password.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub db_targets: Vec<DbTarget>,

    /// Centralised log stores from `[[log_sources]]` (#579), queried by the
    /// agent's `query_logs` tool from any tab. Keys are referenced by name
    /// (`key_env`) only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_sources: Vec<crate::log_sources::LogSourceConfig>,

    /// Secret resolution chain from `[secret_provider]` (#690): which
    /// providers are consulted, in which order, and how long a resolved
    /// value is cached. `None` keeps the legacy resolution order
    /// (static → keyring → env). Only provider parameters live here —
    /// never a secret value.
    ///
    /// Wired into every resolution point by #694: the app builds the
    /// chain once at start-up (`ChainSecretProvider::from_config`) and
    /// resolves LLM keys, SSH passwords, key passphrases and fleet host
    /// credentials through it; synchronous chain calls happen only at
    /// start-up or in `spawn_blocking`, never in the TUI event loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_provider: Option<SecretProviderConfig>,

    /// Local command journal from `[audit]` (#699): off by default, with an
    /// optional directory, retention and writer shape. No secret lives here
    /// — the journal masks values before a line is written ([`crate::audit`]).
    #[serde(default)]
    pub audit: AuditConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ssh_targets: Vec::new(),
            llm: LlmConfig::default(),
            llm_profiles: Vec::new(),
            timeouts: TimeoutConfig::default(),
            confirm_mode: CommandConfirmMode::Allowlist,
            tag_policies: Vec::new(),
            slash_aliases: Vec::new(),
            host_groups: Vec::new(),
            save_dir: None,
            save_runbook: default_save_runbook(),
            arbiter_profile: None,
            arbiter_enabled: default_arbiter_enabled(),
            risk_scorer: None,
            risk_scorer_error: None,
            kube_clusters: Vec::new(),
            winrm_targets: Vec::new(),
            net_targets: Vec::new(),
            db_targets: Vec::new(),
            log_sources: Vec::new(),
            secret_provider: None,
            audit: AuditConfig::default(),
        }
    }
}

fn default_arbiter_enabled() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Audit journal (#699)
// ---------------------------------------------------------------------------

/// Default retention of journal files, days (#699). `0` keeps them forever.
pub const DEFAULT_AUDIT_RETENTION_DAYS: u32 = 30;

/// Default rollover size of one journal file, MiB (#699).
pub const DEFAULT_AUDIT_MAX_FILE_MB: u32 = 10;

/// `[audit]` — the local command journal (#699).
///
/// Off by default: writing every confirmed command to disk must be a
/// deliberate choice, not a surprise. No secret lives here — only the
/// directory, the retention and the writer's shape. The journal itself
/// masks secret values before a line is written ([`crate::audit`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuditConfig {
    /// Whether the journal is written at all. `false` (the default) means
    /// no collector and no files.
    pub enabled: bool,
    /// Journal directory. `None` uses the OS local data directory
    /// ([`crate::audit::default_dir`]).
    pub path: Option<PathBuf>,
    /// Delete journal files older than this many days at start-up.
    /// `0` keeps every file. The current day's file is never deleted.
    pub retention_days: u32,
    /// Rollover size of one journal file, MiB. Must be at least 1.
    pub max_file_mb: u32,
    /// Link records with a SHA-256 hash chain (#697). Off by default so
    /// existing journals keep their shape.
    pub hash_chain: bool,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: None,
            retention_days: DEFAULT_AUDIT_RETENTION_DAYS,
            max_file_mb: DEFAULT_AUDIT_MAX_FILE_MB,
            hash_chain: false,
        }
    }
}

impl AuditConfig {
    /// Validate the section, naming the offending field (#699).
    pub fn validate(&self) -> Result<()> {
        if self.max_file_mb == 0 {
            return Err(CoreError::Config(
                "audit: max_file_mb must be at least 1".into(),
            ));
        }
        if let Some(p) = &self.path {
            if p.as_os_str().is_empty() {
                return Err(CoreError::Config(
                    "audit: path must not be empty (omit it for the OS data directory)".into(),
                ));
            }
        }
        Ok(())
    }

    /// The journal directory this section points at: the explicit `path`,
    /// or the OS local data directory when unset.
    pub fn resolve_dir(&self) -> Result<PathBuf> {
        match &self.path {
            Some(p) => Ok(p.clone()),
            None => crate::audit::default_dir(),
        }
    }
}

// ---------------------------------------------------------------------------
// Command safety scorer
// ---------------------------------------------------------------------------

/// Default per-request timeout of the safety scorer, seconds.
pub const DEFAULT_RISK_SCORER_TIMEOUT_SECS: u64 = 8;

/// Default `warn_below`: a safety rating under this many percent is shown
/// as a warning (#551).
pub const DEFAULT_RISK_WARN_BELOW: u8 = 70;

/// Default `danger_below`: a safety rating under this many percent is shown
/// as dangerous (#551).
pub const DEFAULT_RISK_DANGER_BELOW: u8 = 40;

/// Largest allowed per-request timeout of the safety scorer, seconds. The
/// agent waits for in-flight ratings before it finishes, so this also bounds
/// how long a slow scorer can hold the final answer back.
pub const MAX_RISK_SCORER_TIMEOUT_SECS: u64 = 30;

/// Protocol the safety scorer speaks (`[risk_scorer].kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RiskScorerKind {
    /// A decision model behind the Decisions API (`POST {base_url}/decisions`),
    /// e.g. `typesafe/jev-1.14` on OpenRouter.
    Decisions,
    /// Any OpenAI-compatible chat model whose server returns `logprobs`
    /// (`POST {base_url}/chat/completions`): the level distribution is read
    /// from the log-probabilities of a one-token answer (#550).
    ChatLogprobs,
}

impl RiskScorerKind {
    /// Parse the `kind` value from the config.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "decisions" => Some(Self::Decisions),
            "chat-logprobs" => Some(Self::ChatLogprobs),
            _ => None,
        }
    }
}

/// `[risk_scorer]` — the model that rates how safe a proposed command is (#549).
///
/// Separate from the LLM profiles and from the arbiter: the scorer may live
/// anywhere (OpenRouter, a local server, another provider), so it has its
/// own address, model and key name. The key itself is never stored here —
/// only the name it is looked up under in the environment / OS keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskScorerConfig {
    /// Protocol: `"decisions"` (the default) or `"chat-logprobs"`.
    #[serde(default = "default_risk_kind")]
    pub kind: String,
    /// API base URL, e.g. `https://openrouter.ai/api/alpha` for the Decisions
    /// API, or `http://127.0.0.1:8080/v1` for a local chat server.
    #[serde(default)]
    pub base_url: String,
    /// Model identifier, e.g. `typesafe/jev-1.14`.
    #[serde(default)]
    pub model: String,
    /// Name of the environment variable / OS credential holding the key.
    /// Empty = the server needs no key (a local one).
    #[serde(default = "default_risk_key_env")]
    pub key_env: String,
    /// Per-request timeout, seconds.
    #[serde(default = "default_risk_timeout_secs")]
    pub timeout_secs: u64,
    /// A rating below this percentage is shown as a warning (display only).
    #[serde(default = "default_risk_warn_below")]
    pub warn_below: u8,
    /// A rating below this percentage is shown as dangerous (display only).
    #[serde(default = "default_risk_danger_below")]
    pub danger_below: u8,
}

impl Default for RiskScorerConfig {
    fn default() -> Self {
        Self {
            kind: default_risk_kind(),
            base_url: String::new(),
            model: String::new(),
            key_env: default_risk_key_env(),
            timeout_secs: DEFAULT_RISK_SCORER_TIMEOUT_SECS,
            warn_below: DEFAULT_RISK_WARN_BELOW,
            danger_below: DEFAULT_RISK_DANGER_BELOW,
        }
    }
}

fn default_risk_warn_below() -> u8 {
    DEFAULT_RISK_WARN_BELOW
}

fn default_risk_danger_below() -> u8 {
    DEFAULT_RISK_DANGER_BELOW
}

/// Default `key_env` of the safety scorer.
pub fn default_risk_key_env() -> String {
    crate::secrets::env_vars::RISK_API_KEY.to_string()
}

fn default_risk_kind() -> String {
    "decisions".to_string()
}

fn default_risk_timeout_secs() -> u64 {
    DEFAULT_RISK_SCORER_TIMEOUT_SECS
}

impl RiskScorerConfig {
    /// Check the section and return its protocol. The error names the
    /// offending field only.
    pub fn validate(&self) -> Result<RiskScorerKind> {
        let kind = RiskScorerKind::parse(&self.kind).ok_or_else(|| {
            CoreError::Config(format!(
                "[risk_scorer] unknown kind '{}' (expected \"decisions\" or \"chat-logprobs\")",
                self.kind
            ))
        })?;
        if self.model.trim().is_empty() {
            return Err(CoreError::Config("[risk_scorer] model is empty".into()));
        }
        let url = self.base_url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(CoreError::Config(
                "[risk_scorer] base_url must start with http:// or https://".into(),
            ));
        }
        if self.timeout_secs == 0 || self.timeout_secs > MAX_RISK_SCORER_TIMEOUT_SECS {
            return Err(CoreError::Config(format!(
                "[risk_scorer] timeout_secs must be between 1 and {MAX_RISK_SCORER_TIMEOUT_SECS}"
            )));
        }
        if self.warn_below > 100 || self.danger_below > self.warn_below {
            return Err(CoreError::Config(
                "[risk_scorer] need 0 <= danger_below <= warn_below <= 100".into(),
            ));
        }
        Ok(kind)
    }

    /// `(warn_below, danger_below)` for colouring ratings.
    pub fn thresholds(&self) -> (u8, u8) {
        (self.warn_below, self.danger_below)
    }
}

// ---------------------------------------------------------------------------
// Secret provider chain
// ---------------------------------------------------------------------------

/// Default lifetime of a cached secret in the chain, seconds (#690).
pub const DEFAULT_SECRET_CACHE_TTL_SECS: u64 = 300;

/// A secret source named in `[secret_provider].order` (#690).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecretProviderKind {
    /// OS credential store ([`crate::secrets::KeyringSecretProvider`]).
    Keyring,
    /// Process environment ([`crate::secrets::EnvSecretProvider`]).
    Env,
    /// 1Password CLI (`op read`, [`crate::secrets::OnePasswordProvider`]).
    OnePassword,
    /// Bitwarden CLI (`bw get`, [`crate::secrets::BitwardenProvider`]).
    Bitwarden,
    /// KeePassXC CLI (`keepassxc-cli show`, [`crate::secrets::KeePassXcProvider`]).
    KeePassXc,
}

impl SecretProviderKind {
    /// Parse a `kind` value from the config.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "keyring" => Some(Self::Keyring),
            "env" => Some(Self::Env),
            "onepassword" => Some(Self::OnePassword),
            "bitwarden" => Some(Self::Bitwarden),
            "keepassxc" => Some(Self::KeePassXc),
            _ => None,
        }
    }

    /// The config spelling of this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keyring => "keyring",
            Self::Env => "env",
            Self::OnePassword => "onepassword",
            Self::Bitwarden => "bitwarden",
            Self::KeePassXc => "keepassxc",
        }
    }
}

/// `[secret_provider]` — the ordered chain of secret sources (#690).
///
/// The first provider that returns a non-empty value wins. Only provider
/// parameters are stored here (vault/item references, entry names, a database
/// path) — a secret value never reaches `config.toml` (invariant 3).
///
/// Wired into every resolution point by #694; the GUI launcher edits the
/// section on its Secrets tab (#695).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretProviderConfig {
    /// Provider kinds in resolution order, e.g.
    /// `["keyring", "onepassword", "env"]`. Must not be empty — there is no
    /// silent fallback to env.
    #[serde(default)]
    pub order: Vec<String>,

    /// How long a resolved value is cached, seconds. `0` disables caching.
    #[serde(default = "default_secret_cache_ttl_secs")]
    pub cache_ttl_secs: u64,

    /// Parameters of the 1Password provider (`[secret_provider.onepassword]`).
    #[serde(default)]
    pub onepassword: ProviderItemsConfig,

    /// Parameters of the Bitwarden provider (`[secret_provider.bitwarden]`).
    #[serde(default)]
    pub bitwarden: ProviderItemsConfig,

    /// Parameters of the KeePassXC provider (`[secret_provider.keepassxc]`).
    #[serde(default)]
    pub keepassxc: KeePassXcProviderConfig,
}

impl Default for SecretProviderConfig {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            cache_ttl_secs: DEFAULT_SECRET_CACHE_TTL_SECS,
            onepassword: ProviderItemsConfig::default(),
            bitwarden: ProviderItemsConfig::default(),
            keepassxc: KeePassXcProviderConfig::default(),
        }
    }
}

fn default_secret_cache_ttl_secs() -> u64 {
    DEFAULT_SECRET_CACHE_TTL_SECS
}

impl SecretProviderConfig {
    /// Check the section. Errors name the offending field; an unknown kind
    /// or an empty order is rejected — never silently replaced by env.
    pub fn validate(&self) -> Result<()> {
        if self.order.is_empty() {
            return Err(CoreError::Config(
                "secret_provider.order must list at least one provider \
                 (keyring, env, onepassword, bitwarden, keepassxc)"
                    .into(),
            ));
        }
        for kind in &self.order {
            if SecretProviderKind::parse(kind).is_none() {
                return Err(CoreError::Config(format!(
                    "secret_provider.order: unknown kind '{kind}' \
                     (expected keyring, env, onepassword, bitwarden or keepassxc)"
                )));
            }
        }
        Ok(())
    }
}

/// Logical-name → provider-reference table shared by the 1Password and
/// Bitwarden providers: `op://vault/item/field` references and Bitwarden
/// item ids respectively. References are not secrets.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ProviderItemsConfig {
    /// Maps a logical name (`FILAR_LLM_API_KEY`, `ssh_target:<name>`,
    /// `ssh_key_passphrase:<name>`, `winrm_target:<name>`) to the provider's
    /// own reference.
    #[serde(default)]
    pub items: std::collections::HashMap<String, String>,
}

/// `[secret_provider.keepassxc]` — where the local KeePassXC database lives
/// and how logical names map to its entries. The database password is a
/// secret and is never stored here: `from_config` resolves it through
/// keyring → env under the logical name `FILAR_KEEPASSXC_DB_PASSWORD`, or
/// it comes from a masked startup prompt (#693).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeePassXcProviderConfig {
    /// Path to the `.kdbx` database file.
    #[serde(default)]
    pub database: Option<PathBuf>,

    /// Entry attribute to read (`keepassxc-cli show -a`), default `password`.
    #[serde(default = "default_keepassxc_attribute")]
    pub attribute: String,

    /// Maps a logical name to an entry path inside the database.
    #[serde(default)]
    pub entries: std::collections::HashMap<String, String>,
}

impl Default for KeePassXcProviderConfig {
    fn default() -> Self {
        Self {
            database: None,
            attribute: default_keepassxc_attribute(),
            entries: std::collections::HashMap::new(),
        }
    }
}

fn default_keepassxc_attribute() -> String {
    "password".to_string()
}

/// Runbook generation alongside the Ctrl+S export is on by default: the
/// export is already an explicit user action, and the feature is what the
/// second file is for. Opt-out, like the arbiter (#401).
fn default_save_runbook() -> bool {
    true
}

// ---------------------------------------------------------------------------
// SSH target
// ---------------------------------------------------------------------------

/// A named SSH connection target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshTarget {
    /// Human-readable name (e.g. `"prod-web-1"`).
    pub name: String,
    /// Remote host or IP address.
    pub host: String,
    /// SSH port (default 22).
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// Remote user name.
    pub user: String,
    /// Authentication strategy.
    #[serde(default)]
    pub auth: SshAuth,

    /// Host key verification policy (default: TOFU).
    #[serde(default)]
    pub host_key_policy: HostKeyPolicy,

    /// Free-form tags (e.g. `"prod"`, `"web"`) for grouping and policies.
    /// Empty list = no tags; omitted from serialisation when empty (#413).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

fn default_ssh_port() -> u16 {
    22
}

/// SSH authentication method.
///
/// [`Debug`] is written by hand, not derived: a derived one printed
/// [`Password::password`][Self::Password] in clear, and every type that
/// holds an [`SshTarget`] — `FleetMember`, `FleetOperation`, a launch
/// context — leaked it transitively through its own derived `Debug`. A
/// single `{target:?}` in a log line or a panic message was enough, which
/// invariant 3 of `AGENTS.md` forbids outright. Found in review of #426.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SshAuth {
    /// Use a key file from disk (e.g. `~/.ssh/id_ed25519`).
    Key {
        /// Path to the private key file.
        path: Option<PathBuf>,
        /// Passphrase of an encrypted key, filled at connect time from the OS
        /// credential store, `SSH_KEY_PASSPHRASE` or a masked prompt (#480).
        /// Never read from or written to `config.toml`.
        #[serde(skip)]
        passphrase: Option<String>,
    },
    /// Use the system SSH agent.
    #[default]
    Agent,
    /// Password-based authentication.
    Password {
        /// Password (optional — falls back to `SSH_PASSWORD` env var).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
}

/// Hand-written so a password never reaches a log, a panic message or an
/// error string. Whether one is set stays visible — that is what makes the
/// output useful for debugging — but the value itself is replaced, not
/// shortened: a prefix of a password is still a leak, so
/// [`redact`](crate::secrets::redact), which keeps four characters of a
/// *name*, is the wrong tool here.
impl fmt::Debug for SshAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key { path, passphrase } => f
                .debug_struct("Key")
                .field("path", path)
                .field("passphrase", &passphrase.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::Agent => f.write_str("Agent"),
            Self::Password { password } => f
                .debug_struct("Password")
                .field("password", &password.as_ref().map(|_| "<redacted>"))
                .finish(),
        }
    }
}

// ---------------------------------------------------------------------------
// Host key policy
// ---------------------------------------------------------------------------

/// Host key verification policy for SSH connections.
///
/// Controls how the client handles the server's public key:
/// - [`Strict`](Self::Strict): reject unknown hosts (must be in known_hosts).
/// - [`Tofu`](Self::Tofu): trust on first use — accept, record, then verify.
/// - [`AcceptNew`](Self::AcceptNew): accept new keys without recording.
///
/// There is **no** "accept everything silently" option.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostKeyPolicy {
    /// Reject unknown hosts — only accept keys already in known_hosts.
    Strict,
    /// Trust on first use: accept and record new keys, reject mismatches (default).
    #[default]
    Tofu,
    /// Accept new keys without recording, reject mismatches.
    AcceptNew,
}

// ---------------------------------------------------------------------------
// WinRM target (#707)
// ---------------------------------------------------------------------------

/// Default HTTP port of a WinRM endpoint.
pub const DEFAULT_WINRM_HTTP_PORT: u16 = 5985;
/// Default HTTPS port of a WinRM endpoint.
pub const DEFAULT_WINRM_HTTPS_PORT: u16 = 5986;
/// Default per-operation WinRM timeout, seconds.
pub const DEFAULT_WINRM_TIMEOUT_SECS: u64 = 60;

/// Network transport for a WinRM target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WinrmTransport {
    /// WSMan over HTTP. NTLM still requires message sealing; this does not
    /// authenticate the server by itself.
    #[default]
    Http,
    /// WSMan over HTTPS with mandatory certificate-chain and hostname checks.
    Https,
}

impl WinrmTransport {
    /// Conventional port for this transport when `port` is omitted.
    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => DEFAULT_WINRM_HTTP_PORT,
            Self::Https => DEFAULT_WINRM_HTTPS_PORT,
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            _ => None,
        }
    }
}

/// Authentication mechanism for a WinRM target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WinrmAuth {
    /// NTLMv2. Over HTTP, message sealing is mandatory but does not prove the
    /// server's identity.
    #[default]
    Ntlm,
    /// Kerberos, without silently falling back to NTLM.
    Kerberos,
    /// Basic authentication. Accepted only together with verified HTTPS.
    Basic,
}

impl WinrmAuth {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "ntlm" => Some(Self::Ntlm),
            "kerberos" => Some(Self::Kerberos),
            "basic" => Some(Self::Basic),
            _ => None,
        }
    }
}

/// Where a WinRM executor obtains the password. The configuration stores only
/// this selector; it has no field capable of holding the password itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WinrmPasswordSource {
    /// OS credential store entry `winrm_target:<name>`.
    #[default]
    Keyring,
    /// Process environment variable `WINRM_PASSWORD`.
    Env,
    /// The configured `[secret_provider]` chain, using logical name
    /// `winrm_target:<name>`.
    SecretProvider,
}

impl WinrmPasswordSource {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "keyring" => Some(Self::Keyring),
            "env" => Some(Self::Env),
            "secret_provider" => Some(Self::SecretProvider),
            _ => None,
        }
    }
}

/// A named WinRM connection target from `[[winrm_targets]]` (#707).
///
/// HTTPS always verifies both the certificate chain and hostname. `ca_file`
/// adds a private CA to the trusted roots; there is deliberately no option to
/// accept an arbitrary certificate. No password value is deserialised, stored,
/// serialised or exposed through `Debug` — only [`password_source`](Self::password_source)
/// selects its external source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WinrmTargetFields")]
pub struct WinrmTarget {
    /// Target name, unique across SSH, Kubernetes and WinRM targets.
    #[serde(default)]
    pub name: String,
    /// Remote Windows host or IP address.
    #[serde(default)]
    pub host: String,
    /// WinRM port. Omitted in TOML, this follows [`transport`](Self::transport):
    /// 5985 for HTTP and 5986 for HTTPS.
    pub port: u16,
    /// HTTP or HTTPS (default HTTP).
    #[serde(default)]
    pub transport: WinrmTransport,
    /// NTLM, Kerberos or Basic (default NTLM).
    #[serde(default)]
    pub auth: WinrmAuth,
    /// Remote Windows account, for example `DOMAIN\\user` or `user@domain`.
    #[serde(default)]
    pub username: String,
    /// External password source (default OS keyring). Never a password value.
    #[serde(default)]
    pub password_source: WinrmPasswordSource,
    /// Additional private CA for verified HTTPS. Invalid with plain HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// Free-form tags used by [`tag_policy_floor`], exactly like SSH and
    /// Kubernetes target tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Per-operation timeout in seconds (default 60).
    #[serde(default = "default_winrm_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_winrm_timeout_secs() -> u64 {
    DEFAULT_WINRM_TIMEOUT_SECS
}

impl Default for WinrmTarget {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            port: DEFAULT_WINRM_HTTP_PORT,
            transport: WinrmTransport::Http,
            auth: WinrmAuth::Ntlm,
            username: String::new(),
            password_source: WinrmPasswordSource::Keyring,
            ca_file: None,
            tags: Vec::new(),
            timeout_secs: DEFAULT_WINRM_TIMEOUT_SECS,
        }
    }
}

/// Raw representation used to make the default port depend on `transport` and
/// to report an unknown enum value together with its target and field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WinrmTargetFields {
    #[serde(default)]
    name: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: Option<i64>,
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password_source: Option<String>,
    #[serde(default)]
    ca_file: Option<PathBuf>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "default_winrm_timeout_secs")]
    timeout_secs: u64,
}

impl TryFrom<WinrmTargetFields> for WinrmTarget {
    type Error = String;

    fn try_from(raw: WinrmTargetFields) -> std::result::Result<Self, Self::Error> {
        let label = if raw.name.trim().is_empty() {
            "<unnamed>"
        } else {
            raw.name.as_str()
        };
        let transport_value = raw.transport.as_deref().unwrap_or("http");
        let transport = WinrmTransport::parse(transport_value).ok_or_else(|| {
            format!(
                "winrm_targets: \"{label}\": transport: unknown value \
                 \"{transport_value}\" (expected http or https)"
            )
        })?;
        let auth_value = raw.auth.as_deref().unwrap_or("ntlm");
        let auth = WinrmAuth::parse(auth_value).ok_or_else(|| {
            format!(
                "winrm_targets: \"{label}\": auth: unknown value \"{auth_value}\" \
                 (expected ntlm, kerberos or basic)"
            )
        })?;
        let source_value = raw.password_source.as_deref().unwrap_or("keyring");
        let password_source = WinrmPasswordSource::parse(source_value).ok_or_else(|| {
            format!(
                "winrm_targets: \"{label}\": password_source: unknown value \
                 \"{source_value}\" (expected keyring, env or secret_provider)"
            )
        })?;
        let port = raw
            .port
            .unwrap_or_else(|| i64::from(transport.default_port()));
        let port = u16::try_from(port).map_err(|_| {
            format!(
                "winrm_targets: \"{label}\": port: must be between 1 and 65535"
            )
        })?;
        Ok(Self {
            name: raw.name,
            host: raw.host,
            port,
            transport,
            auth,
            username: raw.username,
            password_source,
            ca_file: raw.ca_file,
            tags: raw.tags,
            timeout_secs: raw.timeout_secs,
        })
    }
}

impl WinrmTarget {
    /// Reject definitions that cannot work or would weaken authentication.
    /// Every error names the target and the offending field.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::Config(
                "winrm_targets: name must not be empty".into(),
            ));
        }
        let field_error = |field: &str, message: &str| {
            CoreError::Config(format!(
                "winrm_targets: \"{}\": {field}: {message}",
                self.name
            ))
        };
        if self.host.trim().is_empty() {
            return Err(field_error("host", "must not be empty"));
        }
        if self.host.chars().any(char::is_whitespace) {
            return Err(field_error(
                "host",
                "must be a host name or IP address without whitespace",
            ));
        }
        if self.port == 0 {
            return Err(field_error("port", "must be between 1 and 65535"));
        }
        if self.username.trim().is_empty() {
            return Err(field_error("username", "must not be empty"));
        }
        if self.auth == WinrmAuth::Basic && self.transport != WinrmTransport::Https {
            return Err(field_error(
                "auth",
                "basic requires transport = \"https\" with certificate verification",
            ));
        }
        if let Some(ca_file) = &self.ca_file {
            if ca_file.as_os_str().is_empty() {
                return Err(field_error("ca_file", "must not be empty"));
            }
            if self.transport != WinrmTransport::Https {
                return Err(field_error(
                    "ca_file",
                    "requires transport = \"https\"; it cannot enable TLS verification on HTTP",
                ));
            }
        }
        if self.timeout_secs == 0 {
            return Err(field_error("timeout_secs", "must be at least 1"));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Network device target (#713)
// ---------------------------------------------------------------------------

/// Default SSH port of a network device.
pub const DEFAULT_NET_PORT: u16 = 22;
/// Default per-command timeout of a network device, seconds.
pub const DEFAULT_NET_TIMEOUT_SECS: u64 = 60;

/// Network operating system of a [`NetTarget`]. Selects the prompt / pager
/// profile of the device; an unknown value is a load error naming the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetVendor {
    /// Cisco IOS.
    Ios,
    /// Cisco IOS-XE.
    Iosxe,
    /// Cisco NX-OS.
    Nxos,
    /// Juniper Junos.
    Junos,
    /// MikroTik RouterOS.
    Routeros,
}

impl NetVendor {
    /// Every vendor, in the order they are listed in messages.
    pub const ALL: [NetVendor; 5] = [Self::Ios, Self::Iosxe, Self::Nxos, Self::Junos, Self::Routeros];

    /// The value used in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Iosxe => "iosxe",
            Self::Nxos => "nxos",
            Self::Junos => "junos",
            Self::Routeros => "routeros",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == value)
    }
}

/// Database engine of a database target (#722). Selects the SQL dialect of
/// the gate's parser and the wire protocol of the executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbEngine {
    /// PostgreSQL.
    Postgres,
    /// MySQL or MariaDB.
    Mysql,
}

impl DbEngine {
    /// Every engine, in the order they are listed in messages.
    pub const ALL: [DbEngine; 2] = [Self::Postgres, Self::Mysql];

    /// The value used in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }
}

/// How a network device authenticates the SSH login.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetAuth {
    /// Password from [`NetTarget::password_source`] (default).
    #[default]
    Password,
    /// Private key file [`NetTarget::key_path`]; its passphrase comes from
    /// the same sources as for SSH targets, never from the config.
    Key,
    /// The system SSH agent.
    Agent,
}

impl NetAuth {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "password" => Some(Self::Password),
            "key" => Some(Self::Key),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }
}

/// Where the login password of a network device comes from. The
/// configuration stores only this selector, never the password.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetPasswordSource {
    /// OS credential store entry `net_target:<name>` (default).
    #[default]
    Keyring,
    /// Process environment variable `NET_PASSWORD`.
    Env,
    /// The configured `[secret_provider]` chain, logical name
    /// `net_target:<name>`.
    SecretProvider,
}

impl NetPasswordSource {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "keyring" => Some(Self::Keyring),
            "env" => Some(Self::Env),
            "secret_provider" => Some(Self::SecretProvider),
            _ => None,
        }
    }
}

/// A named network device from `[[net_targets]]` (#713): a switch, router
/// or firewall reached over SSH with a vendor CLI.
///
/// No secret value is deserialised, stored, serialised or exposed through
/// `Debug`: the login password is selected by
/// [`password_source`](Self::password_source), and the enable secret is
/// referenced by its *name* in [`enable_secret_name`](Self::enable_secret_name),
/// resolved through the `SecretProvider` at use. A `password`,
/// `enable_secret` or `enable_password` key in the file is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "NetTargetFields")]
pub struct NetTarget {
    /// Target name, unique across SSH, Kubernetes, WinRM and network targets.
    pub name: String,
    /// Device host name or IP address.
    pub host: String,
    /// SSH port (default 22).
    pub port: u16,
    /// Network operating system; required.
    pub vendor: NetVendor,
    /// Login user name.
    pub username: String,
    /// Login method (default password).
    pub auth: NetAuth,
    /// Password source for `auth = "password"` (default OS keyring).
    pub password_source: NetPasswordSource,
    /// Private key for `auth = "key"`; `None` uses the default key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<PathBuf>,
    /// Logical name of the enable (privileged-mode) secret in the
    /// `SecretProvider` chain — the name, never the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_secret_name: Option<String>,
    /// Free-form tags; they feed [`tag_policy_floor`] like the tags of every
    /// other target kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Per-command timeout in seconds (default 60).
    pub timeout_secs: u64,
    /// Overrides the vendor's prompt pattern for this device (a regular
    /// expression matched against the last line of output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_regex: Option<String>,
}

impl NetTarget {
    /// A target with the given name, host, vendor and user, everything else
    /// at its default.
    pub fn new(
        name: impl Into<String>,
        host: impl Into<String>,
        vendor: NetVendor,
        username: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            host: host.into(),
            port: DEFAULT_NET_PORT,
            vendor,
            username: username.into(),
            auth: NetAuth::Password,
            password_source: NetPasswordSource::Keyring,
            key_path: None,
            enable_secret_name: None,
            tags: Vec::new(),
            timeout_secs: DEFAULT_NET_TIMEOUT_SECS,
            prompt_regex: None,
        }
    }

    /// Reject definitions that cannot work. Every error names the target
    /// and the offending field.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::Config("net_targets: name must not be empty".into()));
        }
        let field_error = |field: &str, message: &str| {
            CoreError::Config(format!("net_targets: \"{}\": {field}: {message}", self.name))
        };
        if self.host.trim().is_empty() {
            return Err(field_error("host", "must not be empty"));
        }
        if self.host.chars().any(char::is_whitespace) {
            return Err(field_error("host", "must be a host name or IP address without whitespace"));
        }
        if self.port == 0 {
            return Err(field_error("port", "must be between 1 and 65535"));
        }
        if self.username.trim().is_empty() {
            return Err(field_error("username", "must not be empty"));
        }
        if let Some(path) = &self.key_path {
            if path.as_os_str().is_empty() {
                return Err(field_error("key_path", "must not be empty"));
            }
            if self.auth != NetAuth::Key {
                return Err(field_error("key_path", "is used only with auth = \"key\""));
            }
        }
        if let Some(name) = &self.enable_secret_name {
            if name.trim().is_empty() || name.chars().any(char::is_whitespace) {
                return Err(field_error(
                    "enable_secret_name",
                    "must be a secret name without whitespace (the name, not the secret)",
                ));
            }
        }
        if self.timeout_secs == 0 {
            return Err(field_error("timeout_secs", "must be at least 1"));
        }
        if let Some(pattern) = &self.prompt_regex {
            if pattern.trim().is_empty() {
                return Err(field_error("prompt_regex", "must not be empty (omit it for the vendor default)"));
            }
            if let Err(e) = regex::Regex::new(pattern) {
                return Err(field_error("prompt_regex", &format!("is not a valid regular expression: {e}")));
            }
        }
        Ok(())
    }

    /// The logical secret name of the login password for the keyring and
    /// `secret_provider` sources: `net_target:<name>`.
    pub fn password_secret_name(&self) -> String {
        format!("net_target:{}", self.name)
    }

    /// The name the login password is looked up under in its source:
    /// `NET_PASSWORD` for `env`, [`password_secret_name`](Self::password_secret_name)
    /// for the keyring and the secret-provider chain (#717).
    pub fn password_lookup_name(&self) -> String {
        match self.password_source {
            NetPasswordSource::Env => "NET_PASSWORD".into(),
            NetPasswordSource::Keyring | NetPasswordSource::SecretProvider => {
                self.password_secret_name()
            }
        }
    }

    /// The SSH connection of this device (#717): host, port, user, the
    /// login method and the tags. No secret is resolved or stored here — a
    /// password is looked up at connect time from
    /// [`password_source`](Self::password_source), a key's passphrase the
    /// way it is for SSH targets. Host keys use TOFU, the SSH default.
    pub fn ssh_target(&self) -> SshTarget {
        SshTarget {
            name: self.name.clone(),
            host: self.host.clone(),
            port: self.port,
            user: self.username.clone(),
            auth: match self.auth {
                NetAuth::Password => SshAuth::Password { password: None },
                NetAuth::Key => SshAuth::Key {
                    path: self.key_path.clone(),
                    passphrase: None,
                },
                NetAuth::Agent => SshAuth::Agent,
            },
            host_key_policy: HostKeyPolicy::default(),
            tags: self.tags.clone(),
        }
    }
}

/// Raw form, to report an unknown or missing enum value together with its
/// target and field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NetTargetFields {
    #[serde(default)]
    name: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: Option<i64>,
    #[serde(default)]
    vendor: Option<String>,
    #[serde(default)]
    username: String,
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    password_source: Option<String>,
    #[serde(default)]
    key_path: Option<PathBuf>,
    #[serde(default)]
    enable_secret_name: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    timeout_secs: Option<i64>,
    #[serde(default)]
    prompt_regex: Option<String>,
}

impl TryFrom<NetTargetFields> for NetTarget {
    type Error = String;

    fn try_from(raw: NetTargetFields) -> std::result::Result<Self, Self::Error> {
        let label = if raw.name.trim().is_empty() { "<unnamed>" } else { raw.name.as_str() };
        let vendors = NetVendor::ALL.map(NetVendor::as_str).join(", ");
        let vendor_value = raw
            .vendor
            .as_deref()
            .ok_or_else(|| format!("net_targets: \"{label}\": vendor: required (one of {vendors})"))?;
        let vendor = NetVendor::parse(vendor_value).ok_or_else(|| {
            format!("net_targets: \"{label}\": vendor: unknown value \"{vendor_value}\" (expected one of {vendors})")
        })?;
        let auth_value = raw.auth.as_deref().unwrap_or("password");
        let auth = NetAuth::parse(auth_value).ok_or_else(|| {
            format!("net_targets: \"{label}\": auth: unknown value \"{auth_value}\" (expected password, key or agent)")
        })?;
        let source_value = raw.password_source.as_deref().unwrap_or("keyring");
        let password_source = NetPasswordSource::parse(source_value).ok_or_else(|| {
            format!(
                "net_targets: \"{label}\": password_source: unknown value \"{source_value}\" \
                 (expected keyring, env or secret_provider)"
            )
        })?;
        let port = raw.port.unwrap_or(i64::from(DEFAULT_NET_PORT));
        let port = u16::try_from(port)
            .map_err(|_| format!("net_targets: \"{label}\": port: must be between 1 and 65535"))?;
        // Signed in the raw form so a negative value is reported with the
        // target's name instead of a bare TOML type error.
        let timeout_secs = match raw.timeout_secs {
            None => DEFAULT_NET_TIMEOUT_SECS,
            Some(t) => u64::try_from(t)
                .ok()
                .filter(|t| *t > 0)
                .ok_or_else(|| format!("net_targets: \"{label}\": timeout_secs: must be at least 1"))?,
        };
        Ok(Self {
            name: raw.name,
            host: raw.host,
            port,
            vendor,
            username: raw.username,
            auth,
            password_source,
            key_path: raw.key_path,
            enable_secret_name: raw.enable_secret_name,
            tags: raw.tags,
            timeout_secs,
            prompt_regex: raw.prompt_regex,
        })
    }
}

// ---------------------------------------------------------------------------
// LLM config
// ---------------------------------------------------------------------------

/// LLM service configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    /// Model identifier (e.g. `"deepseek-chat"`). Empty when no `[llm]`
    /// section is configured.
    pub model: String,
    /// Base URL of the OpenAI-compatible API (e.g.
    /// `"https://api.deepseek.com/v1"`).
    pub api_base_url: String,
    /// Maximum number of tokens to generate in a single response.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Sampling temperature (0.0–2.0). `None` = provider default.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Nucleus sampling probability (0.0–1.0, exclusive of 0). `None` = provider default.
    #[serde(default)]
    pub top_p: Option<f32>,
    /// Arbitrary extra fields merged into the JSON request body.
    ///
    /// Keys `model`, `messages`, `tools`, `stream` are protected and
    /// ignored (with a warning) if present in `extra_body`.
    #[serde(default)]
    pub extra_body: Option<serde_json::Value>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            // No built-in provider: without `[llm]` or `[[llm_profiles]]` the
            // LLM is simply not configured (#490).
            model: String::new(),
            api_base_url: String::new(),
            max_tokens: default_max_tokens(),
            temperature: None,
            top_p: None,
            extra_body: None,
        }
    }
}

impl LlmConfig {
    /// Validate parameter ranges.
    ///
    /// Returns an error if `temperature` or `top_p` are outside their
    /// valid ranges.
    pub fn validate(&self) -> Result<()> {
        if let Some(t) = self.temperature {
            if !(0.0..=2.0).contains(&t) {
                return Err(CoreError::Config(format!(
                    "temperature must be in [0.0, 2.0], got {t}"
                )));
            }
        }
        if let Some(p) = self.top_p {
            if !(p > 0.0 && p <= 1.0) {
                return Err(CoreError::Config(format!(
                    "top_p must be in (0.0, 1.0], got {p}"
                )));
            }
        }
        Ok(())
    }
}

/// Default `max_tokens` for `[llm]` and `[[llm_profiles]]` — 4096 tokens.
///
/// Public so that front-ends can show the value they fall back to instead of
/// repeating the literal (see #380).
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

fn default_max_tokens() -> u32 {
    DEFAULT_MAX_TOKENS
}

// ---------------------------------------------------------------------------
// LLM profile (named, for multi-LLM support)
// ---------------------------------------------------------------------------

/// A named LLM profile with its own API key environment variable.
///
/// Profiles allow selecting between different LLM backends (e.g. DeepSeek,
/// a local Ollama) at launch time via `--llm <name>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmProfile {
    /// Human-readable name (e.g. `"deepseek"`, `"local"`).
    pub name: String,
    /// Model identifier (e.g. `"deepseek-chat"`).
    pub model: String,
    /// Base URL of the API.
    pub api_base_url: String,
    /// Maximum number of tokens to generate.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Name of the environment variable / OS credential holding the API key
    /// (default: [`env_vars::LLM_API_KEY`](crate::secrets::env_vars::LLM_API_KEY)).
    ///
    /// An **empty** `key_env` is an explicit marker that this profile does not
    /// require a key (local / air-gapped OpenAI-compatible servers such as
    /// ollama). A non-empty `key_env` whose secret is missing is still an error.
    #[serde(default = "default_llm_key_env")]
    pub key_env: String,
    /// Sampling temperature (0.0–2.0). `None` = provider default.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Nucleus sampling probability (0.0–1.0, exclusive of 0). `None` = provider default.
    #[serde(default)]
    pub top_p: Option<f32>,
    /// Arbitrary extra fields merged into the JSON request body.
    #[serde(default)]
    pub extra_body: Option<serde_json::Value>,
    /// Prompt-token count at which the session history is compacted before the
    /// next request. `0` disables compaction for this profile.
    ///
    /// Per-profile because context windows differ: a threshold that makes
    /// sense for a 1M-token window is meaningless for 128k. This is a
    /// client-side setting and is never sent to the API.
    #[serde(default = "default_compact_at_tokens")]
    pub compact_at_tokens: u64,
}

/// Default `[[llm_profiles]].compact_at_tokens` — 200k prompt tokens.
pub const DEFAULT_COMPACT_AT_TOKENS: u64 = 200_000;

fn default_compact_at_tokens() -> u64 {
    DEFAULT_COMPACT_AT_TOKENS
}

/// The `key_env` of the `[llm]` section and of a profile that sets none.
pub fn default_llm_key_env() -> String {
    crate::secrets::env_vars::LLM_API_KEY.to_string()
}

impl LlmProfile {
    /// Whether this profile requires an API key.
    ///
    /// Empty `key_env` means keyless (local / air-gapped). Non-empty means the
    /// key must be resolved from memory, OS credential store, or the env var.
    pub fn requires_api_key(&self) -> bool {
        !self.key_env.trim().is_empty()
    }
}

impl From<&LlmProfile> for LlmConfig {
    fn from(p: &LlmProfile) -> Self {
        Self {
            model: p.model.clone(),
            api_base_url: p.api_base_url.clone(),
            max_tokens: p.max_tokens,
            temperature: p.temperature,
            top_p: p.top_p,
            extra_body: p.extra_body.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Timeouts
// ---------------------------------------------------------------------------

/// Default `[timeouts].command_secs` — 5 minutes.
///
/// Applied to SSH marker wait and local subprocess execution. Long jobs such as
/// `du`/`find` on large trees need more than the previous 120s cap.
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;

/// Timeout configuration (all values in seconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeoutConfig {
    /// Timeout for a single command executed via the transport layer.
    #[serde(default = "default_command_timeout")]
    pub command_secs: u64,
    /// Timeout for a single LLM API call.
    ///
    /// For a non-streaming call this bounds the whole request. For a streaming
    /// reply it bounds the connect phase and the pause between chunks, not the
    /// total length of the answer — a model that keeps producing tokens is
    /// never cut off.
    #[serde(default = "default_llm_timeout")]
    pub llm_secs: u64,
    /// Timeout for establishing an SSH connection.
    #[serde(default = "default_connect_timeout")]
    pub connect_secs: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            command_secs: default_command_timeout(),
            llm_secs: default_llm_timeout(),
            connect_secs: default_connect_timeout(),
        }
    }
}

fn default_command_timeout() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_SECS
}
fn default_llm_timeout() -> u64 {
    60
}
fn default_connect_timeout() -> u64 {
    15
}

impl TimeoutConfig {
    /// Reject values that would make every command fail immediately.
    pub fn validate(&self) -> Result<()> {
        if self.command_secs == 0 {
            return Err(CoreError::Config(
                "timeouts.command_secs must be greater than 0".into(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Confirmation mode
// ---------------------------------------------------------------------------

/// Controls whether the agent must ask the user before executing commands.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandConfirmMode {
    /// Every command requires explicit user approval (safest).
    Always,
    /// Read-only commands in the allowlist are auto-approved; everything else
    /// requires confirmation (default).
    #[default]
    Allowlist,
    /// No confirmation required (dangerous — use only in trusted sandboxes).
    Never,
    /// Safe mode: every command requires confirmation AND a mandatory
    /// explanation from the model. Read-only commands are NOT auto-approved.
    /// The system prompt gets a SAFE MODE block appended.
    Explain,
}

impl CommandConfirmMode {
    /// Strictness rank used by tag-policy resolution (#414):
    /// `Explain` > `Always` > `Allowlist` > `Never`.
    pub fn strictness(self) -> u8 {
        match self {
            CommandConfirmMode::Never => 0,
            CommandConfirmMode::Allowlist => 1,
            CommandConfirmMode::Always => 2,
            CommandConfirmMode::Explain => 3,
        }
    }

    /// The stricter of the two modes (#414).
    pub fn strictest(self, other: CommandConfirmMode) -> CommandConfirmMode {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

/// A slash-command alias (#727), from `[[slash_aliases]]`.
///
/// `command` is one built-in TUI command with its arguments, written as
/// typed in the palette (`/host web1`). Here only its shape is checked;
/// that it names a built-in command is checked by the TUI, which owns the
/// command list. An alias can never be text for the agent, a shell escape
/// or another alias.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlashAlias {
    /// Name typed after `/`: lowercase Latin letters, digits, `-` and `_`,
    /// starting with a letter, at most 32 characters.
    pub name: String,
    /// The command it stands for, e.g. `/host web1`.
    pub command: String,
}

impl SlashAlias {
    /// Check the name and the shape of the command.
    pub fn validate(&self) -> Result<()> {
        let name = &self.name;
        let name_ok = !name.is_empty()
            && name.len() <= 32
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !name_ok {
            return Err(CoreError::Config(format!(
                "[[slash_aliases]] name {name:?}: use lowercase Latin letters, digits, - and _, \
                 starting with a letter, at most 32 characters"
            )));
        }
        let command = self.command.trim();
        let rest = command.strip_prefix('/').unwrap_or("");
        let shape_ok = !rest.is_empty()
            && !rest.starts_with('/')
            && !rest.starts_with(char::is_whitespace)
            // On the raw value: `trim` would drop a trailing newline first
            // (#805 review).
            && !self.command.chars().any(char::is_control);
        if !shape_ok {
            return Err(CoreError::Config(format!(
                "[[slash_aliases]] {name}: command must be one slash command such as \
                 \"/host web1\", got {:?}",
                self.command
            )));
        }
        Ok(())
    }
}

/// Every alias valid on its own, and no name twice.
fn validate_slash_aliases(aliases: &[SlashAlias]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for alias in aliases {
        alias.validate()?;
        if !seen.insert(alias.name.as_str()) {
            return Err(CoreError::Config(format!(
                "[[slash_aliases]] name {:?} is used twice",
                alias.name
            )));
        }
    }
    Ok(())
}

/// A tag-bound confirmation policy (#414), from `[[tag_policies]]`.
///
/// A policy may only **tighten** `confirm_mode` for targets whose SSH,
/// Kubernetes or WinRM `tags` contain [`tag`](Self::tag) — never loosen it.
/// When no policy matches the target, no floor is applied (see
/// [`tag_policy_floor`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TagPolicy {
    /// Tag name, matched exactly against the target's tags.
    pub tag: String,
    /// Mode this tag forces (subject to the global floor).
    pub confirm_mode: CommandConfirmMode,
}

/// The confirmation-mode floor imposed by tag policies for a target with
/// `tags` (#414).
///
/// `Some(mode)` = the strictest of the global mode and every matching policy:
/// a tag can never open more than the global mode allows, and with several
/// matching policies the strictest one wins. `None` = no policy matches, so
/// there is no floor to apply.
pub fn tag_policy_floor(
    global: CommandConfirmMode,
    policies: &[TagPolicy],
    tags: &[String],
) -> Option<CommandConfirmMode> {
    let mut matching = policies
        .iter()
        .filter(|p| tags.iter().any(|t| t == &p.tag));
    let first = matching.next()?;
    Some(
        matching.fold(global.strictest(first.confirm_mode), |acc, p| {
            acc.strictest(p.confirm_mode)
        }),
    )
}

// ---------------------------------------------------------------------------
// Host groups (#418)
// ---------------------------------------------------------------------------

/// What a host group permits its members to do (#418, #701).
///
/// The default is read-only — the fleet mode is "one dialogue session with N
/// executors, read-only". An unknown value in the config is a parse error,
/// not a silently loosened policy: a typo must not turn a ban into
/// permission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostGroupPolicy {
    /// Members are read-only: write commands are refused by the transport.
    #[default]
    ReadOnly,
    /// Staged fleet write (#701): first on [`CanarySettings::canary_host`],
    /// then on the rest, each stage behind its own confirmation. SSH groups
    /// only. The policy by itself permits nothing: until the canary gate
    /// lands, the fleet stays behind the read-only transport.
    Canary,
}

impl HostGroupPolicy {
    /// The config spelling of the policy, as written in `policy = "…"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Canary => "canary",
        }
    }
}

/// One condition the canary host must meet for stage 1 to succeed (#701).
///
/// A host timeout and a cancel by the user always stop the run; they are not
/// listed here because they cannot be switched off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CanaryRequirement {
    /// The command exits with code 0. Mandatory in every list.
    ExitZero,
    /// The read-only state snapshot taken after the command matches the
    /// expectation set by the write plan.
    SnapshotMatches,
}

/// Canary settings of a `policy = "canary"` host group (#701), flattened
/// into the `[[host_groups]]` entry.
///
/// Every field is optional in the file so that a read-only group carries
/// none of them; [`HostGroup::validate`] rejects them on any other policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanarySettings {
    /// Name of the `[[ssh_targets]]` entry that receives the command first;
    /// it must be a member of the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary_host: Option<String>,
    /// What counts as a successful canary; `None` = `["exit-zero"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary_requires: Option<Vec<CanaryRequirement>>,
    /// Confirm each stage separately; `None` = `true`. `false` is rejected:
    /// every stage changes targets and must be approved on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_confirm: Option<bool>,
}

impl CanarySettings {
    /// Whether no canary field is set — the shape of a non-canary group.
    pub fn is_empty(&self) -> bool {
        self.canary_host.is_none() && self.canary_requires.is_none() && self.stage_confirm.is_none()
    }

    /// The effective success conditions: the configured list, or
    /// `[ExitZero]` when the field is absent.
    pub fn requirements(&self) -> Vec<CanaryRequirement> {
        self.canary_requires
            .clone()
            .unwrap_or_else(|| vec![CanaryRequirement::ExitZero])
    }

    /// Whether each stage needs its own confirmation (always `true` for a
    /// valid group).
    pub fn stage_confirm(&self) -> bool {
        self.stage_confirm.unwrap_or(true)
    }
}

/// Kubernetes selection for a fleet host group (#568).
///
/// With a selector, fleet entry freezes the ready pods matching it in every
/// listed cluster. Without one, each cluster/namespace pair is a member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KubeGroup {
    /// Names of entries in `[[kube_clusters]]`, in composition order.
    pub clusters: Vec<String>,
    /// Namespace shared by every member of the group.
    pub namespace: String,
    /// Optional Kubernetes label selector used to discover ready pods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

impl KubeGroup {
    fn validate(&self, group_name: &str) -> Result<()> {
        if self.clusters.is_empty() {
            return Err(CoreError::Config(format!(
                "host_groups: \"{group_name}\": kube.clusters must not be empty"
            )));
        }
        for (index, cluster) in self.clusters.iter().enumerate() {
            if cluster.trim().is_empty() {
                return Err(CoreError::Config(format!(
                    "host_groups: \"{group_name}\": kube.clusters contains an empty name"
                )));
            }
            if self.clusters[..index].contains(cluster) {
                return Err(CoreError::Config(format!(
                    "host_groups: \"{group_name}\": kube.clusters contains duplicate \"{cluster}\""
                )));
            }
        }
        if self.namespace.trim().is_empty() {
            return Err(CoreError::Config(format!(
                "host_groups: \"{group_name}\": kube.namespace must not be empty"
            )));
        }
        if self.selector.as_ref().is_some_and(|selector| selector.trim().is_empty()) {
            return Err(CoreError::Config(format!(
                "host_groups: \"{group_name}\": kube.selector must not be empty when present"
            )));
        }
        Ok(())
    }
}

/// A named selection of SSH targets or Kubernetes scopes, from `[[host_groups]]`.
///
/// The SSH selection is a tag **intersection**: a target belongs to the group
/// when **all** of [`match_tags`](Self::match_tags) are present among its
/// [`SshTarget::tags`]. An empty `match` selects nothing — deliberately not
/// the whole fleet: an unfinished rule must never widen the blast radius.
///
/// The group carries more than the selection — a policy, a parallelism
/// limit, a per-host deadline and an optional LLM profile — which is what
/// makes it a group rather than a convenience list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGroup {
    /// Human-readable group name.
    pub name: String,
    /// Tags a target must **all** carry, e.g. `match = ["work", "prod"]`.
    #[serde(default, rename = "match")]
    pub match_tags: Vec<String>,
    /// Policy the group imposes on its members (default: read-only).
    #[serde(default)]
    pub policy: HostGroupPolicy,
    /// Upper bound on executors running at the same time (default: 3).
    #[serde(default = "default_max_parallel")]
    pub max_parallel: u32,
    /// Deadline for one command on one host, in seconds (default: 30).
    #[serde(default = "default_per_host_timeout_secs")]
    pub per_host_timeout_secs: u64,
    /// Kubernetes clusters and optional pod selector; mutually exclusive with `match`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kube: Option<KubeGroup>,
    /// LLM profile for the group's dialogue; `None` = the session profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_profile: Option<String>,
    /// Canary fields (`canary_host`, `canary_requires`, `stage_confirm`),
    /// meaningful only with `policy = "canary"` (#701).
    #[serde(flatten)]
    pub canary: CanarySettings,
}

fn default_max_parallel() -> u32 {
    3
}

fn default_per_host_timeout_secs() -> u64 {
    30
}

/// Manual `Default` matching the serde defaults — a derived one would
/// give zero limits and diverge from a group parsed out of an empty
/// `[[host_groups]]` entry.
impl Default for HostGroup {
    fn default() -> Self {
        Self {
            name: String::new(),
            match_tags: Vec::new(),
            policy: HostGroupPolicy::default(),
            max_parallel: default_max_parallel(),
            per_host_timeout_secs: default_per_host_timeout_secs(),
            kube: None,
            llm_profile: None,
            canary: CanarySettings::default(),
        }
    }
}

impl HostGroup {
    /// Reject definitions that cannot mean anything (#418): an empty name or
    /// zero limits. An empty rule is deliberately allowed — it selects
    /// nobody, and the Groups tab states that explicitly.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::Config(
                "host_groups: name must not be empty".into(),
            ));
        }
        if self.max_parallel == 0 {
            return Err(CoreError::Config(format!(
                "host_groups: \"{}\": max_parallel must be greater than 0",
                self.name
            )));
        }
        if self.per_host_timeout_secs == 0 {
            return Err(CoreError::Config(format!(
                "host_groups: \"{}\": per_host_timeout_secs must be greater than 0",
                self.name
            )));
        }
        if self.kube.is_some() && !self.match_tags.is_empty() {
            return Err(CoreError::Config(format!(
                "host_groups: \"{}\": match and kube are mutually exclusive",
                self.name
            )));
        }
        if let Some(kube) = &self.kube {
            kube.validate(&self.name)?;
        }
        self.validate_canary()
    }

    /// Structural checks of the canary fields (#701). Membership of
    /// `canary_host` needs the session's target list and is checked by
    /// [`validate_canary_membership`](Self::validate_canary_membership).
    fn validate_canary(&self) -> Result<()> {
        let name = &self.name;
        if self.policy != HostGroupPolicy::Canary {
            let field = if self.canary.canary_host.is_some() {
                Some("canary_host")
            } else if self.canary.canary_requires.is_some() {
                Some("canary_requires")
            } else if self.canary.stage_confirm.is_some() {
                Some("stage_confirm")
            } else {
                None
            };
            if let Some(field) = field {
                return Err(CoreError::Config(format!(
                    "host_groups: \"{name}\": {field} is only valid with policy = \"canary\""
                )));
            }
            return Ok(());
        }
        if self.kube.is_some() {
            return Err(CoreError::Config(format!(
                "host_groups: \"{name}\": policy = \"canary\" is not supported for a kube group; \
                 cluster writes have their own confirmation gate"
            )));
        }
        if self
            .canary
            .canary_host
            .as_deref()
            .is_none_or(|host| host.trim().is_empty())
        {
            return Err(CoreError::Config(format!(
                "host_groups: \"{name}\": canary_host must not be empty with policy = \"canary\""
            )));
        }
        if let Some(requires) = &self.canary.canary_requires {
            if !requires.contains(&CanaryRequirement::ExitZero) {
                return Err(CoreError::Config(format!(
                    "host_groups: \"{name}\": canary_requires must include \"exit-zero\""
                )));
            }
            for (index, req) in requires.iter().enumerate() {
                if requires[..index].contains(req) {
                    return Err(CoreError::Config(format!(
                        "host_groups: \"{name}\": canary_requires contains a duplicate entry"
                    )));
                }
            }
        }
        if self.canary.stage_confirm == Some(false) {
            return Err(CoreError::Config(format!(
                "host_groups: \"{name}\": stage_confirm = false is not allowed; \
                 every stage of a canary write is confirmed separately"
            )));
        }
        Ok(())
    }

    /// Check that `canary_host` names a `[[ssh_targets]]` entry that is a
    /// member of this group (#701). A no-op for non-canary groups.
    pub fn validate_canary_membership(&self, targets: &[SshTarget]) -> Result<()> {
        if self.policy != HostGroupPolicy::Canary {
            return Ok(());
        }
        let Some(host) = self.canary.canary_host.as_deref() else {
            return Ok(());
        };
        let name = &self.name;
        let Some(target) = targets.iter().find(|t| t.name == host) else {
            return Err(CoreError::Config(format!(
                "host_groups: \"{name}\": canary_host \"{host}\" is not an [[ssh_targets]] entry"
            )));
        };
        if !target_matches_group(self, target) {
            return Err(CoreError::Config(format!(
                "host_groups: \"{name}\": canary_host \"{host}\" is not a member of the group \
                 (it must carry every tag in match)"
            )));
        }
        Ok(())
    }
}

/// The targets a group selects: those carrying **all** of its
/// [`match_tags`](HostGroup::match_tags) (#418).
///
/// An empty rule selects nothing — not everything. Tag comparison is exact,
/// like [`tag_policy_floor`].
pub fn select_hosts_for_group<'a>(
    group: &HostGroup,
    targets: &'a [SshTarget],
) -> Vec<&'a SshTarget> {
    targets
        .iter()
        .filter(|t| target_matches_group(group, t))
        .collect()
}

/// Whether `target` is a member of `group`: it carries **all** of the
/// group's [`match_tags`](HostGroup::match_tags).
///
/// An empty rule matches nothing — an unfinished rule must never widen the
/// blast radius (#418).
pub fn target_matches_group(group: &HostGroup, target: &SshTarget) -> bool {
    tags_match_group(group, &target.tags)
}

/// Whether a network device is a member of `group` (#718): the same tag
/// rule as [`target_matches_group`].
pub fn net_target_matches_group(group: &HostGroup, target: &NetTarget) -> bool {
    tags_match_group(group, &target.tags)
}

/// Whether a target carrying `tags` is a member of `group`: the same rule as
/// [`target_matches_group`], for targets that are not SSH hosts (#711).
fn tags_match_group(group: &HostGroup, tags: &[String]) -> bool {
    !group.match_tags.is_empty()
        && group
            .match_tags
            .iter()
            .all(|tag| tags.iter().any(|t| t == tag))
}

/// Whether a WinRM target falls under a read-only policy (#711): it carries
/// every tag of at least one [`HostGroupPolicy::ReadOnly`] or
/// [`HostGroupPolicy::Canary`] group — the rule [`is_read_only_target`]
/// applies to SSH hosts. Fleets never include WinRM targets; only this
/// transport block applies to them.
pub fn is_read_only_winrm_target(groups: &[HostGroup], target: &WinrmTarget) -> bool {
    groups.iter().any(|g| {
        matches!(g.policy, HostGroupPolicy::ReadOnly | HostGroupPolicy::Canary)
            && tags_match_group(g, &target.tags)
    })
}

/// Whether a network device falls under a read-only policy (#717): it
/// carries every tag of at least one [`HostGroupPolicy::ReadOnly`] or
/// [`HostGroupPolicy::Canary`] group — the rule SSH hosts and WinRM targets
/// follow. Its executor then gets the vendor's read-only catalog.
pub fn is_read_only_net_target(groups: &[HostGroup], target: &NetTarget) -> bool {
    groups.iter().any(|g| {
        matches!(g.policy, HostGroupPolicy::ReadOnly | HostGroupPolicy::Canary)
            && tags_match_group(g, &target.tags)
    })
}

/// Whether a database falls under a read-only policy (#724): it carries
/// every tag of at least one [`HostGroupPolicy::ReadOnly`] or
/// [`HostGroupPolicy::Canary`] group — the rule the other target kinds
/// follow. Its tab then has no writable connection.
pub fn is_read_only_db_target(groups: &[HostGroup], target: &DbTarget) -> bool {
    groups.iter().any(|g| {
        matches!(g.policy, HostGroupPolicy::ReadOnly | HostGroupPolicy::Canary)
            && tags_match_group(g, &target.tags)
    })
}

/// Check every canary group against the targets the session will actually
/// use (#701): the canary fields are well-formed and `canary_host` is an
/// SSH target that belongs to its group.
///
/// Not part of [`Config::load`] on purpose: a launch from the GUI brings
/// its own `ssh_targets` (`pending_launch.json`), so `config.toml`'s list is
/// not the composition the group is resolved against. Call this once the
/// session's targets are known, before any connection.
pub fn validate_canary_hosts(groups: &[HostGroup], targets: &[SshTarget]) -> Result<()> {
    for group in groups {
        group.validate_canary()?;
        group.validate_canary_membership(targets)?;
    }
    Ok(())
}

/// Whether `target` falls under a read-only policy: it is a member of at
/// least one [`HostGroupPolicy::ReadOnly`] or [`HostGroupPolicy::Canary`]
/// group (#419, #701).
///
/// A canary group counts as read-only here until the staged write gate
/// exists: the policy by itself must not lift the transport block its
/// members had as a read-only group. The most restrictive policy wins.
pub fn is_read_only_target(groups: &[HostGroup], target: &SshTarget) -> bool {
    groups.iter().any(|g| {
        matches!(g.policy, HostGroupPolicy::ReadOnly | HostGroupPolicy::Canary)
            && target_matches_group(g, target)
    })
}

// ---------------------------------------------------------------------------
// Kubernetes clusters (#562)
// ---------------------------------------------------------------------------

/// Default per-request timeout of Kubernetes API calls, seconds.
pub const DEFAULT_KUBE_REQUEST_TIMEOUT_SECS: u64 = 20;

/// Largest allowed per-request timeout of Kubernetes API calls, seconds.
pub const MAX_KUBE_REQUEST_TIMEOUT_SECS: u64 = 120;

fn default_kube_request_timeout_secs() -> u64 {
    DEFAULT_KUBE_REQUEST_TIMEOUT_SECS
}

/// A named Kubernetes cluster target, from `[[kube_clusters]]` (#562).
///
/// The target of a Kubernetes tab is the **cluster** (a kubeconfig context)
/// plus a namespace — pods are ephemeral and are picked inside the cluster.
/// Only the kubeconfig *path* and the context name are stored: credentials
/// stay in the user's own kubeconfig and are never copied into `config.toml`
/// (invariant 3 of `AGENTS.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KubeCluster {
    /// Target name, unique across SSH targets and clusters together.
    ///
    /// `default` (not a required field for serde) so that a missing key is
    /// reported by [`validate`](Self::validate), which names the cluster and
    /// the field, instead of a bare TOML «missing field» error.
    #[serde(default)]
    pub name: String,
    /// kubeconfig context to use. Mandatory: `current-context` is never
    /// consulted — it can be switched in another terminal, sending a command
    /// to the wrong cluster.
    #[serde(default)]
    pub context: String,
    /// Explicit kubeconfig path. `None` = `$KUBECONFIG`, then `~/.kube/config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubeconfig: Option<PathBuf>,
    /// Namespaces offered by Ctrl+O. Empty = the cluster decides; needed
    /// when RBAC is scoped per namespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
    /// Namespace to start in. Must be listed in [`namespaces`](Self::namespaces)
    /// when that list is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_namespace: Option<String>,
    /// Per-request Kubernetes API timeout, seconds (1–120, default 20).
    #[serde(default = "default_kube_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// Free-form tags, exactly like [`SshTarget::tags`]: they feed
    /// [`tag_policy_floor`] and the safety rating.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// ConfigMaps exempt from secret redaction (#573), as `namespace/name`.
    /// Empty = everything is redacted; an entry is an explicit opt-out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reveal_configmaps: Vec<String>,
    /// Literal pod environment values exempt from redaction (#573), as
    /// `namespace/pod/VARIABLE`. Revealed values are visibly marked in output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reveal_env: Vec<String>,
    /// Images allowed for an ephemeral debug container (#576), e.g.
    /// `["busybox:1.37"]`. Empty = the action is unavailable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub debug_images: Vec<String>,
    /// Pod ports `pod_http_get` may reach besides those declared in the
    /// container spec (#578), e.g. `[8080, 6060]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostic_ports: Vec<u16>,
}

/// Manual `Default` matching the serde defaults — a derived one would give
/// a zero timeout and diverge from a parsed `[[kube_clusters]]` entry.
impl Default for KubeCluster {
    fn default() -> Self {
        Self {
            name: String::new(),
            context: String::new(),
            kubeconfig: None,
            namespaces: Vec::new(),
            default_namespace: None,
            request_timeout_secs: default_kube_request_timeout_secs(),
            tags: Vec::new(),
            reveal_configmaps: Vec::new(),
            reveal_env: Vec::new(),
            debug_images: Vec::new(),
            diagnostic_ports: Vec::new(),
        }
    }
}

/// Whether `s` is a valid DNS-1123 subdomain (Kubernetes object names, e.g.
/// ConfigMaps): lower-case alphanumerics, `-` and `.`, at most 253 characters,
/// starting and ending with an alphanumeric. Dots are legal here — unlike in
/// a namespace — and names may be longer than 63 characters.
fn is_dns1123_subdomain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// Whether `s` is a valid DNS-1123 label (the Kubernetes namespace / object
/// name rules): lower-case alphanumerics and `-`, at most 63 characters,
/// starting and ending with an alphanumeric.
fn is_dns1123_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// Whether `s` is a conventional environment variable identifier.
fn is_environment_variable_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl KubeCluster {
    /// Reject definitions that cannot work or would surprise (#562). Every
    /// error names the cluster and the offending field.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::Config(
                "kube_clusters: name must not be empty".into(),
            ));
        }
        if self.context.trim().is_empty() {
            return Err(CoreError::Config(format!(
                "kube_clusters: \"{}\": context must not be empty \
                 (current-context is never used)",
                self.name
            )));
        }
        for ns in &self.namespaces {
            if !is_dns1123_label(ns) {
                return Err(CoreError::Config(format!(
                    "kube_clusters: \"{}\": namespaces: \"{ns}\" is not a valid \
                     DNS-1123 label (lower-case alphanumerics and '-', max 63 chars)",
                    self.name
                )));
            }
        }
        if let Some(default) = &self.default_namespace {
            if !is_dns1123_label(default) {
                return Err(CoreError::Config(format!(
                    "kube_clusters: \"{}\": default_namespace \"{default}\" is not \
                     a valid DNS-1123 label",
                    self.name
                )));
            }
            if !self.namespaces.is_empty() && !self.namespaces.iter().any(|ns| ns == default) {
                return Err(CoreError::Config(format!(
                    "kube_clusters: \"{}\": default_namespace \"{default}\" is not \
                     listed in namespaces",
                    self.name
                )));
            }
        }
        if self.request_timeout_secs == 0 || self.request_timeout_secs > MAX_KUBE_REQUEST_TIMEOUT_SECS
        {
            return Err(CoreError::Config(format!(
                "kube_clusters: \"{}\": request_timeout_secs must be between 1 and \
                 {MAX_KUBE_REQUEST_TIMEOUT_SECS}",
                self.name
            )));
        }
        for cm in &self.reveal_configmaps {
            let mut parts = cm.split('/');
            let valid = match (parts.next(), parts.next(), parts.next()) {
                (Some(ns), Some(name), None) => {
                    is_dns1123_label(ns) && is_dns1123_subdomain(name)
                }
                _ => false,
            };
            if !valid {
                return Err(CoreError::Config(format!(
                    "kube_clusters: \"{}\": reveal_configmaps entry \"{cm}\" must be \
                     \"<namespace>/<name>\" with exactly one '/', a DNS-1123 label \
                     namespace and a DNS-1123 subdomain name",
                    self.name
                )));
            }
        }
        if let Some(bad) = self
            .debug_images
            .iter()
            .find(|image| image.trim().is_empty() || image.chars().any(char::is_whitespace))
        {
            return Err(CoreError::Config(format!(
                "kube_clusters: \"{}\": debug_images entry \"{bad}\" must be an image reference without spaces",
                self.name
            )));
        }
        if self.diagnostic_ports.contains(&0) {
            return Err(CoreError::Config(format!(
                "kube_clusters: \"{}\": diagnostic_ports must be ports 1–65535",
                self.name
            )));
        }
        for entry in &self.reveal_env {
            let mut parts = entry.split('/');
            let valid = match (parts.next(), parts.next(), parts.next(), parts.next()) {
                (Some(ns), Some(pod), Some(variable), None) => {
                    is_dns1123_label(ns)
                        && is_dns1123_subdomain(pod)
                        && is_environment_variable_name(variable)
                }
                _ => false,
            };
            if !valid {
                return Err(CoreError::Config(format!(
                    "kube_clusters: \"{}\": reveal_env entry \"{entry}\" must be \
                     \"<namespace>/<pod>/<VARIABLE>\" with DNS-1123 object names and \
                     a valid environment variable name",
                    self.name
                )));
            }
        }
        Ok(())
    }

    /// One-line description of the target for the agent (#562), e.g.
    /// `Kubernetes cluster prod-eu (context prod-eu, namespace shop, tags: prod, k8s)`.
    ///
    /// `namespace` is the namespace actually selected in the tab; when it is
    /// `None`, [`default_namespace`](Self::default_namespace) is used, falling
    /// back to Kubernetes' own `default`.
    pub fn describe(&self, namespace: Option<&str>) -> String {
        let ns = namespace
            .or(self.default_namespace.as_deref())
            .unwrap_or("default");
        let tags = if self.tags.is_empty() {
            "-".to_string()
        } else {
            self.tags.join(", ")
        };
        format!(
            "Kubernetes cluster {} (context {}, namespace {}, tags: {})",
            self.name, self.context, ns, tags
        )
    }

    /// One-line description of a pod shell in this cluster for the agent
    /// (#563), e.g.
    /// `Kubernetes pod shop/web-7f9c (container main, cluster prod-eu, tags: prod)`.
    pub fn describe_pod(&self, namespace: &str, pod: &str, container: &str) -> String {
        let tags = if self.tags.is_empty() {
            "-".to_string()
        } else {
            self.tags.join(", ")
        };
        format!(
            "Kubernetes pod {namespace}/{pod} (container {container}, cluster {}, tags: {tags})",
            self.name
        )
    }
}

// ---------------------------------------------------------------------------
// Database targets (#723)
// ---------------------------------------------------------------------------

/// Default PostgreSQL port.
pub const DEFAULT_POSTGRES_PORT: u16 = 5432;
/// Default MySQL/MariaDB port.
pub const DEFAULT_MYSQL_PORT: u16 = 3306;
/// Default statement timeout of a database target, in seconds.
pub const DEFAULT_DB_TIMEOUT_SECS: u64 = 30;
/// Default cap on rows kept from one query.
pub const DEFAULT_DB_MAX_ROWS: usize = 1000;
/// Default cap on the bytes of cell text kept from one query.
pub const DEFAULT_DB_MAX_BYTES: usize = 1024 * 1024;

impl DbEngine {
    /// The engine's usual port.
    pub fn default_port(self) -> u16 {
        match self {
            Self::Postgres => DEFAULT_POSTGRES_PORT,
            Self::Mysql => DEFAULT_MYSQL_PORT,
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == value)
    }
}

/// Where the password of a database target comes from. The configuration
/// stores only this selector, never the password.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbPasswordSource {
    /// OS credential store entry `db_target:<name>` (default).
    #[default]
    Keyring,
    /// Process environment variable `DB_PASSWORD`.
    Env,
    /// The configured `[secret_provider]` chain, logical name
    /// `db_target:<name>`.
    SecretProvider,
    /// No password: the server authenticates otherwise (trust, peer).
    None,
}

impl DbPasswordSource {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "keyring" => Some(Self::Keyring),
            "env" => Some(Self::Env),
            "secret_provider" => Some(Self::SecretProvider),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// TLS mode of the connection from the SSH host to the database server.
/// The connection already runs inside the SSH tunnel; TLS additionally
/// protects the last hop and proves the server's identity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbSslMode {
    /// Certificate checked against the database host name and a trusted
    /// root (default).
    #[default]
    VerifyFull,
    /// No TLS: the SSH tunnel is the only protection. Must be chosen
    /// explicitly.
    Disable,
}

impl DbSslMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "verify_full" => Some(Self::VerifyFull),
            "disable" => Some(Self::Disable),
            _ => None,
        }
    }
}

/// A named database from `[[db_targets]]` (#723), reached through an SSH
/// tunnel opened on one of the [`ssh_targets`](Config::ssh_targets).
///
/// No secret value is deserialised, stored, serialised or exposed through
/// `Debug`: the password is selected by
/// [`password_source`](Self::password_source) and resolved through the
/// `SecretProvider` at connect time. A `password` key in the file is
/// rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DbTargetFields")]
pub struct DbTarget {
    /// Target name, unique across every target kind.
    pub name: String,
    /// Database engine; required.
    pub engine: DbEngine,
    /// Database server host as seen from the SSH host.
    pub host: String,
    /// Database server port (default: the engine's).
    pub port: u16,
    /// Database to work in; required for PostgreSQL, optional for MySQL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Login user name.
    pub user: String,
    /// Password source (default OS keyring).
    pub password_source: DbPasswordSource,
    /// The `[[ssh_targets]]` entry the tunnel is opened through.
    pub ssh_target: String,
    /// TLS mode (default `verify_full`).
    pub ssl_mode: DbSslMode,
    /// Extra trusted CA certificates (PEM) for `verify_full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// MySQL only: allow a password with `ssl_mode = "disable"` (#721). The
    /// MySQL client reaches the tunnel through a one-shot `127.0.0.1`
    /// listener, and without TLS a local process that wins the race for it
    /// can pose as the server and obtain the password. Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_password_without_tls: bool,
    /// Free-form tags; they feed [`tag_policy_floor`] like the tags of every
    /// other target kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Statement timeout in seconds (default 30).
    pub timeout_secs: u64,
    /// Rows kept from one query (default 1000).
    pub max_rows: usize,
    /// Bytes of cell text kept from one query (default 1 MiB).
    pub max_bytes: usize,
}

impl DbTarget {
    /// A target with the given name, engine, host, user and SSH target,
    /// everything else at its default.
    pub fn new(
        name: impl Into<String>,
        engine: DbEngine,
        host: impl Into<String>,
        user: impl Into<String>,
        ssh_target: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            engine,
            host: host.into(),
            port: engine.default_port(),
            database: None,
            user: user.into(),
            password_source: DbPasswordSource::Keyring,
            ssh_target: ssh_target.into(),
            ssl_mode: DbSslMode::VerifyFull,
            ca_file: None,
            allow_password_without_tls: false,
            tags: Vec::new(),
            timeout_secs: DEFAULT_DB_TIMEOUT_SECS,
            max_rows: DEFAULT_DB_MAX_ROWS,
            max_bytes: DEFAULT_DB_MAX_BYTES,
        }
    }

    /// Reject definitions that cannot work. Every error names the target
    /// and the offending field. Whether [`ssh_target`](Self::ssh_target)
    /// exists is checked by [`Config::load`], which knows the SSH targets.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::Config("db_targets: name must not be empty".into()));
        }
        let field_error = |field: &str, message: &str| {
            CoreError::Config(format!("db_targets: \"{}\": {field}: {message}", self.name))
        };
        // The name becomes the secret name `db_target:<name>` and the
        // `--target db/<name>` argument: no whitespace in either.
        if self.name.chars().any(char::is_whitespace) {
            return Err(field_error("name", "must not contain whitespace"));
        }
        if self.host.trim().is_empty() {
            return Err(field_error("host", "must not be empty"));
        }
        if self.host.chars().any(char::is_whitespace) {
            return Err(field_error("host", "must be a host name or IP address without whitespace"));
        }
        if self.port == 0 {
            return Err(field_error("port", "must be between 1 and 65535"));
        }
        match &self.database {
            Some(db) if db.trim().is_empty() => {
                return Err(field_error("database", "must not be empty (omit it for MySQL without a default database)"));
            }
            None if self.engine == DbEngine::Postgres => {
                return Err(field_error("database", "required for engine = \"postgres\""));
            }
            _ => {}
        }
        if self.user.trim().is_empty() {
            return Err(field_error("user", "must not be empty"));
        }
        if self.ssh_target.trim().is_empty() {
            return Err(field_error("ssh_target", "required: the [[ssh_targets]] entry to tunnel through"));
        }
        if let Some(path) = &self.ca_file {
            if path.to_string_lossy().trim().is_empty() {
                return Err(field_error("ca_file", "must not be empty"));
            }
            if self.ssl_mode == DbSslMode::Disable {
                return Err(field_error("ca_file", "is used only with ssl_mode = \"verify_full\""));
            }
        }
        if self.allow_password_without_tls
            && !(self.engine == DbEngine::Mysql && self.ssl_mode == DbSslMode::Disable)
        {
            return Err(field_error(
                "allow_password_without_tls",
                "applies only to engine = \"mysql\" with ssl_mode = \"disable\"",
            ));
        }
        if self.engine == DbEngine::Mysql
            && self.ssl_mode == DbSslMode::Disable
            && self.password_source != DbPasswordSource::None
            && !self.allow_password_without_tls
        {
            return Err(field_error(
                "ssl_mode",
                "\"disable\" with a password is refused for MySQL: without TLS a local process \
                 can pose as the server on the client's 127.0.0.1 bridge and obtain the password; \
                 enable TLS on the server, or set allow_password_without_tls = true where no \
                 untrusted local process runs",
            ));
        }
        if self.timeout_secs == 0 {
            return Err(field_error("timeout_secs", "must be at least 1"));
        }
        if self.max_rows == 0 {
            return Err(field_error("max_rows", "must be at least 1"));
        }
        if self.max_bytes == 0 {
            return Err(field_error("max_bytes", "must be at least 1"));
        }
        Ok(())
    }

    /// The logical secret name of the password for the keyring and
    /// `secret_provider` sources: `db_target:<name>`.
    pub fn password_secret_name(&self) -> String {
        format!("db_target:{}", self.name)
    }

    /// The name the password is looked up under in its source: `DB_PASSWORD`
    /// for `env`, [`password_secret_name`](Self::password_secret_name) for the
    /// keyring and the secret-provider chain, `None` without a password.
    pub fn password_lookup_name(&self) -> Option<String> {
        match self.password_source {
            DbPasswordSource::Env => Some("DB_PASSWORD".into()),
            DbPasswordSource::Keyring | DbPasswordSource::SecretProvider => {
                Some(self.password_secret_name())
            }
            DbPasswordSource::None => None,
        }
    }
}

/// Raw form, to report an unknown or missing enum value together with its
/// target and field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DbTargetFields {
    #[serde(default)]
    name: String,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: Option<i64>,
    #[serde(default)]
    database: Option<String>,
    #[serde(default)]
    user: String,
    #[serde(default)]
    password_source: Option<String>,
    #[serde(default)]
    ssh_target: String,
    #[serde(default)]
    ssl_mode: Option<String>,
    #[serde(default)]
    ca_file: Option<PathBuf>,
    #[serde(default)]
    allow_password_without_tls: bool,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    timeout_secs: Option<i64>,
    #[serde(default)]
    max_rows: Option<i64>,
    #[serde(default)]
    max_bytes: Option<i64>,
}

impl TryFrom<DbTargetFields> for DbTarget {
    type Error = String;

    fn try_from(raw: DbTargetFields) -> std::result::Result<Self, Self::Error> {
        let label = if raw.name.trim().is_empty() { "<unnamed>" } else { raw.name.as_str() };
        let engines = DbEngine::ALL.map(DbEngine::as_str).join(", ");
        let engine_value = raw
            .engine
            .as_deref()
            .ok_or_else(|| format!("db_targets: \"{label}\": engine: required (one of {engines})"))?;
        let engine = DbEngine::parse(engine_value).ok_or_else(|| {
            format!("db_targets: \"{label}\": engine: unknown value \"{engine_value}\" (expected one of {engines})")
        })?;
        let source_value = raw.password_source.as_deref().unwrap_or("keyring");
        let password_source = DbPasswordSource::parse(source_value).ok_or_else(|| {
            format!(
                "db_targets: \"{label}\": password_source: unknown value \"{source_value}\" \
                 (expected keyring, env, secret_provider or none)"
            )
        })?;
        let ssl_value = raw.ssl_mode.as_deref().unwrap_or("verify_full");
        let ssl_mode = DbSslMode::parse(ssl_value).ok_or_else(|| {
            format!(
                "db_targets: \"{label}\": ssl_mode: unknown value \"{ssl_value}\" \
                 (expected verify_full or disable)"
            )
        })?;
        let port = raw.port.unwrap_or(i64::from(engine.default_port()));
        let port = u16::try_from(port)
            .map_err(|_| format!("db_targets: \"{label}\": port: must be between 1 and 65535"))?;
        // Signed in the raw form so a negative value is reported with the
        // target's name instead of a bare TOML type error.
        let positive = |field: &str, value: Option<i64>, default: u64| -> std::result::Result<u64, String> {
            match value {
                None => Ok(default),
                Some(v) => u64::try_from(v)
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| format!("db_targets: \"{label}\": {field}: must be at least 1")),
            }
        };
        let timeout_secs = positive("timeout_secs", raw.timeout_secs, DEFAULT_DB_TIMEOUT_SECS)?;
        let to_usize = |field: &str, v: u64| {
            usize::try_from(v).map_err(|_| format!("db_targets: \"{label}\": {field}: too large"))
        };
        let max_rows = to_usize("max_rows", positive("max_rows", raw.max_rows, DEFAULT_DB_MAX_ROWS as u64)?)?;
        let max_bytes =
            to_usize("max_bytes", positive("max_bytes", raw.max_bytes, DEFAULT_DB_MAX_BYTES as u64)?)?;
        Ok(Self {
            name: raw.name,
            engine,
            host: raw.host,
            port,
            database: raw.database,
            user: raw.user,
            password_source,
            ssh_target: raw.ssh_target,
            ssl_mode,
            ca_file: raw.ca_file,
            allow_password_without_tls: raw.allow_password_without_tls,
            tags: raw.tags,
            timeout_secs,
            max_rows,
            max_bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Reject a WinRM password before serde's `deny_unknown_fields` can produce a
/// TOML error quoting its source line. This structural check does not depend on
/// the wording of a serde or `toml` error and never includes the value.
fn reject_secret_values(value: &toml::Value) -> std::result::Result<(), String> {
    reject_winrm_password_values(value)?;
    reject_net_secret_values(value)?;
    reject_db_secret_values(value)
}

/// The same structural check for `[[db_targets]]` (#723): no password may
/// be written into the file.
fn reject_db_secret_values(value: &toml::Value) -> std::result::Result<(), String> {
    let Some(section) = value.get("db_targets") else {
        return Ok(());
    };
    // Any other shape fails typed parsing with an error that quotes the
    // source line — which may hold a secret. Report it without the source.
    const SHAPE: &str = "db_targets: must be an array of tables ([[db_targets]] entries)";
    let targets = section.as_array().ok_or_else(|| SHAPE.to_string())?;
    for target in targets {
        let table = target.as_table().ok_or_else(|| SHAPE.to_string())?;
        for key in ["password", "passwd", "pass"] {
            if !table.contains_key(key) {
                continue;
            }
            let name = match table.get("name") {
                Some(toml::Value::String(name)) if !name.trim().is_empty() => name,
                Some(toml::Value::String(_)) | None => {
                    return Err(format!("db_targets: name must not be empty (while rejecting {key})"));
                }
                Some(_) => {
                    return Err(format!("db_targets: name must be a string (while rejecting {key})"));
                }
            };
            return Err(format!(
                "db_targets: \"{name}\": {key}: values are forbidden; \
                 use password_source = \"keyring\", \"env\", \"secret_provider\" or \"none\""
            ));
        }
    }
    Ok(())
}

/// The same structural check for `[[net_targets]]` (#713): neither a login
/// password nor an enable secret may be written into the file.
fn reject_net_secret_values(value: &toml::Value) -> std::result::Result<(), String> {
    let Some(section) = value.get("net_targets") else {
        return Ok(());
    };
    // Any other shape fails typed parsing with an error that quotes the
    // source line — which may hold a secret. Report it without the source.
    const SHAPE: &str = "net_targets: must be an array of tables ([[net_targets]] entries)";
    let targets = section.as_array().ok_or_else(|| SHAPE.to_string())?;
    for target in targets {
        let table = target.as_table().ok_or_else(|| SHAPE.to_string())?;
        for key in ["password", "enable_secret", "enable_password"] {
            if !table.contains_key(key) {
                continue;
            }
            let name = table
                .get("name")
                .and_then(toml::Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    format!("net_targets: name must not be empty (while rejecting {key})")
                })?;
            let hint = if key == "password" {
                "use password_source = \"keyring\", \"env\" or \"secret_provider\""
            } else {
                "use enable_secret_name with the secret's name in the secret provider"
            };
            return Err(format!(
                "net_targets: \"{name}\": {key}: values are forbidden; {hint}"
            ));
        }
    }
    Ok(())
}

fn reject_winrm_password_values(value: &toml::Value) -> std::result::Result<(), String> {
    let Some(targets) = value.get("winrm_targets").and_then(toml::Value::as_array) else {
        return Ok(());
    };
    for target in targets {
        let Some(table) = target.as_table() else {
            continue;
        };
        if table.contains_key("password") {
            let name = table
                .get("name")
                .and_then(toml::Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    "winrm_targets: name must not be empty (while rejecting password)"
                        .to_string()
                })?;
            return Err(format!(
                "winrm_targets: \"{name}\": password: values are forbidden; \
                 use password_source = \"keyring\", \"env\" or \"secret_provider\""
            ));
        }
    }
    Ok(())
}

/// A TOML error as its message with line and column, never with the quoted
/// source line (invariant 3): the line could hold a secret the structural
/// checks did not catch — a misspelled key (`passwrod = "…"`) or a syntax
/// error on a password line (#723 review).
fn toml_error_without_source(e: &toml::de::Error, contents: &str) -> String {
    let message = e.message().trim_end();
    match e.span() {
        Some(span) => {
            let start = span.start.min(contents.len());
            let before = &contents[..start];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
            format!("{message} at line {line}, column {column}")
        }
        None => message.to_string(),
    }
}

impl Config {
    /// Load configuration from a TOML file at `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|e| {
            CoreError::Config(format!(
                "failed to read config file {}: {e}",
                path.display()
            ))
        })?;
        // Parse generically first so a forbidden password can be rejected
        // without TOML quoting its value. The typed pass below intentionally
        // remains separate: ordinary type/serde errors keep line and column,
        // without the quoted source line (`toml_error_without_source`).
        let value: toml::Value = toml::from_str(&contents).map_err(|e| {
            CoreError::Config(format!(
                "failed to parse config file {}: {}",
                path.display(),
                toml_error_without_source(&e, &contents)
            ))
        })?;
        reject_secret_values(&value).map_err(|message| {
            CoreError::Config(format!(
                "failed to parse config file {}: {message}",
                path.display()
            ))
        })?;
        let mut cfg: Self = toml::from_str(&contents).map_err(|e| {
            CoreError::Config(format!(
                "failed to parse config file {}: {}",
                path.display(),
                toml_error_without_source(&e, &contents)
            ))
        })?;
        // Validate LLM parameter ranges.
        cfg.llm.validate()?;
        for p in &cfg.llm_profiles {
            LlmConfig::from(p).validate()?;
        }
        cfg.timeouts.validate()?;
        validate_slash_aliases(&cfg.slash_aliases)?;
        for group in &cfg.host_groups {
            group.validate()?;
        }
        for cluster in &cfg.kube_clusters {
            cluster.validate()?;
        }
        for target in &cfg.winrm_targets {
            target.validate()?;
        }
        for target in &cfg.net_targets {
            target.validate()?;
        }
        for target in &cfg.db_targets {
            target.validate()?;
        }
        cfg.validate_target_names()?;
        cfg.validate_db_tunnels()?;
        cfg.validate_log_sources()?;
        if let Some(sp) = &cfg.secret_provider {
            sp.validate()?;
        }
        cfg.audit.validate()?;
        cfg.check_risk_scorer();
        Ok(cfg)
    }

    /// Switch an invalid `[risk_scorer]` off instead of failing the whole
    /// load: the scorer is advisory, the app must start without it (#549).
    /// The reason is kept in [`risk_scorer_error`](Self::risk_scorer_error);
    /// the section itself stays, so a save writes it back unchanged.
    pub fn check_risk_scorer(&mut self) {
        self.risk_scorer_error = match &self.risk_scorer {
            Some(rs) => match rs.validate() {
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!(error = %e, "risk scorer disabled");
                    Some(e.to_string())
                }
            },
            None => None,
        };
    }

    /// The `[risk_scorer]` section to use, or `None` when there is none or
    /// it is invalid.
    pub fn active_risk_scorer(&self) -> Option<&RiskScorerConfig> {
        self.risk_scorer
            .as_ref()
            .filter(|rs| self.risk_scorer_error.is_none() && rs.validate().is_ok())
    }

    /// Resolve the effective arbiter profile name.
    ///
    /// When `arbiter_profile` is unset, returns `session_profile`. When set but
    /// not found in `profiles`, falls back to `session_profile` and returns a
    /// human-readable warning for the UI.
    pub fn resolve_arbiter_profile<'a>(
        &'a self,
        session_profile: &'a str,
        profiles: &'a [LlmProfile],
    ) -> (&'a str, Option<String>) {
        let requested = match &self.arbiter_profile {
            None => {
                return (session_profile, None);
            }
            Some(name) if name.trim().is_empty() => {
                return (session_profile, None);
            }
            Some(name) => name.as_str(),
        };

        if profiles.iter().any(|p| p.name == requested) {
            return (requested, None);
        }

        let warning = format!(
            "Arbiter profile '{requested}' not found — using session profile '{session_profile}' for command audits."
        );
        (session_profile, Some(warning))
    }

    /// Resolve the path [`load_default`][Self::load_default] would read,
    /// without reading it.
    ///
    /// Search order:
    /// 1. `FILAR_CONFIG` environment variable (explicit path)
    /// 2. `config.toml` in the current working directory (override for development)
    /// 3. `{OS data dir}/filar/config.toml` (shared system-wide config)
    /// 4. `config.toml` next to the executable
    ///
    /// `None` means no config file exists anywhere in that order, and
    /// `load_default` falls back to built-in defaults.
    ///
    /// Split out so callers that need the config *directory* — the fleet
    /// check catalog looks for `fleet_checks.toml` next to the config file
    /// (#424) — resolve the same file `load_default` would, instead of
    /// re-implementing the order and drifting from it.
    ///
    /// Only the `FILAR_CONFIG` branch returns a path that may not exist: an
    /// explicit request is honoured so the caller sees the real error
    /// (`load` reports which file it could not read) rather than a silent
    /// fallback to a different config.
    ///
    /// Deliberately silent. It is called more than once per startup — once
    /// to load the config, again to find the fleet catalog beside it — and a
    /// resolver that logs would print the same line each time. Reporting is
    /// `load_default`'s job, which runs once.
    pub fn default_path() -> Option<PathBuf> {
        // 1. FILAR_CONFIG env var.
        if let Ok(explicit) = std::env::var("FILAR_CONFIG") {
            return Some(PathBuf::from(explicit));
        }
        // 2. Current working directory (local override for development).
        if Path::new("config.toml").exists() {
            return Some(PathBuf::from("config.toml"));
        }
        // 3. App-data directory (unified config location).
        if let Ok(base) = crate::default_base_dir() {
            let app_config = base.join("filar").join("config.toml");
            if app_config.exists() {
                return Some(app_config);
            }
        }
        // 4. Next to the executable.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                let exe_config = exe_dir.join("config.toml");
                if exe_config.exists() {
                    return Some(exe_config);
                }
            }
        }
        None
    }

    /// Convenience: load from `config.toml`.
    ///
    /// Reads the file [`default_path`][Self::default_path] resolves, and
    /// falls back to built-in defaults if no file is found anywhere.
    pub fn load_default() -> Result<Self> {
        let Some(path) = Self::default_path() else {
            tracing::info!("no config.toml found, using built-in defaults");
            return Ok(Self::default());
        };
        // A local file silently outranking the one the launcher writes is the
        // single most confusing outcome of the search order (see USER_GUIDE
        // 3.3), so it is called out rather than merely logged as a path.
        if path == Path::new("config.toml") {
            if let Ok(base) = crate::default_base_dir() {
                let app_config = base.join("filar").join("config.toml");
                if app_config.exists() {
                    tracing::warn!(
                        app_data = %app_config.display(),
                        "local ./config.toml overrides app-data config"
                    );
                }
            }
        }
        tracing::info!(path = %path.display(), "loading config");
        Self::load(&path)
    }

    /// Look up an SSH target by name.
    pub fn ssh_target(&self, name: &str) -> Option<&SshTarget> {
        self.ssh_targets.iter().find(|t| t.name == name)
    }

    /// Look up a log source by name (#579).
    pub fn log_source(&self, name: &str) -> Option<&crate::log_sources::LogSourceConfig> {
        self.log_sources.iter().find(|s| s.name == name)
    }

    /// Validate every `[[log_sources]]` entry, their names (unique) and the
    /// clusters they are linked to (must exist in `[[kube_clusters]]`).
    pub fn validate_log_sources(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for source in &self.log_sources {
            source.validate()?;
            if !seen.insert(source.name.trim()) {
                return Err(CoreError::Config(format!(
                    "log_sources: duplicate name \"{}\"",
                    source.name.trim()
                )));
            }
            if let Some(cluster) = source
                .clusters
                .iter()
                .find(|c| self.kube_cluster(c.trim()).is_none())
            {
                return Err(CoreError::Config(format!(
                    "log_sources: \"{}\": clusters: \"{cluster}\" is not a [[kube_clusters]] name",
                    source.name.trim()
                )));
            }
        }
        Ok(())
    }

    /// Look up a Kubernetes cluster by name (#562).
    pub fn kube_cluster(&self, name: &str) -> Option<&KubeCluster> {
        self.kube_clusters.iter().find(|c| c.name == name)
    }

    /// Look up a WinRM target by name (#707).
    pub fn winrm_target(&self, name: &str) -> Option<&WinrmTarget> {
        self.winrm_targets.iter().find(|t| t.name == name)
    }

    /// Look up a network device by name (#713).
    pub fn net_target(&self, name: &str) -> Option<&NetTarget> {
        self.net_targets.iter().find(|t| t.name == name)
    }

    /// Look up a database target by name (#723).
    pub fn db_target(&self, name: &str) -> Option<&DbTarget> {
        self.db_targets.iter().find(|t| t.name == name)
    }

    /// Every database target must tunnel through an existing
    /// `[[ssh_targets]]` entry (#723).
    fn validate_db_tunnels(&self) -> Result<()> {
        for target in &self.db_targets {
            if !self.ssh_targets.iter().any(|t| t.name == target.ssh_target) {
                return Err(CoreError::Config(format!(
                    "db_targets: \"{}\": ssh_target: \"{}\" is not an [[ssh_targets]] entry",
                    target.name, target.ssh_target
                )));
            }
        }
        Ok(())
    }

    /// Enforce one target-name space (#562, #707, #713): `--target` and
    /// Ctrl+O resolve a name without knowing whether it is an SSH host, a
    /// cluster, a WinRM endpoint or a network device, so a name repeated
    /// anywhere is ambiguous and rejected.
    fn validate_target_names(&self) -> Result<()> {
        let mut seen: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        let all = self
            .ssh_targets
            .iter()
            .map(|t| (t.name.as_str(), "[[ssh_targets]]"))
            .chain(
                self.kube_clusters
                    .iter()
                    .map(|c| (c.name.as_str(), "[[kube_clusters]]")),
            )
            .chain(
                self.winrm_targets
                    .iter()
                    .map(|t| (t.name.as_str(), "[[winrm_targets]]")),
            )
            .chain(
                self.net_targets
                    .iter()
                    .map(|t| (t.name.as_str(), "[[net_targets]]")),
            )
            .chain(
                self.db_targets
                    .iter()
                    .map(|t| (t.name.as_str(), "[[db_targets]]")),
            );
        for (name, section) in all {
            if let Some(previous) = seen.insert(name, section) {
                return Err(CoreError::Config(format!(
                    "duplicate target name \"{name}\": used in {previous} and {section}; \
                     names are shared between SSH targets, Kubernetes clusters, WinRM targets, \
                     network targets and database targets"
                )));
            }
        }
        Ok(())
    }

    /// Select an LLM configuration by profile name.
    ///
    /// Returns `(LlmConfig, key_env)` where `key_env` is the name of the
    /// environment variable holding the API key.
    ///
    /// - `None` → the `[llm]` section with [`default_llm_key_env`]; error if
    ///   there is no `[llm]` section (no model configured).
    /// - `Some(name)` → searches `llm_profiles`; error if not found.
    pub fn select_llm(&self, name: Option<&str>) -> Result<(LlmConfig, String)> {
        match name {
            None if self.llm.model.trim().is_empty() => Err(CoreError::Config(
                "no LLM configured: add an [[llm_profiles]] entry (or an [llm] section with \
                 model and api_base_url) to config.toml, or use the GUI launcher"
                    .into(),
            )),
            None => Ok((self.llm.clone(), default_llm_key_env())),
            Some(n) => self
                .llm_profiles
                .iter()
                .find(|p| p.name == n)
                .map(|p| (LlmConfig::from(p), p.key_env.clone()))
                .ok_or_else(|| CoreError::Config(format!("LLM profile '{n}' not found"))),
        }
    }

    /// List all available LLM profile names (including the implicit default).
    pub fn llm_profile_names(&self) -> Vec<String> {
        let mut names = vec!["default".to_string()];
        names.extend(self.llm_profiles.iter().map(|p| p.name.clone()));
        names
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config_with_explain_mode() {
        let toml = r#"
confirm_mode = "explain"

[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.confirm_mode, CommandConfirmMode::Explain);
    }

    // ── Tag policies (#414) ─────────────────────────────────────

    fn policy(tag: &str, mode: CommandConfirmMode) -> TagPolicy {
        TagPolicy { tag: tag.into(), confirm_mode: mode }
    }

    #[test]
    fn tag_policy_stricter_than_global_applies() {
        // Global allowlist + a prod policy of `always`: the policy wins.
        let policies = [policy("prod", CommandConfirmMode::Always)];
        let tags = vec!["prod".to_string()];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &tags),
            Some(CommandConfirmMode::Always)
        );
    }

    #[test]
    fn tag_policy_looser_than_global_is_ignored() {
        // Global always + a `never` policy: the global mode wins — a tag can
        // never open more than the global allows.
        let policies = [policy("prod", CommandConfirmMode::Never)];
        let tags = vec!["prod".to_string()];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Always, &policies, &tags),
            Some(CommandConfirmMode::Always)
        );
    }

    #[test]
    fn several_matching_tag_policies_pick_the_strictest() {
        let policies = [
            policy("web", CommandConfirmMode::Always),
            policy("prod", CommandConfirmMode::Explain),
            policy("db", CommandConfirmMode::Never),
        ];
        let tags = vec!["web".to_string(), "prod".to_string(), "db".to_string()];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &tags),
            Some(CommandConfirmMode::Explain)
        );
    }

    #[test]
    fn no_matching_policy_has_no_floor() {
        // Targets without a matching policy keep the tab's own mode: the
        // F2 Explain toggle must stay able to move freely on them.
        let policies = [policy("prod", CommandConfirmMode::Explain)];
        let tags = vec!["test".to_string()];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &tags),
            None
        );
        assert_eq!(tag_policy_floor(CommandConfirmMode::Allowlist, &[], &tags), None);
    }

    #[test]
    fn strictest_orders_modes_and_never_loosens() {
        use CommandConfirmMode::*;
        assert_eq!(Allowlist.strictest(Always), Always);
        assert_eq!(Always.strictest(Allowlist), Always);
        assert_eq!(Explain.strictest(Never), Explain);
        assert_eq!(Never.strictest(Never), Never);
        assert!(Explain.strictness() > Always.strictness());
        assert!(Always.strictness() > Allowlist.strictness());
        assert!(Allowlist.strictness() > Never.strictness());
    }

    #[test]
    fn slash_aliases_parse_and_validate() {
        let cfg: Config = toml::from_str(
            r#"
[[slash_aliases]]
name = "web"
command = "/host web1"

[[slash_aliases]]
name = "rb"
command = "/runbook"
"#,
        )
        .unwrap();
        assert_eq!(cfg.slash_aliases.len(), 2);
        assert_eq!(cfg.slash_aliases[0].command, "/host web1");
        assert!(validate_slash_aliases(&cfg.slash_aliases).is_ok());
        let alias = |name: &str, command: &str| SlashAlias {
            name: name.into(),
            command: command.into(),
        };
        for bad in ["", "Web", "1web", "we b", "web/x", "ве"] {
            assert!(alias(bad, "/help").validate().is_err(), "name {bad:?}");
        }
        for bad in ["help", "!rm -rf /", "//etc", "/", "/ help", "/host\nweb", "rm", "/help\n", "\t/help"] {
            assert!(alias("x", bad).validate().is_err(), "command {bad:?}");
        }
        assert!(alias("web-1_a", " /host web1 ").validate().is_ok());
        let dup = [alias("a", "/help"), alias("a", "/new")];
        assert!(validate_slash_aliases(&dup).is_err());
    }

    #[test]
    fn tag_policies_parse_from_toml() {
        let toml = r#"
confirm_mode = "allowlist"

[[tag_policies]]
tag = "prod"
confirm_mode = "always"

[[tag_policies]]
tag = "db"
confirm_mode = "explain"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.tag_policies.len(), 2);
        assert_eq!(cfg.tag_policies[0].tag, "prod");
        assert_eq!(cfg.tag_policies[0].confirm_mode, CommandConfirmMode::Always);
        assert_eq!(cfg.tag_policies[1].tag, "db");
        assert_eq!(cfg.tag_policies[1].confirm_mode, CommandConfirmMode::Explain);
    }

    // ── WinRM targets (#707) ──────────────────────────────────

    fn winrm_toml(extra: &str) -> String {
        format!(
            "[[winrm_targets]]\nname = \"prod-win\"\nhost = \"win.example.com\"\n\
             username = \"DOMAIN\\\\Administrator\"\n{extra}"
        )
    }

    fn winrm_err_raw(toml: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "filar-winrm-cfg-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let err = Config::load(&path).err().map(|e| e.to_string());
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("failed to clean up {dir:?}: {e}");
        }
        err.unwrap_or_default()
    }

    fn winrm_err(extra: &str) -> String {
        winrm_err_raw(&winrm_toml(extra))
    }

    #[test]
    fn winrm_targets_absent_by_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.winrm_targets.is_empty());
        assert!(cfg.winrm_target("prod-win").is_none());
        let text = toml::to_string(&cfg).unwrap();
        assert!(!text.contains("winrm_targets"), "{text}");
    }

    #[test]
    fn winrm_target_minimal_entry_uses_transport_defaults() {
        let cfg = load_str(&winrm_toml(""));
        let target = cfg.winrm_target("prod-win").unwrap();
        assert_eq!(target.host, "win.example.com");
        assert_eq!(target.username, "DOMAIN\\Administrator");
        assert_eq!(target.port, DEFAULT_WINRM_HTTP_PORT);
        assert_eq!(target.transport, WinrmTransport::Http);
        assert_eq!(target.auth, WinrmAuth::Ntlm);
        assert_eq!(target.password_source, WinrmPasswordSource::Keyring);
        assert_eq!(target.ca_file, None);
        assert!(target.tags.is_empty());
        assert_eq!(target.timeout_secs, DEFAULT_WINRM_TIMEOUT_SECS);
        assert_eq!(
            *target,
            WinrmTarget {
                name: "prod-win".into(),
                host: "win.example.com".into(),
                username: "DOMAIN\\Administrator".into(),
                ..WinrmTarget::default()
            }
        );

        let https = load_str(&winrm_toml("transport = \"https\"\n"));
        let target = https.winrm_target("prod-win").unwrap();
        assert_eq!(target.transport, WinrmTransport::Https);
        assert_eq!(target.port, DEFAULT_WINRM_HTTPS_PORT);
    }

    #[test]
    fn winrm_target_parses_all_fields_and_feeds_tag_policies() {
        let cfg = load_str(&winrm_toml(
            "port = 8443\ntransport = \"https\"\nauth = \"basic\"\n\
             password_source = \"secret_provider\"\nca_file = \"/etc/filar/private-ca.pem\"\n\
             tags = [\"prod\", \"windows\"]\ntimeout_secs = 90\n",
        ));
        let target = cfg.winrm_target("prod-win").unwrap();
        assert_eq!(target.port, 8443);
        assert_eq!(target.transport, WinrmTransport::Https);
        assert_eq!(target.auth, WinrmAuth::Basic);
        assert_eq!(target.password_source, WinrmPasswordSource::SecretProvider);
        assert_eq!(
            target.ca_file,
            Some(PathBuf::from("/etc/filar/private-ca.pem"))
        );
        assert_eq!(target.tags, vec!["prod", "windows"]);
        assert_eq!(target.timeout_secs, 90);
        let policies = [policy("prod", CommandConfirmMode::Always)];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &target.tags),
            Some(CommandConfirmMode::Always)
        );

        let roundtrip: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(roundtrip.winrm_targets, cfg.winrm_targets);
    }

    #[test]
    fn winrm_target_validation_names_target_and_field() {
        let cases = [
            ("port = 0\n", "port"),
            ("port = -1\n", "port"),
            ("port = 70000\n", "port"),
            ("timeout_secs = 0\n", "timeout_secs"),
            ("transport = \"ftp\"\n", "transport"),
            ("auth = \"credssp\"\n", "auth"),
            ("password_source = \"literal\"\n", "password_source"),
            ("auth = \"basic\"\n", "auth"),
            ("ca_file = \"/tmp/ca.pem\"\n", "ca_file"),
            ("transport = \"https\"\nca_file = \"\"\n", "ca_file"),
        ];
        for (extra, field) in cases {
            let err = winrm_err(extra);
            assert!(err.contains("prod-win"), "{extra}: {err}");
            assert!(err.contains(field), "{extra}: {err}");
        }
        for (entry, field) in [
            ("host = \"\"", "host"),
            ("host = \"bad host\"", "host"),
            ("host = \"win.example.com\"\nusername = \"  \"", "username"),
        ] {
            let err = winrm_err_raw(&format!(
                "[[winrm_targets]]\nname = \"prod-win\"\n{entry}\n"
            ));
            assert!(err.contains("prod-win"), "{entry}: {err}");
            assert!(err.contains(field), "{entry}: {err}");
        }
        let err = winrm_err_raw(
            "[[winrm_targets]]\nhost = \"win.example.com\"\nusername = \"administrator\"\n",
        );
        assert!(err.contains("name must not be empty"), "{err}");
    }

    #[test]
    fn winrm_target_rejects_password_values_and_insecure_tls_fields() {
        let err = winrm_err("password = \"do-not-store\"");
        assert!(err.contains("failed to parse config file"), "{err}");
        assert!(err.contains("config.toml"), "{err}");
        assert!(err.contains("password"), "{err}");
        assert!(err.contains("password_source"), "{err}");
        assert!(!err.contains("do-not-store"), "{err}");

        let err = winrm_err_raw(
            "[[winrm_targets]]\nname = \"  \"\nhost = \"win.example.com\"\n\
             username = \"administrator\"\npassword = \"empty-name-secret\"\n",
        );
        assert!(err.contains("name must not be empty"), "{err}");
        assert!(!err.contains("empty-name-secret"), "{err}");

        let err = winrm_err("accept_invalid_certs = true");
        assert!(err.contains("unknown field"), "{err}");

        // Ordinary type errors keep line and column (never the source line).
        let err = winrm_err("port = \"not-a-port\"");
        assert!(err.contains("at line"), "{err}");
        assert!(err.contains("column"), "{err}");
    }

    #[test]
    fn winrm_target_serialization_and_debug_have_no_password_value() {
        let cfg = load_str(&winrm_toml("password_source = \"env\"\n"));
        let target = cfg.winrm_target("prod-win").unwrap();
        let serialized = toml::to_string(target).unwrap();
        let debug = format!("{target:?}");
        assert!(
            serialized.contains("password_source = \"env\""),
            "{serialized}"
        );
        assert!(debug.contains("password_source: Env"), "{debug}");
        assert!(!serialized.contains("password ="), "{serialized}");
        assert!(!debug.contains("password:"), "{debug}");
        // The marker cannot occur in either representation: WinrmTarget has no
        // password-value field at all, only the external source selector.
        let password_marker = "winrm-test-password-value";
        assert!(!serialized.contains(password_marker));
        assert!(!debug.contains(password_marker));
    }

    #[test]
    fn winrm_names_share_the_ssh_and_kube_namespace() {
        let base = "name = \"shared\"\nhost = \"win.example.com\"\nusername = \"admin\"\n";
        let ssh = format!(
            "[[ssh_targets]]\nname = \"shared\"\nhost = \"10.0.0.1\"\nuser = \"admin\"\n\
             [[winrm_targets]]\n{base}"
        );
        let err = winrm_err_raw(&ssh);
        assert!(err.contains("[[ssh_targets]]"), "{err}");
        assert!(err.contains("[[winrm_targets]]"), "{err}");

        let kube = format!(
            "[[kube_clusters]]\nname = \"shared\"\ncontext = \"prod\"\n\
             [[winrm_targets]]\n{base}"
        );
        let err = winrm_err_raw(&kube);
        assert!(err.contains("[[kube_clusters]]"), "{err}");
        assert!(err.contains("[[winrm_targets]]"), "{err}");

        let duplicate = format!("[[winrm_targets]]\n{base}[[winrm_targets]]\n{base}");
        let err = winrm_err_raw(&duplicate);
        assert!(err.contains("duplicate target name \"shared\""), "{err}");
    }

    // ── Network targets (#713) ────────────────────────────────

    fn net_toml(extra: &str) -> String {
        format!(
            "[[net_targets]]\nname = \"core-sw1\"\nhost = \"10.0.0.2\"\n\
             vendor = \"ios\"\nusername = \"netops\"\n{extra}"
        )
    }

    fn net_err(extra: &str) -> String {
        winrm_err_raw(&net_toml(extra))
    }

    // ── [[db_targets]] (#723) ─────────────────────────────────────────

    const DB_SSH: &str = "[[ssh_targets]]\nname = \"bastion\"\nhost = \"10.0.0.1\"\nuser = \"ops\"\n";

    fn db_toml(extra: &str) -> String {
        format!(
            "{DB_SSH}[[db_targets]]\nname = \"shop-db\"\nengine = \"postgres\"\n\
             host = \"db.internal\"\ndatabase = \"shop\"\nuser = \"app\"\n\
             ssh_target = \"bastion\"\n{extra}"
        )
    }

    fn db_err(extra: &str) -> String {
        winrm_err_raw(&db_toml(extra))
    }

    #[test]
    fn db_targets_absent_by_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.db_targets.is_empty());
        assert!(cfg.db_target("shop-db").is_none());
        let text = toml::to_string(&cfg).unwrap();
        assert!(!text.contains("db_targets"), "{text}");
    }

    #[test]
    fn db_target_defaults() {
        let cfg = load_str(&db_toml(""));
        let t = cfg.db_target("shop-db").unwrap();
        assert_eq!(t.engine, DbEngine::Postgres);
        assert_eq!(t.port, DEFAULT_POSTGRES_PORT);
        assert_eq!(t.database.as_deref(), Some("shop"));
        assert_eq!(t.password_source, DbPasswordSource::Keyring);
        assert_eq!(t.ssl_mode, DbSslMode::VerifyFull, "no insecure TLS mode by default");
        assert_eq!(t.ca_file, None);
        assert!(!t.allow_password_without_tls);
        assert_eq!(t.timeout_secs, DEFAULT_DB_TIMEOUT_SECS);
        assert_eq!(t.max_rows, DEFAULT_DB_MAX_ROWS);
        assert_eq!(t.max_bytes, DEFAULT_DB_MAX_BYTES);
        assert_eq!(t.password_lookup_name().as_deref(), Some("db_target:shop-db"));
        let my = load_str(&format!(
            "{DB_SSH}[[db_targets]]\nname = \"m\"\nengine = \"mysql\"\nhost = \"db\"\n\
             user = \"app\"\nssh_target = \"bastion\"\n"
        ));
        let m = my.db_target("m").unwrap();
        assert_eq!(m.port, DEFAULT_MYSQL_PORT);
        assert_eq!(m.database, None, "database is optional for MySQL");
        assert_eq!(DbTarget::new("x", DbEngine::Mysql, "h", "u", "bastion").port, 3306);
    }

    #[test]
    fn db_target_fields_round_trip() {
        let cfg = load_str(&db_toml(
            "port = 6432\npassword_source = \"env\"\nca_file = \"/etc/filar/db-ca.pem\"\n\
             tags = [\"prod\", \"db\"]\ntimeout_secs = 5\nmax_rows = 50\nmax_bytes = 4096\n",
        ));
        let t = cfg.db_target("shop-db").unwrap();
        assert_eq!(t.port, 6432);
        assert_eq!(t.password_lookup_name().as_deref(), Some("DB_PASSWORD"));
        assert_eq!(t.ca_file.as_deref(), Some(std::path::Path::new("/etc/filar/db-ca.pem")));
        assert_eq!(t.tags, vec!["prod", "db"]);
        assert_eq!((t.timeout_secs, t.max_rows, t.max_bytes), (5, 50, 4096));
        let text = toml::to_string(&cfg).unwrap();
        let roundtrip: Config = toml::from_str(&text).unwrap();
        assert_eq!(roundtrip.db_targets, cfg.db_targets);
        let none = load_str(&db_toml("password_source = \"none\"\n"));
        assert_eq!(none.db_target("shop-db").unwrap().password_lookup_name(), None);
    }

    #[test]
    fn db_target_validation_names_target_and_field() {
        for (extra_or_toml, field) in [
            (db_toml("").replace("engine = \"postgres\"\n", ""), "engine: required"),
            (db_toml("").replace("\"postgres\"", "\"oracle\""), "engine: unknown value \"oracle\""),
            (db_toml("").replace("host = \"db.internal\"", "host = \"\""), "host: must not be empty"),
            (db_toml("").replace("host = \"db.internal\"", "host = \"db internal\""), "host:"),
            (db_toml("port = 0\n"), "port:"),
            (db_toml("port = 70000\n"), "port:"),
            (db_toml("").replace("database = \"shop\"\n", ""), "database: required"),
            (db_toml("").replace("database = \"shop\"", "database = \" \""), "database: must not be empty"),
            (db_toml("").replace("user = \"app\"", "user = \"\""), "user: must not be empty"),
            (db_toml("").replace("ssh_target = \"bastion\"\n", ""), "ssh_target: required"),
            (db_toml("password_source = \"vault\"\n"), "password_source: unknown value"),
            (db_toml("ssl_mode = \"prefer\"\n"), "ssl_mode: unknown value \"prefer\""),
            (db_toml("ssl_mode = \"disable\"\nca_file = \"/ca.pem\"\n"), "ca_file: is used only with"),
            (db_toml("ca_file = \"\"\n"), "ca_file: must not be empty"),
            (db_toml("timeout_secs = 0\n"), "timeout_secs: must be at least 1"),
            (db_toml("timeout_secs = -5\n"), "timeout_secs: must be at least 1"),
            (db_toml("max_rows = 0\n"), "max_rows: must be at least 1"),
            (db_toml("max_bytes = 0\n"), "max_bytes: must be at least 1"),
            (db_toml("allow_password_without_tls = true\n"), "allow_password_without_tls: applies only"),
            (db_toml("sslmode = \"disable\"\n"), "unknown field"),
        ] {
            let err = winrm_err_raw(&extra_or_toml);
            assert!(err.contains(field), "expected {field:?} in: {err}");
            if !field.starts_with("unknown field") {
                assert!(err.contains("shop-db") || err.contains("<unnamed>"), "{err}");
            }
        }
        let err = winrm_err_raw(&db_toml("").replace("name = \"shop-db\"", "name = \"\""));
        assert!(err.contains("db_targets: name must not be empty"), "{err}");
        let err = winrm_err_raw(&db_toml("").replace("name = \"shop-db\"", "name = \"shop db\""));
        assert!(err.contains("db_targets: \"shop db\": name: must not contain whitespace"), "{err}");
        let err = db_err("ca_file = \"   \"\n");
        assert!(err.contains("ca_file: must not be empty"), "{err}");
    }

    #[test]
    fn db_target_must_tunnel_through_a_known_ssh_target() {
        let err = db_err("");
        assert!(err.is_empty(), "the base config loads: {err}");
        let err = winrm_err_raw(&db_toml("").replace("ssh_target = \"bastion\"", "ssh_target = \"jump\""));
        assert!(err.contains("db_targets: \"shop-db\": ssh_target: \"jump\" is not an [[ssh_targets]] entry"), "{err}");
    }

    #[test]
    fn db_target_names_share_the_target_namespace() {
        let dup_ssh = db_toml("").replace("name = \"shop-db\"", "name = \"bastion\"");
        let err = winrm_err_raw(&dup_ssh);
        assert!(err.contains("duplicate target name \"bastion\""), "{err}");
        assert!(err.contains("[[db_targets]]"), "{err}");
        let twice = format!(
            "{}[[db_targets]]\nname = \"shop-db\"\nengine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\nssh_target = \"bastion\"\n",
            db_toml("")
        );
        let err = winrm_err_raw(&twice);
        assert!(err.contains("duplicate target name \"shop-db\""), "{err}");
    }

    #[test]
    fn db_password_values_are_rejected_without_echo() {
        for key in ["password", "passwd", "pass"] {
            let err = db_err(&format!("{key} = \"hunter2-db\"\n"));
            assert!(err.contains(&format!("db_targets: \"shop-db\": {key}: values are forbidden")), "{err}");
            assert!(!err.contains("hunter2-db"), "{err}");
        }
        let err = winrm_err_raw(&db_toml("password = \"inline-db-3\"\n").replace("name = \"shop-db\"", "name = 7"));
        assert!(err.contains("db_targets: name must be a string (while rejecting password)"), "{err}");
        assert!(!err.contains("inline-db"), "{err}");
        for toml in [
            "db_targets = { name = \"x\", password = \"inline-db-1\" }\n",
            "db_targets = [\"inline-db-2\"]\n",
        ] {
            let err = winrm_err_raw(toml);
            assert!(err.contains("array of tables"), "{toml}: {err}");
            assert!(!err.contains("inline-db"), "{toml}: {err}");
        }
    }

    #[test]
    fn toml_errors_do_not_quote_the_source_line() {
        // A misspelled key passes the structural check and fails typed parsing.
        let err = db_err("passwrod = \"hunter2-typo\"\n");
        assert!(err.contains("unknown field `passwrod`"), "{err}");
        assert!(err.contains("at line 12, column 1"), "{err}");
        assert!(!err.contains("hunter2-typo"), "{err}");
        // A syntax error on a secret line fails the generic pass.
        let err = winrm_err_raw("[[db_targets]]\nname = \"x\"\npassword = \"hunter2-syntax\n");
        assert!(!err.contains("hunter2-syntax"), "{err}");
        assert!(err.contains("at line 3"), "{err}");
        // The same holds for every section.
        let err = net_err("enable_secre = \"hunter2-net\"\n");
        assert!(!err.contains("hunter2-net"), "{err}");
    }

    #[test]
    fn db_target_serialization_and_debug_have_no_secret() {
        let cfg = load_str(&db_toml("password_source = \"secret_provider\"\n"));
        let t = cfg.db_target("shop-db").unwrap();
        let serialized = toml::to_string(t).unwrap();
        let debug = format!("{t:?}");
        assert!(serialized.contains("password_source = \"secret_provider\""), "{serialized}");
        assert!(!serialized.contains("password ="), "{serialized}");
        assert!(!debug.contains("password:"), "{debug}");
    }

    #[test]
    fn mysql_without_tls_and_with_a_password_needs_an_explicit_opt_in() {
        let base = format!(
            "{DB_SSH}[[db_targets]]\nname = \"m\"\nengine = \"mysql\"\nhost = \"db\"\n\
             user = \"app\"\nssh_target = \"bastion\"\nssl_mode = \"disable\"\n"
        );
        let err = winrm_err_raw(&base);
        assert!(err.contains("db_targets: \"m\": ssl_mode: \"disable\" with a password is refused for MySQL"), "{err}");
        let cfg = load_str(&format!("{base}allow_password_without_tls = true\n"));
        assert!(cfg.db_target("m").unwrap().allow_password_without_tls);
        let cfg = load_str(&format!("{base}password_source = \"none\"\n"));
        assert_eq!(cfg.db_target("m").unwrap().ssl_mode, DbSslMode::Disable);
        // PostgreSQL connects to the tunnel stream directly: no bridge, no opt-in.
        let cfg = load_str(&db_toml("ssl_mode = \"disable\"\n"));
        assert_eq!(cfg.db_target("shop-db").unwrap().ssl_mode, DbSslMode::Disable);
    }

    #[test]
    fn db_target_in_a_read_only_group_is_read_only() {
        let mut t = DbTarget::new("shop-db", DbEngine::Postgres, "db", "app", "bastion");
        t.tags = vec!["prod".into(), "db".into()];
        let group = |tags: &[&str], policy| HostGroup {
            name: "g".into(),
            match_tags: tags.iter().map(|s| s.to_string()).collect(),
            policy,
            ..HostGroup::default()
        };
        assert!(is_read_only_db_target(&[group(&["db"], HostGroupPolicy::ReadOnly)], &t));
        assert!(!is_read_only_db_target(&[group(&["edge"], HostGroupPolicy::ReadOnly)], &t));
    }

    #[test]
    fn db_target_tags_feed_tag_policies() {
        let cfg = load_str(&db_toml("tags = [\"prod\"]\n"));
        let t = cfg.db_target("shop-db").unwrap();
        let policies = [policy("prod", CommandConfirmMode::Explain)];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &t.tags),
            Some(CommandConfirmMode::Explain)
        );
    }

    #[test]
    fn net_targets_absent_by_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.net_targets.is_empty());
        assert!(cfg.net_target("core-sw1").is_none());
        let text = toml::to_string(&cfg).unwrap();
        assert!(!text.contains("net_targets"), "{text}");
    }

    #[test]
    fn net_target_minimal_entry_uses_defaults() {
        let cfg = load_str(&net_toml(""));
        let target = cfg.net_target("core-sw1").unwrap();
        assert_eq!(
            *target,
            NetTarget::new("core-sw1", "10.0.0.2", NetVendor::Ios, "netops")
        );
        assert_eq!(target.port, DEFAULT_NET_PORT);
        assert_eq!(target.auth, NetAuth::Password);
        assert_eq!(target.password_source, NetPasswordSource::Keyring);
        assert_eq!(target.timeout_secs, DEFAULT_NET_TIMEOUT_SECS);
        assert_eq!(target.key_path, None);
        assert_eq!(target.enable_secret_name, None);
        assert_eq!(target.prompt_regex, None);
        assert!(target.tags.is_empty());
        assert_eq!(target.password_secret_name(), "net_target:core-sw1");
    }

    #[test]
    fn net_target_accepts_every_vendor() {
        for (value, vendor) in [
            ("ios", NetVendor::Ios),
            ("iosxe", NetVendor::Iosxe),
            ("nxos", NetVendor::Nxos),
            ("junos", NetVendor::Junos),
            ("routeros", NetVendor::Routeros),
        ] {
            let toml = format!(
                "[[net_targets]]\nname = \"dev\"\nhost = \"10.0.0.9\"\n\
                 vendor = \"{value}\"\nusername = \"netops\"\n"
            );
            let cfg = load_str(&toml);
            let target = cfg.net_target("dev").unwrap();
            assert_eq!(target.vendor, vendor, "{value}");
            assert_eq!(vendor.as_str(), value);
            let text = toml::to_string(&cfg).unwrap();
            assert!(text.contains(&format!("vendor = \"{value}\"")), "{text}");
        }
    }

    #[test]
    fn net_target_unknown_or_missing_vendor_names_the_field() {
        let err = winrm_err_raw(
            "[[net_targets]]\nname = \"core-sw1\"\nhost = \"10.0.0.2\"\n\
             vendor = \"eos\"\nusername = \"netops\"\n",
        );
        assert!(err.contains("core-sw1"), "{err}");
        assert!(err.contains("vendor"), "{err}");
        assert!(err.contains("eos"), "{err}");
        assert!(err.contains("ios, iosxe, nxos, junos, routeros"), "{err}");

        let err = winrm_err_raw(
            "[[net_targets]]\nname = \"core-sw1\"\nhost = \"10.0.0.2\"\nusername = \"netops\"\n",
        );
        assert!(err.contains("vendor: required"), "{err}");
    }

    #[test]
    fn net_target_parses_all_fields_and_feeds_tag_policies() {
        let cfg = load_str(&net_toml(
            "port = 2222\nauth = \"key\"\nkey_path = \"/home/netops/.ssh/id_net\"\n\
             enable_secret_name = \"core-sw1-enable\"\ntags = [\"prod\", \"core\"]\n\
             timeout_secs = 120\nprompt_regex = \"^core-sw1[>#]$\"\n",
        ));
        let target = cfg.net_target("core-sw1").unwrap();
        assert_eq!(target.port, 2222);
        assert_eq!(target.auth, NetAuth::Key);
        assert_eq!(target.key_path, Some(PathBuf::from("/home/netops/.ssh/id_net")));
        assert_eq!(target.enable_secret_name.as_deref(), Some("core-sw1-enable"));
        assert_eq!(target.tags, vec!["prod", "core"]);
        assert_eq!(target.timeout_secs, 120);
        assert_eq!(target.prompt_regex.as_deref(), Some("^core-sw1[>#]$"));
        let policies = [policy("prod", CommandConfirmMode::Always)];
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &target.tags),
            Some(CommandConfirmMode::Always)
        );
        let roundtrip: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(roundtrip.net_targets, cfg.net_targets);

        let env = load_str(&net_toml("password_source = \"env\"\n"));
        assert_eq!(env.net_target("core-sw1").unwrap().password_source, NetPasswordSource::Env);
        let agent = load_str(&net_toml("auth = \"agent\"\n"));
        assert_eq!(agent.net_target("core-sw1").unwrap().auth, NetAuth::Agent);
    }

    #[test]
    fn net_target_validation_names_target_and_field() {
        let cases = [
            ("port = 0\n", "port"),
            ("port = 70000\n", "port"),
            ("timeout_secs = 0\n", "timeout_secs"),
            ("auth = \"telnet\"\n", "auth"),
            ("password_source = \"literal\"\n", "password_source"),
            ("key_path = \"/tmp/id\"\n", "key_path"),
            ("auth = \"key\"\nkey_path = \"\"\n", "key_path"),
            ("enable_secret_name = \"\"\n", "enable_secret_name"),
            ("enable_secret_name = \"has space\"\n", "enable_secret_name"),
            ("prompt_regex = \"(\"\n", "prompt_regex"),
            ("prompt_regex = \" \"\n", "prompt_regex"),
        ];
        for (extra, field) in cases {
            let err = net_err(extra);
            assert!(err.contains("core-sw1"), "{extra}: {err}");
            assert!(err.contains(field), "{extra}: {err}");
        }
        for (entry, field) in [
            ("host = \"\"\nusername = \"netops\"", "host"),
            ("host = \"bad host\"\nusername = \"netops\"", "host"),
            ("host = \"10.0.0.2\"\nusername = \"  \"", "username"),
        ] {
            let err = winrm_err_raw(&format!(
                "[[net_targets]]\nname = \"core-sw1\"\nvendor = \"junos\"\n{entry}\n"
            ));
            assert!(err.contains("core-sw1"), "{entry}: {err}");
            assert!(err.contains(field), "{entry}: {err}");
        }
        let err = net_err("ssh_password_inline = true\n");
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn net_target_rejects_secret_values_without_echoing_them() {
        for (key, value) in [
            ("password", "pw-do-not-store"),
            ("enable_secret", "en-do-not-store"),
            ("enable_password", "en2-do-not-store"),
        ] {
            let err = net_err(&format!("{key} = \"{value}\"\n"));
            assert!(err.contains("core-sw1"), "{key}: {err}");
            assert!(err.contains(key), "{key}: {err}");
            assert!(err.contains("forbidden"), "{key}: {err}");
            assert!(!err.contains(value), "{key}: {err}");
        }
        let err = winrm_err_raw(
            "[[net_targets]]\nname = \"\"\nhost = \"10.0.0.2\"\nvendor = \"ios\"\n\
             username = \"netops\"\nenable_secret = \"nameless-secret\"\n",
        );
        assert!(err.contains("name must not be empty"), "{err}");
        assert!(!err.contains("nameless-secret"), "{err}");
    }

    #[test]
    fn net_target_negative_timeout_names_the_target() {
        let err = net_err("timeout_secs = -1\n");
        assert!(err.contains("core-sw1"), "{err}");
        assert!(err.contains("timeout_secs"), "{err}");
    }

    #[test]
    fn malformed_net_targets_section_is_rejected_without_quoting_it() {
        for toml in [
            "net_targets = { name = \"core-sw1\", password = \"inline-secret-1\" }\n",
            "net_targets = [\"inline-secret-2\"]\n",
            "net_targets = \"inline-secret-3\"\n",
        ] {
            let err = winrm_err_raw(toml);
            assert!(err.contains("array of tables"), "{toml}: {err}");
            assert!(!err.contains("inline-secret"), "{toml}: {err}");
        }
    }

    #[test]
    fn net_target_serialization_and_debug_have_no_secret_value() {
        let cfg = load_str(&net_toml(
            "password_source = \"secret_provider\"\nenable_secret_name = \"core-sw1-enable\"\n",
        ));
        let target = cfg.net_target("core-sw1").unwrap();
        let serialized = toml::to_string(target).unwrap();
        let debug = format!("{target:?}");
        assert!(serialized.contains("password_source = \"secret_provider\""), "{serialized}");
        assert!(serialized.contains("enable_secret_name = \"core-sw1-enable\""), "{serialized}");
        assert!(debug.contains("password_source: SecretProvider"), "{debug}");
        // There is no field that could hold a secret value at all.
        assert!(!serialized.contains("password ="), "{serialized}");
        assert!(!serialized.contains("enable_secret ="), "{serialized}");
        assert!(!debug.contains("password:"), "{debug}");
    }

    #[test]
    fn net_target_maps_to_an_ssh_target_without_secrets() {
        let mut t = NetTarget::new("core-sw1", "10.0.0.2", NetVendor::Iosxe, "netops");
        t.port = 2222;
        t.tags = vec!["prod".into()];
        let ssh = t.ssh_target();
        assert_eq!((ssh.name.as_str(), ssh.host.as_str(), ssh.port, ssh.user.as_str()), ("core-sw1", "10.0.0.2", 2222, "netops"));
        assert_eq!(ssh.auth, SshAuth::Password { password: None });
        assert_eq!(ssh.host_key_policy, HostKeyPolicy::Tofu);
        assert_eq!(ssh.tags, vec!["prod"]);
        assert_eq!(t.password_lookup_name(), "net_target:core-sw1");
        t.password_source = NetPasswordSource::Env;
        assert_eq!(t.password_lookup_name(), "NET_PASSWORD");
        t.auth = NetAuth::Key;
        t.key_path = Some(PathBuf::from("/k"));
        assert_eq!(t.ssh_target().auth, SshAuth::Key { path: Some(PathBuf::from("/k")), passphrase: None });
        t.auth = NetAuth::Agent;
        assert_eq!(t.ssh_target().auth, SshAuth::Agent);
    }

    #[test]
    fn net_target_read_only_follows_group_tags() {
        let mut t = NetTarget::new("core-sw1", "10.0.0.2", NetVendor::Ios, "netops");
        t.tags = vec!["core".into(), "prod".into()];
        let group = |tags: &[&str], policy| HostGroup {
            name: "g".into(),
            match_tags: tags.iter().map(|s| s.to_string()).collect(),
            policy,
            ..HostGroup::default()
        };
        assert!(is_read_only_net_target(&[group(&["core"], HostGroupPolicy::ReadOnly)], &t));
        assert!(!is_read_only_net_target(&[group(&["edge"], HostGroupPolicy::ReadOnly)], &t));
    }

    #[test]
    fn net_names_share_the_target_namespace() {
        let base = "name = \"shared\"\nhost = \"10.0.0.2\"\nvendor = \"ios\"\nusername = \"netops\"\n";
        for (other, section) in [
            ("[[ssh_targets]]\nname = \"shared\"\nhost = \"10.0.0.1\"\nuser = \"admin\"\n", "[[ssh_targets]]"),
            ("[[kube_clusters]]\nname = \"shared\"\ncontext = \"prod\"\n", "[[kube_clusters]]"),
            (
                "[[winrm_targets]]\nname = \"shared\"\nhost = \"win.example.com\"\nusername = \"admin\"\n",
                "[[winrm_targets]]",
            ),
        ] {
            let err = winrm_err_raw(&format!("{other}[[net_targets]]\n{base}"));
            assert!(err.contains(section), "{err}");
            assert!(err.contains("[[net_targets]]"), "{err}");
        }
        let err = winrm_err_raw(&format!("[[net_targets]]\n{base}[[net_targets]]\n{base}"));
        assert!(err.contains("duplicate target name \"shared\""), "{err}");
    }

    // ── Kubernetes clusters (#562) ────────────────────────────

    fn kube_toml(extra: &str) -> String {
        format!(
            "[[kube_clusters]]\nname = \"prod-eu\"\ncontext = \"prod-eu\"\n{extra}"
        )
    }

    fn kube_err(extra: &str) -> String {
        kube_err_raw(&kube_toml(extra))
    }

    #[test]
    fn log_sources_load_and_link_to_known_clusters() {
        let ok = "[[kube_clusters]]\nname = \"prod-eu\"\ncontext = \"prod-eu\"\n\
                  [[log_sources]]\nname = \"vlogs\"\nkind = \"victorialogs\"\n\
                  url = \"https://vlogs.example.com\"\nclusters = [\"prod-eu\"]\n";
        let dir = std::env::temp_dir().join(format!("filar-logsrc-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, ok).unwrap();
        let cfg = Config::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(cfg.log_sources.len(), 1);
        assert!(cfg.log_source("vlogs").is_some());

        let unknown = kube_err_raw(
            "[[log_sources]]\nname = \"vlogs\"\nkind = \"victorialogs\"\n\
             url = \"https://v\"\nclusters = [\"nope\"]\n",
        );
        assert!(unknown.contains("\"nope\" is not a [[kube_clusters]] name"), "{unknown}");
        let dup = kube_err_raw(
            "[[log_sources]]\nname = \"v\"\nkind = \"loki\"\nurl = \"http://l\"\n\
             [[log_sources]]
name = \"v\"
kind = \"loki\"
url = \"http://m\"
",
        );
        assert!(dup.contains("duplicate name \"v\""), "{dup}");
        let bad = kube_err_raw("[[log_sources]]\nname = \"v\"\nkind = \"loki\"\nurl = \"l\"\n");
        assert!(bad.contains("url"), "{bad}");
    }

    #[test]
    fn log_sources_are_not_written_when_absent() {
        let text = toml::to_string(&Config::default()).unwrap();
        assert!(!text.contains("log_sources"), "{text}");
    }

    fn kube_err_raw(toml: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "filar-kube-cfg-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let err = Config::load(&path).err().map(|e| e.to_string());
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("failed to clean up {dir:?}: {e}");
        }
        err.unwrap_or_default()
    }

    #[test]
    fn kube_clusters_absent_by_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.kube_clusters.is_empty());
        assert!(cfg.kube_cluster("prod-eu").is_none());
    }

    #[test]
    fn kube_cluster_parses_all_fields() {
        let cfg: Config = toml::from_str(
            r#"
[[kube_clusters]]
name = "prod-eu"
context = "prod-eu"
kubeconfig = "~/.kube/config"
namespaces = ["shop", "pay"]
default_namespace = "shop"
request_timeout_secs = 30
tags = ["prod", "k8s"]
reveal_configmaps = ["shop/feature-flags"]
reveal_env = ["shop/api/PUBLIC_MODE"]
"#,
        )
        .unwrap();
        let c = cfg.kube_cluster("prod-eu").unwrap();
        assert_eq!(c.context, "prod-eu");
        assert_eq!(c.kubeconfig, Some(PathBuf::from("~/.kube/config")));
        assert_eq!(c.namespaces, vec!["shop", "pay"]);
        assert_eq!(c.default_namespace.as_deref(), Some("shop"));
        assert_eq!(c.request_timeout_secs, 30);
        assert_eq!(c.tags, vec!["prod", "k8s"]);
        assert_eq!(c.reveal_configmaps, vec!["shop/feature-flags"]);
        assert_eq!(c.reveal_env, vec!["shop/api/PUBLIC_MODE"]);
        assert_eq!(
            c.describe(None),
            "Kubernetes cluster prod-eu (context prod-eu, namespace shop, tags: prod, k8s)"
        );
        assert_eq!(
            c.describe(Some("pay")),
            "Kubernetes cluster prod-eu (context prod-eu, namespace pay, tags: prod, k8s)"
        );
    }

    #[test]
    fn kube_cluster_minimal_entry_uses_defaults() {
        let cfg = load_str(&kube_toml(""));
        let c = cfg.kube_cluster("prod-eu").unwrap();
        assert_eq!(c.request_timeout_secs, DEFAULT_KUBE_REQUEST_TIMEOUT_SECS);
        assert_eq!(*c, KubeCluster {
            name: "prod-eu".into(),
            context: "prod-eu".into(),
            ..KubeCluster::default()
        });
        // No namespaces configured: the description falls back to `default`.
        assert_eq!(
            c.describe(None),
            "Kubernetes cluster prod-eu (context prod-eu, namespace default, tags: -)"
        );
    }

    #[test]
    fn pod_description_names_namespace_pod_container_cluster_and_tags() {
        let cluster = KubeCluster {
            name: "prod-eu".into(),
            context: "ctx".into(),
            tags: vec!["prod".into(), "k8s".into()],
            ..KubeCluster::default()
        };
        assert_eq!(
            cluster.describe_pod("shop", "web-7f9c", "main"),
            "Kubernetes pod shop/web-7f9c (container main, cluster prod-eu, tags: prod, k8s)"
        );
        let bare = KubeCluster {
            name: "dev".into(),
            ..KubeCluster::default()
        };
        assert_eq!(
            bare.describe_pod("default", "p", "c"),
            "Kubernetes pod default/p (container c, cluster dev, tags: -)"
        );
    }

    #[test]
    fn kube_cluster_empty_name_is_rejected() {
        let err = kube_err_raw("[[kube_clusters]]\nname = \"  \"\ncontext = \"prod-eu\"\n");
        assert!(err.contains("name must not be empty"), "{err}");
    }

    #[test]
    fn kube_cluster_empty_context_is_rejected() {
        let err = kube_err_raw("[[kube_clusters]]\nname = \"prod-eu\"\ncontext = \"  \"\n");
        assert!(err.contains("prod-eu"), "{err}");
        assert!(err.contains("context must not be empty"), "{err}");
    }

    #[test]
    fn kube_cluster_invalid_namespace_is_rejected() {
        for bad in ["Shop", "-shop", "shop-", "shop_eu", ""] {
            let err = kube_err(&format!("namespaces = [\"{bad}\"]\n"));
            assert!(err.contains("namespaces"), "{bad}: {err}");
            assert!(err.contains("DNS-1123"), "{bad}: {err}");
        }
    }

    #[test]
    fn kube_cluster_default_namespace_must_be_listed() {
        let err = kube_err("namespaces = [\"shop\", \"pay\"]\ndefault_namespace = \"web\"\n");
        assert!(err.contains("default_namespace"), "{err}");
        assert!(err.contains("not listed in namespaces"), "{err}");
        // No explicit list: any valid namespace is acceptable.
        let cfg = load_str(&kube_toml("default_namespace = \"web\"\n"));
        assert_eq!(
            cfg.kube_cluster("prod-eu").unwrap().default_namespace.as_deref(),
            Some("web")
        );
    }

    #[test]
    fn kube_cluster_timeout_range_is_enforced() {
        assert!(kube_err("request_timeout_secs = 0\n").contains("request_timeout_secs"));
        assert!(kube_err("request_timeout_secs = 121\n").contains("request_timeout_secs"));
        let cfg = load_str(&kube_toml("request_timeout_secs = 120\n"));
        assert_eq!(cfg.kube_cluster("prod-eu").unwrap().request_timeout_secs, 120);
    }

    #[test]
    fn kube_cluster_reveal_configmaps_must_be_namespaced() {
        assert!(kube_err("reveal_configmaps = [\"feature-flags\"]\n").contains("reveal_configmaps"));
        assert!(kube_err("reveal_configmaps = [\"Shop/feature-flags\"]\n").contains("reveal_configmaps"));
        let cfg = load_str(&kube_toml("reveal_configmaps = [\"shop/feature-flags\"]\n"));
        assert_eq!(cfg.kube_cluster("prod-eu").unwrap().reveal_configmaps.len(), 1);
    }

    #[test]
    fn kube_cluster_debug_images_reject_blank_entries() {
        assert!(kube_err("debug_images = [\"\"]\n").contains("debug_images"));
        assert!(kube_err("debug_images = [\"busy box\"]\n").contains("debug_images"));
    }

    #[test]
    fn kube_cluster_diagnostic_ports_parse_and_reject_zero() {
        assert!(kube_err("diagnostic_ports = [0]\n").contains("diagnostic_ports"));
    }

    #[test]
    fn kube_cluster_reveal_env_is_scoped_to_one_pod_variable() {
        assert!(kube_err("reveal_env = [\"PUBLIC_MODE\"]\n").contains("reveal_env"));
        assert!(kube_err("reveal_env = [\"shop/api/1BAD\"]\n").contains("reveal_env"));
        assert!(kube_err("reveal_env = [\"shop/api/PASS-WORD\"]\n").contains("reveal_env"));
        let cfg = load_str(&kube_toml("reveal_env = [\"shop/api/PUBLIC_MODE\"]\n"));
        assert_eq!(
            cfg.kube_cluster("prod-eu").unwrap().reveal_env,
            vec!["shop/api/PUBLIC_MODE"]
        );
    }

    #[test]
    fn kube_cluster_tags_feed_tag_policy_floor() {
        let policies = [policy("prod", CommandConfirmMode::Always)];
        let cfg = load_str(&kube_toml("tags = [\"prod\", \"k8s\"]\n"));
        let c = cfg.kube_cluster("prod-eu").unwrap();
        assert_eq!(
            tag_policy_floor(CommandConfirmMode::Allowlist, &policies, &c.tags),
            Some(CommandConfirmMode::Always)
        );
    }

    #[test]
    fn target_names_are_unique_across_ssh_and_kube() {
        let clash = r#"
[[ssh_targets]]
name = "prod-eu"
host = "10.0.0.1"
user = "admin"

[[kube_clusters]]
name = "prod-eu"
context = "prod-eu"
"#;
        let dir = std::env::temp_dir().join(format!("filar-kube-dup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, clash).unwrap();
        let err = Config::load(&path).unwrap_err().to_string();
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("failed to clean up {dir:?}: {e}");
        }
        assert!(err.contains("duplicate target name \"prod-eu\""), "{err}");
        assert!(err.contains("[[ssh_targets]]"), "{err}");
        assert!(err.contains("[[kube_clusters]]"), "{err}");
    }

    #[test]
    fn kube_cluster_missing_context_names_the_cluster() {
        // A missing key must not surface as a bare TOML «missing field»:
        // the validation error names the target and the field (#562).
        let err = kube_err_raw("[[kube_clusters]]\nname = \"prod-eu\"\n");
        assert!(err.contains("prod-eu"), "{err}");
        assert!(err.contains("context must not be empty"), "{err}");
        let err = kube_err_raw("[[kube_clusters]]\ncontext = \"prod-eu\"\n");
        assert!(err.contains("name must not be empty"), "{err}");
    }

    #[test]
    fn reveal_configmaps_names_are_dns_subdomains() {
        // ConfigMap names may contain dots and exceed 63 chars; namespaces
        // may not (#562 review).
        let long = "f".repeat(80);
        let cfg = load_str(&kube_toml(&format!(
            "reveal_configmaps = [\"shop/feature.flags\", \"shop/{long}\"]\n"
        )));
        assert_eq!(cfg.kube_cluster("prod-eu").unwrap().reveal_configmaps.len(), 2);
        assert!(kube_err("reveal_configmaps = [\"shop/feature_flags\"]\n").contains("reveal_configmaps"));
        assert!(kube_err("reveal_configmaps = [\"shop./flags\"]\n").contains("reveal_configmaps"));
    }

    #[test]
    fn two_ssh_targets_with_the_same_name_are_rejected() {
        // Before #562 duplicate SSH names were silently accepted; now that
        // `--target` resolves one shared name space they are a load error.
        let err = kube_err_raw(
            r#"
[[ssh_targets]]
name = "dup"
host = "10.0.0.1"
user = "admin"

[[ssh_targets]]
name = "dup"
host = "10.0.0.2"
user = "admin"
"#,
        );
        assert!(err.contains("duplicate target name \"dup\""), "{err}");
    }

    #[test]
    fn reveal_configmaps_rejects_extra_slashes() {
        assert!(kube_err("reveal_configmaps = [\"shop/a/b\"]\n").contains("exactly one '/'"));
        assert!(kube_err("reveal_configmaps = [\"shop/\"]\n").contains("reveal_configmaps"));
        assert!(kube_err("reveal_configmaps = [\"/flags\"]\n").contains("reveal_configmaps"));
    }

    #[test]
    fn two_clusters_with_the_same_name_are_rejected() {
        let err = kube_err("\n[[kube_clusters]]\nname = \"prod-eu\"\ncontext = \"other\"\n");
        assert!(err.contains("duplicate target name \"prod-eu\""), "{err}");
    }

    #[test]
    fn risk_scorer_absent_by_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.risk_scorer.is_none());
        assert!(cfg.active_risk_scorer().is_none());
        assert!(cfg.risk_scorer_error.is_none());
    }

    fn load_str(toml: &str) -> Config {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "filar-risk-cfg-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let cfg = Config::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        cfg
    }

    #[test]
    fn risk_scorer_parses_with_defaults() {
        let cfg = load_str(
            r#"
[risk_scorer]
base_url = "https://openrouter.ai/api/alpha"
model = "typesafe/jev-1.14"
"#,
        );
        let rs = cfg.active_risk_scorer().expect("scorer configured").clone();
        assert_eq!(rs.kind, "decisions");
        assert_eq!(rs.key_env, crate::secrets::env_vars::RISK_API_KEY);
        assert_eq!(rs.timeout_secs, DEFAULT_RISK_SCORER_TIMEOUT_SECS);
        assert_eq!(rs.thresholds(), (DEFAULT_RISK_WARN_BELOW, DEFAULT_RISK_DANGER_BELOW));
        assert_eq!(rs.validate().unwrap(), RiskScorerKind::Decisions);
    }

    #[test]
    fn risk_scorer_chat_logprobs_kind_parses() {
        let cfg = load_str(
            r#"
[risk_scorer]
kind = "chat-logprobs"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen2.5-7b-instruct"
key_env = ""
"#,
        );
        let rs = cfg.active_risk_scorer().expect("valid");
        assert_eq!(rs.validate().unwrap(), RiskScorerKind::ChatLogprobs);
        assert_eq!(RiskScorerKind::parse(" decisions "), Some(RiskScorerKind::Decisions));
        assert_eq!(RiskScorerKind::parse("chat"), None);
    }

    #[test]
    fn risk_scorer_empty_key_env_means_keyless() {
        let cfg = load_str(
            r#"
[risk_scorer]
kind = "decisions"
base_url = "http://127.0.0.1:8080"
model = "local"
key_env = ""
timeout_secs = 3
"#,
        );
        let rs = cfg.active_risk_scorer().unwrap();
        assert!(rs.key_env.is_empty());
        assert_eq!(rs.timeout_secs, 3);
    }

    #[test]
    fn invalid_risk_scorer_is_switched_off_not_fatal() {
        for (toml, needle) in [
            ("[risk_scorer]\nkind = \"magic\"\nbase_url = \"https://x\"\nmodel = \"m\"\n", "unknown kind"),
            ("[risk_scorer]\nbase_url = \"https://x\"\n", "model is empty"),
            ("[risk_scorer]\nbase_url = \"ftp://x\"\nmodel = \"m\"\n", "base_url"),
            ("[risk_scorer]\nbase_url = \"https://x\"\nmodel = \"m\"\ntimeout_secs = 0\n", "timeout_secs"),
            ("[risk_scorer]\nbase_url = \"https://x\"\nmodel = \"m\"\ntimeout_secs = 31\n", "timeout_secs"),
            ("[risk_scorer]\nbase_url = \"https://x\"\nmodel = \"m\"\nwarn_below = 30\ndanger_below = 50\n", "danger_below"),
            ("[risk_scorer]\nbase_url = \"https://x\"\nmodel = \"m\"\nwarn_below = 120\n", "warn_below"),
        ] {
            let cfg = load_str(toml);
            assert!(cfg.active_risk_scorer().is_none(), "{toml}");
            let err = cfg.risk_scorer_error.clone().expect("reason kept");
            assert!(err.contains(needle), "{err}");
            // A save writes the section back as it was, without the reason.
            let saved = toml::to_string_pretty(&cfg).unwrap();
            assert!(saved.contains("[risk_scorer]"), "{saved}");
            assert!(!saved.contains(&err), "{saved}");
            let reread: Config = toml::from_str(&saved).unwrap();
            assert_eq!(reread.risk_scorer, cfg.risk_scorer);
        }
    }

    #[test]
    fn parse_config_arbiter_defaults() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.arbiter_enabled);
        assert!(cfg.arbiter_profile.is_none());
    }

    #[test]
    fn runbook_generation_is_on_by_default_and_optout_parses() {
        // A config that predates the setting gets runbooks; an explicit
        // `false` turns Ctrl+S back into a purely local save (#401).
        let minimal = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
"#;
        let cfg: Config = toml::from_str(minimal).unwrap();
        assert!(cfg.save_runbook, "runbook generation must default to on");

        // The key must sit at the document root — after a `[llm]` header it
        // would land inside that table and the setting would not parse.
        let opted_out = format!("save_runbook = false\n{minimal}");
        let cfg: Config = toml::from_str(&opted_out).unwrap();
        assert!(!cfg.save_runbook);
    }

    #[test]
    fn resolve_arbiter_profile_falls_back_when_missing() {
        let cfg = Config {
            arbiter_profile: Some("missing".into()),
            ..Config::default()
        };
        let profiles = vec![LlmProfile {
            name: "session".into(),
            model: "m".into(),
            api_base_url: "http://localhost".into(),
            key_env: String::new(),
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: DEFAULT_COMPACT_AT_TOKENS,
        }];
        let (name, warn) = cfg.resolve_arbiter_profile("session", &profiles);
        assert_eq!(name, "session");
        assert!(warn.is_some());
    }

    #[test]
    fn parse_minimal_config() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"

[[ssh_targets]]
name = "test"
host = "127.0.0.1"
port = 2222
user = "testuser"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.llm.model, "glm-5.1");
        assert_eq!(cfg.ssh_targets.len(), 1);
        assert_eq!(cfg.ssh_targets[0].port, 2222);
        assert_eq!(cfg.confirm_mode, CommandConfirmMode::Allowlist);
        assert_eq!(cfg.timeouts.command_secs, DEFAULT_COMMAND_TIMEOUT_SECS);
    }

    #[test]
    fn default_command_timeout_is_five_minutes() {
        assert_eq!(DEFAULT_COMMAND_TIMEOUT_SECS, 300);
        assert_eq!(TimeoutConfig::default().command_secs, 300);
        // Omitted `[timeouts]` still deserialises to the 300s default.
        let cfg: Config = toml::from_str(
            r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
"#,
        )
        .unwrap();
        assert_eq!(cfg.timeouts.command_secs, 300);
    }

    #[test]
    fn reject_zero_command_timeout() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"

[timeouts]
command_secs = 0
"#;
        let tmp = std::env::temp_dir().join(format!(
            "filar_config_timeout_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&tmp, toml).unwrap();
        let result = Config::load(&tmp);
        let _ = std::fs::remove_file(&tmp);
        let err = result.expect_err("Config::load should reject command_secs = 0");
        assert!(
            err.to_string().contains("command_secs"),
            "error should mention command_secs: {err}"
        );
    }

    #[test]
    fn parse_full_config() {
        let toml = r#"
confirm_mode = "allowlist"

[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
max_tokens = 8192

[timeouts]
command_secs = 90
llm_secs = 90
connect_secs = 10

[[ssh_targets]]
name = "prod"
host = "10.0.0.5"
user = "deploy"

[ssh_targets.auth]
type = "key"
path = "~/.ssh/id_ed25519"

[[ssh_targets]]
name = "staging"
host = "10.0.0.6"
user = "ubuntu"

[ssh_targets.auth]
type = "agent"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.llm.max_tokens, 8192);
        assert_eq!(cfg.timeouts.command_secs, 90);
        assert_eq!(cfg.confirm_mode, CommandConfirmMode::Allowlist);
        assert_eq!(cfg.ssh_targets.len(), 2);
        assert_eq!(cfg.ssh_target("staging").unwrap().host, "10.0.0.6");
    }

    #[test]
    fn parse_ssh_target_tags() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"

[[ssh_targets]]
name = "prod"
host = "10.0.0.5"
user = "deploy"
tags = ["prod", "web"]

[[ssh_targets]]
name = "dev"
host = "10.0.0.6"
user = "dev"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.ssh_targets[0].tags, vec!["prod", "web"]);
        // Omitted tags deserialise to an empty list.
        assert!(cfg.ssh_targets[1].tags.is_empty());
    }

    #[test]
    fn ssh_target_tags_round_trip_skips_empty() {
        let mut target = SshTarget {
            name: "prod".into(),
            host: "10.0.0.5".into(),
            port: 22,
            user: "deploy".into(),
            auth: SshAuth::Agent,
            host_key_policy: HostKeyPolicy::Tofu,
            tags: vec!["prod".into()],
        };
        let json = serde_json::to_string(&target).unwrap();
        assert!(json.contains("\"tags\":[\"prod\"]"), "json: {json}");
        let back: SshTarget = serde_json::from_str(&json).unwrap();
        assert_eq!(back.tags, vec!["prod"]);

        // Empty tags are not serialised at all — old and new files stay
        // byte-compatible for untagged hosts.
        target.tags.clear();
        let json = serde_json::to_string(&target).unwrap();
        assert!(!json.contains("tags"), "json: {json}");
    }

    #[test]
    fn parse_host_key_policy() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"

[[ssh_targets]]
name = "prod"
host = "10.0.0.5"
user = "deploy"
host_key_policy = "strict"

[[ssh_targets]]
name = "dev"
host = "10.0.0.6"
user = "dev"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.ssh_targets[0].host_key_policy, HostKeyPolicy::Strict);
        // Default is Tofu.
        assert_eq!(cfg.ssh_targets[1].host_key_policy, HostKeyPolicy::Tofu);
    }

    #[test]
    fn without_an_llm_section_the_default_selection_is_an_error() {
        // No [llm]: there is no built-in provider to fall back to (#490).
        let toml = r#"
[[llm_profiles]]
name = "openrouter"
model = "some/model"
api_base_url = "https://openrouter.ai/api/v1"
key_env = "OPENROUTER_API_KEY"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let msg = cfg.select_llm(None).expect_err("no [llm]").to_string();
        assert!(msg.contains("no LLM configured"), "{msg}");
        let (llm_cfg, key_env) = cfg.select_llm(Some("openrouter")).unwrap();
        assert_eq!(llm_cfg.model, "some/model");
        assert_eq!(key_env, "OPENROUTER_API_KEY");
        assert!(Config::default().select_llm(None).is_err());
    }

    #[test]
    fn parse_multi_llm_config() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"

[[llm_profiles]]
name = "deepseek"
model = "deepseek-chat"
api_base_url = "https://api.deepseek.com/v1"
max_tokens = 8192
key_env = "DEEPSEEK_API_KEY"

[[llm_profiles]]
name = "glm"
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.llm_profiles.len(), 2);

        // Default selection (no name).
        let (llm_cfg, key_env) = cfg.select_llm(None).unwrap();
        assert_eq!(llm_cfg.model, "glm-5.1");
        assert_eq!(key_env, "FILAR_LLM_API_KEY");

        // Named profile.
        let (llm_cfg, key_env) = cfg.select_llm(Some("deepseek")).unwrap();
        assert_eq!(llm_cfg.model, "deepseek-chat");
        assert_eq!(llm_cfg.max_tokens, 8192);
        assert_eq!(key_env, "DEEPSEEK_API_KEY");

        // Profile with default key_env.
        let (_, key_env) = cfg.select_llm(Some("glm")).unwrap();
        assert_eq!(key_env, "FILAR_LLM_API_KEY");

        // Non-existent profile.
        assert!(cfg.select_llm(Some("nonexistent")).is_err());

        // Profile names list.
        assert_eq!(cfg.llm_profile_names(), vec!["default", "deepseek", "glm"]);
    }

    #[test]
    fn parse_config_with_temperature() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
temperature = 0.3
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.llm.temperature, Some(0.3));
        assert_eq!(cfg.llm.top_p, None);
        assert_eq!(cfg.llm.extra_body, None);
    }

    #[test]
    fn parse_config_with_extra_body() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
temperature = 0.5
top_p = 0.9
[llm.extra_body]
thinking = { type = "disabled" }
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.llm.temperature, Some(0.5));
        assert_eq!(cfg.llm.top_p, Some(0.9));
        assert!(cfg.llm.extra_body.is_some());
        assert_eq!(cfg.llm.extra_body.as_ref().unwrap()["thinking"]["type"], "disabled");
    }

    #[test]
    fn validate_temperature_out_of_range() {
        let cfg = LlmConfig {
            model: "test".into(),
            api_base_url: "http://localhost".into(),
            max_tokens: 4096,
            temperature: Some(3.0),
            top_p: None,
            extra_body: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_top_p_zero() {
        let cfg = LlmConfig {
            model: "test".into(),
            api_base_url: "http://localhost".into(),
            max_tokens: 4096,
            temperature: None,
            top_p: Some(0.0),
            extra_body: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_valid_params() {
        let cfg = LlmConfig {
            model: "test".into(),
            api_base_url: "http://localhost".into(),
            max_tokens: 4096,
            temperature: Some(1.5),
            top_p: Some(0.7),
            extra_body: None,
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn profile_carries_params() {
        let toml = r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
[[llm_profiles]]
name = "local"
model = "llama3"
api_base_url = "http://localhost:11434/v1"
temperature = 0.2
[llm_profiles.extra_body]
options = { num_ctx = 8192 }
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (llm_cfg, _) = cfg.select_llm(Some("local")).unwrap();
        assert_eq!(llm_cfg.temperature, Some(0.2));
        assert!(llm_cfg.extra_body.is_some());
    }

    /// A uniquely named config file, removed when the value is dropped.
    ///
    /// The name carries a per-test label and a process-wide counter, not a
    /// timestamp. Two tests that build a name from the pid and
    /// `SystemTime::now()` alone collide whenever the clock's resolution is
    /// coarser than the gap between them — and they then race on one path,
    /// where `std::fs::write` truncates before it writes. The loser observes
    /// a zero-length file, which parses as an all-default `Config` and
    /// passes validation, so a test asserting `is_err()` sees `Ok`. That is
    /// not hypothetical: it is how `config_load_rejects_out_of_range_temperature`
    /// failed on the macOS runner while passing everywhere else. A counter
    /// cannot collide, so the shape is gone rather than made less likely.
    struct TempConfig(PathBuf);

    impl TempConfig {
        fn new(label: &str, contents: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "filar_config_test_{label}_{}_{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempConfig {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn config_load_rejects_out_of_range_temperature() {
        let file = TempConfig::new(
            "temperature",
            r#"
[llm]
model = "glm-5.1"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
temperature = 5.0
"#,
        );
        assert!(
            Config::load(file.path()).is_err(),
            "Config::load should reject temperature=5.0"
        );
    }

    // ── Host groups (#418) ─────────────────────────────────────

    fn group(name: &str, tags: &[&str]) -> HostGroup {
        HostGroup {
            name: name.into(),
            match_tags: tags.iter().map(|t| t.to_string()).collect(),
            ..HostGroup::default()
        }
    }

    fn target_with_tags(name: &str, tags: &[&str]) -> SshTarget {
        SshTarget {
            name: name.into(),
            host: "10.0.0.1".into(),
            port: 22,
            user: "root".into(),
            auth: SshAuth::default(),
            host_key_policy: HostKeyPolicy::default(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn host_group_round_trip() {
        // The exact shape from #418.
        let text = r#"
[[host_groups]]
name = "Рабочий прод"
match = ["work", "prod"]
policy = "read-only"
max_parallel = 3
per_host_timeout_secs = 30
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        let g = &cfg.host_groups[0];
        assert_eq!(g.name, "Рабочий прод");
        assert_eq!(g.match_tags, ["work", "prod"]);
        assert_eq!(g.policy, HostGroupPolicy::ReadOnly);
        assert_eq!(g.max_parallel, 3);
        assert_eq!(g.per_host_timeout_secs, 30);
        assert_eq!(g.llm_profile, None);

        // Round trip: serialize and parse back — the definition survives.
        let serialized = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(back.host_groups, cfg.host_groups);
        assert!(
            !serialized.contains("llm_profile ="),
            "an unset profile must stay out of the file"
        );
    }

    #[test]
    fn host_group_defaults_fill_missing_fields() {
        let text = r#"
[[host_groups]]
name = "prod"
match = ["prod"]
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        let g = &cfg.host_groups[0];
        assert_eq!(
            g.policy,
            HostGroupPolicy::ReadOnly,
            "read-only is the default policy"
        );
        assert_eq!(g.max_parallel, 3);
        assert_eq!(g.per_host_timeout_secs, 30);
        assert_eq!(g.llm_profile, None);
    }

    #[test]
    fn host_group_unknown_policy_is_rejected() {
        let text = r#"
[[host_groups]]
name = "prod"
match = ["prod"]
policy = "read-write"
"#;
        assert!(
            toml::from_str::<Config>(text).is_err(),
            "a policy typo must fail the parse, not silently loosen the ban"
        );
    }

    // ── Canary policy (#701) ───────────────────────────────────

    const CANARY_TARGETS: &str = r#"
[[ssh_targets]]
name = "web-1"
host = "10.0.0.1"
user = "root"
tags = ["work", "prod"]

[[ssh_targets]]
name = "web-2"
host = "10.0.0.2"
user = "root"
tags = ["work", "prod"]

[[ssh_targets]]
name = "dev-1"
host = "10.0.0.3"
user = "root"
tags = ["work"]
"#;

    fn load_config_text(text: &str) -> Result<Config> {
        let file = TempConfig::new("canary", text);
        Config::load(file.path())
    }

    #[test]
    fn host_group_default_policy_carries_no_canary_fields() {
        let cfg = load_config_text(&format!(
            "{CANARY_TARGETS}\n[[host_groups]]\nname = \"prod\"\nmatch = [\"prod\"]\n"
        ))
        .unwrap();
        let g = &cfg.host_groups[0];
        assert_eq!(g.policy, HostGroupPolicy::ReadOnly, "the default stays read-only");
        assert!(g.canary.is_empty());
        let serialized = toml::to_string(&cfg).unwrap();
        for field in ["canary_host", "canary_requires", "stage_confirm"] {
            assert!(!serialized.contains(field), "{field} must stay out of a read-only group");
        }
    }

    #[test]
    fn host_group_valid_canary_loads_and_round_trips() {
        let cfg = load_config_text(&format!(
            r#"{CANARY_TARGETS}
[[host_groups]]
name = "prod"
match = ["work", "prod"]
policy = "canary"
canary_host = "web-1"
canary_requires = ["exit-zero", "snapshot-matches"]
stage_confirm = true
"#
        ))
        .unwrap();
        let g = &cfg.host_groups[0];
        assert_eq!(g.policy, HostGroupPolicy::Canary);
        assert_eq!(g.canary.canary_host.as_deref(), Some("web-1"));
        assert_eq!(
            g.canary.requirements(),
            [CanaryRequirement::ExitZero, CanaryRequirement::SnapshotMatches]
        );
        assert!(g.canary.stage_confirm());
        validate_canary_hosts(&cfg.host_groups, &cfg.ssh_targets).unwrap();
        assert!(
            is_read_only_target(&cfg.host_groups, &cfg.ssh_targets[0]),
            "a canary member keeps the read-only transport until the canary gate lands"
        );
        assert!(
            !is_read_only_target(&cfg.host_groups, &cfg.ssh_targets[2]),
            "a non-member is unaffected"
        );

        let serialized = toml::to_string(&cfg).unwrap();
        assert!(serialized.contains("policy = \"canary\""));
        let back: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(back.host_groups, cfg.host_groups);
    }

    #[test]
    fn host_group_canary_defaults_fill_optional_fields() {
        let cfg = load_config_text(&format!(
            "{CANARY_TARGETS}\n[[host_groups]]\nname = \"prod\"\nmatch = [\"prod\"]\npolicy = \"canary\"\ncanary_host = \"web-2\"\n"
        ))
        .unwrap();
        let g = &cfg.host_groups[0];
        assert_eq!(g.canary.requirements(), [CanaryRequirement::ExitZero]);
        assert!(g.canary.stage_confirm(), "each stage is confirmed by default");
    }

    fn canary_load_error(group: &str) -> String {
        load_config_text(&format!("{CANARY_TARGETS}\n[[host_groups]]\n{group}"))
            .unwrap_err()
            .to_string()
    }

    fn canary_membership_error(host: &str) -> String {
        let cfg = load_config_text(&format!(
            "{CANARY_TARGETS}\n[[host_groups]]\nname = \"prod\"\nmatch = [\"prod\"]\npolicy = \"canary\"\ncanary_host = \"{host}\"\n"
        ))
        .expect("membership is not checked at load: the session's targets may differ");
        validate_canary_hosts(&cfg.host_groups, &cfg.ssh_targets)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn host_group_canary_host_outside_composition_is_rejected() {
        let err = canary_membership_error("dev-1");
        assert!(err.contains("canary_host \"dev-1\" is not a member"), "{err}");
        let err = canary_membership_error("ghost");
        assert!(err.contains("canary_host \"ghost\" is not an [[ssh_targets]] entry"), "{err}");
    }

    #[test]
    fn host_group_canary_membership_uses_the_given_targets() {
        // A GUI launch brings its own targets: config.toml may list none,
        // and the check runs against the launch's list (#701 review).
        let cfg = load_config_text(
            "[[host_groups]]\nname = \"prod\"\nmatch = [\"prod\"]\npolicy = \"canary\"\ncanary_host = \"web-1\"\n",
        )
        .expect("a canary group loads without [[ssh_targets]] in the file");
        let launch = [target_with_tags("web-1", &["prod"])];
        validate_canary_hosts(&cfg.host_groups, &launch).unwrap();
        assert!(validate_canary_hosts(&cfg.host_groups, &[]).is_err());
    }

    #[test]
    fn validate_canary_hosts_rechecks_structure() {
        // Launch groups skip Config::load; the session check catches a
        // loosened definition all the same.
        let group = HostGroup {
            name: "prod".into(),
            match_tags: vec!["prod".into()],
            policy: HostGroupPolicy::Canary,
            canary: CanarySettings {
                canary_host: Some("web-1".into()),
                stage_confirm: Some(false),
                ..CanarySettings::default()
            },
            ..HostGroup::default()
        };
        let targets = [target_with_tags("web-1", &["prod"])];
        let err = validate_canary_hosts(&[group], &targets).unwrap_err().to_string();
        assert!(err.contains("stage_confirm = false"), "{err}");
    }

    #[test]
    fn host_group_canary_requires_a_canary_host() {
        for line in ["", "canary_host = \"  \"\n"] {
            let err = canary_load_error(&format!(
                "name = \"prod\"\nmatch = [\"prod\"]\npolicy = \"canary\"\n{line}"
            ));
            assert!(err.contains("canary_host must not be empty"), "{err}");
        }
    }

    #[test]
    fn host_group_canary_for_kube_group_is_rejected() {
        let group = HostGroup {
            name: "shop".into(),
            policy: HostGroupPolicy::Canary,
            kube: Some(KubeGroup {
                clusters: vec!["c1".into()],
                namespace: "shop".into(),
                selector: None,
            }),
            canary: CanarySettings {
                canary_host: Some("c1".into()),
                ..CanarySettings::default()
            },
            ..HostGroup::default()
        };
        let err = group.validate().unwrap_err().to_string();
        assert!(err.contains("policy = \"canary\" is not supported for a kube group"), "{err}");
    }

    #[test]
    fn host_group_canary_fields_need_the_canary_policy() {
        for line in [
            "canary_host = \"web-1\"",
            "canary_requires = [\"exit-zero\"]",
            "stage_confirm = true",
        ] {
            let field = line.split(' ').next().unwrap();
            let err = canary_load_error(&format!(
                "name = \"prod\"\nmatch = [\"prod\"]\n{line}\n"
            ));
            assert!(
                err.contains(&format!("{field} is only valid with policy = \"canary\"")),
                "{err}"
            );
        }
    }

    #[test]
    fn host_group_canary_cannot_be_loosened() {
        let base = "name = \"prod\"\nmatch = [\"prod\"]\npolicy = \"canary\"\ncanary_host = \"web-1\"\n";
        let err = canary_load_error(&format!("{base}stage_confirm = false\n"));
        assert!(err.contains("stage_confirm = false is not allowed"), "{err}");
        let err = canary_load_error(&format!("{base}canary_requires = []\n"));
        assert!(err.contains("must include \"exit-zero\""), "{err}");
        let err = canary_load_error(&format!("{base}canary_requires = [\"snapshot-matches\"]\n"));
        assert!(err.contains("must include \"exit-zero\""), "{err}");
        let err = canary_load_error(&format!(
            "{base}canary_requires = [\"exit-zero\", \"exit-zero\"]\n"
        ));
        assert!(err.contains("duplicate"), "{err}");
        assert!(
            load_config_text(&format!(
                "{CANARY_TARGETS}\n[[host_groups]]\n{base}canary_requires = [\"exit-always\"]\n"
            ))
            .is_err(),
            "an unknown requirement is a parse error"
        );
    }

    #[test]
    fn read_only_target_is_detected_via_group_membership() {
        let groups = [group("prod", &["work", "prod"])];
        let member = target_with_tags("both", &["work", "prod"]);
        let outsider = target_with_tags("partial", &["work"]);
        let untagged = target_with_tags("adhoc", &[]);
        assert!(is_read_only_target(&groups, &member));
        assert!(!is_read_only_target(&groups, &outsider), "all tags are required");
        assert!(
            !is_read_only_target(&groups, &untagged),
            "a tagless ad-hoc target matches nothing"
        );
        assert!(!is_read_only_target(&[], &member), "no groups = no read-only policy");
        assert!(
            !is_read_only_target(&[group("draft", &[])], &member),
            "an empty rule must not silently cover everyone"
        );
    }

    #[test]
    fn read_only_winrm_target_follows_the_same_group_rule() {
        let groups = [group("prod", &["win", "prod"])];
        let winrm = |tags: &[&str]| WinrmTarget {
            name: "dc01".into(),
            host: "dc01.corp".into(),
            username: "CORP\\admin".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            ..WinrmTarget::default()
        };
        assert!(is_read_only_winrm_target(&groups, &winrm(&["win", "prod"])));
        assert!(
            !is_read_only_winrm_target(&groups, &winrm(&["win"])),
            "all tags are required"
        );
        assert!(!is_read_only_winrm_target(&[], &winrm(&["win", "prod"])));
        assert!(
            !is_read_only_winrm_target(&[group("draft", &[])], &winrm(&["win"])),
            "an empty rule must not silently cover everyone"
        );
    }

    #[test]
    fn debug_for_password_auth_hides_the_password() {
        let auth = SshAuth::Password {
            password: Some("hunter2".into()),
        };
        let printed = format!("{auth:?}");

        assert!(
            !printed.contains("hunter2"),
            "a password must never reach a log or a panic message, got: {printed}"
        );
        assert!(
            printed.contains("<redacted>"),
            "whether a password is set stays visible, got: {printed}"
        );
    }

    #[test]
    fn debug_for_a_target_hides_a_nested_password() {
        // The leak path this closes: every type holding an `SshTarget`
        // printed the password through its own derived `Debug`.
        let mut target = target_with_tags("prod-web", &["prod"]);
        target.auth = SshAuth::Password {
            password: Some("hunter2".into()),
        };

        let printed = format!("{target:?}");

        assert!(
            !printed.contains("hunter2"),
            "nested password leaked through SshTarget, got: {printed}"
        );
        assert!(printed.contains("prod-web"), "the rest stays debuggable");
    }

    #[test]
    fn debug_for_the_other_auth_variants_stays_informative() {
        assert_eq!(
            format!(
                "{:?}",
                SshAuth::Password {
                    password: Option::<String>::None
                }
            ),
            "Password { password: None }",
            "no password set must read differently from one that is"
        );
        assert_eq!(format!("{:?}", SshAuth::Agent), "Agent");
        assert_eq!(
            format!(
                "{:?}",
                SshAuth::Key {
                    path: Some(PathBuf::from("/home/me/.ssh/id_ed25519")),
                    passphrase: None,
                }
            ),
            "Key { path: Some(\"/home/me/.ssh/id_ed25519\"), passphrase: None }",
            "a key path is not a secret and stays readable"
        );
        let with_passphrase = format!(
            "{:?}",
            SshAuth::Key { path: None, passphrase: Some("open sesame".into()) }
        );
        assert!(!with_passphrase.contains("open sesame"), "{with_passphrase}");
        assert!(with_passphrase.contains("<redacted>"), "{with_passphrase}");
    }

    #[test]
    fn a_key_passphrase_never_goes_to_or_comes_from_config_toml() {
        let auth = SshAuth::Key { path: None, passphrase: Some("open sesame".into()) };
        let written = toml::to_string(&auth).expect("serialize");
        assert!(!written.contains("open sesame"), "{written}");
        assert!(!written.contains("passphrase"), "{written}");

        let read: SshAuth =
            toml::from_str("type = \"key\"\npassphrase = \"typed in config\"").expect("parse");
        match read {
            SshAuth::Key { passphrase, .. } => assert_eq!(passphrase, None),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn host_group_selects_the_tag_intersection() {
        let targets = [
            target_with_tags("both", &["work", "prod"]),
            target_with_tags("work-only", &["work"]),
            target_with_tags("prod-only", &["prod"]),
            target_with_tags("none", &[]),
        ];
        let selected: Vec<&str> =
            select_hosts_for_group(&group("prod", &["work", "prod"]), &targets)
                .iter()
                .map(|t| t.name.as_str())
                .collect();
        assert_eq!(selected, ["both"], "only the host carrying every tag matches");
    }

    #[test]
    fn host_group_empty_match_selects_nothing() {
        let targets = [
            target_with_tags("a", &["prod"]),
            target_with_tags("b", &[]),
        ];
        // Not "the whole fleet": an unfinished rule must not widen the list.
        assert!(select_hosts_for_group(&group("everything?", &[]), &targets).is_empty());
    }

    #[test]
    fn host_group_with_no_matches_selects_nothing() {
        let targets = [target_with_tags("a", &["dev"])];
        assert!(select_hosts_for_group(&group("prod", &["prod"]), &targets).is_empty());
    }

    #[test]
    fn host_group_validation_rejects_empty_name_and_zero_limits() {
        assert!(HostGroup {
            name: "  ".into(),
            ..HostGroup::default()
        }
        .validate()
        .is_err());
        assert!(HostGroup {
            name: "prod".into(),
            max_parallel: 0,
            ..HostGroup::default()
        }
        .validate()
        .is_err());
        assert!(HostGroup {
            name: "prod".into(),
            per_host_timeout_secs: 0,
            ..HostGroup::default()
        }
        .validate()
        .is_err());
        // An empty rule is legal — it selects nobody, and the UI says so.
        assert!(HostGroup {
            name: "prod".into(),
            ..HostGroup::default()
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn config_loads_a_kubernetes_host_group() {
        let file = TempConfig::new(
            "kube-group",
            r#"
[[host_groups]]
name = "web-prod"
kube = { clusters = ["prod-eu", "prod-us"], namespace = "shop", selector = "app=web" }
max_parallel = 5
per_host_timeout_secs = 30
"#,
        );
        let config = Config::load(file.path()).expect("Kubernetes host group loads");
        let group = &config.host_groups[0];
        assert_eq!(
            group.kube,
            Some(KubeGroup {
                clusters: vec!["prod-eu".into(), "prod-us".into()],
                namespace: "shop".into(),
                selector: Some("app=web".into()),
            })
        );
        assert_eq!(group.max_parallel, 5);
    }

    #[test]
    fn kubernetes_host_group_validation_rejects_ambiguous_or_empty_selection() {
        let valid = || KubeGroup {
            clusters: vec!["prod-eu".into()],
            namespace: "shop".into(),
            selector: Some("app=web".into()),
        };
        let group = |kube| HostGroup {
            name: "web-prod".into(),
            kube: Some(kube),
            ..HostGroup::default()
        };
        assert!(group(valid()).validate().is_ok());
        assert!(HostGroup {
            match_tags: vec!["prod".into()],
            ..group(valid())
        }
        .validate()
        .is_err());
        assert!(group(KubeGroup {
            clusters: Vec::new(),
            ..valid()
        })
        .validate()
        .is_err());
        assert!(group(KubeGroup {
            clusters: vec!["prod-eu".into(), "prod-eu".into()],
            ..valid()
        })
        .validate()
        .is_err());
        assert!(group(KubeGroup {
            namespace: " ".into(),
            ..valid()
        })
        .validate()
        .is_err());
        assert!(group(KubeGroup {
            selector: Some(" ".into()),
            ..valid()
        })
        .validate()
        .is_err());
    }

    #[test]
    fn config_load_rejects_a_zero_group_limit() {
        let file = TempConfig::new(
            "group-limit",
            r#"
[[host_groups]]
name = "prod"
match = ["prod"]
max_parallel = 0
"#,
        );
        assert!(
            Config::load(file.path()).is_err(),
            "Config::load should reject max_parallel = 0"
        );
    }

    /// The collision that made the two tests above flaky is a property of
    /// the name, so it is worth asserting on the name rather than hoping a
    /// scheduler reproduces the race.
    #[test]
    fn temp_config_names_never_collide() {
        let a = TempConfig::new("same", "");
        let b = TempConfig::new("same", "");
        assert_ne!(a.path(), b.path());
    }

    /// Why the race was silent rather than loud: an empty config is valid.
    /// A truncation window during a concurrent write therefore looked like
    /// a well-formed default config to whichever test read it.
    #[test]
    fn an_empty_config_file_loads_as_defaults() {
        let file = TempConfig::new("empty", "");
        let cfg = Config::load(file.path()).expect("an empty config is all defaults");
        assert!(cfg.ssh_targets.is_empty());
        assert_eq!(cfg.confirm_mode, CommandConfirmMode::Allowlist);
    }

    /// The only test in this crate that touches `FILAR_CONFIG`.
    ///
    /// `cargo test` runs tests as threads of one process and environment
    /// variables are per-process, so two tests setting this variable race each
    /// other regardless of what their guards do. Keep it that way: a second
    /// test that reads or writes `FILAR_CONFIG` (or calls `load_default`, which
    /// reads it) must not be added without putting both behind a shared lock.
    #[test]
    fn load_default_prefers_filar_config_env() {
        let dir = std::env::temp_dir().join(format!("filar_cfg_test_{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "[llm]\nmodel = \"env-model\"\napi_base_url = \"https://test.example.com\"\n").unwrap();

        let _dir_guard = DirGuard(dir);
        let old_val = std::env::var("FILAR_CONFIG").ok();
        std::env::set_var("FILAR_CONFIG", path.as_os_str());
        let _env_guard = EnvGuard { key: "FILAR_CONFIG", old: old_val };

        let cfg = Config::load_default().unwrap();
        assert_eq!(cfg.llm.model, "env-model", "FILAR_CONFIG must take priority");
    }

    struct EnvGuard { key: &'static str, old: Option<String> }
    impl Drop for EnvGuard { fn drop(&mut self) { match &self.old { Some(v) => std::env::set_var(self.key, v), None => std::env::remove_var(self.key), } } }
    struct DirGuard(std::path::PathBuf);
    impl Drop for DirGuard { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    // ── [secret_provider] (#690) ────────────────────────────────────────

    #[test]
    fn secret_provider_section_parses_with_defaults() {
        let cfg: Config = toml::from_str(
            r#"
[secret_provider]
order = ["keyring", "onepassword", "env"]

[secret_provider.onepassword.items]
FILAR_LLM_API_KEY = "op://Private/openrouter/credential"

[secret_provider.keepassxc]
database = "C:/vaults/admin.kdbx"

[secret_provider.keepassxc.entries]
"ssh_target:prod-web" = "Servers/prod-web"
"#,
        )
        .unwrap();
        let sp = cfg.secret_provider.expect("section present");
        sp.validate().unwrap();
        assert_eq!(sp.order, vec!["keyring", "onepassword", "env"]);
        assert_eq!(sp.cache_ttl_secs, DEFAULT_SECRET_CACHE_TTL_SECS);
        assert_eq!(
            sp.onepassword.items.get("FILAR_LLM_API_KEY").map(String::as_str),
            Some("op://Private/openrouter/credential")
        );
        assert_eq!(sp.keepassxc.attribute, "password");
        assert_eq!(
            sp.keepassxc.entries.get("ssh_target:prod-web").map(String::as_str),
            Some("Servers/prod-web")
        );
    }

    #[test]
    fn secret_provider_absent_section_is_none() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.secret_provider.is_none());
    }

    #[test]
    fn secret_provider_empty_order_is_rejected() {
        let cfg: Config = toml::from_str("[secret_provider]\n").unwrap();
        let err = cfg.secret_provider.unwrap().validate().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("secret_provider.order"), "{msg}");
    }

    #[test]
    fn secret_provider_unknown_kind_is_rejected_by_name() {
        let cfg: Config = toml::from_str(
            "[secret_provider]\norder = [\"keyring\", \"lastpass\"]\n",
        )
        .unwrap();
        let err = cfg.secret_provider.unwrap().validate().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("secret_provider.order"), "{msg}");
        assert!(msg.contains("lastpass"), "{msg}");
    }

    #[test]
    fn secret_provider_load_rejects_unknown_kind() {
        let file = TempConfig::new(
            "sp_bad_kind",
            "[secret_provider]\norder = [\"nope\"]\n",
        );
        let err = Config::load(file.path()).unwrap_err();
        assert!(format!("{err}").contains("secret_provider.order"));
    }

    #[test]
    fn secret_provider_load_rejects_empty_order() {
        let file = TempConfig::new("sp_empty_order", "[secret_provider]\ncache_ttl_secs = 10\n");
        assert!(Config::load(file.path()).is_err());
    }

    #[test]
    fn secret_provider_kind_parse_roundtrip() {
        for kind in [
            SecretProviderKind::Keyring,
            SecretProviderKind::Env,
            SecretProviderKind::OnePassword,
            SecretProviderKind::Bitwarden,
            SecretProviderKind::KeePassXc,
        ] {
            assert_eq!(SecretProviderKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(SecretProviderKind::parse(""), None);
        assert_eq!(SecretProviderKind::parse(" env "), Some(SecretProviderKind::Env));
    }

    #[test]
    fn secret_provider_section_survives_serialisation_without_values() {
        // The section holds references only; a save must round-trip it
        // unchanged and never invent a value field.
        let cfg: Config = toml::from_str(
            "[secret_provider]\norder = [\"env\"]\ncache_ttl_secs = 0\n",
        )
        .unwrap();
        let out = toml::to_string(&cfg).unwrap();
        assert!(out.contains("[secret_provider]"));
        let back: Config = toml::from_str(&out).unwrap();
        assert_eq!(back.secret_provider, cfg.secret_provider);
    }

    #[test]
    fn audit_absent_by_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.audit, AuditConfig::default());
        assert!(!cfg.audit.enabled, "the journal is opt-in");
        assert_eq!(cfg.audit.retention_days, DEFAULT_AUDIT_RETENTION_DAYS);
        assert_eq!(cfg.audit.max_file_mb, DEFAULT_AUDIT_MAX_FILE_MB);
        assert!(!cfg.audit.hash_chain);
        assert!(cfg.audit.path.is_none());
    }

    #[test]
    fn audit_section_parses_with_defaults() {
        let cfg: Config = toml::from_str("[audit]\nenabled = true\n").unwrap();
        assert!(cfg.audit.enabled);
        assert_eq!(cfg.audit.retention_days, DEFAULT_AUDIT_RETENTION_DAYS);
        assert_eq!(cfg.audit.max_file_mb, DEFAULT_AUDIT_MAX_FILE_MB);
        assert!(!cfg.audit.hash_chain);
        cfg.audit.validate().unwrap();
    }

    #[test]
    fn audit_full_section_roundtrips() {
        let cfg: Config = toml::from_str(
            "[audit]\nenabled = true\npath = \"/var/log/filar\"\nretention_days = 7\nmax_file_mb = 25\nhash_chain = true\n",
        )
        .unwrap();
        assert_eq!(cfg.audit.path.as_deref(), Some(std::path::Path::new("/var/log/filar")));
        assert_eq!(cfg.audit.retention_days, 7);
        assert_eq!(cfg.audit.max_file_mb, 25);
        assert!(cfg.audit.hash_chain);
        let out = toml::to_string(&cfg).unwrap();
        assert!(out.contains("[audit]"));
        let back: Config = toml::from_str(&out).unwrap();
        assert_eq!(back.audit, cfg.audit);
    }

    #[test]
    fn audit_zero_max_file_mb_rejected_by_name() {
        let cfg: Config = toml::from_str("[audit]\nmax_file_mb = 0\n").unwrap();
        let msg = format!("{}", cfg.audit.validate().unwrap_err());
        assert!(msg.contains("max_file_mb"), "{msg}");
    }

    #[test]
    fn audit_empty_path_rejected_by_name() {
        let cfg: Config = toml::from_str("[audit]\npath = \"\"\n").unwrap();
        let msg = format!("{}", cfg.audit.validate().unwrap_err());
        assert!(msg.contains("path"), "{msg}");
    }

    #[test]
    fn audit_load_rejects_zero_max_file_mb() {
        let file = TempConfig::new("audit_bad_mb", "[audit]\nenabled = true\nmax_file_mb = 0\n");
        let err = Config::load(file.path()).unwrap_err();
        assert!(format!("{err}").contains("audit"));
        assert!(format!("{err}").contains("max_file_mb"));
    }

    #[test]
    fn audit_retention_zero_is_valid() {
        let cfg: Config = toml::from_str("[audit]\nretention_days = 0\n").unwrap();
        cfg.audit.validate().unwrap();
    }
}
