//! The vCPUs and memory of a sandbox: set when the sandbox is created, and changed when an
//! existing sandbox starts with other ones. microsandbox can't resize a running sandbox, so a
//! running one gets them when it restarts.

use microsandbox::MicrosandboxError;
use microsandbox::sandbox::{SandboxRecord, SandboxSpec};

/// The vCPUs and memory of a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compute {
    /// Number of vCPUs.
    pub cpus: u8,
    /// Memory in MiB.
    pub memory_mib: u32,
}

impl Compute {
    /// Returns the vCPUs and memory the sandbox spec gives the sandbox when it boots.
    pub fn of(spec: &SandboxSpec) -> Self {
        Self {
            cpus: spec.resources.cpus,
            memory_mib: spec.resources.memory_mib,
        }
    }
}

/// What to do with the vCPUs and memory of an existing sandbox for the requested ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// The sandbox has the requested ones.
    Keep,
    /// Change the stopped sandbox to the requested ones.
    Change,
    /// The running sandbox gets the requested ones when it restarts.
    PendingRestart,
}

/// Gives the stopped sandbox the requested vCPUs and memory when it has other ones, so it boots
/// with them. Fails when the sandbox's config can't be read or changed.
pub(super) async fn apply_stopped(
    sb: &SandboxRecord,
    requested: Compute,
) -> Result<(), MicrosandboxError> {
    let current = Compute::of(&sb.config()?.spec);

    if action(current, requested, false) == Action::Keep {
        return Ok(());
    }

    sb.modify()
        .cpus(requested.cpus)
        .memory(requested.memory_mib)
        .apply()
        .await?;

    tracing::info!(
        "changed sandbox {} from {} vCPUs and {} MiB to {} vCPUs and {} MiB",
        sb.name(),
        current.cpus,
        current.memory_mib,
        requested.cpus,
        requested.memory_mib
    );
    Ok(())
}

/// Whether the running sandbox has other vCPUs or memory than the requested ones, which it gets
/// when it restarts. Fails when the sandbox's config can't be read.
pub(super) fn pending(sb: &SandboxRecord, requested: Compute) -> Result<bool, MicrosandboxError> {
    let current = Compute::of(&sb.config()?.spec);

    Ok(action(current, requested, true) == Action::PendingRestart)
}

/// Decides what to do with a sandbox that has `current` when `requested` is asked for.
fn action(current: Compute, requested: Compute, running: bool) -> Action {
    if current == requested {
        Action::Keep
    } else if running {
        Action::PendingRestart
    } else {
        Action::Change
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use microsandbox::Sandbox;

    #[tokio::test]
    async fn of_reads_the_vcpus_and_memory_the_sandbox_was_created_with() {
        let spec = Sandbox::builder("compute-test")
            .image("ubuntu:26.04")
            .cpus(4)
            .memory(8192)
            .build()
            .await
            .unwrap()
            .spec;

        assert_eq!(
            Compute::of(&spec),
            Compute {
                cpus: 4,
                memory_mib: 8192
            }
        );
    }

    #[test]
    fn action_changes_a_stopped_sandbox_and_waits_for_a_running_one() {
        let compute = |cpus, memory_mib| Compute { cpus, memory_mib };
        let current = compute(2, 4096);
        let cases = [
            (compute(2, 4096), false, Action::Keep),
            (compute(2, 4096), true, Action::Keep),
            (compute(4, 4096), false, Action::Change),
            (compute(2, 8192), false, Action::Change),
            (compute(4, 4096), true, Action::PendingRestart),
            (compute(2, 8192), true, Action::PendingRestart),
        ];

        for (requested, running, expected) in cases {
            assert_eq!(
                action(current, requested, running),
                expected,
                "{requested:?}, running {running}"
            );
        }
    }
}
