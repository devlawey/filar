//! Core crate: shared types, error handling, configuration, and secrets.
//!
//! This crate provides the foundation for the entire workspace:
//! - [`error`]: Error types and a unified `Result` alias.
//! - [`config`]: Configuration loading from TOML files and environment variables.
//! - [`secrets`]: Secure reading of API keys and other secrets from the environment.
//! - [`audit`]: Local append-only audit journal (#696).
//! - [`fleet_checks`]: The declarative catalog of fleet checks (built-in + user).
//! - [`fleet_op`]: Fleet operations — one question, a frozen set of hosts.
//! - [`os_family`]: Which family of OS a host belongs to, for command variants.

pub mod audit;
pub mod chat;
pub mod compaction;
pub mod config;
pub mod error;
pub mod fleet_checks;
pub mod fleet_file_check;
pub mod fleet_op;
pub mod kube_pod;
pub mod log_sources;
pub mod os_family;
pub mod secrets;
pub mod session;

pub use audit::{
    secret_snapshot, verify_chain, AuditDecision, AuditDecisionSource, AuditRecord, AuditTarget,
    AuditWriter, ChainOutcome, ChainVerifyReport, DEFAULT_AUDIT_MAX_BYTES, GENESIS_HASH,
};
pub use chat::{ChatBlock, ToolInvocation, SHELL_ESCAPE_EXPLANATION};
pub use compaction::{
    compact_history, compaction_boundary, should_compact, transcript_for_summary,
    DEFAULT_KEEP_TURNS,
};
pub use config::{
    is_read_only_db_target, is_read_only_net_target, is_read_only_target, is_read_only_winrm_target, net_target_matches_group, select_hosts_for_group, tag_policy_floor, target_matches_group,
    validate_canary_hosts,
    AuditConfig, CanaryRequirement, CanarySettings, CommandConfirmMode, Config, DbEngine, DbPasswordSource, DbSslMode, DbTarget, HostGroup,
    HostGroupPolicy, HostKeyPolicy,
    KeePassXcProviderConfig, KubeCluster, KubeGroup, LlmConfig, LlmProfile, NetAuth,
    NetPasswordSource, NetTarget, NetVendor, ProviderItemsConfig,
    RiskScorerConfig, RiskScorerKind, SecretProviderConfig, SecretProviderKind, SshAuth, SshTarget,
    SlashAlias, TagPolicy, TimeoutConfig, WinrmAuth, WinrmPasswordSource, WinrmTarget, WinrmTransport,
    DEFAULT_AUDIT_MAX_FILE_MB, DEFAULT_AUDIT_RETENTION_DAYS,
    DEFAULT_COMMAND_TIMEOUT_SECS, DEFAULT_COMPACT_AT_TOKENS, DEFAULT_DB_MAX_BYTES, DEFAULT_DB_MAX_ROWS,
    DEFAULT_DB_TIMEOUT_SECS, DEFAULT_MYSQL_PORT, DEFAULT_POSTGRES_PORT, DEFAULT_KUBE_REQUEST_TIMEOUT_SECS,
    DEFAULT_MAX_TOKENS, DEFAULT_NET_PORT, DEFAULT_NET_TIMEOUT_SECS, DEFAULT_RISK_DANGER_BELOW, DEFAULT_RISK_SCORER_TIMEOUT_SECS,
    DEFAULT_RISK_WARN_BELOW, DEFAULT_SECRET_CACHE_TTL_SECS, DEFAULT_WINRM_HTTPS_PORT,
    DEFAULT_WINRM_HTTP_PORT, DEFAULT_WINRM_TIMEOUT_SECS, MAX_KUBE_REQUEST_TIMEOUT_SECS,
    MAX_RISK_SCORER_TIMEOUT_SECS,
};
pub use error::{CoreError, Result};
pub use fleet_checks::{
    user_catalog_path, CheckSource, CommandForOs, CommandSpec, FleetCheck, FleetCheckCatalog,
    RejectedCheck, DEFAULT_COMMAND_KEY, USER_CATALOG_ENV, USER_CATALOG_FILE,
};
pub use fleet_file_check::{FileBaseline, FileProbe, FileReference};
pub use fleet_op::{
    FleetMember, FleetOperation, FleetTarget, HostHandle, HostProgress, KubePodRef, KubeScopeRef, NetMember,
    OperationId,
};
pub use kube_pod::{PodLimits, PodRef, PodSelector};
pub use log_sources::{K8sFieldPreset, K8sFields, LogAuth, LogSourceConfig, LogSourceKind};
pub use os_family::{OsFamily, OS_RELEASE_COMMAND};
pub use secrets::{
    contains_secret_marker, redact, redact_secrets, secret_marker, ssh_cred_name,
    ssh_key_passphrase_name, ssh_target_display_name,
    BitwardenProvider, ChainSecretProvider, EnvSecretProvider, KeePassXcProvider,
    KeyringSecretProvider, OnePasswordProvider, SecretProvider, StaticSecretProvider,
    DEFAULT_SECRET_CLI_TIMEOUT_SECS,
};
pub use session::{
    default_base_dir, FleetSnapshot, KubePodSnapshot, KubeSessionSnapshot, ProfileUsage, Session, SessionMeta,
    SessionStore,
};
