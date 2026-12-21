//! Conversions between the gRPC messages and the sandbox management types: checks and parses
//! the requests, and turns results, progress, network records and errors into responses.

use crate::api::{
    EnvVars, GitIdentity, GuestListener, ImagePullProgress, ListPortsResponse, MiseInstallProgress,
    Mount, NetworkActivity, NetworkActivityKind, NetworkPolicy, PortForward, PortForwardFailure,
    PortForwards, RootDiskNotice as RootDiskMessage, SandboxResources, SandboxStarted,
    SandboxStatus, SandboxSummary, SandboxUpgraded, SecretSummary, StartSandboxRequest,
    StartSandboxResponse, UpgradeSandboxResponse, start_sandbox_response, upgrade_sandbox_response,
};
use crate::forward::ForwardFailure;
use crate::guest::listeners::{Listener, Reading};
use crate::guest::netlog::{ConnectionEntry, DnsEntry, Protocol, Record};
use crate::sandboxes::provision::git;
use crate::sandboxes::provision::mise::MiseUpdate;
use crate::sandboxes::provision::network;
use crate::sandboxes::provision::pull::PullUpdate;
use crate::sandboxes::{
    Compute, NoticeReason, PortsListing, Resources, RootDiskNotice, SandboxError, SandboxInfo,
    StartProgress, StartSandbox, Started, Upgrade,
};
use crate::secrets::Secret;
use anyhow::Result;
use firebrick_spec::{
    MountSpec, NetworkRule, NetworkSpec, PortMapping, SandboxResourcesSpec, VolumesSpec,
};
use std::collections::{BTreeMap, HashSet};
use tonic::Status;
use url::Host;

/// The settings of a start request that fbkd parses before it starts the sandbox.
#[derive(Debug, Default)]
pub(super) struct ParsedStart {
    network: NetworkSpec,
    ports: Option<Vec<PortMapping>>,
    mounts: Vec<MountSpec>,
    env: Option<BTreeMap<String, String>>,
    root_disk_mib: Option<u32>,
    compute: Option<Compute>,
}

impl ParsedStart {
    /// Checks the name and image of a start request and parses its settings, failing with
    /// `InvalidArgument` when one of them is invalid.
    pub(super) fn of(request: &StartSandboxRequest) -> Result<Self, Status> {
        check_name(&request.name)?;
        check_image(&request.image)?;

        Ok(Self {
            network: network_spec(request.network.as_ref())?,
            ports: request.ports.as_ref().map(port_mappings).transpose()?,
            mounts: mount_specs(&request.mounts),
            env: request.env.as_ref().map(env_vars).transpose()?,
            root_disk_mib: root_disk_mib(request)?,
            compute: request.resources.as_ref().map(compute).transpose()?,
        })
    }
}

/// Reads the sandbox to start from a request with its parsed settings. A request without
/// `init` runs the image's init, and one without `mise` installs the workspace's mise tools. A
/// request without `clipboard` doesn't share the host clipboard.
pub(super) fn start_sandbox_from<'a>(
    request: &'a StartSandboxRequest,
    parsed: &'a ParsedStart,
) -> StartSandbox<'a> {
    StartSandbox {
        name: &request.name,
        workspace: &request.workspace,
        image: &request.image,
        init: request.init.unwrap_or(true),
        mise: request.mise.unwrap_or(true),
        network: &parsed.network,
        ports: parsed.ports.as_deref(),
        mounts: &parsed.mounts,
        dotfiles: Some(request.mise_config.as_str()).filter(|path| !path.is_empty()),
        clipboard: request.clipboard.unwrap_or(false),
        env: parsed.env.as_ref(),
        git_identity: request.git_identity.as_ref().map(git_identity),
        root_disk_mib: parsed.root_disk_mib,
        compute: parsed.compute,
    }
}

/// Reads the root disk size of a request in MiB, or `None` for a missing or empty size, and fails
/// with `InvalidArgument` on a size that [`firebrick_spec::parse_root_disk_mib`] refuses.
fn root_disk_mib(request: &StartSandboxRequest) -> Result<Option<u32>, Status> {
    match request
        .volumes
        .as_ref()
        .map(|volumes| volumes.root.as_str())
    {
        None | Some("") => Ok(None),
        Some(size) => firebrick_spec::parse_root_disk_mib(size)
            .map(Some)
            .map_err(|err| Status::invalid_argument(format!("volumes.root: {err}"))),
    }
}

/// Reads the git identity of a request.
fn git_identity(identity: &GitIdentity) -> git::GitIdentity<'_> {
    git::GitIdentity {
        name: identity.name.as_deref(),
        email: identity.email.as_deref(),
    }
}

/// Reads the environment variables of a request, failing with `InvalidArgument` on a name
/// that [`firebrick_spec::validate_env_name`] refuses or a value with a NUL character.
fn env_vars(env: &EnvVars) -> Result<BTreeMap<String, String>, Status> {
    env.vars
        .iter()
        .map(|(name, value)| {
            firebrick_spec::validate_env_name(name)
                .map_err(|err| Status::invalid_argument(err.to_string()))?;

            if value.contains('\0') {
                return Err(Status::invalid_argument(format!(
                    "env variable {name} has a NUL character"
                )));
            }

            Ok((name.clone(), value.clone()))
        })
        .collect()
}

/// Parses the ports of a request, failing with `InvalidArgument` on a port outside 1 to 65535
/// or a host port that is listed more than once.
fn port_mappings(ports: &PortForwards) -> Result<Vec<PortMapping>, Status> {
    let mut host_ports = HashSet::new();

    ports
        .ports
        .iter()
        .map(|port| {
            let mapping = PortMapping {
                host: port_number(port.host)?,
                guest: port_number(port.guest)?,
            };

            if !host_ports.insert(mapping.host) {
                return Err(Status::invalid_argument(format!(
                    "host port {} is listed more than once",
                    mapping.host
                )));
            }

            Ok(mapping)
        })
        .collect()
}

/// Converts a port from the request, failing with `InvalidArgument` outside 1 to 65535.
pub(super) fn port_number(port: u32) -> Result<u16, Status> {
    u16::try_from(port)
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| Status::invalid_argument(format!("invalid port {port}: use 1 to 65535")))
}

/// Converts the forwards of a sandbox to the message that ends the start stream.
pub(super) fn sandbox_started(started: Started) -> SandboxStarted {
    let report = started.forwards;

    SandboxStarted {
        env_pending_restart: started.env_pending_restart,
        root_disk: started.root_disk.map(root_disk_notice),
        resources_pending_restart: started.resources_pending_restart,
        java_trust_store_error: started.java_trust_store_error,
        forwards: report.open.into_iter().map(port_forward).collect(),
        failed_forwards: report
            .failed
            .into_iter()
            .map(|ForwardFailure { port, reason }| PortForwardFailure {
                port: Some(port_forward(port)),
                reason,
            })
            .collect(),
    }
}

/// Converts a root disk notice to its protobuf message.
fn root_disk_notice(notice: RootDiskNotice) -> RootDiskMessage {
    use crate::api::root_disk_notice::Reason;

    let (reason, error) = match notice.reason {
        NoticeReason::PendingRestart => (Reason::PendingRestart, String::new()),
        NoticeReason::ShrinkUnsupported => (Reason::ShrinkUnsupported, String::new()),
        NoticeReason::GrowFailed(error) => (Reason::GrowFailed, error),
    };

    RootDiskMessage {
        reason: reason.into(),
        requested_mib: notice.requested_mib,
        current_mib: notice.current_mib,
        error,
    }
}

/// Wraps a message in the response of the start stream.
pub(super) fn start_sandbox_response(
    message: start_sandbox_response::Message,
) -> StartSandboxResponse {
    StartSandboxResponse {
        message: Some(message),
    }
}

/// Converts the progress of an image pull to its protobuf message.
pub(super) fn image_pull_progress(update: PullUpdate) -> ImagePullProgress {
    ImagePullProgress {
        image: update.image,
        downloaded_bytes: update.downloaded_bytes,
        total_bytes: update.total_bytes,
        complete: update.complete,
    }
}

/// Converts the progress of a start to a response of the start stream.
pub(super) fn start_progress_response(progress: StartProgress) -> StartSandboxResponse {
    match progress {
        StartProgress::Pull(update) => pull_progress_response(update),
        StartProgress::Mise(update) => mise_progress_response(update),
    }
}

/// Converts the progress of installing the mise tools to a response of the start stream.
fn mise_progress_response(update: MiseUpdate) -> StartSandboxResponse {
    start_sandbox_response(start_sandbox_response::Message::MiseProgress(
        MiseInstallProgress {
            line: update.line,
            complete: update.complete,
            warning: update.warning.unwrap_or_default(),
        },
    ))
}

/// Converts the progress of an image pull to a response of the start stream.
fn pull_progress_response(update: PullUpdate) -> StartSandboxResponse {
    start_sandbox_response(start_sandbox_response::Message::PullProgress(
        image_pull_progress(update),
    ))
}

/// Wraps a message in the response of the upgrade stream.
pub(super) fn upgrade_sandbox_response(
    message: upgrade_sandbox_response::Message,
) -> UpgradeSandboxResponse {
    UpgradeSandboxResponse {
        message: Some(message),
    }
}

/// Converts the result of an upgrade to the message that ends the upgrade stream.
pub(super) fn sandbox_upgraded(upgrade: Upgrade) -> UpgradeSandboxResponse {
    upgrade_sandbox_response(upgrade_sandbox_response::Message::Upgraded(
        SandboxUpgraded {
            upgraded: upgrade.upgraded,
            old_image: upgrade.old_image,
            new_image: upgrade.new_image,
        },
    ))
}

/// Converts the ports of a sandbox to the response of `ListPorts`.
pub(super) fn list_ports_response(listing: PortsListing) -> ListPortsResponse {
    let (reading, listeners_error) = match listing.listeners {
        Ok(reading) => (reading, None),
        Err(err) => (Reading::default(), Some(err)),
    };

    ListPortsResponse {
        running: listing.running,
        forwards: listing.forwards.into_iter().map(port_forward).collect(),
        listeners: reading.listeners.into_iter().map(guest_listener).collect(),
        listeners_error,
        listeners_truncated: reading.truncated,
    }
}

/// Converts a listener to its protobuf message.
fn guest_listener(listener: Listener) -> GuestListener {
    GuestListener {
        port: listener.port.into(),
        addresses: listener.addresses.iter().map(ToString::to_string).collect(),
        pid: listener.process.as_ref().map(|p| p.pid),
        process: listener.process.map(|p| p.name).unwrap_or_default(),
    }
}

/// Converts a mapping to its protobuf message.
fn port_forward(port: PortMapping) -> PortForward {
    PortForward {
        host: port.host.into(),
        guest: port.guest.into(),
    }
}

/// Reads the extra mounts of a request. The sandbox manager checks their paths.
fn mount_specs(mounts: &[Mount]) -> Vec<MountSpec> {
    mounts.iter().map(MountSpec::from).collect()
}

/// Parses the egress rules of a request. A request without them gets microsandbox's default
/// policy. Fails with `InvalidArgument` on the first invalid rule.
pub(super) fn network_spec(network: Option<&NetworkPolicy>) -> Result<NetworkSpec, Status> {
    let Some(network) = network else {
        return Ok(NetworkSpec::default());
    };

    Ok(NetworkSpec {
        enabled: network.enabled,
        enforce: network.enforce,
        allow: parse_rules(&network.allow)?,
        deny: parse_rules(&network.deny)?,
        proxy: network
            .proxy
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|err: firebrick_spec::InvalidProxy| {
                Status::invalid_argument(err.to_string())
            })?,
    })
}

/// Parses network rules, failing with `InvalidArgument` on the first invalid one.
fn parse_rules(rules: &[String]) -> Result<Vec<NetworkRule>, Status> {
    rules
        .iter()
        .map(|rule| {
            rule.parse::<NetworkRule>()
                .map_err(|err| Status::invalid_argument(err.to_string()))
        })
        .collect()
}

/// Converts the record of a sandbox to its entries, sorted by last seen, newest first, each
/// with whether the rules allow its destination: domain rules for a DNS lookup, IP and CIDR
/// rules for a connection.
pub(super) fn network_activity(record: Record, rules: &NetworkSpec) -> Vec<NetworkActivity> {
    let dns = record
        .dns
        .into_iter()
        .map(|entry| dns_activity(entry, rules));
    let connections = record
        .connections
        .into_iter()
        .map(|entry| connection_activity(entry, rules));
    let mut entries: Vec<NetworkActivity> = dns.chain(connections).collect();

    entries.sort_by_key(|entry| std::cmp::Reverse(entry.last_seen));

    entries
}

/// Converts a DNS lookup of the record to its protobuf entry.
fn dns_activity(entry: DnsEntry, rules: &NetworkSpec) -> NetworkActivity {
    NetworkActivity {
        kind: NetworkActivityKind::Dns.into(),
        allowed: network::allows_host(rules, &Host::Domain(entry.name.as_str())),
        destination: entry.name,
        addresses: entry.addresses.iter().map(ToString::to_string).collect(),
        ports: Vec::new(),
        count: entry.count,
        first_seen: entry.first_seen.timestamp(),
        last_seen: entry.last_seen.timestamp(),
    }
}

/// Converts the connection attempts of the record to their protobuf entry.
fn connection_activity(entry: ConnectionEntry, rules: &NetworkSpec) -> NetworkActivity {
    let kind = match entry.protocol {
        Protocol::Tcp => NetworkActivityKind::Tcp,
        Protocol::Udp => NetworkActivityKind::Udp,
    };

    NetworkActivity {
        kind: kind.into(),
        destination: entry.ip.to_string(),
        addresses: Vec::new(),
        ports: entry.ports.into_iter().map(u32::from).collect(),
        count: entry.count,
        first_seen: entry.first_seen.timestamp(),
        last_seen: entry.last_seen.timestamp(),
        allowed: network::allows_host(rules, &Host::Ipv4(entry.ip)),
    }
}

impl From<SandboxError> for Status {
    fn from(err: SandboxError) -> Self {
        match err {
            SandboxError::NotFound(message) => Status::not_found(message),
            SandboxError::InvalidArgument(message) => Status::invalid_argument(message),
            SandboxError::FailedPrecondition(message) => Status::failed_precondition(message),
            SandboxError::Unavailable(message) => Status::unavailable(message),
            SandboxError::Internal(message) => Status::internal(message),
        }
    }
}

/// Fails with `InvalidArgument` when the sandbox name isn't one microsandbox accepts. fbkd names
/// files after sandboxes, so every request checks the name before it touches the file system or
/// microsandbox.
pub(super) fn check_name(name: &str) -> Result<(), Status> {
    firebrick_spec::validate_sandbox_name(name)
        .map_err(|err| Status::invalid_argument(err.to_string()))
}

/// Fails with `InvalidArgument` when the image isn't an OCI reference. Empty means the default
/// image. fbkd shows the image in status messages and logs, so a request checks it before the
/// image reaches either.
pub(super) fn check_image(image: &str) -> Result<(), Status> {
    if image.is_empty() {
        return Ok(());
    }

    firebrick_spec::validate_image(image).map_err(|err| Status::invalid_argument(err.to_string()))
}

/// Converts a sandbox to its protobuf summary.
pub(super) fn sandbox_summary(sandbox: SandboxInfo) -> SandboxSummary {
    SandboxSummary {
        name: sandbox.name,
        status: map_sandbox_status(sandbox.status),
        hostname: sandbox.hostname.unwrap_or_default(),
    }
}

/// Converts a secret to its protobuf summary, without its value.
pub(super) fn secret_summary(secret: &Secret) -> SecretSummary {
    SecretSummary {
        name: secret.name().to_string(),
        allowed_hosts: secret.allowed_hosts().to_vec(),
        sandbox: secret.sandbox().map(str::to_string),
    }
}

/// Converts the requested resources and volumes to vCPUs and MiB, using the defaults for
/// missing resources, missing volumes and an empty volume size.
pub(super) fn sandbox_resources(request: &StartSandboxRequest) -> Result<Resources, SandboxError> {
    let resources = request.resources.clone().unwrap_or_else(|| {
        let defaults = SandboxResourcesSpec::default();

        SandboxResources {
            cpu: defaults.cpu.into(),
            memory: defaults.memory,
        }
    });
    let volumes = request.volumes.as_ref();
    let defaults = VolumesSpec::default();
    let Compute { cpus, memory_mib } = compute(&resources)?;

    Ok(Resources {
        cpus,
        memory_mib,
        docker_volume_mib: volume_mib(volumes.map(|v| v.docker.as_str()), defaults.docker)?,
        workspace_quota_mib: volume_mib(volumes.map(|v| v.workspace.as_str()), defaults.workspace)?,
    })
}

/// Converts the requested resources to vCPUs and MiB of memory, failing with `InvalidArgument`
/// on a vCPU count outside 1 to 255 or an invalid memory size.
fn compute(resources: &SandboxResources) -> Result<Compute, SandboxError> {
    let cpus = u8::try_from(resources.cpu)
        .ok()
        .filter(|cpus| *cpus > 0)
        .ok_or_else(|| SandboxError::InvalidArgument("cpu must be between 1 and 255".into()))?;

    Ok(Compute {
        cpus,
        memory_mib: parse_size_mib(&resources.memory)?,
    })
}

/// Parses a requested volume size into MiB, using `default` for a missing or empty size.
fn volume_mib(requested: Option<&str>, default: String) -> Result<u32, SandboxError> {
    parse_size_mib(
        requested
            .filter(|size| !size.is_empty())
            .unwrap_or(&default),
    )
}

/// Parses a requested size into MiB, reporting a bad size as an invalid argument.
fn parse_size_mib(size: &str) -> Result<u32, SandboxError> {
    firebrick_spec::parse_size_mib(size)
        .map_err(|err| SandboxError::InvalidArgument(err.to_string()))
}

/// Converts a microsandbox status to its protobuf status value, and a missing one to `Unknown`.
pub(super) fn map_sandbox_status(s: Option<microsandbox::sandbox::SandboxStatus>) -> i32 {
    let status = match s {
        Some(microsandbox::sandbox::SandboxStatus::Running) => SandboxStatus::Running,
        Some(microsandbox::sandbox::SandboxStatus::Stopped) => SandboxStatus::Stopped,
        Some(microsandbox::sandbox::SandboxStatus::Created) => SandboxStatus::Stopped,
        Some(microsandbox::sandbox::SandboxStatus::Starting) => SandboxStatus::Starting,
        Some(microsandbox::sandbox::SandboxStatus::Paused) => SandboxStatus::Paused,
        Some(microsandbox::sandbox::SandboxStatus::Draining) => SandboxStatus::Stopping,
        Some(microsandbox::sandbox::SandboxStatus::Crashed) => SandboxStatus::Crashed,
        None => SandboxStatus::Unknown,
    };

    status.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::SandboxVolumes;
    use crate::api::root_disk_notice::Reason;
    use crate::forward::ForwardReport;
    use microsandbox::sandbox::SandboxStatus as MsbStatus;

    #[test]
    fn map_sandbox_status_maps_every_variant() {
        let cases = [
            (Some(MsbStatus::Running), SandboxStatus::Running),
            (Some(MsbStatus::Stopped), SandboxStatus::Stopped),
            (Some(MsbStatus::Created), SandboxStatus::Stopped),
            (Some(MsbStatus::Starting), SandboxStatus::Starting),
            (Some(MsbStatus::Paused), SandboxStatus::Paused),
            (Some(MsbStatus::Draining), SandboxStatus::Stopping),
            (Some(MsbStatus::Crashed), SandboxStatus::Crashed),
            (None, SandboxStatus::Unknown),
        ];

        for (input, expected) in cases {
            assert_eq!(map_sandbox_status(input), expected as i32);
        }
    }

    #[test]
    fn start_sandbox_from_request_keeps_the_request_and_defaults_init_and_mise_to_true() {
        let empty = StartSandboxRequest::default();
        let request = StartSandboxRequest {
            name: "dev".to_string(),
            image: "alpine:3.22".to_string(),
            workspace: "/home/user/project".to_string(),
            init: Some(false),
            mise: Some(false),
            ..Default::default()
        };
        let env = BTreeMap::from([("A".to_string(), "1".to_string())]);
        let parsed = ParsedStart {
            env: Some(env.clone()),
            ..ParsedStart::default()
        };

        let defaults = start_sandbox_from(&empty, &parsed);
        let start = start_sandbox_from(&request, &parsed);

        assert!(defaults.init && defaults.mise);
        assert_eq!(
            (start.name, start.image, start.workspace),
            ("dev", "alpine:3.22", "/home/user/project")
        );
        assert!(!start.init && !start.mise);
        assert_eq!(start.env, Some(&env));
    }

    #[test]
    fn port_mappings_converts_the_ports() {
        let ports = PortForwards {
            ports: vec![
                PortForward {
                    host: 3000,
                    guest: 3000,
                },
                PortForward {
                    host: 8080,
                    guest: 5173,
                },
            ],
        };

        assert_eq!(
            port_mappings(&ports).unwrap(),
            [
                PortMapping {
                    host: 3000,
                    guest: 3000
                },
                PortMapping {
                    host: 8080,
                    guest: 5173
                },
            ]
        );
    }

    #[test]
    fn port_mappings_rejects_invalid_and_duplicate_ports() {
        let port = |host, guest| PortForward { host, guest };

        for ports in [
            vec![port(0, 80)],
            vec![port(80, 0)],
            vec![port(65536, 80)],
            vec![port(80, 65536)],
            vec![port(80, 80), port(80, 81)],
        ] {
            let status = port_mappings(&PortForwards {
                ports: ports.clone(),
            })
            .unwrap_err();

            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{ports:?}");
        }
    }

    fn mise_update(line: &str, complete: bool) -> StartProgress {
        StartProgress::Mise(MiseUpdate {
            line: line.to_string(),
            complete,
            warning: None,
        })
    }

    fn mise_response(line: &str, complete: bool) -> StartSandboxResponse {
        start_sandbox_response(start_sandbox_response::Message::MiseProgress(
            MiseInstallProgress {
                line: line.to_string(),
                complete,
                warning: String::new(),
            },
        ))
    }

    fn pull_update() -> StartProgress {
        StartProgress::Pull(PullUpdate {
            image: "alpine:3.22".to_string(),
            downloaded_bytes: 100,
            total_bytes: Some(400),
            complete: false,
        })
    }

    fn pull_response() -> StartSandboxResponse {
        StartSandboxResponse {
            message: Some(start_sandbox_response::Message::PullProgress(
                ImagePullProgress {
                    image: "alpine:3.22".to_string(),
                    downloaded_bytes: 100,
                    total_bytes: Some(400),
                    complete: false,
                },
            )),
        }
    }

    #[test]
    fn start_progress_response_converts_each_kind_of_progress() {
        let cases = [
            (
                mise_update("mise node@22 download", false),
                mise_response("mise node@22 download", false),
            ),
            (mise_update("", true), mise_response("", true)),
            (pull_update(), pull_response()),
        ];

        for (progress, expected) in cases {
            assert_eq!(
                start_progress_response(progress.clone()),
                expected,
                "{progress:?}"
            );
        }
    }

    /// Returns a listener on the port and addresses, owned by the pid and name when given.
    fn listener(port: u16, addresses: &[&str], process: Option<(u32, &str)>) -> Listener {
        use crate::guest::listeners::Process;

        Listener {
            port,
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
            process: process.map(|(pid, name)| Process {
                pid,
                name: name.to_string(),
            }),
        }
    }

    #[test]
    fn list_ports_response_carries_forwards_and_listeners() {
        let forward = PortMapping {
            host: 8080,
            guest: 80,
        };
        let reading = Reading {
            listeners: vec![
                listener(80, &["0.0.0.0", "::"], Some((12, "nginx"))),
                listener(22, &["127.0.0.1"], None),
            ],
            truncated: false,
        };

        let response = list_ports_response(PortsListing {
            running: true,
            forwards: vec![forward],
            listeners: Ok(reading),
        });

        assert!(response.running);
        assert_eq!(response.forwards, [port_forward(forward)]);
        assert_eq!(response.listeners_error, None);
        assert_eq!(
            response.listeners[0],
            GuestListener {
                port: 80,
                addresses: vec!["0.0.0.0".to_string(), "::".to_string()],
                pid: Some(12),
                process: "nginx".to_string(),
            }
        );
        let unowned = &response.listeners[1];
        assert_eq!((unowned.pid, unowned.process.as_str()), (None, ""));
    }

    #[test]
    fn list_ports_response_says_when_the_listeners_are_truncated() {
        let reading = Reading {
            listeners: vec![listener(80, &["0.0.0.0"], None)],
            truncated: true,
        };

        let response = list_ports_response(PortsListing {
            running: true,
            forwards: vec![],
            listeners: Ok(reading),
        });

        assert_eq!(response.listeners.len(), 1);
        assert!(response.listeners_truncated);
    }

    #[test]
    fn list_ports_response_carries_the_listeners_error() {
        let listing = PortsListing {
            running: true,
            forwards: vec![],
            listeners: Err("the guest didn't answer within 5 seconds".to_string()),
        };

        let response = list_ports_response(listing);

        assert!(response.listeners.is_empty());
        assert_eq!(
            response.listeners_error.as_deref(),
            Some("the guest didn't answer within 5 seconds")
        );
    }

    #[test]
    fn sandbox_started_lists_open_and_failed_forwards() {
        let mapping = |host, guest| PortMapping { host, guest };
        let report = ForwardReport {
            open: vec![mapping(8080, 5173)],
            failed: vec![ForwardFailure {
                port: mapping(3000, 3000),
                reason: "Address in use".to_string(),
            }],
        };

        let response = sandbox_started(Started {
            forwards: report,
            env_pending_restart: true,
            root_disk: None,
            resources_pending_restart: true,
            java_trust_store_error: Some("the build exited with code 1: no openssl".to_string()),
        });

        assert!(response.env_pending_restart && response.resources_pending_restart);
        assert_eq!(response.root_disk, None);
        assert_eq!(
            response.java_trust_store_error.as_deref(),
            Some("the build exited with code 1: no openssl")
        );
        assert_eq!(response.forwards, [port_forward(mapping(8080, 5173))]);
        assert_eq!(
            response.failed_forwards,
            [PortForwardFailure {
                port: Some(port_forward(mapping(3000, 3000))),
                reason: "Address in use".to_string(),
            }]
        );
    }

    fn env_request(pairs: &[(&str, &str)]) -> EnvVars {
        EnvVars {
            vars: pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn env_vars_keep_names_and_values() {
        let env = env_vars(&env_request(&[("GREETING", "$HOME"), ("EMPTY", "")])).unwrap();

        assert_eq!(
            env,
            BTreeMap::from([
                ("EMPTY".to_string(), String::new()),
                ("GREETING".to_string(), "$HOME".to_string()),
            ])
        );
    }

    #[test]
    fn env_vars_reject_invalid_names() {
        for name in ["1X", "A-B", ""] {
            let status = env_vars(&env_request(&[(name, "x")])).unwrap_err();

            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{name:?}");
            assert!(
                status
                    .message()
                    .starts_with(&format!("invalid variable name {name:?}")),
                "{}",
                status.message()
            );
        }
    }

    #[test]
    fn env_vars_reject_reserved_names() {
        let status = env_vars(&env_request(&[("MSB_TOKEN", "x")])).unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(status.message(), "MSB_TOKEN: the MSB_ prefix is reserved");
    }

    #[test]
    fn env_vars_reject_a_nul_character() {
        let status = env_vars(&env_request(&[("A", "a\0b")])).unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(status.message(), "env variable A has a NUL character");
    }

    #[test]
    fn network_spec_without_network_does_not_enforce() {
        assert_eq!(network_spec(None).unwrap(), NetworkSpec::default());
    }

    #[test]
    fn network_spec_parses_the_rules() {
        let network = NetworkPolicy {
            enforce: true,
            allow: vec!["*.github.com".to_string(), "10.0.0.0/8".to_string()],
            deny: vec!["gist.github.com".to_string()],
            ..Default::default()
        };

        let spec = network_spec(Some(&network)).unwrap();

        assert!(spec.enforce);
        assert!(spec.is_enabled());
        assert_eq!(
            spec.allow,
            [
                NetworkRule::DomainSuffix("github.com".to_string()),
                NetworkRule::Cidr {
                    address: "10.0.0.0".parse().unwrap(),
                    prefix: 8
                },
            ]
        );
        assert_eq!(
            spec.deny,
            [NetworkRule::Domain("gist.github.com".to_string())]
        );
    }

    #[test]
    fn network_spec_passes_on_the_network_switch() {
        for enabled in [None, Some(true), Some(false)] {
            let network = NetworkPolicy {
                enabled,
                ..Default::default()
            };

            assert_eq!(network_spec(Some(&network)).unwrap().enabled, enabled);
        }
    }

    #[test]
    fn network_spec_validates_proxy_from_rpc_clients() {
        let network = NetworkPolicy {
            proxy: Some("http://proxy.example:3128".to_string()),
            ..Default::default()
        };
        assert_eq!(
            network_spec(Some(&network)).unwrap().proxy,
            Some("http://proxy.example:3128".parse().unwrap())
        );
        let invalid = NetworkPolicy {
            proxy: Some("http://user:password@127.0.0.1:3128".to_string()),
            ..Default::default()
        };
        let status = network_spec(Some(&invalid)).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(!status.message().contains("password"));
    }

    #[test]
    fn network_spec_rejects_invalid_rules() {
        for network in [
            NetworkPolicy {
                allow: vec!["https://github.com".to_string()],
                ..Default::default()
            },
            NetworkPolicy {
                deny: vec!["https://github.com".to_string()],
                ..Default::default()
            },
        ] {
            let status = network_spec(Some(&network)).unwrap_err();

            assert_eq!(status.code(), tonic::Code::InvalidArgument);
            assert_eq!(
                status.message(),
                "invalid network rule \"https://github.com\": use a host name, *.domain, an IP \
                 address or a CIDR range"
            );
        }
    }

    #[test]
    fn sandbox_errors_map_to_status_codes_and_messages() {
        let cases = [
            (SandboxError::NotFound("a".into()), tonic::Code::NotFound),
            (
                SandboxError::InvalidArgument("b".into()),
                tonic::Code::InvalidArgument,
            ),
            (
                SandboxError::FailedPrecondition("c".into()),
                tonic::Code::FailedPrecondition,
            ),
            (
                SandboxError::Unavailable("e".into()),
                tonic::Code::Unavailable,
            ),
            (SandboxError::Internal("d".into()), tonic::Code::Internal),
        ];

        for (err, code) in cases {
            let message = err.to_string();
            let status = Status::from(err);

            assert_eq!(status.code(), code);
            assert_eq!(status.message(), message);
        }
    }

    #[test]
    fn sandbox_started_carries_the_root_disk_notice() {
        let reasons = [
            (NoticeReason::PendingRestart, Reason::PendingRestart, ""),
            (
                NoticeReason::ShrinkUnsupported,
                Reason::ShrinkUnsupported,
                "",
            ),
            (
                NoticeReason::GrowFailed("disk full".to_string()),
                Reason::GrowFailed,
                "disk full",
            ),
        ];

        for (notice_reason, reason, error) in reasons {
            let response = sandbox_started(started_with_root_disk(RootDiskNotice {
                requested_mib: 32768,
                current_mib: Some(16384),
                reason: notice_reason,
            }));

            let message = response.root_disk.unwrap();
            assert_eq!(
                (message.reason(), message.requested_mib, message.current_mib),
                (reason, 32768, Some(16384))
            );
            assert_eq!(message.error, error);
        }
    }

    /// Returns a started sandbox with the root disk notice and nothing else to report.
    fn started_with_root_disk(notice: RootDiskNotice) -> Started {
        Started {
            forwards: ForwardReport::default(),
            env_pending_restart: false,
            root_disk: Some(notice),
            resources_pending_restart: false,
            java_trust_store_error: None,
        }
    }

    /// Returns a start request with the root disk size.
    fn root_disk_request(root: Option<&str>) -> StartSandboxRequest {
        StartSandboxRequest {
            name: "dev".to_string(),
            volumes: root.map(|root| SandboxVolumes {
                root: root.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn start_reads_the_root_disk_size_or_none() {
        let cases = [
            (Some("32 GiB"), Some(32768)),
            (Some(""), None),
            (None, None),
        ];

        for (root, expected) in cases {
            let request = root_disk_request(root);
            let parsed = ParsedStart::of(&request).unwrap();

            assert_eq!(
                start_sandbox_from(&request, &parsed).root_disk_mib,
                expected,
                "{root:?}"
            );
        }
    }

    #[test]
    fn start_rejects_an_invalid_root_disk_size() {
        for root in ["16 GB", "0 GiB", "2 GiB"] {
            let status = ParsedStart::of(&root_disk_request(Some(root))).unwrap_err();

            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{root:?}");
            assert!(status.message().starts_with("volumes.root: "), "{root:?}");
        }
    }

    /// Returns a start request with the resources and Docker volume size.
    fn resources_request(cpu: u32, memory: &str, docker: Option<&str>) -> StartSandboxRequest {
        StartSandboxRequest {
            resources: Some(SandboxResources {
                cpu,
                memory: memory.to_string(),
            }),
            volumes: docker.map(|docker| SandboxVolumes {
                docker: docker.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn sandbox_resources_converts_the_request_or_falls_back_to_defaults() {
        let resources = |cpus, memory_mib, docker_volume_mib, workspace_quota_mib| Resources {
            cpus,
            memory_mib,
            docker_volume_mib,
            workspace_quota_mib,
        };
        let workspace_request = StartSandboxRequest {
            volumes: Some(SandboxVolumes {
                workspace: "64 GiB".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cases = [
            (
                resources_request(4, "8 GiB", Some("40 GiB")),
                resources(4, 8192, 40960, 4096),
            ),
            (
                resources_request(4, "8 GiB", None),
                resources(4, 8192, 20480, 4096),
            ),
            (
                resources_request(4, "8 GiB", Some("")),
                resources(4, 8192, 20480, 4096),
            ),
            (
                StartSandboxRequest::default(),
                resources(2, 4096, 20480, 4096),
            ),
            (workspace_request, resources(2, 4096, 20480, 65536)),
        ];

        for (request, expected) in cases {
            assert_eq!(
                sandbox_resources(&request).unwrap(),
                expected,
                "{request:?}"
            );
        }
    }

    #[test]
    fn sandbox_resources_rejects_invalid_values() {
        let cases = [
            (0, "1 GiB", None),
            (256, "1 GiB", None),
            (2, "lots", None),
            (2, "", None),
            (2, "1 GiB", Some("20 GB")),
            (2, "1 GiB", Some("0 GiB")),
        ];

        for (cpu, memory, docker) in cases {
            let request = resources_request(cpu, memory, docker);

            assert_eq!(
                Status::from(sandbox_resources(&request).unwrap_err()).code(),
                tonic::Code::InvalidArgument,
                "cpu {cpu}, memory {memory:?}, docker {docker:?} should be rejected"
            );
        }
    }

    #[test]
    fn start_reads_the_resources_or_none() {
        let with_resources = StartSandboxRequest {
            name: "dev".to_string(),
            ..resources_request(4, "8 GiB", None)
        };
        let without_resources = root_disk_request(None);
        let compute = |request| {
            let parsed = ParsedStart::of(request).unwrap();
            start_sandbox_from(request, &parsed).compute
        };

        assert_eq!(
            compute(&with_resources),
            Some(Compute {
                cpus: 4,
                memory_mib: 8192
            })
        );
        assert_eq!(compute(&without_resources), None);
    }

    #[test]
    fn start_rejects_invalid_resources() {
        for (cpu, memory) in [(0, "1 GiB"), (256, "1 GiB"), (2, "lots")] {
            let request = StartSandboxRequest {
                name: "dev".to_string(),
                ..resources_request(cpu, memory, None)
            };

            assert_eq!(
                ParsedStart::of(&request).unwrap_err().code(),
                tonic::Code::InvalidArgument,
                "cpu {cpu}, memory {memory:?}"
            );
        }
    }

    /// Returns the time `seconds` after 2026-10-11 14:00:00 UTC.
    fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(1_791_727_200 + seconds, 0).unwrap()
    }

    fn dns_entry(name: &str, last_seen: i64) -> DnsEntry {
        DnsEntry {
            name: name.to_string(),
            addresses: ["140.82.112.6".parse().unwrap()].into(),
            count: 12,
            first_seen: at(0),
            last_seen: at(last_seen),
        }
    }

    fn connection_entry(ip: &str, protocol: Protocol, last_seen: i64) -> ConnectionEntry {
        ConnectionEntry {
            ip: ip.parse().unwrap(),
            protocol,
            ports: [443, 80].into(),
            count: 3,
            first_seen: at(0),
            last_seen: at(last_seen),
        }
    }

    fn record() -> Record {
        Record {
            dns: vec![
                dns_entry("api.github.com", 131),
                dns_entry("evil.example.com", 220),
            ],
            connections: vec![
                connection_entry("140.82.112.6", Protocol::Tcp, 130),
                connection_entry("10.0.0.1", Protocol::Udp, 5),
            ],
        }
    }

    fn enforced(allow: &[&str]) -> NetworkSpec {
        NetworkSpec {
            enforce: true,
            allow: allow.iter().map(|rule| rule.parse().unwrap()).collect(),
            ..NetworkSpec::default()
        }
    }

    /// Describes each entry as `<destination> <allowed>`.
    fn allowed(entries: &[NetworkActivity]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| format!("{} {}", entry.destination, entry.allowed))
            .collect()
    }

    #[test]
    fn network_activity_sorts_entries_newest_first() {
        let entries = network_activity(record(), &NetworkSpec::default());
        let destinations: Vec<&str> = entries.iter().map(|e| e.destination.as_str()).collect();

        assert_eq!(
            destinations,
            [
                "evil.example.com",
                "api.github.com",
                "140.82.112.6",
                "10.0.0.1"
            ]
        );
    }

    #[test]
    fn network_activity_converts_the_entries() {
        let entries = network_activity(record(), &NetworkSpec::default());

        assert_eq!(
            entries[1],
            NetworkActivity {
                kind: NetworkActivityKind::Dns.into(),
                destination: "api.github.com".to_string(),
                addresses: vec!["140.82.112.6".to_string()],
                ports: vec![],
                count: 12,
                first_seen: 1_791_727_200,
                last_seen: 1_791_727_331,
                allowed: true,
            }
        );
        assert_eq!(
            entries[3],
            NetworkActivity {
                kind: NetworkActivityKind::Udp.into(),
                destination: "10.0.0.1".to_string(),
                addresses: vec![],
                ports: vec![80, 443],
                count: 3,
                first_seen: 1_791_727_200,
                last_seen: 1_791_727_205,
                allowed: true,
            }
        );
        assert_eq!(entries[2].kind(), NetworkActivityKind::Tcp);
    }

    #[test]
    fn network_activity_evaluates_domain_rules_for_dns_and_ip_rules_for_connections() {
        let rules = enforced(&["api.github.com", "140.82.112.0/20"]);

        assert_eq!(
            allowed(&network_activity(record(), &rules)),
            [
                "evil.example.com false",
                "api.github.com true",
                "140.82.112.6 true",
                "10.0.0.1 false"
            ]
        );
    }

    #[test]
    fn network_activity_allows_every_entry_when_the_rules_are_not_enforced() {
        let rules = NetworkSpec {
            enforce: false,
            ..enforced(&["api.github.com"])
        };

        let entries = network_activity(record(), &rules);

        assert!(entries.iter().all(|entry| entry.allowed), "{entries:?}");
    }
}
