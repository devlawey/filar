//! Canary fleet write against the docker-sshd container (#703).
//!
//! Every "host" of the fleet is the same container on port 2222, so the
//! file written by the command counts how many members received it. Run
//! with `SSH_PASSWORD=testpassword cargo test -p filar-agent --test
//! canary_ssh -- --ignored` after `docker run -d -p 2222:22` of
//! `docker/sshd`.

use std::sync::Arc;

use filar_agent::fleet_canary::{CanaryStop, CanaryVerdict};
use filar_agent::fleet_creds::FleetCredentials;
use filar_agent::fleet_exec::{FleetExecutor, HostConnector, WriteRun};
use filar_agent::fleet_write::FleetWritePlan;
use filar_core::config::{HostGroup, HostKeyPolicy, SshAuth, SshTarget};
use filar_core::fleet_op::{FleetOperation, FleetTarget};
use filar_core::secrets::StaticSecretProvider;
use filar_core::{CanarySettings, HostGroupPolicy};
use filar_transport::{CommandExecutor, SshExecutor};

fn docker() -> SshTarget {
    SshTarget {
        name: "docker".into(),
        host: "127.0.0.1".into(),
        port: 2222,
        user: "testuser".into(),
        auth: SshAuth::Password { password: None },
        host_key_policy: HostKeyPolicy::Tofu,
        tags: Vec::new(),
    }
}

fn group() -> HostGroup {
    HostGroup {
        name: "canary".into(),
        match_tags: vec!["web".into()],
        policy: HostGroupPolicy::Canary,
        per_host_timeout_secs: 20,
        canary: CanarySettings {
            canary_host: Some("web-2".into()),
            ..CanarySettings::default()
        },
        ..HostGroup::default()
    }
}

fn fleet(group: &HostGroup) -> FleetOperation {
    let members: Vec<SshTarget> = ["web-1", "web-2", "web-3"]
        .iter()
        .map(|n| SshTarget {
            name: (*n).into(),
            auth: SshAuth::Key { path: None, passphrase: None },
            tags: vec!["web".into()],
            ..docker()
        })
        .collect();
    FleetOperation::open(group, &members)
}

/// Every member connects to the container, without the read-only wrapper.
fn writer() -> HostConnector {
    Arc::new(|_: FleetTarget| {
        Box::pin(async {
            let exec = SshExecutor::connect(&docker()).await?;
            Ok(Arc::new(exec) as Arc<dyn CommandExecutor>)
        })
    })
}

fn executor(op: &FleetOperation) -> FleetExecutor {
    let creds = FleetCredentials::resolve(op, &StaticSecretProvider::new());
    FleetExecutor::new(op, creds, writer())
        .unwrap()
        .with_write_connector(writer())
        .unwrap()
}

async fn lines_in(path: &str) -> usize {
    let exec = SshExecutor::connect(&docker()).await.unwrap();
    let out = exec.run(&format!("cat {path} 2>/dev/null; true")).await.unwrap();
    exec.run(&format!("rm -f {path}")).await.unwrap();
    out.stdout.lines().count()
}

#[tokio::test]
#[ignore = "requires Docker sshd container on port 2222"]
async fn a_passed_canary_reaches_every_member_and_a_failed_one_none() {
    std::env::var("SSH_PASSWORD").expect("set SSH_PASSWORD to run ignored SSH integration tests");
    let g = group();
    let op = fleet(&g);
    let names: Vec<String> = op.members().iter().map(|m| m.name()).collect();
    let file = format!("/tmp/filar-canary-703-{}", std::process::id());

    let exec = executor(&op);
    let plan = FleetWritePlan::new(&format!("echo x >> {file}"), &g, &names, None).unwrap();
    let run = exec.run_write_plan(&plan, |_| async { true }).await.unwrap();
    assert!(matches!(run, WriteRun::Completed { rest: Some(_), .. }), "{run:?}");
    assert_eq!(lines_in(&file).await, 3, "canary + two others");

    let plan = FleetWritePlan::new(&format!("echo x >> {file}; false"), &g, &names, None).unwrap();
    let run = exec.run_write_plan(&plan, |_| async { true }).await.unwrap();
    let WriteRun::Stopped(report) = run else {
        panic!("a failing canary must stop the run: {run:?}");
    };
    assert!(matches!(report.verdict, CanaryVerdict::Stopped(CanaryStop::NonZeroExit(_))));
    assert_eq!(lines_in(&file).await, 1, "only the canary ran it");
}
