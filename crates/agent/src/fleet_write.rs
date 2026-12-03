//! The staged write plan of a canary fleet (#702).
//!
//! A write across a [`HostGroupPolicy::Canary`] group runs in two stages:
//! [`FleetStageKind::Canary`] on the group's `canary_host` alone, then
//! [`FleetStageKind::Rest`] on every other member of the frozen
//! composition. [`FleetWritePlan`] is the model of that run — the command,
//! what counts as a successful canary and when to stop. It runs nothing:
//! execution is [`crate::fleet_exec`]'s job, and the confirmation of every
//! stage is the gate's ([`crate::fleet_gate::fleet_gate_for`]).
//!
//! A plan can only be built for a valid canary group whose canary host is a
//! member, and it always confirms each stage separately — there is no way
//! to express "one click for both stages".

use filar_core::{CanaryRequirement, CoreError, HostGroup, HostGroupPolicy, Result};
use filar_transport::readonly::check_read_only;

/// Which of the two stages of a canary write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetStageKind {
    /// Stage 1: the command on the canary host only.
    Canary,
    /// Stage 2: the command on the remaining members.
    Rest,
}

/// One stage: who receives the command. Each stage is confirmed on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetStage {
    /// Stage 1 or stage 2.
    pub kind: FleetStageKind,
    /// Member names in composition order.
    pub hosts: Vec<String>,
}

/// The read-only state snapshot taken on the canary host before and after
/// the command (#703).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSpec {
    /// The snapshot command; must pass the read-only allowlist.
    pub command: String,
    /// The expected output after the command; `None` = only "the snapshot
    /// was taken" is checked, the diff is shown to the user. Required when
    /// the group requires `snapshot-matches`.
    pub expected_after: Option<String>,
}

/// A condition that stops the run after the canary stage: the remaining
/// hosts then receive nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCondition {
    /// The command exited with a non-zero code on the canary host.
    NonZeroExit,
    /// The snapshot after the command differs from the expectation.
    SnapshotMismatch,
    /// The canary host did not answer within the per-host deadline.
    HostTimeout,
    /// The user cancelled the run.
    Cancelled,
}

/// A staged canary write over a frozen fleet composition (#702).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetWritePlan {
    command: String,
    canary_host: String,
    rest: Vec<String>,
    requirements: Vec<CanaryRequirement>,
    snapshot: Option<SnapshotSpec>,
}

impl FleetWritePlan {
    /// Build the plan for `command` over `members` (the frozen composition,
    /// in order) of `group`.
    ///
    /// Refused when the group is not a valid canary group, its canary host
    /// is not among `members`, the command is empty or read-only (a read
    /// needs no staging), or `snapshot-matches` is required without a
    /// read-only `snapshot`.
    pub fn new(
        command: &str,
        group: &HostGroup,
        members: &[String],
        snapshot: Option<SnapshotSpec>,
    ) -> Result<Self> {
        if group.policy != HostGroupPolicy::Canary {
            return Err(plan_error(format!(
                "group \"{}\" has policy \"{}\"; staged writes need policy = \"canary\"",
                group.name,
                group.policy.as_str()
            )));
        }
        group.validate()?;
        if !group.canary.stage_confirm() {
            return Err(plan_error("every stage must be confirmed separately".into()));
        }
        // Stored as given: trimming could drop an escaped trailing space
        // (`…name\ `) and change what the shell runs.
        if command.trim().is_empty() {
            return Err(plan_error("the command is empty".into()));
        }
        if check_read_only(command).is_ok() {
            return Err(plan_error(
                "the command is read-only; it runs over the fleet without stages".into(),
            ));
        }
        let canary_host = group
            .canary
            .canary_host
            .clone()
            .ok_or_else(|| plan_error("canary_host is not set".into()))?;
        if !members.iter().any(|m| m == &canary_host) {
            return Err(plan_error(format!(
                "canary host \"{canary_host}\" is not in the fleet's composition"
            )));
        }
        let requirements = group.canary.requirements();
        if let Some(spec) = &snapshot {
            if let Err(reason) = check_read_only(&spec.command) {
                return Err(plan_error(format!(
                    "the snapshot command must be read-only: {reason}"
                )));
            }
        }
        if requirements.contains(&CanaryRequirement::SnapshotMatches) {
            match &snapshot {
                None => {
                    return Err(plan_error(
                        "the group requires snapshot-matches, but the plan has no snapshot command"
                            .into(),
                    ))
                }
                Some(spec) if spec.expected_after.is_none() => {
                    return Err(plan_error(
                        "the group requires snapshot-matches, but the snapshot has no expected result"
                            .into(),
                    ))
                }
                Some(_) => {}
            }
        }
        let rest = members
            .iter()
            .filter(|m| **m != canary_host)
            .cloned()
            .collect();
        Ok(Self {
            command: command.to_string(),
            canary_host,
            rest,
            requirements,
            snapshot,
        })
    }

    /// The same plan with `excluded` hosts dropped from stage 2 (#704):
    /// the user may leave hosts out in the stage-2 window. The canary host
    /// cannot be excluded — it already ran.
    pub fn excluding(&self, excluded: &[String]) -> Result<Self> {
        if excluded.contains(&self.canary_host) {
            return Err(plan_error("the canary host cannot be excluded from its own plan".into()));
        }
        let mut plan = self.clone();
        plan.rest.retain(|h| !excluded.contains(h));
        Ok(plan)
    }

    /// The command both stages run.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The host of stage 1.
    pub fn canary_host(&self) -> &str {
        &self.canary_host
    }

    /// The hosts of stage 2, in composition order (may be empty).
    pub fn rest(&self) -> &[String] {
        &self.rest
    }

    /// What the canary must meet for stage 2 to be offered.
    pub fn requirements(&self) -> &[CanaryRequirement] {
        &self.requirements
    }

    /// The read-only snapshot around the canary command, if any.
    pub fn snapshot(&self) -> Option<&SnapshotSpec> {
        self.snapshot.as_ref()
    }

    /// The two stages in order: the canary, then the rest. A fleet of one
    /// has an empty second stage.
    pub fn stages(&self) -> [FleetStage; 2] {
        [
            FleetStage {
                kind: FleetStageKind::Canary,
                hosts: vec![self.canary_host.clone()],
            },
            FleetStage {
                kind: FleetStageKind::Rest,
                hosts: self.rest.clone(),
            },
        ]
    }

    /// Every condition that stops the run after the canary stage. A host
    /// timeout, a cancel and a non-zero exit always stop it; a snapshot
    /// mismatch does when the group requires `snapshot-matches`.
    pub fn stop_conditions(&self) -> Vec<StopCondition> {
        let mut stops = vec![
            StopCondition::NonZeroExit,
            StopCondition::HostTimeout,
            StopCondition::Cancelled,
        ];
        if self.requirements.contains(&CanaryRequirement::SnapshotMatches) {
            stops.insert(1, StopCondition::SnapshotMismatch);
        }
        stops
    }
}

fn plan_error(reason: String) -> CoreError {
    CoreError::Other(format!("canary write plan: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use filar_core::CanarySettings;

    fn group(requires: Option<Vec<CanaryRequirement>>) -> HostGroup {
        HostGroup {
            name: "prod".into(),
            match_tags: vec!["prod".into()],
            policy: HostGroupPolicy::Canary,
            canary: CanarySettings {
                canary_host: Some("web-2".into()),
                canary_requires: requires,
                stage_confirm: None,
            },
            ..HostGroup::default()
        }
    }

    fn members() -> Vec<String> {
        ["web-1", "web-2", "web-3"].map(String::from).to_vec()
    }

    #[test]
    fn the_plan_runs_the_canary_first_then_the_rest_in_order() {
        let plan = FleetWritePlan::new("systemctl restart nginx", &group(None), &members(), None)
            .unwrap();
        let [first, second] = plan.stages();
        assert_eq!(first.kind, FleetStageKind::Canary);
        assert_eq!(first.hosts, ["web-2"]);
        assert_eq!(second.kind, FleetStageKind::Rest);
        assert_eq!(second.hosts, ["web-1", "web-3"]);
        assert_eq!(plan.command(), "systemctl restart nginx");
        assert_eq!(plan.requirements(), [CanaryRequirement::ExitZero]);
        assert_eq!(
            plan.stop_conditions(),
            [StopCondition::NonZeroExit, StopCondition::HostTimeout, StopCondition::Cancelled]
        );
    }

    #[test]
    fn snapshot_matches_needs_a_read_only_snapshot_and_adds_a_stop() {
        let g = group(Some(vec![
            CanaryRequirement::ExitZero,
            CanaryRequirement::SnapshotMatches,
        ]));
        let err = FleetWritePlan::new("systemctl restart nginx", &g, &members(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no snapshot command"), "{err}");

        let writing = SnapshotSpec {
            command: "touch /tmp/snap".into(),
            expected_after: None,
        };
        let err = FleetWritePlan::new("systemctl restart nginx", &g, &members(), Some(writing))
            .unwrap_err()
            .to_string();
        assert!(err.contains("snapshot command must be read-only"), "{err}");

        let no_expectation = SnapshotSpec {
            command: "systemctl is-active nginx".into(),
            expected_after: None,
        };
        let err =
            FleetWritePlan::new("systemctl restart nginx", &g, &members(), Some(no_expectation.clone()))
                .unwrap_err()
                .to_string();
        assert!(err.contains("no expected result"), "{err}");
        // Without snapshot-matches, a snapshot without expectation is fine.
        assert!(FleetWritePlan::new(
            "systemctl restart nginx",
            &group(None),
            &members(),
            Some(no_expectation)
        )
        .is_ok());

        let snap = SnapshotSpec {
            command: "systemctl is-active nginx".into(),
            expected_after: Some("active".into()),
        };
        let plan =
            FleetWritePlan::new("systemctl restart nginx", &g, &members(), Some(snap.clone()))
                .unwrap();
        assert_eq!(plan.snapshot(), Some(&snap));
        assert!(plan.stop_conditions().contains(&StopCondition::SnapshotMismatch));
    }

    #[test]
    fn a_plan_is_refused_outside_a_valid_canary_group() {
        let mut read_only = group(None);
        read_only.policy = HostGroupPolicy::ReadOnly;
        read_only.canary = CanarySettings::default();
        let err = FleetWritePlan::new("rm -f /tmp/x", &read_only, &members(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("policy = \"canary\""), "{err}");

        let mut loose = group(None);
        loose.canary.stage_confirm = Some(false);
        assert!(FleetWritePlan::new("rm -f /tmp/x", &loose, &members(), None).is_err());

        let outside = ["web-1".to_string(), "web-3".to_string()];
        let err = FleetWritePlan::new("rm -f /tmp/x", &group(None), &outside, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not in the fleet's composition"), "{err}");
    }

    #[test]
    fn reads_and_empty_commands_need_no_plan() {
        for cmd in ["uname -r", "   "] {
            assert!(FleetWritePlan::new(cmd, &group(None), &members(), None).is_err(), "{cmd}");
        }
    }

    #[test]
    fn the_command_is_stored_as_given() {
        let cmd = "echo x > /tmp/filar-name\\ ";
        let plan = FleetWritePlan::new(cmd, &group(None), &members(), None).unwrap();
        assert_eq!(plan.command(), cmd, "an escaped trailing space must survive");
    }

    #[test]
    fn excluding_drops_hosts_from_stage_two_only() {
        let plan = FleetWritePlan::new("rm -f /tmp/x", &group(None), &members(), None).unwrap();
        let narrowed = plan.excluding(&["web-3".into(), "ghost".into()]).unwrap();
        assert_eq!(narrowed.rest(), ["web-1"]);
        assert_eq!(narrowed.canary_host(), "web-2");
        assert!(plan.excluding(&["web-2".into()]).is_err(), "the canary cannot be excluded");
    }

    #[test]
    fn a_fleet_of_one_has_an_empty_second_stage() {
        let plan =
            FleetWritePlan::new("rm -f /tmp/x", &group(None), &["web-2".into()], None).unwrap();
        assert!(plan.rest().is_empty());
        assert!(plan.stages()[1].hosts.is_empty());
    }
}
