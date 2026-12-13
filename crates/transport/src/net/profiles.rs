//! Vendor profiles for [`PromptExecutor`](super::PromptExecutor) (#714).
//!
//! A profile is data — prompt, pager, setup and error patterns, destructive
//! commands, privileged mode and the configuration model — never a branch
//! in the executor. This module holds the profiles for Cisco IOS, IOS-XE,
//! NX-OS, Juniper Junos (#714) and MikroTik RouterOS (#715).
//!
//! Vendor differences worth knowing are recorded in `docs/PLATFORM_NOTES.md`
//! ("Network device CLIs").

use filar_core::{NetTarget, NetVendor, Result};

use super::{ConfigModel, EnableSpec, IdentifySpec, PromptProfile};

/// Cisco prompt: host name, an optional mode in parentheses
/// (`(config-if)`), then `>` (user EXEC) or `#` (privileged EXEC).
const CISCO_PROMPT: &str = r"^[A-Za-z0-9][\w.:/-]*(\([\w.:/-]+\))?[>#] ?$";

/// NX-OS has no user EXEC mode: every prompt ends in `#`.
const NXOS_PROMPT: &str = r"^[A-Za-z0-9][\w.:/-]*(\([\w.:/-]+\))?# ?$";

/// Junos prompt: `user@host>` (operational) or `user@host#` (configuration).
const JUNOS_PROMPT: &str = r"^[\w.-]+@[\w.-]+[>#] ?$";

/// Cisco pager: ` --More-- `.
const CISCO_PAGER: &str = r"-- ?More ?--";

/// Junos pager: `---(more)---`, `---(more 45%)---`.
const JUNOS_PAGER: &str = r"---\(more( \d+%)?\)---";

/// Commands that change a Cisco device's stored state or availability.
const CISCO_DESTRUCTIVE: &[&str] = &[
    r"^(?i)wr(i(te?)?)?(\s+mem(o(ry?)?)?)?$",
    r"^(?i)write\s+erase\b",
    r"^(?i)copy\s+\S+\s+(startup-config|start)\b",
    r"^(?i)reload\b",
    r"^(?i)erase\b",
    r"^(?i)delete\b",
    r"^(?i)format\b",
];

impl PromptProfile {
    /// The built-in profile for `vendor`.
    pub fn for_vendor(vendor: NetVendor) -> Self {
        match vendor {
            NetVendor::Ios => cisco_ios("cisco-ios"),
            NetVendor::Iosxe => cisco_ios("cisco-iosxe"),
            NetVendor::Nxos => cisco_nxos(),
            NetVendor::Junos => juniper_junos(),
            NetVendor::Routeros => mikrotik_routeros(),
        }
    }

    /// The profile for a configured `[[net_targets]]` entry: the vendor's
    /// built-in profile with the target's `prompt_regex`, if set, replacing
    /// the vendor prompt. Errors when the resulting profile is invalid.
    pub fn for_target(target: &NetTarget) -> Result<Self> {
        let mut profile = Self::for_vendor(target.vendor);
        if let Some(prompt) = &target.prompt_regex {
            profile.prompt_patterns = vec![prompt.clone()];
        }
        profile.validate()?;
        Ok(profile)
    }
}

/// Cisco IOS and IOS-XE share their CLI: `terminal length 0`, `% …` errors,
/// `enable` with a password prompt, changes apply to the running config.
fn cisco_ios(name: &str) -> PromptProfile {
    PromptProfile {
        name: name.into(),
        prompt_patterns: vec![CISCO_PROMPT.into()],
        pager_patterns: vec![CISCO_PAGER.into()],
        pager_continue: " ".into(),
        pager_quit: "q".into(),
        setup_commands: vec!["terminal length 0".into()],
        error_patterns: vec![
            r"^% (Invalid input|Ambiguous command|Incomplete command|Unknown command)".into(),
            r"^% (Bad secrets|Bad passwords?|Access denied|Authorization failed)".into(),
            r"^% (Error|Invalid)\b".into(),
        ],
        interrupt: "\u{3}".into(),
        line_ending: "\n".into(),
        strip_patterns: Vec::new(),
        destructive_patterns: CISCO_DESTRUCTIVE.iter().map(|p| (*p).into()).collect(),
        enable: Some(EnableSpec {
            command: "enable".into(),
            password_prompt: r"^Password: ?$".into(),
            privileged_prompt: r"# ?$".into(),
        }),
        config_model: ConfigModel::Running,
        login_suffix: None,
        identify: Some(IdentifySpec {
            command: "show version".into(),
            model_pattern: r"(?mi)^(?:Model Number\s*:\s*(\S+)|cisco (\S+) .*(?:processor|bytes of memory))".into(),
            version_pattern: r"(?m)\bVersion ([^,\s]+)".into(),
        }),
    }
}

/// Cisco NX-OS: role-based access instead of `enable`, `#` prompts only,
/// its own `% Invalid command` wording.
fn cisco_nxos() -> PromptProfile {
    PromptProfile {
        name: "cisco-nxos".into(),
        prompt_patterns: vec![NXOS_PROMPT.into()],
        pager_patterns: vec![CISCO_PAGER.into()],
        pager_continue: " ".into(),
        pager_quit: "q".into(),
        setup_commands: vec!["terminal length 0".into()],
        error_patterns: vec![
            r"^% (Invalid command|Incomplete command|Invalid parameter|Invalid number|Invalid range)".into(),
            r"^% (Permission denied|Invalid ip address|Ambiguous command)".into(),
            r"(?i)^syntax error".into(),
        ],
        interrupt: "\u{3}".into(),
        line_ending: "\n".into(),
        strip_patterns: Vec::new(),
        destructive_patterns: vec![
            // NX-OS has no `write memory`, but a `cli alias` can add it.
            CISCO_DESTRUCTIVE[0].into(),
            r"^(?i)copy\s+\S+\s+(startup-config|start)\b".into(),
            r"^(?i)write\s+erase\b".into(),
            r"^(?i)reload\b".into(),
            r"^(?i)delete\b".into(),
            r"^(?i)install\s+all\b".into(),
        ],
        enable: None,
        config_model: ConfigModel::Running,
        login_suffix: None,
        identify: Some(IdentifySpec {
            command: "show version".into(),
            model_pattern: r"(?m)^\s*cisco (Nexus\S*(?: \S+)?) [Cc]hassis".into(),
            version_pattern: r"(?mi)^\s*NXOS: version (\S+)".into(),
        }),
    }
}

/// Juniper Junos: `set cli screen-length 0`, `user@host>` prompts, a
/// candidate configuration that takes effect only on `commit`.
fn juniper_junos() -> PromptProfile {
    PromptProfile {
        name: "juniper-junos".into(),
        prompt_patterns: vec![JUNOS_PROMPT.into()],
        pager_patterns: vec![JUNOS_PAGER.into()],
        pager_continue: " ".into(),
        pager_quit: "q".into(),
        setup_commands: vec!["set cli screen-length 0".into()],
        error_patterns: vec![
            r"(?i)^(error:|syntax error|unknown command|missing argument|invalid (value|interface|numeric))".into(),
        ],
        interrupt: "\u{3}".into(),
        line_ending: "\n".into(),
        // Routing-engine marker printed before every prompt on
        // multi-RE chassis and virtual chassis.
        strip_patterns: vec![r"^\{(master|backup|linecard|primary|secondary)(:\d+)?\}$".into()],
        destructive_patterns: vec![
            r"^commit\b".into(),
            r"^request\s+system\s+(reboot|halt|power-off|zeroize|software)\b".into(),
        ],
        enable: None,
        config_model: ConfigModel::Candidate {
            enter: "configure".into(),
            compare: "show | compare".into(),
            commit: "commit".into(),
            discard: "rollback 0".into(),
            leave: "exit".into(),
        },
        login_suffix: None,
        identify: Some(IdentifySpec {
            command: "show version".into(),
            model_pattern: r"(?m)^Model: (\S+)".into(),
            version_pattern: r"(?m)^Junos: (\S+)".into(),
        }),
    }
}

/// RouterOS prompt: `[user@identity] >`, with an optional menu path
/// (`[admin@MikroTik] /ip address>`, `/ip/route>` on v7). In safe mode the
/// marker `<SAFE>` takes the place of the final `>`
/// (`[admin@MikroTik] /ip/route<SAFE>`, `[admin@MikroTik] <SAFE>`).
const ROUTEROS_PROMPT: &str = r"^\[[^\]@\s]+@[^\]]+\] ?(/[\w/ -]*?)?(>|<SAFE>) ?$";

/// MikroTik RouterOS: `/path command` syntax, no in-session pager command
/// (terminal options travel in the login name), plain-text errors without a
/// prefix, changes that apply at once with an optional safe mode.
fn mikrotik_routeros() -> PromptProfile {
    PromptProfile {
        name: "mikrotik-routeros".into(),
        prompt_patterns: vec![ROUTEROS_PROMPT.into()],
        // Shown by `print` when output exceeds the terminal height; the
        // login suffix sets a tall terminal, so this is only a fallback.
        pager_patterns: vec![r"-- \[Q quit\|D dump\|(down|C-z pause)[^\]]*\]".into()],
        // `d` dumps the rest without further pages.
        pager_continue: "d".into(),
        pager_quit: "q".into(),
        setup_commands: Vec::new(),
        error_patterns: vec![
            r"^(bad command name|no such (item|command|command prefix)|input does not match)\b".into(),
            r"^(expected end of command|syntax error|invalid value|ambiguous value|failure:|missing value)".into(),
            r"^(not enough permissions|action timed out)".into(),
        ],
        interrupt: "\u{3}".into(),
        line_ending: "\r\n".into(),
        strip_patterns: Vec::new(),
        // Path components may be separated by spaces or slashes
        // (`/system package downgrade` = `/system/package/downgrade`).
        destructive_patterns: vec![
            r"(^|[/\s])(reboot|shutdown|reset-configuration)([/\s]|$)".into(),
            r"(^|[/\s])(remove|disable|enable)([/\s]|$)".into(),
            r"^/?system[/\s]+package[/\s]+(downgrade|uninstall)\b".into(),
            r"^/?system[/\s]+routerboard[/\s]+upgrade\b".into(),
            r"^/?(user|password)\b.*[/\s](set|add)([/\s]|$)".into(),
            r"^/?password([/\s]|$)".into(),
        ],
        enable: None,
        config_model: ConfigModel::SafeMode {
            toggle: "\u{18}".into(),
        },
        login_suffix: Some("+ct511w4098h".into()),
        identify: Some(IdentifySpec {
            command: "/system resource print".into(),
            model_pattern: r"(?m)^\s*board-name:\s*(.+?)\s*$".into(),
            version_pattern: r"(?m)^\s*version:\s*(.+?)\s*$".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_built_in_profile_is_valid() {
        for vendor in NetVendor::ALL {
            PromptProfile::for_vendor(vendor)
                .validate()
                .unwrap_or_else(|e| panic!("{vendor:?}: {e}"));
        }
    }

    #[test]
    fn cisco_prompts() {
        let p = PromptProfile::for_vendor(NetVendor::Ios).compile().unwrap();
        for ok in ["core-sw1>", "core-sw1#", "core-sw1(config)#", "core-sw1(config-if)#", "R1# "] {
            assert!(p.is_prompt(ok), "{ok}");
        }
        for no in ["core-sw1>show version", "% Invalid input", "50%", "netops@mx1>"] {
            assert!(!p.is_prompt(no), "{no}");
        }
        assert!(p.pager_start(" --More-- ").is_some());
    }

    #[test]
    fn nxos_prompts_have_no_user_mode() {
        let p = PromptProfile::for_vendor(NetVendor::Nxos).compile().unwrap();
        assert!(p.is_prompt("nx1#"));
        assert!(p.is_prompt("nx1(config-if)# "));
        assert!(!p.is_prompt("nx1>"));
    }

    #[test]
    fn junos_prompts_and_pager() {
        let p = PromptProfile::for_vendor(NetVendor::Junos).compile().unwrap();
        assert!(p.is_prompt("netops@mx1> "));
        assert!(p.is_prompt("netops@mx1# "));
        assert!(!p.is_prompt("mx1>"));
        assert!(!p.is_prompt("netops@mx1% "), "the shell prompt is not the CLI");
        assert!(p.pager_start("---(more)---").is_some());
        assert!(p.pager_start("---(more 45%)---").is_some());
        assert!(p.is_strip("{master:0}"));
        assert!(!p.is_strip("[edit]"), "configuration context stays in the output");
    }

    #[test]
    fn destructive_commands_per_vendor() {
        let ios = PromptProfile::for_vendor(NetVendor::Ios);
        for cmd in ["write memory", "wr", "wr mem", "copy running-config startup-config", "reload", "write erase"] {
            assert!(ios.is_destructive(cmd), "{cmd}");
        }
        for cmd in ["show running-config", "configure terminal", "write-something"] {
            assert!(!ios.is_destructive(cmd), "{cmd}");
        }
        let junos = PromptProfile::for_vendor(NetVendor::Junos);
        for cmd in ["commit", "commit confirmed 5", "commit and-quit", "request system reboot"] {
            assert!(junos.is_destructive(cmd), "{cmd}");
        }
        for cmd in ["show | compare", "set system host-name x", "rollback 0", "configure"] {
            assert!(!junos.is_destructive(cmd), "{cmd}");
        }
        let nxos = PromptProfile::for_vendor(NetVendor::Nxos);
        assert!(nxos.is_destructive("copy running-config startup-config"));
        assert!(nxos.is_destructive("write memory"));
        assert!(!nxos.is_destructive("show running-config"));
    }

    #[test]
    fn config_models() {
        assert_eq!(PromptProfile::for_vendor(NetVendor::Ios).config_model, ConfigModel::Running);
        assert_eq!(PromptProfile::for_vendor(NetVendor::Nxos).config_model, ConfigModel::Running);
        match PromptProfile::for_vendor(NetVendor::Junos).config_model {
            ConfigModel::Candidate { enter, compare, commit, .. } => {
                assert_eq!((enter.as_str(), compare.as_str(), commit.as_str()), ("configure", "show | compare", "commit"));
            }
            other => panic!("{other:?}"),
        }
        assert!(PromptProfile::for_vendor(NetVendor::Ios).enable.is_some());
        assert!(PromptProfile::for_vendor(NetVendor::Nxos).enable.is_none());
        assert!(PromptProfile::for_vendor(NetVendor::Junos).enable.is_none());
    }

    #[test]
    fn target_prompt_regex_overrides_the_vendor_prompt() {
        let mut target = NetTarget::new("edge", "10.0.0.1", NetVendor::Iosxe, "netops");
        assert_eq!(PromptProfile::for_target(&target).unwrap().name, "cisco-iosxe");
        target.prompt_regex = Some(r"^EDGE-\d+[>#]$".into());
        let p = PromptProfile::for_target(&target).unwrap();
        assert_eq!(p.prompt_patterns, vec![r"^EDGE-\d+[>#]$".to_string()]);
        let routeros = NetTarget::new("rb", "10.0.0.9", NetVendor::Routeros, "admin");
        assert_eq!(PromptProfile::for_target(&routeros).unwrap().name, "mikrotik-routeros");
    }

    #[test]
    fn routeros_prompts_pager_and_errors() {
        let p = PromptProfile::for_vendor(NetVendor::Routeros).compile().unwrap();
        for ok in [
            "[admin@MikroTik] > ",
            "[admin@MikroTik] >",
            "[admin@edge-rb4011] /ip address> ",
            "[admin@MikroTik] /ip/route<SAFE>",
            "[admin@MikroTik] <SAFE>",
            "[admin@MikroTik] /ip/route> ",
            "[admin@MikroTik] /interface bridge port> ",
        ] {
            assert!(p.is_prompt(ok), "{ok}");
        }
        for no in [
            "[admin@MikroTik] > /ip address print",
            "admin@MikroTik >",
            "[admin@MikroTik] <SAFE> >",
            "R1#",
            "50%",
        ] {
            assert!(!p.is_prompt(no), "{no}");
        }
        assert!(p.pager_start("-- [Q quit|D dump|down]").is_some());
        assert!(p.pager_start("-- [Q quit|D dump|C-z pause]").is_some());
        for err in [
            "bad command name adress (line 1 column 5)",
            "no such item",
            "input does not match any value of type",
            "expected end of command (line 1 column 14)",
            "failure: already have such address",
        ] {
            assert!(p.is_error(err), "{err}");
        }
        assert!(!p.is_error("Flags: D - DYNAMIC"));
    }

    #[test]
    fn routeros_destructive_and_read_only_commands() {
        let p = PromptProfile::for_vendor(NetVendor::Routeros);
        for cmd in [
            "/system reboot",
            "/system reset-configuration no-defaults=yes",
            "/ip address remove 0",
            "/interface disable ether2",
            "/system package downgrade",
            "/system/package/downgrade",
            "/system/reboot",
            "/ip/address/remove 0",
            "/user enable 0",
            "/user/set admin group=read",
            "/password",
            "system shutdown",
        ] {
            assert!(p.is_destructive(cmd), "{cmd}");
        }
        for cmd in [
            "/ip address print",
            "/system resource print",
            "/system/resource/print",
            "/interface print detail",
            "/export",
            "/user print",
        ] {
            assert!(!p.is_destructive(cmd), "{cmd}");
        }
        assert_eq!(p.config_model, ConfigModel::SafeMode { toggle: "\u{18}".into() });
        assert_eq!(p.login_suffix.as_deref(), Some("+ct511w4098h"));
        assert!(p.enable.is_none());
    }

    #[test]
    fn identify_parses_model_and_version() {
        let p = PromptProfile::for_vendor(NetVendor::Routeros).compile().unwrap();
        let spec = p.identify.as_ref().unwrap();
        let info = spec.parse(
            "                   uptime: 3d4h12m\n                  version: 7.12.1 (stable)\n               board-name: CHR\n",
        );
        assert_eq!(info.model.as_deref(), Some("CHR"));
        assert_eq!(info.version.as_deref(), Some("7.12.1 (stable)"));
        assert_eq!(spec.parse("nothing here"), super::super::DeviceInfo::default());
    }

    /// Manual check against real hardware or an emulator (vrnetlab,
    /// Containerlab). Set `FILAR_TEST_NET_HOST`, `FILAR_TEST_NET_USER`,
    /// `FILAR_TEST_NET_VENDOR` (`ios`, `iosxe`, `nxos`, `junos`, `routeros`),
    /// optionally `FILAR_TEST_NET_PORT`, and `SSH_PASSWORD`; with
    /// `FILAR_TEST_NET_ENABLE` (an environment variable *name* holding the
    /// enable secret) the Cisco enable path is exercised too.
    #[tokio::test]
    #[ignore = "needs a network device or emulator (FILAR_TEST_NET_*)"]
    async fn live_device_roundtrip() {
        use crate::{CommandExecutor, PromptExecutor, SshTransportConfig};
        use filar_core::{EnvSecretProvider, HostKeyPolicy, SshAuth, SshTarget};
        use std::sync::Arc;

        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"));
        let vendor = env("FILAR_TEST_NET_VENDOR");
        let vendor = NetVendor::ALL
            .into_iter()
            .find(|v| v.as_str() == vendor)
            .expect("FILAR_TEST_NET_VENDOR");
        let target = SshTarget {
            name: "live-net".into(),
            host: env("FILAR_TEST_NET_HOST"),
            port: std::env::var("FILAR_TEST_NET_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(22),
            user: env("FILAR_TEST_NET_USER"),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::AcceptNew,
            tags: Vec::new(),
        };
        let profile = PromptProfile::for_vendor(vendor);
        let exec = PromptExecutor::connect(
            target,
            profile,
            SshTransportConfig::default(),
            Arc::new(EnvSecretProvider::new()),
        )
        .await
        .expect("connect");
        // RouterOS has no `show`; its version probe is the identify command.
        let probe = if vendor == NetVendor::Routeros { "/system resource print" } else { "show version" };
        let r = exec.run(probe).await.expect("version probe");
        assert!(!r.stdout.is_empty());
        assert_eq!(r.stderr, "", "{}", r.stdout);
        let r = exec.run("show filar-no-such-command").await.expect("bad command");
        assert!(!r.stderr.is_empty(), "the error heuristic should catch: {}", r.stdout);
        if let Ok(name) = std::env::var("FILAR_TEST_NET_ENABLE") {
            exec.enable(Arc::new(EnvSecretProvider::new()), &name).await.expect("enable");
            assert!(exec.is_privileged());
        }
        exec.close().await.unwrap();
    }
}
