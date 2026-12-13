use std::time::Duration;

use filar_core::config::HostGroup;
use filar_core::error::CoreError;
use filar_core::{NetTarget, NetVendor};

use super::*;
use crate::fleet_run::{run_on_fleet, HostTask};

const IOS_SW1: &str = include_str!("fixtures/ios_sw1.txt");
const IOS_SW2: &str = include_str!("fixtures/ios_sw2.txt");
const IOS_SW3: &str = include_str!("fixtures/ios_sw3.txt");
const JUNOS: &str = include_str!("fixtures/junos.txt");
const ROUTEROS: &str = include_str!("fixtures/routeros.txt");

#[test]
fn capture_commands_are_recognised_per_vendor() {
    for cmd in ["show running-config", "show run", "sh run", "show  running"] {
        assert!(is_config_capture(NetVendor::Iosxe, cmd), "{cmd}");
    }
    for cmd in ["show running-config interface Gi1/0/1", "show running-config | include vlan", "show version"] {
        assert!(!is_config_capture(NetVendor::Ios, cmd), "{cmd}");
    }
    for cmd in ["show configuration", "show configuration | display set", "show conf | disp set"] {
        assert!(is_config_capture(NetVendor::Junos, cmd), "{cmd}");
    }
    assert!(!is_config_capture(NetVendor::Junos, "show configuration interfaces"));
    for cmd in ["/export", "export", "/export terse"] {
        assert!(is_config_capture(NetVendor::Routeros, cmd), "{cmd}");
    }
    assert!(!is_config_capture(NetVendor::Routeros, "/export file=backup"));
    for vendor in [NetVendor::Ios, NetVendor::Iosxe, NetVendor::Nxos, NetVendor::Junos, NetVendor::Routeros] {
        let cmd = config_command(vendor);
        assert!(is_config_capture(vendor, cmd), "{cmd}");
        filar_transport::check_read_only_net(vendor, cmd)
            .unwrap_or_else(|e| panic!("{cmd} must pass the read-only catalog: {e}"));
    }
}

#[test]
fn cisco_normalisation_drops_volatile_lines_and_masks_secrets() {
    let lines = normalize_config(NetVendor::Iosxe, IOS_SW1);
    let text = lines.join("\n");
    for gone in ["Building configuration", "Current configuration", "Last configuration change", "ntp clock-period", "$9$", "s3cret"] {
        assert!(!text.contains(gone), "{gone} survived:\n{text}");
    }
    assert!(lines.iter().all(|l| !l.trim().is_empty() && !l.starts_with('!')));
    assert!(lines.contains(&"enable secret 9 <secret>".to_string()), "{text}");
    assert!(lines.contains(&"username netops privilege 15 secret 9 <secret>".to_string()), "{text}");
    assert!(lines.contains(&"snmp-server community <secret> RO".to_string()), "{text}");
    assert!(lines.contains(&" switchport access vlan 10".to_string()), "indentation is kept");
    assert_eq!(
        normalize_config(NetVendor::Ios, "key chain OSPF\n key 1\n  key-string 7 0822455D0A16\ntacacs-server key 7 1234"),
        ["key chain OSPF", " key 1", "  key-string 7 <secret>", "tacacs-server key 7 <secret>"]
    );
    // Two devices that differ only in timestamps, byte counts, salts and
    // clock drift have the same configuration.
    assert_eq!(lines, normalize_config(NetVendor::Iosxe, IOS_SW2));
}

#[test]
fn junos_and_routeros_normalisation() {
    let junos = normalize_config(NetVendor::Junos, JUNOS);
    assert_eq!(
        junos,
        [
            "set version 21.4R3.15",
            "set system host-name edge-1",
            "set system root-authentication encrypted-password <secret>",
            "set snmp community <secret> authorization read-only",
            "set interfaces ge-0/0/0 unit 0 family inet address 192.0.2.1/30",
        ]
    );
    let ros = normalize_config(NetVendor::Routeros, ROUTEROS);
    assert_eq!(
        ros,
        [
            "/interface bridge",
            "add name=bridge1",
            "/ip address",
            "add address=192.168.88.1/24 comment=\"lan side of the office\" interface=bridge1 network=192.168.88.0",
            "/ip service",
            "set telnet disabled=yes",
        ]
    );
}

#[test]
fn diff_reports_changed_added_and_removed_lines() {
    let a = normalize_config(NetVendor::Iosxe, IOS_SW1);
    let b = normalize_config(NetVendor::Iosxe, IOS_SW3);
    let diff = diff_lines(&a, &b);
    assert_eq!(diff_counts(&diff), (3, 2));
    let text = render_diff(&diff);
    assert!(text.contains("-  name voice\n+  name voice-new"), "{text}");
    assert!(text.contains("-  switchport access vlan 10\n+  switchport access vlan 20"), "{text}");
    assert!(text.contains("+ ntp server 10.0.0.2"), "{text}");
    assert!(!text.contains("hostname"), "far context is left out:\n{text}");
    // Applying the diff gives the other configuration back.
    let rebuilt: Vec<String> = diff
        .iter()
        .filter_map(|l| match l {
            DiffLine::Same(l) | DiffLine::Added(l) => Some(l.clone()),
            DiffLine::Removed(_) => None,
        })
        .collect();
    assert_eq!(rebuilt, b);
    assert!(diff_lines(&a, &a).iter().all(|l| matches!(l, DiffLine::Same(_))));
    assert_eq!(diff_counts(&diff_lines(&[], &b)), (b.len(), 0));
}

#[test]
fn set_difference_stands_in_for_very_different_configurations() {
    let a: Vec<String> = (0..10).map(|i| format!("a{i}")).collect();
    let b: Vec<String> = (0..10).map(|i| format!("b{i}")).collect();
    let diff = set_difference(&a, &b);
    assert_eq!(diff_counts(&diff), (10, 10));
    assert_eq!(diff_counts(&myers(&a, &b).expect("small")), (10, 10));
}

/// A device that answers with a fixed result or error, after `delay`.
struct Device {
    answer: std::result::Result<CommandResult, String>,
    lost: bool,
    delay: Duration,
}

#[async_trait::async_trait]
impl CommandExecutor for Device {
    async fn run(&self, _command: &str) -> Result<CommandResult> {
        tokio::time::sleep(self.delay).await;
        match &self.answer {
            Ok(r) => Ok(r.clone()),
            Err(e) if self.lost => Err(CoreError::ConnectionLost(e.clone())),
            Err(e) => Err(CoreError::Other(e.clone())),
        }
    }

    async fn cancel(&self) -> Result<()> {
        Ok(())
    }
}

fn answer(stdout: &str, stderr: &str) -> std::result::Result<CommandResult, String> {
    Ok(CommandResult {
        stdout: stdout.into(),
        stderr: stderr.into(),
        exit_code: None,
        duration: Duration::from_millis(1),
        cwd: None,
    })
}

#[tokio::test]
async fn fold_keeps_each_outcome_apart_from_configuration_differences() {
    let names = ["sw1", "sw2", "sw3", "sw4", "sw5", "sw6", "sw7"];
    let targets: Vec<FleetTarget> = names
        .iter()
        .map(|n| {
            let mut t = NetTarget::new(*n, format!("{n}.example"), NetVendor::Iosxe, "netops");
            t.tags = vec!["core".into()];
            t.into()
        })
        .collect();
    let group = HostGroup {
        name: "core".into(),
        match_tags: vec!["core".into()],
        per_host_timeout_secs: 1,
        ..Default::default()
    };
    let mut op = FleetOperation::open(&group, &targets);
    let devices = [
        Device { answer: answer(IOS_SW1, ""), lost: false, delay: Duration::ZERO },
        Device { answer: answer(IOS_SW2, ""), lost: false, delay: Duration::ZERO },
        Device { answer: answer(IOS_SW3, ""), lost: false, delay: Duration::ZERO },
        Device { answer: Err("connection refused".into()), lost: true, delay: Duration::ZERO },
        // How a fleet reports a refused login: the connector's error,
        // wrapped as a lost connection.
        Device {
            answer: Err("connection lost: password authentication rejected".into()),
            lost: true,
            delay: Duration::ZERO,
        },
        Device { answer: answer(IOS_SW1, ""), lost: false, delay: Duration::from_secs(30) },
        Device {
            answer: answer("", "% Invalid input detected at '^' marker."),
            lost: false,
            delay: Duration::ZERO,
        },
    ];
    let tasks: Vec<HostTask> = op
        .handles()
        .zip(devices)
        .map(|(h, d)| {
            HostTask::new(
                h,
                Arc::new(DeviceAnswers::new(Arc::new(d))) as Arc<dyn CommandExecutor>,
                "show running-config",
            )
        })
        .collect();
    let report = run_on_fleet(&mut op, tasks).await.expect("fan-out");
    let mut result = OperationResult::build(&op, &report, &[]).expect("result");
    let fold = fold_configs("show running-config", &op, &report, &mut result).expect("fold");

    assert_eq!(fold.reference(), ["sw1", "sw2"]);
    let outcome = |host: &str| fold.rows().iter().find(|r| r.host == host).unwrap().outcome.clone();
    assert_eq!(outcome("sw1"), ConfigOutcome::Reference);
    assert_eq!(outcome("sw2"), ConfigOutcome::Reference);
    assert_eq!(outcome("sw3"), ConfigOutcome::Differs { added: 3, removed: 2 });
    let not = |state| ConfigOutcome::NotCompared { state, reason: None };
    assert_eq!(outcome("sw4"), not(HostState::NoContact));
    assert_eq!(outcome("sw5"), not(HostState::AuthRejected));
    assert_eq!(outcome("sw6"), not(HostState::TimedOut));
    assert_eq!(
        outcome("sw7"),
        ConfigOutcome::NotCompared {
            state: HostState::ExecutionError,
            reason: Some("% Invalid input detected at '^' marker.".into()),
        }
    );

    // The summary counts the differing device as such.
    let summary = result.summary();
    assert_eq!(summary.count(HostState::Divergent), 1);
    assert_eq!(summary.count(HostState::AuthRejected), 1);

    // The model's copy carries counts, never a configuration line.
    let model = fold.to_string();
    assert!(model.contains("reference (majority): sw1, sw2"), "{model}");
    assert!(model.contains("sw3: differs from the reference: +3 / -2 lines"), "{model}");
    assert!(model.contains("sw5: auth rejected"), "{model}");
    assert!(model.contains("sw6: timeout"), "{model}");
    assert!(model.contains("sw4: no contact"), "{model}");
    for leaked in ["voice", "vlan", "ntp server", "hostname"] {
        assert!(!model.contains(leaked), "{leaked} reached the model:\n{model}");
    }

    // The person's copy has the diff.
    let person = fold.diff_text();
    assert!(person.contains("+  name voice-new"), "{person}");
    assert!(person.contains("sw5: auth rejected"), "{person}");
    assert!(!person.contains("$9$") && !person.contains("s3cret"), "{person}");
    let groups = fold.view_groups();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].role, GroupRole::Baseline);
    assert_eq!(groups[1].hosts, ["sw3"]);
    assert_eq!(fold.view_dropped().len(), 4);
}

#[tokio::test]
async fn a_device_answer_gets_an_exit_code_from_its_error_lines() {
    let ok = DeviceAnswers::new(Arc::new(Device { answer: answer("x", ""), lost: false, delay: Duration::ZERO }));
    assert_eq!(ok.run("show clock").await.unwrap().exit_code, Some(0));
    let bad = DeviceAnswers::new(Arc::new(Device {
        answer: answer("", "% Invalid input"),
        lost: false,
        delay: Duration::ZERO,
    }));
    assert_eq!(bad.run("show clok").await.unwrap().exit_code, Some(1));
}
