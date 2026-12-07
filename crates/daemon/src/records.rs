//! Looks up sandboxes as microsandbox records.
//!
//! Since microsandbox 0.8, `Sandbox::get` and `Sandbox::list_with` return resources that start a
//! stopped sandbox, attached to this process, on their first guest operation, and read their
//! status and config with a database lookup per call. `fbkd` needs the record instead: one
//! observation of the status and config, and an explicit choice between connecting to a running
//! sandbox and starting a stopped one detached. microsandbox's own CLI reads records the same
//! way, through the configured context.

use microsandbox::sandbox::{
    SandboxInspectedSettings, SandboxListBuilder, SandboxRecord, SandboxSpec,
};
use microsandbox::{MicrosandboxError, MicrosandboxResult, Sandbox, configured_context};

/// Returns the record of the sandbox with the name.
pub async fn get(name: &str) -> MicrosandboxResult<SandboxRecord> {
    let context = configured_context();
    context.sandbox_ops().get(context.clone(), name).await
}

/// Returns one page of sandbox records, and the cursor of the next page when there is one.
pub async fn list_with(
    configure: impl FnOnce(SandboxListBuilder) -> SandboxListBuilder,
) -> MicrosandboxResult<(Vec<SandboxRecord>, Option<String>)> {
    let context = configured_context();
    let page = context
        .sandbox_ops()
        .list(context.clone(), configure(SandboxListBuilder::default()))
        .await?;
    Ok((page.sandboxes, page.next_cursor))
}

/// Reads the stored spec of the sandbox. Since microsandbox 0.8 `Sandbox::config` looks the
/// config up again instead of returning the one read when the sandbox was connected.
pub async fn spec(sb: &Sandbox) -> MicrosandboxResult<SandboxSpec> {
    match sb.config().await?.settings {
        SandboxInspectedSettings::Local(spec) => Ok(*spec),
        SandboxInspectedSettings::Remote(_) => Err(MicrosandboxError::Custom(format!(
            "sandbox {} has no local config",
            sb.name()
        ))),
    }
}

/// Reads the stored spec of the sandbox like [`spec`], and logs a warning that says what
/// `consequence` the failure has when it can't be read.
pub async fn spec_or_warn(sb: &Sandbox, consequence: &str) -> Option<SandboxSpec> {
    spec(sb)
        .await
        .inspect_err(|err| {
            tracing::warn!(
                "can't read the config of sandbox {}, so {consequence}: {err}",
                sb.name()
            );
        })
        .ok()
}
