//! The confirmation gate over a fleet (#435).
//!
//! Решения по развилкам 14, 20, 10. A read-only group never writes (#419),
//! so what the user approves is not "this command on twelve machines" but
//! "read this on these twelve" — **one** approval covers the whole radius.
//!
//! # Scope follows what the command does, not how many hosts there are
//!
//! [`approval_scope`] is the model: a command the transport's read-only
//! allowlist accepts ([`filar_transport::check_read_only`]) needs one
//! approval ([`ApprovalScope::Once`]); anything else would need an approval
//! **per host** ([`ApprovalScope::PerHost`]). That second path is written
//! into the model now so a future fleet write cannot arrive as "one click
//! for twelve hosts". [`fleet_gate`] — the read-only group's gate — refuses
//! such a command before the user is asked, whatever the answer would have
//! been.
//!
//! # The canary path (#702)
//!
//! [`fleet_gate_for`] takes the group's policy and the fleet tab's effective
//! confirmation mode. The per-host path opens **only** for a
//! [`HostGroupPolicy::Canary`] group and only in `always` or `explain`: in
//! `never` and `allowlist` a write is refused with the reason before it
//! runs. A read-only group refuses writes exactly as before — the gate and
//! the members' `ReadOnlyExecutor` are two independent layers. The staged
//! plan itself is [`crate::fleet_write::FleetWritePlan`]; each of its two
//! stages is approved on its own.
//!
//! # Two layers, on purpose
//!
//! The gate decides whether the user is asked. Each host's
//! `ReadOnlyExecutor` decides, independently, that a write never reaches
//! it. The gate reuses the same allowlist, so the two cannot disagree on
//! what a write is, and the refusal comes before a dialog that could never
//! lead anywhere.

use filar_core::{tag_policy_floor, CommandConfirmMode, HostGroupPolicy, TagPolicy};
use filar_transport::readonly::check_read_only;

/// How many approvals a fleet command needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalScope {
    /// Read-only: one approval covers every host of the radius.
    Once,
    /// Changes state: every host must be approved on its own — one
    /// approval never stands for the others. Reached only through a canary
    /// group (#702).
    PerHost,
}

impl ApprovalScope {
    /// Approvals required to run over `hosts` hosts.
    pub fn approvals_needed(self, hosts: usize) -> usize {
        match self {
            ApprovalScope::Once => hosts.min(1),
            ApprovalScope::PerHost => hosts,
        }
    }

    /// Whether `approvals` affirmative answers cover `hosts` hosts.
    ///
    /// For [`PerHost`](Self::PerHost), fewer than one per host is not
    /// enough — one approval can never stand for the others.
    pub fn is_covered(self, hosts: usize, approvals: usize) -> bool {
        approvals >= self.approvals_needed(hosts)
    }
}

/// The scope a command falls under in a fleet.
pub fn approval_scope(command: &str) -> ApprovalScope {
    if check_read_only(command).is_ok() {
        ApprovalScope::Once
    } else {
        ApprovalScope::PerHost
    }
}

/// The reason shown to the user when the gate refuses a write: they were
/// never asked, so the feed says who said no and why.
pub const FLEET_WRITE_DENIED: &str = "the fleet is read-only, nothing was sent to any host";

/// What the gate does with a command proposed in a fleet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetGate {
    /// Ask the user, with this scope.
    Ask(ApprovalScope),
    /// Refuse without asking; the text is the tool result for the model.
    Refuse(String),
}

/// Decide what the gate does with `command` in a **read-only** group.
///
/// Read-only → [`FleetGate::Ask`] with [`ApprovalScope::Once`]. Everything
/// else → [`FleetGate::Refuse`]: no approval, however given, lets a write
/// through. Same as [`fleet_gate_for`] with
/// [`FleetGateContext::read_only`].
pub fn fleet_gate(command: &str) -> FleetGate {
    fleet_gate_for(command, &FleetGateContext::read_only())
}

/// What the gate needs to know about the fleet besides the command (#702).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FleetGateContext {
    /// The policy of the group the fleet was opened over.
    pub policy: HostGroupPolicy,
    /// The fleet tab's effective confirmation mode, already tightened by
    /// the members' tag policies ([`fleet_confirm_mode`]).
    pub confirm_mode: CommandConfirmMode,
}

impl FleetGateContext {
    /// A read-only group: writes are refused whatever the mode.
    pub fn read_only() -> Self {
        Self {
            policy: HostGroupPolicy::ReadOnly,
            confirm_mode: CommandConfirmMode::Always,
        }
    }
}

/// The confirmation mode of a fleet over members carrying `member_tags`:
/// the tab's `global` mode tightened by every member's tag policies (#414).
///
/// A tag can only tighten — the strictest floor over all members wins, so
/// one `prod` host makes the whole fleet as strict as `prod` demands.
pub fn fleet_confirm_mode<'a>(
    global: CommandConfirmMode,
    policies: &[TagPolicy],
    member_tags: impl IntoIterator<Item = &'a [String]>,
) -> CommandConfirmMode {
    member_tags
        .into_iter()
        .filter_map(|tags| tag_policy_floor(global, policies, tags))
        .fold(global, CommandConfirmMode::strictest)
}

/// Decide what the gate does with `command` in a fleet described by `ctx`.
///
/// - A Ctrl+P secret placeholder → refused in every group.
/// - A read-only command → [`FleetGate::Ask`] with [`ApprovalScope::Once`].
/// - A write in a read-only group → refused before anyone is asked.
/// - A write in a canary group with `confirm_mode` `always` or `explain` →
///   [`FleetGate::Ask`] with [`ApprovalScope::PerHost`]; with `never` or
///   `allowlist` → refused with the reason, before it runs.
pub fn fleet_gate_for(command: &str, ctx: &FleetGateContext) -> FleetGate {
    // A Ctrl+P secret was typed for one host (#436). `$` used to keep it
    // out on its own, but inside single quotes `$` is literal since #515,
    // so the placeholder is refused by name.
    if command.contains("$FILAR_SECRET") {
        return FleetGate::Refuse(read_only_refusal(
            "Ctrl+P secrets ($FILAR_SECRET_N) are not available in a fleet",
        ));
    }
    let reason = match check_read_only(command) {
        Ok(()) => return FleetGate::Ask(ApprovalScope::Once),
        Err(reason) => reason,
    };
    match ctx.policy {
        HostGroupPolicy::ReadOnly => FleetGate::Refuse(read_only_refusal(&reason)),
        HostGroupPolicy::Canary => match ctx.confirm_mode {
            CommandConfirmMode::Always | CommandConfirmMode::Explain => {
                FleetGate::Ask(ApprovalScope::PerHost)
            }
            mode @ (CommandConfirmMode::Never | CommandConfirmMode::Allowlist) => {
                FleetGate::Refuse(format!(
                    "Error: a write across a canary group needs the fleet's confirmation \
                     mode to be always or explain, and it is {}; nothing was sent to any \
                     host. Ask the user to switch the mode with F2, or use read-only \
                     commands.",
                    confirm_mode_name(mode)
                ))
            }
        },
    }
}

/// [`fleet_gate_for`] over a fleet whose members are held to `catalogs`
/// (#718): a command at least one member's catalog takes is a read — one
/// approval for the radius (members whose catalog does not take it are not
/// asked). Empty `catalogs` means POSIX only, i.e. [`fleet_gate_for`].
///
/// A fleet with network devices never writes, whatever its policy: a
/// canary write needs an SSH canary host (#701), and there is no staged
/// write for a device CLI.
pub fn fleet_gate_over(
    command: &str,
    ctx: &FleetGateContext,
    catalogs: &[filar_transport::ReadOnlyCatalog],
) -> FleetGate {
    use filar_transport::ReadOnlyCatalog;
    if catalogs.is_empty() || catalogs == [ReadOnlyCatalog::Posix] {
        return fleet_gate_for(command, ctx);
    }
    if command.contains("$FILAR_SECRET") {
        return FleetGate::Refuse(read_only_refusal(
            "Ctrl+P secrets ($FILAR_SECRET_N) are not available in a fleet",
        ));
    }
    let mut reason = None;
    for catalog in catalogs {
        match catalog.check(command) {
            Ok(()) => return FleetGate::Ask(ApprovalScope::Once),
            Err(r) => {
                reason.get_or_insert(r);
            }
        }
    }
    let reason = reason.unwrap_or_default();
    if catalogs.iter().any(|c| matches!(c, ReadOnlyCatalog::Network(_))) {
        return FleetGate::Refuse(read_only_refusal(&reason));
    }
    // Only shell catalogs: the ordinary policy decides.
    fleet_gate_for(command, ctx)
}

/// The tool result for a write refused by a read-only group.
fn read_only_refusal(reason: &str) -> String {
    format!(
        "Error: the fleet is read-only, so this command runs on no host: {reason}. \
         Changing state across a fleet would need approval on every host and is \
         not available; use read-only commands, or ask the user to open one host \
         in its own tab with Ctrl+O."
    )
}

/// The config spelling of a confirmation mode, for refusal texts.
fn confirm_mode_name(mode: CommandConfirmMode) -> &'static str {
    match mode {
        CommandConfirmMode::Always => "always",
        CommandConfirmMode::Allowlist => "allowlist",
        CommandConfirmMode::Never => "never",
        CommandConfirmMode::Explain => "explain",
    }
}

/// One line naming the radius, for the Explain (F2) explanation and the
/// transcript: `on 3 hosts: web-1, web-2, db-1`.
pub fn radius_line(hosts: &[String]) -> String {
    let noun = if hosts.len() == 1 { "host" } else { "hosts" };
    format!("on {} {noun}: {}", hosts.len(), hosts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_network_fleet_asks_once_for_a_vendor_read_and_never_lets_a_write_through() {
        use filar_core::NetVendor;
        use filar_transport::ReadOnlyCatalog;
        let cisco = [ReadOnlyCatalog::Network(NetVendor::Iosxe)];
        let canary = FleetGateContext {
            policy: HostGroupPolicy::Canary,
            confirm_mode: CommandConfirmMode::Always,
        };
        for cmd in ["show running-config", "show ip interface brief"] {
            assert_eq!(fleet_gate_over(cmd, &canary, &cisco), FleetGate::Ask(ApprovalScope::Once), "{cmd}");
        }
        for cmd in ["reload", "configure terminal", "uname -r"] {
            assert!(
                matches!(fleet_gate_over(cmd, &canary, &cisco), FleetGate::Refuse(_)),
                "{cmd} must be refused, canary policy or not"
            );
        }
        // A mixed fleet: a shell read and a vendor read both pass.
        let mixed = [ReadOnlyCatalog::Posix, ReadOnlyCatalog::Network(NetVendor::Routeros)];
        let ro = FleetGateContext::read_only();
        assert_eq!(fleet_gate_over("uname -r", &ro, &mixed), FleetGate::Ask(ApprovalScope::Once));
        assert_eq!(fleet_gate_over("/export", &ro, &mixed), FleetGate::Ask(ApprovalScope::Once));
        assert!(matches!(fleet_gate_over("/system reboot", &ro, &mixed), FleetGate::Refuse(_)));
        // POSIX only is the old gate.
        assert_eq!(fleet_gate_over("uname -r", &ro, &[]), fleet_gate("uname -r"));
    }

    #[test]
    fn a_read_only_command_needs_one_approval_for_the_whole_radius() {
        assert_eq!(approval_scope("uname -r"), ApprovalScope::Once);
        assert_eq!(fleet_gate("uname -r"), FleetGate::Ask(ApprovalScope::Once));
        assert_eq!(ApprovalScope::Once.approvals_needed(12), 1);
        assert!(ApprovalScope::Once.is_covered(12, 1));
        assert!(!ApprovalScope::Once.is_covered(12, 0));
        assert_eq!(ApprovalScope::Once.approvals_needed(0), 0);
    }

    #[test]
    fn a_write_needs_an_approval_per_host_and_that_path_is_closed() {
        for cmd in ["rm -rf /tmp/x", "systemctl restart nginx", "uname -r; reboot", "echo x > /etc/motd"] {
            assert_eq!(approval_scope(cmd), ApprovalScope::PerHost, "{cmd}");
            match fleet_gate(cmd) {
                FleetGate::Refuse(text) => {
                    assert!(text.starts_with("Error: the fleet is read-only"), "{text}");
                }
                other => panic!("{cmd}: expected a refusal, got {other:?}"),
            }
        }
        // One approval never stands for twelve hosts.
        assert_eq!(ApprovalScope::PerHost.approvals_needed(12), 12);
        assert!(!ApprovalScope::PerHost.is_covered(12, 1));
        assert!(!ApprovalScope::PerHost.is_covered(12, 11));
        assert!(ApprovalScope::PerHost.is_covered(12, 12));
    }

    fn canary(mode: CommandConfirmMode) -> FleetGateContext {
        FleetGateContext {
            policy: HostGroupPolicy::Canary,
            confirm_mode: mode,
        }
    }

    const WRITES: [&str; 3] = ["systemctl restart nginx", "rm -rf /tmp/x", "echo x > /etc/motd"];

    #[test]
    fn a_read_only_group_still_refuses_writes_in_every_mode() {
        for mode in [
            CommandConfirmMode::Never,
            CommandConfirmMode::Allowlist,
            CommandConfirmMode::Always,
            CommandConfirmMode::Explain,
        ] {
            let ctx = FleetGateContext {
                policy: HostGroupPolicy::ReadOnly,
                confirm_mode: mode,
            };
            for cmd in WRITES {
                let FleetGate::Refuse(text) = fleet_gate_for(cmd, &ctx) else {
                    panic!("{cmd} in a read-only group must be refused ({mode:?})");
                };
                assert!(text.starts_with("Error: the fleet is read-only"), "{text}");
            }
            assert_eq!(fleet_gate_for("uname -r", &ctx), FleetGate::Ask(ApprovalScope::Once));
        }
    }

    #[test]
    fn a_canary_write_in_always_or_explain_asks_per_host() {
        for mode in [CommandConfirmMode::Always, CommandConfirmMode::Explain] {
            for cmd in WRITES {
                assert_eq!(
                    fleet_gate_for(cmd, &canary(mode)),
                    FleetGate::Ask(ApprovalScope::PerHost),
                    "{cmd} ({mode:?})"
                );
            }
            // Reads keep the single approval.
            assert_eq!(
                fleet_gate_for("uname -r", &canary(mode)),
                FleetGate::Ask(ApprovalScope::Once)
            );
        }
    }

    #[test]
    fn a_canary_write_in_never_or_allowlist_is_refused_before_it_runs() {
        for (mode, name) in [
            (CommandConfirmMode::Never, "never"),
            (CommandConfirmMode::Allowlist, "allowlist"),
        ] {
            for cmd in WRITES {
                let FleetGate::Refuse(text) = fleet_gate_for(cmd, &canary(mode)) else {
                    panic!("{cmd} must be refused in {name}");
                };
                assert!(text.contains("always or explain"), "{text}");
                assert!(text.contains(&format!("it is {name}")), "{text}");
                assert!(text.contains("nothing was sent"), "{text}");
            }
        }
    }

    #[test]
    fn a_secret_placeholder_is_refused_in_a_canary_group_too() {
        let FleetGate::Refuse(text) =
            fleet_gate_for("echo $FILAR_SECRET_1 > /etc/x", &canary(CommandConfirmMode::Always))
        else {
            panic!("a secret must never fan out");
        };
        assert!(text.contains("Ctrl+P secrets"), "{text}");
    }

    #[test]
    fn a_prod_tag_tightens_the_fleet_mode_and_never_loosens_it() {
        let prod = TagPolicy {
            tag: "prod".into(),
            confirm_mode: CommandConfirmMode::Explain,
        };
        let loose = TagPolicy {
            tag: "dev".into(),
            confirm_mode: CommandConfirmMode::Never,
        };
        let policies = [prod, loose];
        let web: Vec<String> = vec!["prod".into()];
        let dev: Vec<String> = vec!["dev".into()];
        let plain: Vec<String> = Vec::new();

        // One prod member tightens allowlist to explain for the whole fleet,
        // which is what opens the canary path.
        let mode = fleet_confirm_mode(
            CommandConfirmMode::Allowlist,
            &policies,
            [web.as_slice(), plain.as_slice()],
        );
        assert_eq!(mode, CommandConfirmMode::Explain);
        assert_eq!(
            fleet_gate_for("systemctl restart nginx", &canary(mode)),
            FleetGate::Ask(ApprovalScope::PerHost)
        );

        // A loose tag never opens more than the global mode allows.
        let mode = fleet_confirm_mode(
            CommandConfirmMode::Always,
            &policies,
            [dev.as_slice(), plain.as_slice()],
        );
        assert_eq!(mode, CommandConfirmMode::Always);
        let mode = fleet_confirm_mode(CommandConfirmMode::Allowlist, &policies, [dev.as_slice()]);
        assert_eq!(mode, CommandConfirmMode::Allowlist);
        assert!(matches!(
            fleet_gate_for("systemctl restart nginx", &canary(mode)),
            FleetGate::Refuse(_)
        ));
    }

    #[test]
    fn radius_line_names_every_host() {
        let hosts = vec!["web-1".to_string(), "web-2".to_string()];
        assert_eq!(radius_line(&hosts), "on 2 hosts: web-1, web-2");
        assert_eq!(radius_line(&hosts[..1]), "on 1 host: web-1");
    }

    #[test]
    fn a_secret_placeholder_is_refused_even_in_single_quotes() {
        for cmd in ["grep -c '$FILAR_SECRET_1' /etc/hostname", "echo '$FILAR_SECRET_12'"] {
            let FleetGate::Refuse(text) = fleet_gate(cmd) else {
                panic!("{cmd} must be refused");
            };
            assert!(text.contains("Ctrl+P secrets"), "{text}");
        }
        assert_eq!(fleet_gate("grep -c 'x' /etc/hostname"), FleetGate::Ask(ApprovalScope::Once));
    }
}
