//! Integration tests for the gRPC handlers.
//!
//! These tests talk to a real daemon over a unix socket and use the local microsandbox
//! runtime, so they boot real VMs and pull the sandbox image. They only build with the
//! `vm-tests` feature; run them with `cargo test -p firebrick-daemon --features vm-tests`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use firebrick_daemon::api::sandbox_management_service_client::SandboxManagementServiceClient;
use firebrick_daemon::api::{
    AttachInput, AttachRequest, AttachResize, AttachResponse, AttachStart, EnvVars,
    ForwardPortRequest, ForwardPortResponse, GetSandboxRequest, GetSandboxResponse, GitIdentity,
    GuestListener, ListNetworkActivityRequest, ListPortsRequest, ListPortsResponse,
    ListSandboxesRequest, ListSecretsRequest, MiseInstallProgress, Mount, NetworkActivity,
    NetworkActivityKind, NetworkPolicy, PortForward, PortForwards, RemovePortRequest,
    RemovePortResponse, RemoveSandboxRequest, RemoveSecretRequest, RootDiskNotice,
    SandboxResources, SandboxStarted, SandboxStatus, SandboxUpgraded, SandboxVolumes,
    SetSecretRequest, SetSecretResponse, ShutdownRequest, StartSandboxRequest,
    StartSandboxResponse, StopSandboxRequest, UpdateNetworkRequest, UpgradeSandboxRequest,
    UpgradeSandboxResponse, attach_request, attach_response, root_disk_notice,
    start_sandbox_response, upgrade_sandbox_response,
};
use firebrick_daemon::forward::TlsBridge;
use firebrick_daemon::guest::clipboard::{self, Cause, Clipboards, HostClipboard, HostError, Kind};
use firebrick_daemon::guest::netlog;
use firebrick_daemon::guest::open::{self, Opener};
use firebrick_daemon::sandboxes::provision::{dns, env, mise};
use firebrick_daemon::secrets::{self, Secret, SecretStore};
use firebrick_daemon::{certificate, records, sandboxes, server};
use firebrick_utils::ipc;
use hyper_util::rt::TokioIo;
use microsandbox::sandbox::{
    OwnedVolumeStorage, RootDisk, RootfsSource, SandboxRecord, SandboxSpec, SshOutput, VolumeMount,
    VsockSocketType,
};
use microsandbox::snapshot::{Checkpoint, Snapshot};
use microsandbox::{MicrosandboxError, MicrosandboxResult, Sandbox};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OnceCell, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Code, Status, Streaming};
use tower::service_fn;
use tracing_subscriber::EnvFilter;

const STATUS_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_SIZE: AttachResize = AttachResize {
    width: 80,
    height: 24,
};

/// Records the URLs the daemon opens instead of launching a browser.
#[derive(Default)]
struct RecordingOpener {
    urls: Mutex<Vec<String>>,
}

impl Opener for RecordingOpener {
    fn open(&self, url: &str) -> std::io::Result<()> {
        self.urls.lock().unwrap().push(url.to_string());
        Ok(())
    }
}

impl RecordingOpener {
    fn urls(&self) -> Vec<String> {
        self.urls.lock().unwrap().clone()
    }
}

/// Text on the fake host clipboard of the test daemons.
const CLIPBOARD_TEXT: &[u8] = b"hello from the host";

/// PNG on the fake host clipboard of the test daemons: the PNG signature and a few bytes that
/// aren't valid UTF-8, so a stand-in that mangles binary output fails the test.
const CLIPBOARD_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\xfe";

/// What the fake host clipboard of a test daemon holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FakeContent {
    /// [`CLIPBOARD_TEXT`] and [`CLIPBOARD_PNG`].
    Full,
    /// Nothing.
    Empty,
    /// Text and a PNG one byte over their limits, which the host clipboard hands over anyway.
    Large,
    /// It can't be read, for the cause.
    Unavailable(Cause),
}

/// A host clipboard whose content the test sets, so the tests don't need a display. It starts
/// [`FakeContent::Full`], and records what the sandbox copies.
struct FakeClipboard {
    content: Mutex<FakeContent>,
    written: Mutex<Vec<(Kind, Vec<u8>)>>,
}

impl FakeClipboard {
    fn content(&self) -> FakeContent {
        *self.content.lock().unwrap()
    }
}

#[async_trait::async_trait]
impl HostClipboard for FakeClipboard {
    async fn kinds(&self) -> Result<Vec<Kind>, HostError> {
        match self.content() {
            FakeContent::Full | FakeContent::Large => Ok(vec![Kind::Text, Kind::Png]),
            FakeContent::Empty => Ok(vec![]),
            FakeContent::Unavailable(cause) => {
                Err(HostError::Unavailable(cause, "fake".to_string()))
            }
        }
    }

    async fn read(&self, kind: Kind, _limit: usize) -> Result<Vec<u8>, HostError> {
        match (self.content(), kind) {
            (FakeContent::Full, Kind::Text) => Ok(CLIPBOARD_TEXT.to_vec()),
            (FakeContent::Full, Kind::Png) => Ok(CLIPBOARD_PNG.to_vec()),
            (FakeContent::Large, kind) => Ok(vec![b'a'; kind.limit() + 1]),
            (FakeContent::Empty, _) => Err(HostError::Empty),
            (FakeContent::Unavailable(cause), _) => {
                Err(HostError::Unavailable(cause, "fake".to_string()))
            }
        }
    }

    async fn write(&self, kind: Kind, content: Vec<u8>) -> Result<(), HostError> {
        if let FakeContent::Unavailable(cause) = self.content() {
            return Err(HostError::Unavailable(cause, "fake".to_string()));
        }

        self.written.lock().unwrap().push((kind, content));
        Ok(())
    }
}

/// Returns a TLS bridge with a certificate from a new localhost CA, and that CA as the only root
/// a client trusts.
fn tls_bridge() -> (Arc<TlsBridge>, rustls::RootCertStore) {
    let dir = tempfile::tempdir().expect("failed to create the CA directory");
    let (certificate, _) = certificate::ensure_in(dir.path(), time::OffsetDateTime::now_utc())
        .expect("failed to create the localhost CA");
    let ca =
        CertificateDer::from_pem_file(dir.path().join(firebrick_utils::LOCALHOST_CA_CERT_FILE))
            .expect("failed to read the localhost CA");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca).expect("failed to trust the localhost CA");
    let bridge = TlsBridge::new(certificate).expect("failed to create the TLS bridge");

    (Arc::new(bridge), roots)
}

struct TestDaemon {
    socket_path: PathBuf,
    opener: Arc<RecordingOpener>,
    clipboard: Arc<FakeClipboard>,
    /// The localhost CA of the daemon's TLS bridge, which a test client trusts.
    ca: rustls::RootCertStore,
    shutdown: Option<oneshot::Sender<()>>,
    handle: JoinHandle<Result<(), server::ServerError>>,
}

impl TestDaemon {
    async fn start(name: &str) -> Self {
        let secrets_path = std::env::temp_dir().join(format!(
            "fbk-it-{}-{}-secrets.yml",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_file(&secrets_path);

        Self::start_with_secrets(name, SecretStore::new(secrets_path)).await
    }

    async fn start_with_secrets(name: &str, secrets: SecretStore) -> Self {
        Self::start_with(name, secrets, false).await
    }

    /// Starts a daemon that listens for the network logs and clipboards of the existing
    /// sandboxes first, like `fbkd` does when it starts.
    async fn start_restoring_listeners(name: &str) -> Self {
        let secrets_path = std::env::temp_dir().join(format!(
            "fbk-it-{}-{}-secrets.yml",
            std::process::id(),
            name
        ));

        Self::start_with(name, SecretStore::new(secrets_path), true).await
    }

    async fn start_with(name: &str, secrets: SecretStore, restore_listeners: bool) -> Self {
        init_logging();
        RUNTIME.get_or_init(ensure_runtime).await;
        STALE_SWEEP.get_or_init(sweep_stale_sandboxes).await;

        let socket_path = daemon_endpoint(name);
        let _ = ipc::remove(&socket_path).await;

        let (tx, rx) = oneshot::channel();
        let opener = Arc::new(RecordingOpener::default());
        let clipboard = Arc::new(FakeClipboard {
            content: Mutex::new(FakeContent::Full),
            written: Mutex::new(Vec::new()),
        });
        let (tls, ca) = tls_bridge();
        let service =
            server::FirebrickServer::new(secrets, opener.clone(), clipboard.clone(), Some(tls));

        if restore_listeners {
            service.restore_listeners().await;
        }

        let handle = tokio::spawn(serve_until(socket_path.clone(), service, rx));

        wait_for_socket(&socket_path).await;

        Self {
            socket_path,
            opener,
            clipboard,
            ca,
            shutdown: Some(tx),
            handle,
        }
    }

    /// Sets what the daemon's fake host clipboard holds.
    fn set_clipboard(&self, content: FakeContent) {
        *self.clipboard.content.lock().unwrap() = content;
    }

    /// Returns what the sandboxes copied to the daemon's fake host clipboard, in order.
    fn copied(&self) -> Vec<(Kind, Vec<u8>)> {
        self.clipboard.written.lock().unwrap().clone()
    }

    async fn client(&self) -> SandboxManagementServiceClient<Channel> {
        let path = self.socket_path.clone();

        // The HTTP endpoint isn't used; it only shows up in the authority header.
        let channel = Endpoint::try_from("http://localhost")
            .unwrap()
            .connect_with_connector(service_fn(move |_: Uri| connect(path.clone())))
            .await
            .expect("failed to connect to test daemon");

        SandboxManagementServiceClient::new(channel)
    }

    async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        self.handle
            .await
            .unwrap()
            .expect("daemon exited with an error");
    }
}

/// Sends the daemon's logs through libtest's output capture, so a failing test prints them.
///
/// The tests use the current-thread runtime, so the daemon logs on the test's own thread and
/// its lines end up under the right test. Only the first call installs the subscriber.
fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();
}

/// Serves the daemon on the socket until `stop` fires.
async fn serve_until(
    path: PathBuf,
    service: server::FirebrickServer,
    stop: oneshot::Receiver<()>,
) -> Result<(), server::ServerError> {
    server::serve(&path, service, async {
        let _ = stop.await;
    })
    .await
}

/// Connects to the daemon socket for a gRPC channel.
async fn connect(path: PathBuf) -> std::io::Result<TokioIo<ipc::Stream>> {
    Ok(TokioIo::new(ipc::connect(&path).await?))
}

async fn wait_for_socket(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);

    while !ipc::is_served(path).await {
        assert!(Instant::now() < deadline, "daemon did not start listening");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Prefix of every sandbox the tests create, followed by the id of the test process.
const SANDBOX_PREFIX: &str = "fbk-it-";

/// Runs the sweep of sandboxes left behind by killed test runs once per test process.
static STALE_SWEEP: OnceCell<()> = OnceCell::const_new();

/// Runs fbkd's runtime check once per test process.
static RUNTIME: OnceCell<()> = OnceCell::const_new();

/// Makes the runtime in the microsandbox home the one embedded in fbkd, as fbkd does when it
/// starts. microsandbox's build script keeps an installed runtime of the same version, so without
/// it the tests could boot another guest kernel than fbkd ships.
async fn ensure_runtime() {
    let config = microsandbox::config::config().unwrap_or_else(|err| panic_unusable_home(err));
    if let Err(err) = firebrick_daemon::runtime::ensure(&config).await {
        panic_unusable_home(format!("{err:#}"));
    }
}

/// Returns the name of a test sandbox: `fbk-it-<pid>-<test>`. The process id keeps concurrent
/// test runs that share the microsandbox home from touching each other's sandboxes.
fn sandbox_name(test: &str) -> String {
    format!("{SANDBOX_PREFIX}{}-{test}", std::process::id())
}

/// Start of the names of the probe sandboxes the daemon pulls images with for an upgrade,
/// followed by the id of the process that created them.
const PROBE_PREFIX: &str = "fbk-upgrade-";

/// Returns the id of the test process that created the sandbox or upgrade probe, if the name
/// has one.
fn sandbox_pid(name: &str) -> Option<u32> {
    let rest = name
        .strip_prefix(SANDBOX_PREFIX)
        .or_else(|| name.strip_prefix(PROBE_PREFIX))?;
    let (pid, _) = rest.split_once('-')?;
    pid.parse().ok()
}

/// Returns the endpoint of the test daemon `name`: a socket in the temp directory, or a pipe on
/// Windows.
fn daemon_endpoint(name: &str) -> PathBuf {
    let file = format!("fbk-it-{}-{}", std::process::id(), name);
    if cfg!(windows) {
        // The pipe name is absolute; only the test name and process id vary.
        // foxguard: ignore[rs/no-path-traversal]
        return PathBuf::from(format!(r"\\.\pipe\{file}"));
    }
    std::env::temp_dir().join(format!("{file}.sock"))
}

/// Whether a process with the id still runs. `kill -0` works on both Linux and macOS.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether a process with the id still runs, by whether `tasklist` lists it. Its CSV quotes the
/// PID, which no message for a missing process does, in any language.
#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\"")))
}

/// Removes the sandboxes, and their host directories, of test processes that no longer run.
///
/// Panics when the microsandbox home can't be listed, because no test can run against it.
async fn sweep_stale_sandboxes() {
    let all = sandboxes::list_all()
        .await
        .unwrap_or_else(|err| panic_unusable_home(err));

    for sb in all.iter().filter(|sb| is_stale(sb.name())) {
        remove_stale_sandbox(sb).await;
    }

    remove_stale_host_files();
}

/// Whether the name belongs to a test sandbox, or its host files, of a process that no longer
/// runs. Names without a process id are never stale.
fn is_stale(name: &str) -> bool {
    sandbox_pid(name).is_some_and(|pid| !process_is_alive(pid))
}

fn panic_unusable_home(err: impl std::fmt::Display) -> ! {
    let home = microsandbox::config::config()
        .map(|config| config.home().display().to_string())
        .unwrap_or_else(|_| "$MSB_HOME".to_string());

    panic!("microsandbox home {home} is unusable: {err}; remove it and run the tests again")
}

/// Kills and removes a sandbox of a dead test process. A failure is logged, so one broken
/// leftover doesn't fail the run.
async fn remove_stale_sandbox(sb: &SandboxRecord) {
    let removed = match sb.kill().await {
        Ok(()) => sb.remove().await,
        Err(err) => Err(err),
    };

    if let Err(err) = removed {
        tracing::warn!("failed to remove stale test sandbox {}: {err}", sb.name());
    }
}

/// Removes the workspaces, mount directories, sockets and secrets files that dead test
/// processes left in the temp directory, and the network log sockets and records and the
/// clipboard sockets of their sandboxes. They're all named `fbk-it-<pid>-...`, also when the
/// process was killed before it created the sandbox.
fn remove_stale_host_files() {
    let dirs = [
        Some(std::env::temp_dir()),
        firebrick_utils::netlog_socket_dir().ok().flatten(),
        firebrick_utils::network_log_dir(),
        firebrick_utils::clipboard_socket_dir().ok().flatten(),
    ];

    for dir in dirs.iter().flatten() {
        remove_stale_files_in(dir);
    }
}

/// Removes the files and directories of dead test processes in the directory.
fn remove_stale_files_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        if is_stale(&entry.file_name().to_string_lossy()) {
            let path = entry.path();
            let _ = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
        }
    }
}

/// Stops and removes a sandbox, its workspace, its network log and its clipboard socket,
/// including ones left over from an earlier (failed) run.
async fn remove_sandbox(name: &str) {
    if let Ok(sb) = records::get(name).await {
        let _ = sb.stop().await;
        let _ = sb.remove().await;
    }

    let _ = std::fs::remove_dir_all(workspace_path(name));
    let _ = ipc::remove(&netlog_socket(name)).await;
    let _ = std::fs::remove_file(netlog_record(name));
    let _ = ipc::remove(&clipboard_socket(name)).await;
}

async fn sandbox_status(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> Option<SandboxStatus> {
    client
        .list_sandboxes(ListSandboxesRequest {})
        .await
        .expect("list_sandboxes failed")
        .into_inner()
        .sandboxes
        .into_iter()
        .find(|sb| sb.name == name)
        .map(|sb| SandboxStatus::try_from(sb.status).expect("invalid sandbox status"))
}

async fn wait_for_status(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    expected: SandboxStatus,
) {
    let deadline = Instant::now() + STATUS_TIMEOUT;

    loop {
        let status = sandbox_status(client, name).await;

        if status == Some(expected) {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "sandbox {name} did not reach {expected:?}, last status: {status:?}"
        );

        sleep(POLL_INTERVAL).await;
    }
}

/// Returns the resolved temp directory for the host directories the tests mount. On macOS the
/// temp directory goes through the `/var` symlink, and microsandbox refuses to bind mount a
/// host path that goes through a symlink.
fn test_temp_dir() -> PathBuf {
    dunce::canonicalize(std::env::temp_dir()).expect("failed to resolve the temp directory")
}

/// Returns the host directory used as the workspace of a test sandbox. It's named after the
/// sandbox, so `remove_sandbox` and the sweep of stale sandboxes can find it again.
fn workspace_path(name: &str) -> PathBuf {
    test_temp_dir().join(format!("{name}-ws"))
}

/// Creates an empty host directory to mount as the workspace of a test sandbox.
fn test_workspace(name: &str) -> PathBuf {
    let workspace = workspace_path(name);
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("failed to create test workspace");

    workspace
}

/// Returns the path the daemon mounts a workspace at in the guest.
fn guest_workspace(workspace: &Path) -> String {
    let leaf = workspace.file_name().unwrap().to_string_lossy();

    format!("/workspaces/{leaf}")
}

/// Image the tests boot, independent of the default image.
const TEST_IMAGE: &str = "ubuntu:26.04";

fn start_request(name: &str) -> StartSandboxRequest {
    StartSandboxRequest {
        name: name.to_string(),
        workspace: test_workspace(name).to_string_lossy().into_owned(),
        // The default image is only published on release, so it doesn't exist for unreleased versions.
        image: TEST_IMAGE.to_string(),
        // The test image has no /sbin/init.
        init: Some(false),
        ..Default::default()
    }
}

/// Returns the sandbox as the daemon reports it.
async fn get_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> GetSandboxResponse {
    client
        .get_sandbox(GetSandboxRequest {
            name: name.to_string(),
        })
        .await
        .expect("failed to get sandbox")
        .into_inner()
}

/// Stops the sandbox and waits until it has stopped.
async fn stop_sandbox(client: &mut SandboxManagementServiceClient<Channel>, name: &str) {
    client
        .stop_sandbox(StopSandboxRequest {
            name: name.to_string(),
        })
        .await
        .expect("failed to stop sandbox");
    wait_for_status(client, name, SandboxStatus::Stopped).await;
}

/// Returns the configuration microsandbox stores for the sandbox.
async fn sandbox_spec(name: &str) -> SandboxSpec {
    records::get(name)
        .await
        .expect("failed to get sandbox")
        .config()
        .expect("failed to read sandbox config")
        .spec
}

/// Returns the capacity in MiB of the sandbox-owned disk mounted at `/var/lib/docker`.
fn docker_disk_mib(spec: &SandboxSpec) -> Option<u32> {
    spec.mounts.iter().find_map(|mount| match mount {
        VolumeMount::Owned {
            guest,
            storage: OwnedVolumeStorage::Disk { capacity_mib },
            ..
        } if guest == "/var/lib/docker" => Some(*capacity_mib),
        _ => None,
    })
}

/// Returns the host directory that holds the sandbox's owned volumes, such as its Docker disk.
fn owned_volumes_dir(name: &str) -> PathBuf {
    microsandbox::config::config()
        .expect("failed to read microsandbox config")
        .sandboxes_dir()
        .join(name)
        .join("owned-volumes")
}

#[test]
fn sandbox_pid_parses_the_pid_of_test_sandboxes_only() {
    assert_eq!(sandbox_pid("fbk-it-48211-get"), Some(48211));
    assert_eq!(sandbox_pid(&sandbox_name("get")), Some(std::process::id()));
    assert_eq!(sandbox_pid("fbk-it-does-not-exist"), None);
    assert_eq!(sandbox_pid("other-48211-get"), None);
}

#[test]
fn process_is_alive_tells_live_from_dead_processes() {
    let (program, args): (&str, &[&str]) = if cfg!(windows) {
        ("cmd", &["/C", "exit"])
    } else {
        ("true", &[])
    };
    // Runs a constant program to get a process that exits.
    // foxguard: ignore[rs/no-command-injection]
    let mut child = std::process::Command::new(program)
        .args(args)
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();

    assert!(process_is_alive(std::process::id()));
    assert!(!process_is_alive(pid));
}

#[tokio::test]
async fn rpcs_return_not_found_for_an_unknown_sandbox() {
    let daemon = TestDaemon::start("unknown").await;
    let mut client = daemon.client().await;
    let name = "fbk-it-does-not-exist";
    let (tx, rx) = mpsc::channel(4);
    tx.send(attach_start(name, "sh", &[], DEFAULT_SIZE))
        .await
        .unwrap();

    let stop = client
        .stop_sandbox(StopSandboxRequest {
            name: name.to_string(),
        })
        .await
        .map(drop);
    let get = client
        .get_sandbox(GetSandboxRequest {
            name: name.to_string(),
        })
        .await
        .map(drop);
    let remove = client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            force: false,
        })
        .await
        .map(drop);
    let update = update_network(&mut client, name, NetworkPolicy::default()).await;
    let upgraded = upgrade(&mut client, name, UPGRADE_IMAGE).await.map(drop);
    let activity = list_network_activity(&mut client, name).await.map(drop);
    let attach = client.attach(ReceiverStream::new(rx)).await.map(drop);

    daemon.stop().await;

    let update = update.unwrap_err();
    assert_eq!(update.message(), "couldn't find specified sandbox");
    let results = [
        ("stop", stop),
        ("get", get),
        ("remove", remove),
        ("update_network", Err(update)),
        ("upgrade", upgraded),
        ("list_network_activity", activity),
        ("attach", attach),
    ];
    for (rpc, result) in results {
        let code = result.map_err(|status| status.code());
        assert_eq!(code, Err(Code::NotFound), "{rpc}");
    }
}

#[tokio::test]
async fn get_sandbox_returns_name_status_workspace_path_and_image() {
    let name: &str = &sandbox_name("get");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("get").await;
    let mut client = daemon.client().await;

    start_running_sandbox(&mut client, name).await;

    let sandbox = get_sandbox(&mut client, name).await;

    assert_eq!(sandbox.name, name);
    assert_eq!(sandbox.status(), SandboxStatus::Running);
    assert_eq!(
        sandbox.workspace_path,
        guest_workspace(&workspace_path(name))
    );
    assert_eq!(
        Path::new(&sandbox.workspace_host_path),
        dunce::canonicalize(workspace_path(name)).unwrap()
    );
    assert_eq!(
        sandbox_spec(name).await.labels.get(sandboxes::IMAGE_LABEL),
        Some(&TEST_IMAGE.to_string())
    );
    assert_eq!(sandbox.image, TEST_IMAGE);
    // The test image isn't a firebrick-base image, so it's never outdated.
    assert_eq!(sandbox.upgrade_image, "");

    stop_sandbox(&mut client, name).await;

    assert_eq!(
        get_sandbox(&mut client, name).await.status(),
        SandboxStatus::Stopped
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_is_a_no_op_for_running_sandbox() {
    let name: &str = &sandbox_name("start-twice");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("start-twice").await;
    let mut client = daemon.client().await;

    let request = start_request(name);
    start_and_wait(&mut client, request.clone()).await;

    start(&mut client, request)
        .await
        .expect("failed to start running sandbox");

    assert_eq!(
        get_sandbox(&mut client, name).await.status(),
        SandboxStatus::Running
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_sends_no_pull_progress_for_cached_image_or_existing_sandbox() {
    let first: &str = &sandbox_name("pull-cached-1");
    let second: &str = &sandbox_name("pull-cached-2");
    remove_sandbox(first).await;
    remove_sandbox(second).await;

    let daemon = TestDaemon::start("pull-cached").await;
    let mut client = daemon.client().await;

    // Creating the first sandbox caches the image, if it wasn't already.
    start_and_wait(&mut client, start_request(first)).await;

    let (created_progress, _) = start_stream(&mut client, start_request(second))
        .await
        .expect("failed to create sandbox from cached image");
    stop_sandbox(&mut client, first).await;
    let (restarted_progress, _) = start_stream(&mut client, start_request(first))
        .await
        .expect("failed to restart sandbox");

    assert_eq!(created_progress, vec![]);
    assert_eq!(restarted_progress, vec![]);

    daemon.stop().await;
    remove_sandbox(first).await;
    remove_sandbox(second).await;
}

#[tokio::test]
async fn concurrent_starts_of_stopped_sandbox_both_succeed() {
    let name: &str = &sandbox_name("start-race");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("start-race").await;
    let mut client = daemon.client().await;

    let request = start_request(name);
    start_and_wait(&mut client, request.clone()).await;
    stop_sandbox(&mut client, name).await;

    let mut other_client = client.clone();
    let (first, second) = tokio::join!(
        start(&mut client, request.clone()),
        start(&mut other_client, request),
    );

    first.expect("first start failed");
    second.expect("second start failed");
    wait_for_status(&mut client, name, SandboxStatus::Running).await;

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_uses_requested_image_and_resources() {
    let name: &str = &sandbox_name("resources");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("resources").await;
    let mut client = daemon.client().await;

    let request = StartSandboxRequest {
        image: "alpine:3.22".to_string(),
        resources: Some(SandboxResources {
            cpu: 1,
            memory: "1 GiB".to_string(),
        }),
        volumes: Some(SandboxVolumes {
            docker: "1 GiB".to_string(),
            ..Default::default()
        }),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;

    let spec = sandbox_spec(name).await;

    assert!(
        matches!(&spec.image, RootfsSource::Oci(oci) if oci.reference.contains("alpine")),
        "unexpected image: {:?}",
        spec.image
    );
    assert_eq!(spec.resources.cpus, 1);
    assert_eq!(spec.resources.memory_mib, 1024);
    assert_eq!(docker_disk_mib(&spec), Some(1024));
    assert!(spec.init.is_none(), "unexpected init: {:?}", spec.init);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn sandbox_gets_default_docker_disk_that_survives_restart() {
    let name: &str = &sandbox_name("docker-disk");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("docker-disk").await;
    let mut client = daemon.client().await;
    // The test request has no resources or volumes and init disabled, like a non-firebrick image.
    start_running_sandbox(&mut client, name).await;

    assert_eq!(docker_disk_mib(&sandbox_spec(name).await), Some(20 * 1024));

    let script = "mount | grep ' /var/lib/docker '; echo kept > /var/lib/docker/marker";
    let (output, code) = run_command(&mut client, name, "sh", &["-c", script]).await;
    assert_eq!(code, 0, "unexpected output: {output:?}");
    assert!(output.contains("type ext4"), "unexpected mount: {output:?}");

    restart_sandbox(&mut client, name).await;

    let (output, code) = run_command(&mut client, name, "cat", &["/var/lib/docker/marker"]).await;
    assert_eq!(code, 0, "unexpected output: {output:?}");
    assert!(output.contains("kept"), "marker was lost: {output:?}");

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Returns a start request for the sandbox with a root disk of `root`.
fn root_disk_request(name: &str, root: &str) -> StartSandboxRequest {
    StartSandboxRequest {
        volumes: Some(SandboxVolumes {
            root: root.to_string(),
            ..Default::default()
        }),
        ..start_request(name)
    }
}

/// Returns the size in MiB of the file system the sandbox's root sits on, as `df` reports it.
/// Uses the POSIX output, which GNU df and busybox df share.
async fn root_fs_mib(client: &mut SandboxManagementServiceClient<Channel>, name: &str) -> u32 {
    let (output, code) = run_command(client, name, "df", &["-Pk", "/"]).await;
    assert_eq!(code, 0, "unexpected output: {output:?}");

    output
        .lines()
        .last()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|kib| kib.parse::<u32>().ok())
        .map(|kib| kib / 1024)
        .unwrap_or_else(|| panic!("unexpected df output: {output:?}"))
}

/// Asserts that a file system of `actual` MiB fills a disk of `disk` MiB, apart from the ext4
/// overhead.
fn assert_fills_disk(actual: u32, disk: u32) {
    assert!(
        actual <= disk && actual >= disk / 10 * 9,
        "{actual} MiB doesn't fill a disk of {disk} MiB"
    );
}

/// Returns the root disk microsandbox records for the sandbox.
fn recorded_root_disk(spec: &SandboxSpec) -> Option<RootDisk> {
    match &spec.image {
        RootfsSource::Oci(oci) => oci.root_disk.clone(),
        _ => None,
    }
}

/// Returns the reason and the sizes of the root disk notice of a start.
fn notice_of(started: &SandboxStarted) -> Option<(root_disk_notice::Reason, u32, u32)> {
    started.root_disk.as_ref().map(|notice: &RootDiskNotice| {
        (notice.reason(), notice.requested_mib, notice.current_mib())
    })
}

#[tokio::test]
async fn new_sandbox_gets_a_16_gib_root_disk_by_default() {
    let name: &str = &sandbox_name("root-default");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("root-default").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    let size = root_fs_mib(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_fills_disk(size, 16 * 1024);
}

/// Starts the sandbox with a root disk of `root` and returns the started sandbox, once it runs.
async fn start_with_root_disk(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    root: &str,
) -> SandboxStarted {
    let started = start(client, root_disk_request(name, root)).await.unwrap();
    wait_for_status(client, name, SandboxStatus::Running).await;

    started
}

#[tokio::test]
async fn stopped_sandbox_grows_its_root_disk_and_keeps_its_files() {
    let name: &str = &sandbox_name("root-grow");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("root-grow").await;
    let mut client = daemon.client().await;
    start_with_root_disk(&mut client, name, "4 GiB").await;
    let small = root_fs_mib(&mut client, name).await;
    let script = "echo kept > /opt/marker";
    let (output, code) = run_command(&mut client, name, "sh", &["-c", script]).await;
    assert_eq!(code, 0, "unexpected output: {output:?}");

    stop_sandbox(&mut client, name).await;
    let grown = start_with_root_disk(&mut client, name, "8 GiB").await;
    let large = root_fs_mib(&mut client, name).await;
    let (marker, _) = run_command(&mut client, name, "cat", &["/opt/marker"]).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_fills_disk(small, 4 * 1024);
    assert_eq!(notice_of(&grown), None);
    assert_fills_disk(large, 8 * 1024);
    assert!(marker.contains("kept"), "marker was lost: {marker:?}");
}

#[tokio::test]
async fn start_without_a_root_disk_size_keeps_the_disk() {
    let name: &str = &sandbox_name("root-keep");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("root-keep").await;
    let mut client = daemon.client().await;
    start_with_root_disk(&mut client, name, "4 GiB").await;

    let running = start(&mut client, start_request(name)).await.unwrap();
    stop_sandbox(&mut client, name).await;
    let stopped = start(&mut client, start_request(name)).await.unwrap();
    wait_for_status(&mut client, name, SandboxStatus::Running).await;
    let size = root_fs_mib(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(notice_of(&running), None);
    assert_eq!(notice_of(&stopped), None);
    assert_fills_disk(size, 4 * 1024);
}

#[tokio::test]
async fn running_sandbox_keeps_its_root_disk_and_tells_why() {
    let name: &str = &sandbox_name("root-running");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("root-running").await;
    let mut client = daemon.client().await;
    start_with_root_disk(&mut client, name, "8 GiB").await;

    let larger = start_with_root_disk(&mut client, name, "16 GiB").await;
    let smaller = start_with_root_disk(&mut client, name, "4 GiB").await;
    let same = start_with_root_disk(&mut client, name, "8 GiB").await;
    let size = root_fs_mib(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(
        notice_of(&larger),
        Some((root_disk_notice::Reason::PendingRestart, 16384, 8192))
    );
    assert_eq!(
        notice_of(&smaller),
        Some((root_disk_notice::Reason::ShrinkUnsupported, 4096, 8192))
    );
    assert_eq!(notice_of(&same), None);
    assert_fills_disk(size, 8 * 1024);
}

#[tokio::test]
async fn stopped_sandbox_keeps_a_root_disk_larger_than_requested() {
    let name: &str = &sandbox_name("root-shrink");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("root-shrink").await;
    let mut client = daemon.client().await;
    start_with_root_disk(&mut client, name, "8 GiB").await;
    stop_sandbox(&mut client, name).await;

    let smaller = start_with_root_disk(&mut client, name, "4 GiB").await;
    let size = root_fs_mib(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(
        notice_of(&smaller),
        Some((root_disk_notice::Reason::ShrinkUnsupported, 4096, 8192))
    );
    assert_fills_disk(size, 8 * 1024);
}

/// Starts the sandbox with `cpu` vCPUs and `memory` and returns the started sandbox, once it
/// runs.
async fn start_with_resources(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    cpu: u32,
    memory: &str,
) -> SandboxStarted {
    let request = StartSandboxRequest {
        resources: Some(SandboxResources {
            cpu,
            memory: memory.to_string(),
        }),
        ..start_request(name)
    };
    let started = start(client, request).await.unwrap();
    wait_for_status(client, name, SandboxStatus::Running).await;

    started
}

/// Returns the number of vCPUs the guest has online and its memory in MiB.
async fn guest_resources(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> (u32, u32) {
    let script = "nproc; sed -n 's/^MemTotal: *\\([0-9]*\\) kB$/\\1/p' /proc/meminfo";
    let (output, code) = run_command(client, name, "sh", &["-c", script]).await;
    assert_eq!(code, 0, "unexpected output: {output:?}");
    let numbers: Vec<u32> = output
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();

    match numbers[..] {
        [cpus, mem_kib] => (cpus, mem_kib / 1024),
        _ => panic!("unexpected output: {output:?}"),
    }
}

/// Asserts that a guest with `actual` MiB of memory got `requested` MiB, apart from what the
/// kernel reserves.
fn assert_has_memory(actual: u32, requested: u32) {
    assert!(
        actual <= requested && actual >= requested / 10 * 8,
        "{actual} MiB doesn't match {requested} MiB of memory"
    );
}

#[tokio::test]
async fn stopped_sandbox_gets_the_requested_resources_and_keeps_its_files() {
    let name: &str = &sandbox_name("resources-stopped");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("resources-stopped").await;
    let mut client = daemon.client().await;
    start_with_resources(&mut client, name, 1, "1 GiB").await;
    let before = guest_resources(&mut client, name).await;
    let script = "echo kept > /opt/marker";
    let (output, code) = run_command(&mut client, name, "sh", &["-c", script]).await;
    assert_eq!(code, 0, "unexpected output: {output:?}");

    stop_sandbox(&mut client, name).await;
    let changed = start_with_resources(&mut client, name, 2, "2 GiB").await;
    let after = guest_resources(&mut client, name).await;
    let (marker, _) = run_command(&mut client, name, "cat", &["/opt/marker"]).await;

    // A start without resources, such as `fbk start <name>`, keeps the changed ones.
    stop_sandbox(&mut client, name).await;
    start_and_wait(&mut client, start_request(name)).await;
    let kept = guest_resources(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(before.0, 1);
    assert_has_memory(before.1, 1024);
    assert!(!changed.resources_pending_restart);
    assert_eq!(after.0, 2);
    assert_has_memory(after.1, 2048);
    assert!(marker.contains("kept"), "marker was lost: {marker:?}");
    assert_eq!(kept.0, 2);
    assert_has_memory(kept.1, 2048);
}

#[tokio::test]
async fn running_sandbox_keeps_its_resources_and_tells_why() {
    let name: &str = &sandbox_name("resources-running");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("resources-running").await;
    let mut client = daemon.client().await;
    start_with_resources(&mut client, name, 1, "1 GiB").await;

    let other = start_with_resources(&mut client, name, 2, "2 GiB").await;
    let same = start_with_resources(&mut client, name, 1, "1 GiB").await;
    let without = start(&mut client, start_request(name)).await.unwrap();
    let running = guest_resources(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(other.resources_pending_restart);
    assert!(!same.resources_pending_restart);
    assert!(!without.resources_pending_restart);
    assert_eq!(running.0, 1);
    assert_has_memory(running.1, 1024);
}

#[tokio::test]
async fn update_network_keeps_the_root_disk_size() {
    let name: &str = &sandbox_name("root-network");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("root-network").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, root_disk_request(name, "8 GiB")).await;

    let network = allow_policy(true, &["example.com"]);
    assert!(update_network(&mut client, name, network).await.unwrap());
    wait_for_status(&mut client, name, SandboxStatus::Running).await;
    let recreated = root_fs_mib(&mut client, name).await;
    let recorded = recorded_root_disk(&sandbox_spec(name).await);
    let smaller = start_with_root_disk(&mut client, name, "4 GiB").await;
    stop_sandbox(&mut client, name).await;
    let grown = start_with_root_disk(&mut client, name, "16 GiB").await;
    let size = root_fs_mib(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_fills_disk(recreated, 8 * 1024);
    assert_eq!(
        recorded,
        Some(RootDisk::Managed {
            size_mib: Some(8192)
        })
    );
    assert_eq!(
        notice_of(&smaller),
        Some((root_disk_notice::Reason::ShrinkUnsupported, 4096, 8192))
    );
    assert_eq!(notice_of(&grown), None);
    assert_fills_disk(size, 16 * 1024);
}

#[tokio::test]
async fn remove_sandbox_removes_a_stopped_sandbox_and_its_docker_disk() {
    let name: &str = &sandbox_name("docker-disk-rm");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("docker-disk-rm").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    stop_sandbox(&mut client, name).await;

    let disk_dir = owned_volumes_dir(name);
    assert!(disk_dir.exists(), "no disk at {}", disk_dir.display());

    client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            ..Default::default()
        })
        .await
        .expect("failed to remove sandbox");

    assert_eq!(sandbox_status(&mut client, name).await, None);
    assert!(!disk_dir.exists(), "disk kept at {}", disk_dir.display());

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_with_init_explains_missing_init() {
    let name: &str = &sandbox_name("missing-init");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("missing-init").await;
    let mut client = daemon.client().await;

    let status = start(
        &mut client,
        StartSandboxRequest {
            init: None,
            ..start_request(name)
        },
    )
    .await
    .expect_err("an image without /sbin/init should fail to boot with init");

    assert_eq!(status.code(), Code::FailedPrecondition);
    assert!(
        status.message().contains("init: false"),
        "{}",
        status.message()
    );
    assert!(records::get(name).await.is_err(), "failed sandbox was kept");

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_with_unknown_image_tag_names_the_image() {
    let name: &str = &sandbox_name("unknown-image");
    const IMAGE: &str = "alpine:0.0.404";
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("unknown-image").await;
    let mut client = daemon.client().await;

    let status = start(
        &mut client,
        StartSandboxRequest {
            image: IMAGE.to_string(),
            ..start_request(name)
        },
    )
    .await
    .expect_err("an image tag that doesn't exist can't be pulled");

    assert_eq!(status.code(), Code::NotFound, "{}", status.message());
    assert_eq!(
        status.message(),
        format!("failed to create sandbox: image {IMAGE} doesn't exist")
    );
    assert!(records::get(name).await.is_err(), "failed sandbox was kept");

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_rejects_invalid_resources() {
    let name: &str = &sandbox_name("bad-resources");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("bad-resources").await;
    let mut client = daemon.client().await;

    for (memory, docker) in [("lots", ""), ("1 GiB", "20 GB")] {
        let status = start(
            &mut client,
            StartSandboxRequest {
                resources: Some(SandboxResources {
                    cpu: 2,
                    memory: memory.to_string(),
                }),
                volumes: Some(SandboxVolumes {
                    docker: docker.to_string(),
                    ..Default::default()
                }),
                ..start_request(name)
            },
        )
        .await
        .expect_err("start_sandbox should reject invalid resources");

        assert_eq!(
            status.code(),
            Code::InvalidArgument,
            "{memory:?}, {docker:?}"
        );
        assert!(records::get(name).await.is_err(), "sandbox was created");
    }

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn remove_sandbox_refuses_running_sandbox() {
    let name: &str = &sandbox_name("remove-running");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("remove-running").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let status = client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            force: false,
        })
        .await
        .expect_err("removing a running sandbox without force should fail");

    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    assert!(status.message().contains("running"), "{status:?}");
    assert_eq!(
        sandbox_status(&mut client, name).await,
        Some(SandboxStatus::Running)
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn remove_sandbox_with_force_stops_and_removes_running_sandbox() {
    let name: &str = &sandbox_name("remove-force");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("remove-force").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            force: true,
        })
        .await
        .expect("failed to force-remove running sandbox");

    let status = client
        .get_sandbox(GetSandboxRequest {
            name: name.to_string(),
        })
        .await
        .expect_err("the removed sandbox should be gone");
    assert_eq!(status.code(), Code::NotFound);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn remove_sandbox_with_force_removes_stopped_sandbox() {
    let name: &str = &sandbox_name("remove-force-stopped");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("remove-force-stopped").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    stop_sandbox(&mut client, name).await;

    client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            force: true,
        })
        .await
        .expect("failed to force-remove stopped sandbox");

    assert_eq!(sandbox_status(&mut client, name).await, None);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn stop_or_kill_kills_sandbox_that_misses_the_timeout() {
    let name: &str = &sandbox_name("stop-or-kill");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("stop-or-kill").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    // A zero budget makes the graceful stop time out before it asks the guest to shut down,
    // so only the kill can stop the sandbox.
    let sb = records::get(name).await.expect("failed to get sandbox");
    sandboxes::stop_or_kill(&sb, Duration::ZERO)
        .await
        .expect("failed to stop or kill sandbox");

    assert_eq!(
        sandbox_status(&mut client, name).await,
        Some(SandboxStatus::Stopped)
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

fn attach_start(name: &str, command: &str, args: &[&str], size: AttachResize) -> AttachRequest {
    AttachRequest {
        message: Some(attach_request::Message::Start(AttachStart {
            name: name.to_string(),
            command: command.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            size: Some(size),
        })),
    }
}

fn attach_input(data: &[u8]) -> AttachRequest {
    AttachRequest {
        message: Some(attach_request::Message::Input(AttachInput {
            data: data.to_vec(),
        })),
    }
}

fn attach_resize(width: u32, height: u32) -> AttachRequest {
    AttachRequest {
        message: Some(attach_request::Message::Resize(AttachResize {
            width,
            height,
        })),
    }
}

/// Collects session output until the session reports its exit code.
async fn collect_session(mut responses: Streaming<AttachResponse>) -> (String, i32) {
    let mut output = Vec::new();

    loop {
        let response = tokio::time::timeout(STATUS_TIMEOUT, responses.message())
            .await
            .expect("session did not finish in time")
            .expect("attach stream failed")
            .expect("attach stream closed before the session exited");

        match response.message {
            Some(attach_response::Message::Output(data)) => output.extend(data),
            Some(attach_response::Message::ExitCode(code)) => {
                return (String::from_utf8_lossy(&output).into_owned(), code);
            }
            None => {}
        }
    }
}

/// Sends the start message and returns the sender for further messages and the session output.
async fn open_session(
    client: &mut SandboxManagementServiceClient<Channel>,
    start: AttachRequest,
) -> (mpsc::Sender<AttachRequest>, Streaming<AttachResponse>) {
    let (tx, rx) = mpsc::channel(4);
    tx.send(start).await.unwrap();

    let responses = client
        .attach(ReceiverStream::new(rx))
        .await
        .expect("attach failed")
        .into_inner();

    (tx, responses)
}

/// Runs a command in the sandbox without input and returns its output and exit code.
async fn run_command(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    command: &str,
    args: &[&str],
) -> (String, i32) {
    let (tx, responses) =
        open_session(client, attach_start(sandbox, command, args, DEFAULT_SIZE)).await;
    let result = collect_session(responses).await;

    // Closing the input ends the session, so keep it open until the session has exited.
    drop(tx);

    result
}

async fn start_running_sandbox(client: &mut SandboxManagementServiceClient<Channel>, name: &str) {
    start_and_wait(client, start_request(name)).await;
}

/// Sends the start request and reads its stream to the end. Returns the progress messages and
/// the started sandbox, or the status the stream ended with. Fails when a message follows the
/// started sandbox.
async fn start_stream(
    client: &mut SandboxManagementServiceClient<Channel>,
    request: StartSandboxRequest,
) -> Result<(Vec<start_sandbox_response::Message>, SandboxStarted), Status> {
    let mut stream = client.start_sandbox(request).await?.into_inner();
    let mut progress = vec![];

    while let Some(StartSandboxResponse { message }) = stream.message().await? {
        match message.expect("empty start response") {
            start_sandbox_response::Message::Started(started) => {
                let rest = stream.message().await?;
                assert_eq!(rest, None, "the stream continued after the start");
                return Ok((progress, started));
            }
            message => progress.push(message),
        }
    }

    panic!("the start stream ended without starting the sandbox");
}

/// Sends the start request and returns the started sandbox, or the status the stream ended
/// with.
async fn start(
    client: &mut SandboxManagementServiceClient<Channel>,
    request: StartSandboxRequest,
) -> Result<SandboxStarted, Status> {
    start_stream(client, request)
        .await
        .map(|(_, started)| started)
}

/// Starts a sandbox with the request and waits until it runs.
async fn start_and_wait(
    client: &mut SandboxManagementServiceClient<Channel>,
    request: StartSandboxRequest,
) {
    let name = request.name.clone();

    start(client, request)
        .await
        .expect("failed to create sandbox");
    wait_for_status(client, &name, SandboxStatus::Running).await;
}

#[tokio::test]
async fn attach_rejects_missing_start() {
    let daemon = TestDaemon::start("attach-no-start").await;
    let mut client = daemon.client().await;

    let (tx, rx) = mpsc::channel(4);
    tx.send(attach_input(b"hi\n")).await.unwrap();

    let status = client
        .attach(ReceiverStream::new(rx))
        .await
        .expect_err("attach without start should fail");

    assert_eq!(status.code(), Code::InvalidArgument);

    daemon.stop().await;
}

#[tokio::test]
async fn attach_runs_command_and_streams_output() {
    let name: &str = &sandbox_name("attach");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("attach").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let start = attach_start(name, "sh", &["-c", "read x; echo got:$x"], DEFAULT_SIZE);
    let (tx, responses) = open_session(&mut client, start).await;
    tx.send(attach_input(b"hi\n")).await.unwrap();

    let (output, code) = collect_session(responses).await;
    drop(tx);

    assert!(output.contains("got:hi"), "unexpected output: {output:?}");
    assert_eq!(code, 0);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn attach_uses_generic_terminal_type() {
    let name: &str = &sandbox_name("attach-term");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("attach-term").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    // Without an explicit TERM, the session would get the daemon's own, which the guest may
    // not have a terminfo entry for (for example `xterm-ghostty`).
    let (output, code) = run_print_env(&mut client, name, "TERM").await;

    assert_eq!(output.trim(), "xterm-256color");
    assert_eq!(code, 0);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn attach_applies_window_size_and_resize() {
    let name: &str = &sandbox_name("attach-resize");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("attach-resize").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let start = attach_start(
        name,
        "sh",
        &["-c", "stty size; read x; stty size"],
        AttachResize {
            width: 100,
            height: 40,
        },
    );
    let (tx, responses) = open_session(&mut client, start).await;

    // Resize before releasing the `read` so the second `stty size` sees the new size.
    sleep(Duration::from_millis(500)).await;
    tx.send(attach_resize(120, 50)).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    tx.send(attach_input(b"\n")).await.unwrap();

    let (output, code) = collect_session(responses).await;
    drop(tx);

    assert!(
        output.contains("40 100"),
        "initial size not applied: {output:?}"
    );
    assert!(output.contains("50 120"), "resize not applied: {output:?}");
    assert_eq!(code, 0);

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Waits until no process with the name runs in the sandbox.
async fn wait_for_process_exit(sandbox: &str, process: &str) {
    let sb = records::get(sandbox)
        .await
        .expect("sandbox disappeared")
        .connect()
        .await
        .expect("failed to connect to sandbox");
    let deadline = Instant::now() + Duration::from_secs(10);
    let check = format!("pgrep -x {process} || true");

    while !process_output(&sb, &check).await.is_empty() {
        assert!(Instant::now() < deadline, "{process} is still running");
        sleep(POLL_INTERVAL).await;
    }
}

/// Runs a shell command in the sandbox and returns its standard output.
async fn process_output(sb: &Sandbox, command: &str) -> Vec<u8> {
    sb.exec("sh", ["-c", command])
        .await
        .expect("failed to check for session process")
        .stdout_bytes()
        .to_vec()
}

/// Whether the shell command succeeds in the sandbox.
async fn succeeds(sb: &Sandbox, command: &str) -> bool {
    sb.exec("sh", ["-c", command])
        .await
        .expect("failed to run the command")
        .status()
        .success
}

/// Shell commands that succeed only when the guest kernel has the option, for the options kind
/// with Cilium and kube-proxy need (ADR 0070).
const KERNEL_CHECKS: [(&str, &str); 4] = [
    // The kernel opens a NETLINK_XFRM (6) socket of its own when it has CONFIG_XFRM_USER.
    (
        "CONFIG_XFRM_USER",
        "awk '$2 == 6 { found = 1 } END { exit !found }' /proc/net/netlink",
    ),
    ("CONFIG_DEBUG_INFO_BTF", "test -e /sys/kernel/btf/vmlinux"),
    (
        "CONFIG_NETFILTER_XT_MATCH_STATISTIC",
        "grep -qx statistic /proc/net/ip_tables_matches",
    ),
    (
        "CONFIG_CGROUP_NET_CLASSID",
        "grep -q '^net_cls' /proc/cgroups",
    ),
];

#[tokio::test]
async fn guest_kernel_has_the_options_kind_and_cilium_need() {
    let name: &str = &sandbox_name("guest-kernel");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("guest-kernel").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    let sb = records::get(name)
        .await
        .expect("sandbox disappeared")
        .connect()
        .await
        .expect("failed to connect to sandbox");

    let mut missing = vec![];
    for (option, check) in KERNEL_CHECKS {
        let passed = succeeds(&sb, check).await;
        missing.extend((!passed).then_some(option));
    }

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(
        missing.is_empty(),
        "the guest kernel lacks {missing:?}; build fbkd with MSB_EMBED_ARTIFACTS_DIR set to the \
         runtime of `mise run kernel`"
    );
}

#[tokio::test]
async fn attach_disconnect_ends_session() {
    let name: &str = &sandbox_name("attach-disconnect");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("attach-disconnect").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let start = attach_start(name, "sleep", &["300"], DEFAULT_SIZE);
    let (tx, responses) = open_session(&mut client, start).await;

    sleep(Duration::from_millis(500)).await;
    drop(tx);
    drop(responses);

    wait_for_process_exit(name, "sleep").await;

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Sends `Shutdown` until the daemon accepts it, failing after 10 seconds. The test daemon
/// keeps serving after it accepted, so the test can go on.
async fn wait_until_shutdown_accepted(client: &mut SandboxManagementServiceClient<Channel>) {
    let deadline = Instant::now() + Duration::from_secs(10);

    while let Err(status) = client.shutdown(ShutdownRequest {}).await {
        assert!(
            Instant::now() < deadline,
            "shutdown still refused: {status}"
        );
        sleep(POLL_INTERVAL).await;
    }
}

#[tokio::test]
async fn shutdown_is_refused_while_a_session_is_attached() {
    let name: &str = &sandbox_name("shutdown-attached");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("shutdown-attached").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let start = attach_start(name, "sh", &["-c", "echo ready; sleep 300"], DEFAULT_SIZE);
    let (tx, mut responses) = open_session(&mut client, start).await;
    wait_for_output(&mut responses, "ready").await;
    let refused = client.shutdown(ShutdownRequest {}).await.unwrap_err();

    drop(tx);
    drop(responses);
    wait_until_shutdown_accepted(&mut client).await;

    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(refused.message(), "1 session is open");

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn shutdown_is_refused_while_a_sandbox_starts() {
    let name: &str = &sandbox_name("shutdown-starting");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("shutdown-starting").await;
    let mut client = daemon.client().await;

    let mut stream = client
        .start_sandbox(start_request(name))
        .await
        .expect("failed to start the sandbox")
        .into_inner();
    let refused = client.shutdown(ShutdownRequest {}).await.unwrap_err();

    while stream.message().await.expect("start failed").is_some() {}
    wait_until_shutdown_accepted(&mut client).await;

    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(refused.message(), "1 session is open");

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Starts a sandbox, runs the shell command `prepare` in it with exec, then `command` over SSH
/// as root, and returns the SSH output.
async fn ssh_output_after(test: &str, prepare: &str, command: &str) -> SshOutput {
    let name: &str = &sandbox_name(test);
    remove_sandbox(name).await;

    let daemon = TestDaemon::start(test).await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let sb = records::get(name)
        .await
        .expect("sandbox disappeared")
        .connect()
        .await
        .expect("failed to connect to sandbox");
    let prepared = sb
        .exec("sh", ["-c", prepare])
        .await
        .expect("failed to prepare the sandbox");
    assert_eq!(prepared.status().code, 0, "{prepared:?}");
    let output = sb
        .ssh()
        .connect()
        .await
        .expect("failed to connect over SSH")
        .exec(command)
        .await
        .expect("failed to run command over SSH");

    daemon.stop().await;
    remove_sandbox(name).await;

    output
}

#[tokio::test]
async fn ssh_command_runs_in_the_login_shell_with_shell_exported() {
    // root's login shell in the test image is /bin/bash; BASH_VERSION is only set in bash.
    let output = ssh_output_after(
        "ssh-shell",
        "true",
        r#"printenv SHELL; [ -n "$BASH_VERSION" ] && echo bash"#,
    )
    .await;

    assert_eq!(output.status, 0, "{output:?}");
    assert_eq!(output.stdout, "/bin/bash\nbash\n", "{output:?}");
}

#[tokio::test]
async fn ssh_falls_back_to_sh_without_an_executable_login_shell() {
    let output = ssh_output_after(
        "ssh-shell-fallback",
        "usermod --shell /nonexistent root",
        r#"printenv SHELL; [ -z "$BASH_VERSION" ] && echo not-bash"#,
    )
    .await;

    assert_eq!(output.status, 0, "{output:?}");
    assert_eq!(output.stdout, "/bin/sh\nnot-bash\n", "{output:?}");
}

#[tokio::test]
async fn ssh_session_without_a_command_starts_a_login_shell() {
    // An interactive SSH session runs the login script without arguments; feed it a script.
    let output = ssh_output_after(
        "ssh-shell-login",
        "true",
        "echo 'shopt -q login_shell && echo login' | /.msb/scripts/firebrick-login",
    )
    .await;

    assert_eq!(output.status, 0, "{output:?}");
    assert_eq!(output.stdout, "login\n", "{output:?}");
}

#[tokio::test]
async fn start_sandbox_rejects_relative_workspace() {
    let name: &str = &sandbox_name("relative-workspace");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("relative-workspace").await;
    let mut client = daemon.client().await;

    let status = start(
        &mut client,
        StartSandboxRequest {
            name: name.to_string(),
            workspace: "project".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect_err("a relative workspace should be rejected");

    assert_eq!(status.code(), Code::InvalidArgument);

    daemon.stop().await;
}

#[tokio::test]
async fn workspace_is_mounted_read_write() {
    let name: &str = &sandbox_name("workspace");
    remove_sandbox(name).await;

    let request = start_request(name);
    // The workspace is a directory the test created.
    // foxguard: ignore[rs/no-path-traversal]
    let workspace = PathBuf::from(&request.workspace);
    let guest_path = guest_workspace(&workspace);
    std::fs::write(workspace.join("from-host.txt"), "hello from host").unwrap();

    let daemon = TestDaemon::start("workspace").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, request).await;

    let script = format!(
        "pwd; cat {guest_path}/from-host.txt; echo; echo hello from guest > {guest_path}/from-guest.txt"
    );
    let (output, code) = run_command(&mut client, name, "sh", &["-c", &script]).await;

    assert_eq!(code, 0, "unexpected output: {output:?}");
    assert!(
        output.contains(&guest_path),
        "session didn't start in the workspace: {output:?}"
    );
    assert!(
        output.contains("hello from host"),
        "unexpected output: {output:?}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("from-guest.txt")).unwrap(),
        "hello from guest\n"
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn workspace_is_owned_by_agent_user() {
    let name: &str = &sandbox_name("workspace-owner");
    remove_sandbox(name).await;

    let request = start_request(name);
    // The workspace is a directory the test created.
    // foxguard: ignore[rs/no-path-traversal]
    let workspace = PathBuf::from(&request.workspace);
    let guest_path = guest_workspace(&workspace);
    std::fs::write(workspace.join("from-host.txt"), "hello from host").unwrap();

    let daemon = TestDaemon::start("workspace-owner").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, request).await;

    // The test image runs as root, so switch to UID/GID 1000 the way the agent user would run.
    let script = format!(
        "stat -c %u:%g {guest_path} {guest_path}/from-host.txt; \
         setpriv --reuid=1000 --regid=1000 --clear-groups touch {guest_path}/from-agent.txt"
    );
    let (output, code) = run_command(&mut client, name, "sh", &["-c", &script]).await;

    assert_eq!(code, 0, "unexpected output: {output:?}");
    assert_eq!(
        output.matches("1000:1000").count(),
        2,
        "unexpected output: {output:?}"
    );
    assert!(workspace.join("from-agent.txt").exists());

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Creates an empty host directory to mount next to the workspace of a test sandbox.
fn test_mount_dir(name: &str, suffix: &str) -> PathBuf {
    let dir = test_temp_dir().join(format!("{name}-{suffix}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("failed to create test mount directory");

    dir
}

/// Returns the request message that mounts the host directory at the guest path.
fn mount(host: &Path, guest: &str, readonly: bool) -> Mount {
    Mount {
        host: host.to_string_lossy().into_owned(),
        guest: guest.to_string(),
        readonly,
    }
}

#[tokio::test]
async fn extra_mounts_are_writable_unless_readonly() {
    let name: &str = &sandbox_name("extra-mounts");
    remove_sandbox(name).await;

    let writable = test_mount_dir(name, "rw");
    let readonly = test_mount_dir(name, "ro");
    std::fs::write(readonly.join("from-host.txt"), "hello from host").unwrap();
    let request = StartSandboxRequest {
        mounts: vec![
            mount(&writable, "/mnt/rw", false),
            mount(&readonly, "/mnt/ro", true),
        ],
        ..start_request(name)
    };

    let daemon = TestDaemon::start("extra-mounts").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, request).await;

    // The test image runs as root, so switch to UID/GID 1000 the way the agent user would run.
    let script = "setpriv --reuid=1000 --regid=1000 --clear-groups touch /mnt/rw/from-agent.txt \
                  && cat /mnt/ro/from-host.txt \
                  && ! touch /mnt/ro/from-guest.txt";
    let (output, code) = run_command(&mut client, name, "sh", &["-c", script]).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(code, 0, "unexpected output: {output:?}");
    assert!(output.contains("hello from host"), "{output:?}");
    assert!(output.contains("Read-only file system"), "{output:?}");
    assert!(writable.join("from-agent.txt").exists());
    assert!(!readonly.join("from-guest.txt").exists());

    let _ = std::fs::remove_dir_all(writable);
    let _ = std::fs::remove_dir_all(readonly);
}

#[tokio::test]
async fn start_sandbox_rejects_mount_at_workspace_guest_path() {
    let name: &str = &sandbox_name("mount-conflict");
    remove_sandbox(name).await;

    let extra = test_mount_dir(name, "extra");
    let request = start_request(name);
    // The workspace is a directory the test created.
    // foxguard: ignore[rs/no-path-traversal]
    let guest = guest_workspace(Path::new(&request.workspace));
    let request = StartSandboxRequest {
        mounts: vec![mount(&extra, &guest, false)],
        ..request
    };

    let daemon = TestDaemon::start("mount-conflict").await;
    let mut client = daemon.client().await;
    let status = start(&mut client, request).await.unwrap_err();
    let exists = records::get(name).await.is_ok();

    daemon.stop().await;
    remove_sandbox(name).await;
    let _ = std::fs::remove_dir_all(extra);

    assert_eq!(status.code(), Code::InvalidArgument);
    assert_eq!(
        status.message(),
        format!("mount {guest} conflicts with the workspace mount")
    );
    assert!(!exists, "the sandbox should not have been created");
}

fn test_secret(name: &str) -> Secret {
    Secret::new(
        name.to_string(),
        "fbk-it-secret-value".to_string(),
        vec!["example.com".to_string()],
    )
    .unwrap()
}

/// Prints the environment variable in the sandbox and returns its value, without the line
/// ending.
///
/// The terminal writes the value and its `\r\n` separately, and microsandbox sometimes reports
/// the exit before the line ending, so the session output may lack it.
async fn print_env(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    var: &str,
) -> String {
    let (output, code) = run_print_env(client, sandbox, var).await;
    assert_eq!(code, 0, "printenv {var} failed: {output:?}");

    output.trim_end_matches(['\r', '\n']).to_string()
}

/// Runs `printenv` for the variable in the sandbox and returns its output and exit code.
async fn run_print_env(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    var: &str,
) -> (String, i32) {
    run_command(client, sandbox, "printenv", &[var]).await
}

/// Stops the sandbox and starts it again.
async fn restart_sandbox(client: &mut SandboxManagementServiceClient<Channel>, name: &str) {
    stop_sandbox(client, name).await;
    start_running_sandbox(client, name).await;
}

/// Variables the recreation and upgrade tests give their sandboxes. The value would expand in
/// a shell, so it shows that fbkd passes it on literally.
const TEST_ENV: &[(&str, &str)] = &[("FIREBRICK_IT_GREETING", "$HOME")];

/// Returns the variables as a map.
fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// Returns the variables as their API message.
fn env_vars(pairs: &[(&str, &str)]) -> EnvVars {
    EnvVars {
        vars: env_map(pairs).into_iter().collect(),
    }
}

/// Returns the start request of the sandbox with the variables.
fn env_request(name: &str, pairs: &[(&str, &str)]) -> StartSandboxRequest {
    StartSandboxRequest {
        env: Some(env_vars(pairs)),
        ..start_request(name)
    }
}

#[tokio::test]
async fn new_sandbox_has_the_env_variables_as_written() {
    let name: &str = &sandbox_name("env-new");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("env-new").await;
    let mut client = daemon.client().await;
    let request = env_request(
        name,
        &[("GREETING", "$HOME"), ("PORT", "3000"), ("EMPTY", "")],
    );
    start_and_wait(&mut client, request).await;

    let (output, code) = run_command(
        &mut client,
        name,
        "sh",
        &[
            "-c",
            "printenv GREETING PORT EMPTY; echo rc=$?; printenv PATH",
        ],
    )
    .await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(code, 0, "{output:?}");
    assert!(
        output.starts_with("$HOME\r\n3000\r\n\r\nrc=0\r\n"),
        "{output:?}"
    );
    // The image's own variables are still there.
    assert!(output.contains("/usr/bin"), "{output:?}");
}

/// Image with git, for the git identity tests.
const GIT_IMAGE: &str = "buildpack-deps:resolute-scm";

/// Returns the identity with the name and email.
fn identity(name: Option<&str>, email: Option<&str>) -> GitIdentity {
    GitIdentity {
        name: name.map(str::to_string),
        email: email.map(str::to_string),
    }
}

/// Returns the start request of a sandbox with git and the identity.
fn git_request(name: &str, git_identity: Option<GitIdentity>) -> StartSandboxRequest {
    StartSandboxRequest {
        image: GIT_IMAGE.to_string(),
        git_identity,
        ..start_request(name)
    }
}

/// Returns the default user's global `user.name` and `user.email` in the sandbox.
async fn global_identity(name: &str) -> (String, String) {
    let sb = records::get(name)
        .await
        .expect("sandbox disappeared")
        .connect()
        .await
        .expect("failed to connect to sandbox");

    (
        global_git_config(&sb, "user.name").await,
        global_git_config(&sb, "user.email").await,
    )
}

/// Returns the value of the key in the default user's global git config.
async fn global_git_config(sb: &Sandbox, key: &str) -> String {
    // Outside the workspace, whose repository git would read too.
    let output = sb
        .exec_with("git", |exec| {
            exec.args(["config", "--global", "--get", key]).cwd("/")
        })
        .await
        .expect("failed to run git");

    output
        .stdout()
        .expect("git printed no UTF-8")
        .trim_end_matches('\n')
        .to_string()
}

#[tokio::test]
async fn start_writes_the_git_identity_and_updates_it_on_each_start() {
    let name: &str = &sandbox_name("git-identity");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("git-identity").await;
    let mut client = daemon.client().await;
    let first = identity(Some("O'Brien; $(id)"), Some("obrien@example.com"));
    start_and_wait(&mut client, git_request(name, Some(first))).await;
    let created = global_identity(name).await;

    // An already running sandbox gets a changed name and keeps the email the request leaves out.
    start_and_wait(
        &mut client,
        git_request(name, Some(identity(Some("Ada"), None))),
    )
    .await;
    let changed = global_identity(name).await;

    // A request without an identity leaves the git config alone.
    start_and_wait(&mut client, git_request(name, None)).await;
    let unchanged = global_identity(name).await;

    stop_sandbox(&mut client, name).await;
    let restart = identity(Some("Grace"), Some("grace@example.com"));
    start_and_wait(&mut client, git_request(name, Some(restart))).await;
    let restarted = global_identity(name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    let expected = |name: &str, email: &str| (name.to_string(), email.to_string());
    assert_eq!(created, expected("O'Brien; $(id)", "obrien@example.com"));
    assert_eq!(changed, expected("Ada", "obrien@example.com"));
    assert_eq!(unchanged, expected("Ada", "obrien@example.com"));
    assert_eq!(restarted, expected("Grace", "grace@example.com"));
}

#[tokio::test]
async fn start_succeeds_with_a_git_identity_when_the_image_has_no_git() {
    let name: &str = &sandbox_name("git-identity-no-git");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("git-identity-no-git").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        git_identity: Some(identity(Some("Ada"), Some("ada@example.com"))),
        ..start_request(name)
    };
    let started = start(&mut client, request).await;
    let status = get_sandbox(&mut client, name).await.status();
    let sb = records::get(name)
        .await
        .expect("sandbox disappeared")
        .connect()
        .await
        .expect("failed to connect to sandbox");
    let has_git = sb
        .exec("sh", ["-c", "command -v git"])
        .await
        .expect("failed to look for git")
        .status()
        .success;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(!has_git, "{TEST_IMAGE} has git");
    started.expect("the start failed");
    assert_eq!(status, SandboxStatus::Running);
}

/// Prints the variables of the sync test, then the exit code of printing the removed one, then
/// the test secret's placeholder and the image's `PATH`.
const ENV_SYNC_CHECK: &str =
    "printenv KEPT CHANGED ADDED; printenv REMOVED; echo $?; printenv FIREBRICK_IT_TOKEN PATH";

#[tokio::test]
async fn start_of_stopped_sandbox_syncs_its_env_with_the_request() {
    let name: &str = &sandbox_name("env-sync");
    remove_sandbox(name).await;

    let dir = tempfile::tempdir().unwrap();
    let daemon =
        TestDaemon::start_with_secrets("env-sync", store_with_test_secret(dir.path())).await;
    let mut client = daemon.client().await;
    let old = env_request(name, &[("KEPT", "1"), ("CHANGED", "old"), ("REMOVED", "x")]);
    start_and_wait(&mut client, old).await;
    stop_sandbox(&mut client, name).await;

    let new = env_request(name, &[("KEPT", "1"), ("CHANGED", "new"), ("ADDED", "2")]);
    let started = start(&mut client, new).await.expect("failed to start");
    wait_for_status(&mut client, name, SandboxStatus::Running).await;
    let (output, code) = run_command(&mut client, name, "sh", &["-c", ENV_SYNC_CHECK]).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(!started.env_pending_restart);
    assert_eq!(code, 0, "{output:?}");
    assert!(
        output.starts_with("1\r\nnew\r\n2\r\n1\r\n$MSB_FIREBRICK_IT_TOKEN\r\n"),
        "{output:?}"
    );
    assert!(output.contains("/usr/bin"), "{output:?}");
}

#[tokio::test]
async fn start_of_running_sandbox_keeps_its_env_and_reports_the_change() {
    let name: &str = &sandbox_name("env-running");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("env-running").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, env_request(name, &[("MODE", "old")])).await;

    let same = start(&mut client, env_request(name, &[("MODE", "old")])).await;
    let changed = start(&mut client, env_request(name, &[("MODE", "new")])).await;
    let kept = start(&mut client, start_request(name)).await;
    let mode = print_env(&mut client, name, "MODE").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(!same.unwrap().env_pending_restart);
    assert!(changed.unwrap().env_pending_restart);
    // A request without env keeps the stored variables, so there is nothing to apply.
    assert!(!kept.unwrap().env_pending_restart);
    assert_eq!(mode, "old");
}

/// What fbkd answers to a start whose env has the name of the test secret.
const CONFLICT_MESSAGE: &str =
    "env variable FIREBRICK_IT_TOKEN conflicts with secret FIREBRICK_IT_TOKEN; remove one of them";

#[tokio::test]
async fn start_rejects_env_that_conflicts_with_a_secret() {
    let name: &str = &sandbox_name("env-secret");
    remove_sandbox(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = store_with_test_secret(dir.path());
    let daemon =
        TestDaemon::start_with_secrets("env-secret", store_with_test_secret(dir.path())).await;
    let mut client = daemon.client().await;
    let conflicting = || env_request(name, &[("FIREBRICK_IT_TOKEN", "plain")]);

    let create = start(&mut client, conflicting()).await.unwrap_err();
    let created = sandbox_status(&mut client, name).await;

    store.remove("FIREBRICK_IT_TOKEN", None).unwrap();
    start_and_wait(&mut client, start_request(name)).await;
    stop_sandbox(&mut client, name).await;
    store.set(test_secret("FIREBRICK_IT_TOKEN")).unwrap();
    let restart = start(&mut client, conflicting()).await.unwrap_err();
    let status = sandbox_status(&mut client, name).await;
    let stored = env::stored(&sandbox_spec(name).await);

    daemon.stop().await;
    remove_sandbox(name).await;

    for status in [&create, &restart] {
        assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
        assert_eq!(status.message(), CONFLICT_MESSAGE);
    }
    assert_eq!(created, None);
    assert_eq!(status, Some(SandboxStatus::Stopped));
    // The sandbox keeps only the variables fbkd gives every sandbox with a network.
    assert_eq!(stored, trust_env());
}

/// Asks the daemon to set a secret with the name, for the sandbox or globally.
async fn set_secret(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    sandbox: Option<&str>,
) -> Result<SetSecretResponse, Status> {
    client
        .set_secret(SetSecretRequest {
            name: name.to_string(),
            value: "fbk-it-secret-value".to_string(),
            allowed_hosts: vec!["example.com".to_string()],
            sandbox: sandbox.map(str::to_string),
        })
        .await
        .map(tonic::Response::into_inner)
}

#[tokio::test]
async fn set_secret_rejects_a_name_a_sandbox_uses_in_env() {
    let name: &str = &sandbox_name("env-secret-set");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("env-secret-set").await;
    let mut client = daemon.client().await;
    start_and_wait(
        &mut client,
        env_request(name, &[("FIREBRICK_IT_ENV_KEY", "dev")]),
    )
    .await;

    let scoped = set_secret(&mut client, "FIREBRICK_IT_ENV_KEY", Some(name)).await;
    let global = set_secret(&mut client, "FIREBRICK_IT_ENV_KEY", None).await;
    let listed = client
        .list_secrets(ListSecretsRequest {})
        .await
        .unwrap()
        .into_inner();

    daemon.stop().await;
    remove_sandbox(name).await;

    let message = format!(
        "secret FIREBRICK_IT_ENV_KEY conflicts with env variable FIREBRICK_IT_ENV_KEY of \
         sandbox {name}; remove one of them"
    );
    for status in [scoped.unwrap_err(), global.unwrap_err()] {
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        assert_eq!(status.message(), message);
    }
    assert!(listed.secrets.is_empty(), "{listed:?}");
}

#[tokio::test]
async fn new_sandbox_sees_secret_placeholder_only() {
    let name: &str = &sandbox_name("secret-new");
    remove_sandbox(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = SecretStore::new(dir.path().join("secrets.yml"));
    store.set(test_secret("FIREBRICK_IT_TOKEN")).unwrap();

    let daemon = TestDaemon::start_with_secrets("secret-new", store).await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let output = print_env(&mut client, name, "FIREBRICK_IT_TOKEN").await;

    assert!(
        output.contains("$MSB_FIREBRICK_IT_TOKEN"),
        "unexpected output: {output:?}"
    );
    assert!(!output.contains("fbk-it-secret-value"));

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn existing_sandbox_sees_added_secret_after_restart() {
    let name: &str = &sandbox_name("secret-existing");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("secret-existing").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let handle = records::get(name).await.unwrap();
    secrets::add_to_sandbox(&handle, &test_secret("FIREBRICK_IT_TOKEN"))
        .await
        .expect("failed to add secret");

    restart_sandbox(&mut client, name).await;

    let output = print_env(&mut client, name, "FIREBRICK_IT_TOKEN").await;

    assert!(
        output.contains("$MSB_FIREBRICK_IT_TOKEN"),
        "unexpected output: {output:?}"
    );
    assert!(!output.contains("fbk-it-secret-value"));

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn existing_sandbox_loses_removed_secret_after_restart() {
    let name: &str = &sandbox_name("secret-removed");
    remove_sandbox(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = SecretStore::new(dir.path().join("secrets.yml"));
    store.set(test_secret("FIREBRICK_IT_TOKEN")).unwrap();

    let daemon = TestDaemon::start_with_secrets("secret-removed", store).await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    // The RemoveSecret RPC would change every firebrick sandbox on the host, so remove the secret
    // from the test sandbox only.
    let handle = records::get(name).await.unwrap();
    secrets::remove_from_sandbox(&handle, "FIREBRICK_IT_TOKEN")
        .await
        .expect("failed to remove secret");
    restart_sandbox(&mut client, name).await;

    let (output, code) = run_print_env(&mut client, name, "FIREBRICK_IT_TOKEN").await;

    assert_ne!(code, 0, "secret is still set: {output:?}");

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Returns the allowed hosts microsandbox stores for the sandbox's secret, as debug text. The
/// guest sees the same placeholder for every value, so the hosts tell which secret it got.
async fn stored_secret_hosts(sandbox: &str, var: &str) -> String {
    let spec = sandbox_spec(sandbox).await;
    let entry = spec
        .network
        .secrets
        .iter()
        .flat_map(|config| &config.secrets)
        .find(|entry| entry.env_var == var)
        .unwrap_or_else(|| panic!("sandbox {sandbox} has no secret {var}"));

    format!("{:?}", entry.allowed_hosts)
}

/// Returns a secret with the name for the host.
fn secret_for_host(name: &str, host: &str) -> Secret {
    Secret::new(
        name.to_string(),
        "fbk-it-secret-value".to_string(),
        vec![host.to_string()],
    )
    .unwrap()
}

/// Sets a secret for `host` scoped to the sandbox and checks it was added to the sandbox.
async fn set_scoped_secret(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    var: &str,
    host: &str,
) {
    let response = client
        .set_secret(SetSecretRequest {
            name: var.to_string(),
            value: "fbk-it-scoped-value".to_string(),
            allowed_hosts: vec![host.to_string()],
            sandbox: Some(sandbox.to_string()),
        })
        .await
        .expect("failed to set scoped secret")
        .into_inner();

    assert!(response.failed_sandboxes.is_empty(), "{response:?}");
}

/// Removes the secret scoped to the sandbox and checks it was removed from the sandbox.
async fn remove_scoped_secret(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    var: &str,
) {
    let response = client
        .remove_secret(RemoveSecretRequest {
            name: var.to_string(),
            sandbox: Some(sandbox.to_string()),
        })
        .await
        .expect("failed to remove scoped secret")
        .into_inner();

    assert!(response.failed_sandboxes.is_empty(), "{response:?}");
}

/// Checks that the running sandbox sees the secret's placeholder, and that microsandbox stores
/// the secret for `host`.
async fn assert_sees_secret_for_host(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    var: &str,
    host: &str,
) {
    let output = print_env(client, sandbox, var).await;
    assert!(output.contains(&format!("$MSB_{var}")), "{output:?}");

    let hosts = stored_secret_hosts(sandbox, var).await;
    assert!(hosts.contains(&format!("{host:?}")), "{sandbox}: {hosts}");
}

#[tokio::test]
async fn sandbox_scoped_secret_overrides_global_secret_after_restart() {
    let scoped: &str = &sandbox_name("secret-scoped");
    let other: &str = &sandbox_name("secret-unscoped");
    const VAR: &str = "FIREBRICK_IT_SCOPED_TOKEN";
    remove_sandbox(scoped).await;
    remove_sandbox(other).await;

    // The global secret is stored up front, because the global SetSecret RPC would change every
    // firebrick sandbox on the host.
    let dir = tempfile::tempdir().unwrap();
    let store = SecretStore::new(dir.path().join("secrets.yml"));
    store
        .set(secret_for_host(VAR, "global.example.com"))
        .unwrap();

    let daemon = TestDaemon::start_with_secrets("secret-scoped", store).await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, scoped).await;
    start_running_sandbox(&mut client, other).await;

    set_scoped_secret(&mut client, scoped, VAR, "scoped.example.com").await;
    restart_sandbox(&mut client, scoped).await;
    restart_sandbox(&mut client, other).await;

    assert_sees_secret_for_host(&mut client, scoped, VAR, "scoped.example.com").await;
    assert_sees_secret_for_host(&mut client, other, VAR, "global.example.com").await;

    remove_scoped_secret(&mut client, scoped, VAR).await;
    restart_sandbox(&mut client, scoped).await;

    assert_sees_secret_for_host(&mut client, scoped, VAR, "global.example.com").await;

    daemon.stop().await;
    remove_sandbox(scoped).await;
    remove_sandbox(other).await;
}

#[tokio::test]
async fn remove_sandbox_removes_its_scoped_secrets() {
    let name: &str = &sandbox_name("secret-scoped-rm");
    remove_sandbox(name).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secrets.yml");
    let global = secret_for_host("FIREBRICK_IT_TOKEN", "example.com");
    SecretStore::new(&path).set(global.clone()).unwrap();

    let daemon = TestDaemon::start_with_secrets("secret-scoped-rm", SecretStore::new(&path)).await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    set_scoped_secret(&mut client, name, "FIREBRICK_IT_TOKEN", "example.com").await;
    assert_eq!(SecretStore::new(&path).load().unwrap().len(), 2);

    client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            force: true,
        })
        .await
        .expect("failed to remove sandbox");

    assert_eq!(SecretStore::new(&path).load().unwrap(), [global]);

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Creates the sandbox with `mise_toml` as the workspace's `mise.toml`, if any, then stops and
/// restarts it. Returns the mise progress messages that each start sent.
async fn mise_progress_of_create_and_restart(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    mise_toml: Option<&str>,
) -> [Vec<MiseInstallProgress>; 2] {
    // `start_request` empties the workspace, so the config is written after it and the restart
    // reuses the request.
    let request = start_request(name);
    if let Some(config) = mise_toml {
        std::fs::write(workspace_path(name).join("mise.toml"), config).unwrap();
    }
    let created = start_stream(client, request.clone())
        .await
        .expect("failed to create sandbox");
    wait_for_status(client, name, SandboxStatus::Running).await;
    stop_sandbox(client, name).await;
    let restarted = start_stream(client, request)
        .await
        .expect("failed to restart sandbox");
    wait_for_status(client, name, SandboxStatus::Running).await;

    [created.0, restarted.0].map(mise_progress)
}

/// Returns the mise progress messages among the progress messages of a start.
fn mise_progress(messages: Vec<start_sandbox_response::Message>) -> Vec<MiseInstallProgress> {
    messages
        .into_iter()
        .filter_map(|message| match message {
            start_sandbox_response::Message::MiseProgress(progress) => Some(progress),
            _ => None,
        })
        .collect()
}

/// Creates the sandbox and gives it a fake `mise` that runs `install` for `mise install` and
/// does nothing for `mise trust`. Then adds a `mise.toml` to the workspace and restarts the
/// sandbox, so the restart installs the tools. Returns the result of the restart.
async fn restart_with_fake_mise(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    install: &str,
) -> Result<(Vec<start_sandbox_response::Message>, SandboxStarted), Status> {
    // `start_request` empties the workspace, so the restart reuses the request.
    let request = start_request(name);
    start_and_wait(client, request.clone()).await;
    let workspace = workspace_path(name);
    let script = format!("#!/bin/sh\n[ \"$1\" = install ] || exit 0\n{install}\n");
    std::fs::write(workspace.join("fake-mise"), script).unwrap();
    let copy = format!(
        "cp {}/fake-mise /usr/local/bin/mise && chmod +x /usr/local/bin/mise",
        guest_workspace(&workspace)
    );
    let (output, code) = run_command(client, name, "sh", &["-c", &copy]).await;
    assert_eq!(code, 0, "failed to install the fake mise: {output}");

    std::fs::write(workspace.join("mise.toml"), "[tools]\n").unwrap();
    stop_sandbox(client, name).await;

    start_stream(client, request).await
}

#[tokio::test]
async fn start_sandbox_streams_mise_progress_without_control_characters() {
    let name: &str = &sandbox_name("mise-progress");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-progress").await;
    let mut client = daemon.client().await;
    // Only the first line within a progress interval is reported right away, and a line still
    // waiting when mise exits is dropped, so the escaped line is the fake mise's only output.
    let install = r"printf 'mise \033[1;32minstalling\033[0m node\n'";

    let (messages, _) = restart_with_fake_mise(&mut client, name, install)
        .await
        .expect("failed to restart sandbox");
    let progress = mise_progress(messages);

    let ends =
        [progress.first(), progress.last()].map(|p| p.map(|p| (p.line.as_str(), p.complete)));
    assert_eq!(ends, [Some(("", false)), Some(("", true))], "{progress:?}");
    assert!(
        progress.iter().any(|p| p.line.contains("installing")),
        "{progress:?}"
    );
    assert!(
        progress
            .iter()
            .all(|p| !p.line.chars().any(char::is_control)),
        "{progress:?}"
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_reports_the_stderr_of_a_failed_mise_install() {
    let name: &str = &sandbox_name("mise-failed");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-failed").await;
    let mut client = daemon.client().await;
    let install = r"printf 'mise ERROR \033]52;c;ZXZpbA==\007no such version\n' >&2; exit 1";

    let status = restart_with_fake_mise(&mut client, name, install)
        .await
        .expect_err("the failed install started the sandbox");

    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        format!("mise install failed in sandbox {name}: mise ERROR no such version")
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_skips_mise_when_image_has_none() {
    let name: &str = &sandbox_name("mise-missing");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-missing").await;
    let mut client = daemon.client().await;
    // The test image has no mise, so both the create and the restart only log a warning.
    let config = "[tools]\nnode = \"22\"\n";

    let progress = mise_progress_of_create_and_restart(&mut client, name, Some(config)).await;

    assert_eq!(progress, [vec![], vec![]]);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_sends_no_mise_progress_without_a_mise_config() {
    let name: &str = &sandbox_name("mise-no-config");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-no-config").await;
    let mut client = daemon.client().await;

    let progress = mise_progress_of_create_and_restart(&mut client, name, None).await;

    assert_eq!(progress, [vec![], vec![]]);

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Creates the sandbox with a [`dotfiles_dir`] as its mise config directory and gives it a fake `mise`
/// that logs its working directory and arguments to `mise.log` in the workspace, then runs the
/// `case` arms in `arms` against its arguments. Then adds a `mise.toml` to the workspace when
/// `workspace_config` is set, and restarts the sandbox, so the restart applies the dotfiles.
/// Returns the dotfiles directory and the progress messages of the restart.
async fn restart_with_dotfiles(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    arms: &str,
    workspace_config: bool,
) -> (tempfile::TempDir, Vec<MiseInstallProgress>) {
    let dotfiles = dotfiles_dir();
    // `start_request` empties the workspace, so the restart reuses the request.
    let request = StartSandboxRequest {
        mise_config: dunce::canonicalize(dotfiles.path())
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        ..start_request(name)
    };
    start_and_wait(client, request.clone()).await;
    let workspace = workspace_path(name);
    let guest = guest_workspace(&workspace);
    let script = format!(
        "#!/bin/sh\necho \"$PWD $*\" >> {guest}/mise.log\ncase \"$*\" in {arms} esac\nexit 0\n"
    );
    std::fs::write(workspace.join("fake-mise"), script).unwrap();
    let copy = format!("cp {guest}/fake-mise /usr/local/bin/mise && chmod +x /usr/local/bin/mise");
    let (output, code) = run_command(client, name, "sh", &["-c", &copy]).await;
    assert_eq!(code, 0, "failed to install the fake mise: {output}");

    if workspace_config {
        std::fs::write(workspace.join("mise.toml"), "[tools]\n").unwrap();
    }
    stop_sandbox(client, name).await;
    let (messages, _) = start_stream(client, request)
        .await
        .expect("failed to restart sandbox");
    wait_for_status(client, name, SandboxStatus::Running).await;

    (dotfiles, mise_progress(messages))
}

/// Asserts that the sandbox sees the `mise.toml` of the dotfiles directory and can't write to
/// it.
async fn assert_dotfiles_mount_is_read_only(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    dotfiles: &Path,
) {
    let script = "cat /opt/firebrick/dotfiles/mise.toml && touch /opt/firebrick/dotfiles/new";

    let (output, code) = run_command(client, name, "sh", &["-c", script]).await;

    assert!(output.starts_with("[dotfiles]"), "{output}");
    assert_ne!(code, 0, "the dotfiles mount is writable: {output}");
    assert!(!dotfiles.join("new").exists());
}

/// Returns a host directory with a `mise.toml`, as the mise config of a sandbox.
fn dotfiles_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mise.toml"), "[dotfiles]\n").unwrap();

    dir
}

/// Returns the lines the fake mise of [`restart_with_dotfiles`] logged.
fn mise_log(name: &str) -> Vec<String> {
    std::fs::read_to_string(workspace_path(name).join("mise.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn start_sandbox_trusts_then_applies_the_dotfiles_then_installs_the_tools() {
    let name: &str = &sandbox_name("mise-dotfiles");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-dotfiles").await;
    let mut client = daemon.client().await;

    let (dotfiles, _) = restart_with_dotfiles(&mut client, name, "", true).await;

    let guest = guest_workspace(&workspace_path(name));
    assert_eq!(
        mise_log(name),
        [
            format!("{guest} trust /opt/firebrick/dotfiles/mise.toml"),
            format!("{guest} trust {guest}/mise.toml"),
            format!("{guest} -C /opt/firebrick/dotfiles dot apply --yes --force"),
            format!("{guest} install --yes"),
        ]
    );
    assert_dotfiles_mount_is_read_only(&mut client, name, dotfiles.path()).await;

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_warns_about_dotfiles_it_cant_apply_and_installs_the_tools() {
    let name: &str = &sandbox_name("mise-dotfiles-failed");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-dotfiles-failed").await;
    let mut client = daemon.client().await;
    let apply = r#"*"dot apply"*) printf 'mise ERROR \033[31mconflict\033[0m at ~/.bashrc\n' >&2; exit 1 ;;"#;

    let (_dotfiles, progress) = restart_with_dotfiles(&mut client, name, apply, false).await;

    let warnings: Vec<&str> = progress
        .iter()
        .map(|p| p.warning.as_str())
        .filter(|warning| !warning.is_empty())
        .collect();
    assert_eq!(
        warnings,
        ["couldn't apply the dotfiles: mise ERROR conflict at ~/.bashrc"]
    );
    // Without a mise config of its own, the workspace still gets the tools of the dotfiles.
    let guest = guest_workspace(&workspace_path(name));
    assert_eq!(
        mise_log(name).last(),
        Some(&format!("{guest} install --yes"))
    );
    assert!(progress.last().is_some_and(|p| p.complete), "{progress:?}");

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_rejects_a_mount_at_the_dotfiles_path() {
    let name: &str = &sandbox_name("mise-dotfiles-clash");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-dotfiles-clash").await;
    let mut client = daemon.client().await;
    let dotfiles = dotfiles_dir();
    let request = StartSandboxRequest {
        mounts: vec![Mount {
            host: dunce::canonicalize(dotfiles.path())
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            guest: "/opt/firebrick/dotfiles".to_string(),
            readonly: false,
        }],
        ..start_request(name)
    };

    let status = start_stream(&mut client, request)
        .await
        .expect_err("the clashing mount started the sandbox");

    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        status.message(),
        "mount /opt/firebrick/dotfiles conflicts with the mise dotfiles mount"
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn start_sandbox_skips_dotfiles_it_cant_trust_and_installs_the_tools() {
    let name: &str = &sandbox_name("mise-dotfiles-untrusted");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("mise-dotfiles-untrusted").await;
    let mut client = daemon.client().await;
    let trust =
        r#""trust /opt/firebrick/dotfiles/mise.toml") echo 'mise ERROR untrusted' >&2; exit 1 ;;"#;

    let (_dotfiles, progress) = restart_with_dotfiles(&mut client, name, trust, true).await;

    let warnings: Vec<&str> = progress
        .iter()
        .map(|p| p.warning.as_str())
        .filter(|warning| !warning.is_empty())
        .collect();
    assert_eq!(
        warnings,
        ["couldn't apply the dotfiles: mise ERROR untrusted"]
    );
    let guest = guest_workspace(&workspace_path(name));
    assert_eq!(
        mise_log(name),
        [
            format!("{guest} trust /opt/firebrick/dotfiles/mise.toml"),
            format!("{guest} trust {guest}/mise.toml"),
            format!("{guest} install --yes"),
        ]
    );

    daemon.stop().await;
    remove_sandbox(name).await;
}

/// Returns the mise label microsandbox stores for the sandbox.
async fn mise_label(name: &str) -> Option<String> {
    sandbox_spec(name)
        .await
        .labels
        .get(mise::ENABLED_LABEL)
        .cloned()
}

#[tokio::test]
async fn start_sandbox_stores_the_mise_setting() {
    let enabled: &str = &sandbox_name("mise-enabled");
    let disabled: &str = &sandbox_name("mise-disabled");
    remove_sandbox(enabled).await;
    remove_sandbox(disabled).await;

    let daemon = TestDaemon::start("mise-setting").await;
    let mut client = daemon.client().await;

    start_running_sandbox(&mut client, enabled).await;
    let request = StartSandboxRequest {
        mise: Some(false),
        ..start_request(disabled)
    };
    start_and_wait(&mut client, request).await;

    assert_eq!(mise_label(enabled).await.as_deref(), Some("true"));
    assert_eq!(mise_label(disabled).await.as_deref(), Some("false"));

    daemon.stop().await;
    remove_sandbox(enabled).await;
    remove_sandbox(disabled).await;
}

/// Image with `curl` for the network tests; the default test image has no HTTP client.
const CURL_IMAGE: &str = "buildpack-deps:trixie-curl";

/// Requests the URL over IPv4 from inside the sandbox and returns the body followed by the
/// HTTP status code on its own line.
///
/// curl writes the status code as it exits, and microsandbox drops terminal output that the
/// guest agent hasn't read when it reports the exit. The shell waits a second after curl exits
/// so the status code is read first.
async fn fetch(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    url: &str,
) -> String {
    let script = "curl -4 -sS -m 30 -w '\\n%{http_code}' \"$1\"; code=$?; sleep 1; exit $code";
    let (output, _) = run_command(client, name, "sh", &["-c", script, "fetch", url]).await;

    output
}

/// Starts a sandbox from the curl image that enforces the allow and deny rules.
async fn start_enforced_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    allow: &[&str],
    deny: &[&str],
) {
    let rules = |rules: &[&str]| rules.iter().map(ToString::to_string).collect();
    let request = StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network: Some(NetworkPolicy {
            enforce: true,
            allow: rules(allow),
            deny: rules(deny),
            ..Default::default()
        }),
        ..start_request(name)
    };

    start_and_wait(client, request).await;
}

#[tokio::test]
async fn enforced_network_policy_answers_hosts_it_does_not_allow_with_deny_page() {
    let name: &str = &sandbox_name("network-allow");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-allow").await;
    let mut client = daemon.client().await;
    start_enforced_sandbox(&mut client, name, &["example.com"], &[]).await;

    let allowed = fetch(&mut client, name, "https://example.com").await;
    let not_allowed = fetch(&mut client, name, "https://example.org").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(allowed.trim_end().ends_with("200"), "{allowed:?}");
    assert!(
        not_allowed.contains(
            "firebrick blocked the connection to example.org: the network policy of this \
             sandbox doesn't allow it. To allow it, run `fbk network allow example.org` on the \
             host, outside the sandbox."
        ),
        "{not_allowed:?}"
    );
    assert!(not_allowed.trim_end().ends_with("403"), "{not_allowed:?}");
}

#[tokio::test]
async fn enforced_network_policy_denies_host_that_is_also_allowed() {
    let name: &str = &sandbox_name("network-deny");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-deny").await;
    let mut client = daemon.client().await;
    start_enforced_sandbox(&mut client, name, &["*.example.net"], &["example.net"]).await;

    let allowed = fetch(&mut client, name, "https://www.example.net").await;
    let denied = fetch(&mut client, name, "https://example.net").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    // The allowed subdomain proves the rules apply, so the failure comes from the deny rule.
    assert!(!allowed.trim_end().ends_with("000"), "{allowed:?}");
    assert!(denied.trim_end().ends_with("000"), "{denied:?}");
}

/// Prints the guest's `resolv.conf`, then the exit code of `getent hosts` for each argument.
/// The shell waits a second so the last line is read first, see [`fetch`].
const RESOLVE_SCRIPT: &str = r#"cat /etc/resolv.conf
for name in "$@"; do getent hosts "$name" >/dev/null; echo "$name $?"; done
sleep 1"#;

/// Prints the guest's `resolv.conf` file and its inode.
const RESOLV_CONF_SCRIPT: &str = "cat /etc/resolv.conf; ls -i /etc/resolv.conf; sleep 1";

#[tokio::test]
async fn guest_resolves_through_host_dns_servers_under_the_network_policy() {
    let name: &str = &sandbox_name("dns-host");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("dns-host").await;
    let mut client = daemon.client().await;
    // The deny rule covers the DNS server the guest queries, which must still answer.
    let deny = ["example.org", "1.1.1.1"];
    start_enforced_sandbox(&mut client, name, &["example.com"], &deny).await;

    let resolv_conf = ["-c", RESOLV_CONF_SCRIPT];
    let (at_start, _) = run_command(&mut client, name, "sh", &resolv_conf).await;
    let sb = records::get(name).await.unwrap().connect().await.unwrap();
    let args = [
        "-c",
        RESOLVE_SCRIPT,
        "resolve",
        "example.com",
        "example.org",
    ];
    dns::apply(&sb, &[]).await.unwrap();
    let (gateway_only, _) = run_command(&mut client, name, "sh", &args).await;
    let host_server = "1.1.1.1".parse().unwrap();
    dns::apply(&sb, &[host_server]).await.unwrap();
    let (written, _) = run_command(&mut client, name, "sh", &resolv_conf).await;
    dns::apply(&sb, &[host_server]).await.unwrap();
    let (rewritten, _) = run_command(&mut client, name, "sh", &resolv_conf).await;
    let (output, _) = run_command(&mut client, name, "sh", &args).await;
    let port_53 = fetch(&mut client, name, "http://1.1.1.1:53/").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    // fbkd wrote the guest's DNS servers when it started the sandbox, except on Windows hosts,
    // where microsandbox asks the system's DNS client for every query (ADR 0066).
    assert_eq!(
        at_start.starts_with("# Written by firebrick"),
        !cfg!(windows),
        "{at_start:?}"
    );

    // Without host servers the guest resolves through the gateway it found.
    let gateway_lines = lines_of(&gateway_only);
    let gateway = nameservers_of(&gateway_lines);
    assert_eq!(gateway.len(), 1, "{gateway_only:?}");
    assert!(gateway_lines.contains(&"example.com 0"), "{gateway_only:?}");
    assert!(gateway_lines.contains(&"example.org 2"), "{gateway_only:?}");

    // Applying the same servers again leaves the file alone; a write would replace its inode.
    assert_eq!(written, rewritten);

    let lines = lines_of(&output);
    assert_eq!(
        nameservers_of(&lines),
        ["1.1.1.1", gateway[0]],
        "{output:?}"
    );
    // The query to 1.1.1.1 gets an answer, so glibc doesn't fall back to the gateway: the
    // policy allows DNS to that server despite the deny rule, and its domain rules still apply.
    assert!(lines.contains(&"example.com 0"), "{output:?}");
    assert!(lines.contains(&"example.org 2"), "{output:?}");

    // Port 53 only carries DNS: an HTTP request to it gets no HTTP response.
    assert!(port_53.trim_end().ends_with("000"), "{port_53:?}");
}

/// Returns the lines of a terminal's output without their line endings.
fn lines_of(output: &str) -> Vec<&str> {
    output.lines().map(str::trim_end).collect()
}

/// Returns the servers of the `nameserver` lines.
fn nameservers_of<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix("nameserver "))
        .collect()
}

/// The options fbkd gives the JVMs of a sandbox with TLS interception.
const JAVA_TRUST_STORE_OPTIONS: &str = "-Djavax.net.ssl.trustStore=/etc/ssl/certs/java/firebrick.p12 \
     -Djavax.net.ssl.trustStorePassword=changeit";

/// Downloads the latest Temurin 25 JDK into `/opt/jdk`, writes a Java program that prints the
/// status code of a GET request to its first argument, and runs it against `$1`. The shell
/// waits a second after Java exits so its output is read first, see [`fetch`].
const JAVA_FETCH_SCRIPT: &str = r#"set -e
case "$(uname -m)" in aarch64) arch=aarch64 ;; *) arch=x64 ;; esac
mkdir -p /opt/jdk
curl -4 -fsSL "https://api.adoptium.net/v3/binary/latest/25/ga/linux/$arch/jdk/hotspot/normal/eclipse" \
  | tar -xz -C /opt/jdk --strip-components 1
cat > /tmp/Fetch.java <<'JAVA'
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;

public class Fetch {
    public static void main(String[] args) throws Exception {
        var request = HttpRequest.newBuilder(URI.create(args[0])).build();
        var response = HttpClient.newHttpClient().send(request, HttpResponse.BodyHandlers.discarding());
        System.out.println("status " + response.statusCode());
    }
}
JAVA
code=0
/opt/jdk/bin/java /tmp/Fetch.java "$1" 2>&1 || code=$?
sleep 1
exit $code
"#;

/// Returns the start request of a sandbox from the curl image with its own
/// `JAVA_TOOL_OPTIONS`, that enforces rules allowing `example.com` and the hosts the Temurin
/// download needs.
fn java_request(name: &str) -> StartSandboxRequest {
    let allow = [
        "example.com",
        "api.adoptium.net",
        "github.com",
        "*.githubusercontent.com",
    ];

    StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network: Some(allow_policy(true, &allow)),
        env: Some(env_vars(&[("JAVA_TOOL_OPTIONS", "-Dfirebrick.test=kept")])),
        ..start_request(name)
    }
}

#[tokio::test]
async fn java_trusts_the_tls_interception_ca_and_keeps_the_users_options() {
    let name: &str = &sandbox_name("network-java");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-java").await;
    let mut client = daemon.client().await;
    let request = java_request(name);
    start_and_wait(&mut client, request.clone()).await;

    let (output, code) = java_fetch(&mut client, name, "https://example.com").await;
    let mode = java_trust_store_mode(&mut client, name).await;
    stop_sandbox(&mut client, name).await;
    start_and_wait(&mut client, request).await;
    let synced = sandbox_spec(name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(code, 0, "{output}");
    assert!(output.contains("status 200"), "{output}");
    // The tests run as root, so the mode shows that the image's default user can read it too.
    assert_eq!(mode.trim(), "644");
    // Every JVM reports the variable it picked up, with the user's options first.
    let options = format!("-Dfirebrick.test=kept {JAVA_TRUST_STORE_OPTIONS}");
    assert!(
        output.contains(&format!("Picked up JAVA_TOOL_OPTIONS: {options}")),
        "{output}"
    );
    // An env sync on a later start keeps both.
    assert_eq!(
        env::stored(&synced).get("JAVA_TOOL_OPTIONS"),
        Some(&options)
    );
}

#[tokio::test]
async fn the_certificate_directory_trusts_the_tls_interception_ca() {
    let name: &str = &sandbox_name("network-cert-dir");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-cert-dir").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network: Some(allow_policy(true, &["example.com"])),
        ..start_request(name)
    };
    start_and_wait(&mut client, request.clone()).await;

    let first = verify_with_cert_dir(&mut client, name).await;
    stop_sandbox(&mut client, name).await;
    start_and_wait(&mut client, request).await;
    let restarted = verify_with_cert_dir(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    for output in [first, restarted] {
        // The interception CA issued the certificate, and the directory alone trusts it.
        assert!(output.contains("microsandbox CA"), "{output}");
        assert!(output.contains("Verify return code: 0 (ok)"), "{output}");
    }
}

/// Splits the host's roots that microsandbox ships into the guest into one file each, leaving out
/// the ones signed with MD2 or MD4, which OpenSSL 3 can't verify and fbkd drops, such as a root
/// in the Windows root store, and prints `untrusted` for each one that has no hash link in the
/// certificate directory, then the number of roots and of the files fbkd split them into, the
/// variables that point at the bundle and the mode of the Java trust store.
const HOST_CAS_SCRIPT: &str = r#"dir=$(mktemp -d)
awk -v prefix="$dir/ca-" '
  /-----BEGIN CERTIFICATE-----/ { n++; out = prefix n ".pem" }
  out { print > out }
  /-----END CERTIFICATE-----/ { close(out); out = "" }
' /.msb/tls/host-cas.pem
for ca in "$dir"/ca-*.pem; do
  openssl x509 -in "$ca" -noout -text | grep -q 'Signature Algorithm: md[24]With' && rm "$ca"
done
for ca in "$dir"/ca-*.pem; do
  found=
  for link in /etc/ssl/certs/"$(openssl x509 -hash -noout -in "$ca")".*; do
    cmp -s "$link" "$ca" && found=yes
  done
  [ -n "$found" ] || echo "untrusted $ca"
done
echo "roots $(ls "$dir" | wc -l)"
echo "split $(ls /etc/ssl/certs/firebrick-host-cas-*.pem | wc -l)"
echo "SSL_CERT_FILE=$SSL_CERT_FILE"
echo "REQUESTS_CA_BUNDLE=$REQUESTS_CA_BUNDLE"
echo "CURL_CA_BUNDLE=$CURL_CA_BUNDLE"
echo "NODE_EXTRA_CA_CERTS=$NODE_EXTRA_CA_CERTS"
stat -c %a /etc/ssl/certs/java/firebrick.p12 2>&1
sleep 1
"#;

#[tokio::test]
async fn a_sandbox_without_tls_interception_trusts_the_host_cas() {
    let name: &str = &sandbox_name("network-host-cas");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-host-cas").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network: Some(allow_policy(false, &[])),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;

    let (output, _) = run_command(&mut client, name, "sh", &["-c", HOST_CAS_SCRIPT]).await;
    let spec = sandbox_spec(name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    let lines = lines_of(&output);
    let bundle = "/etc/firebrick/ca-certificates.crt";
    assert!(spec.network.trust_host_cas);
    assert!(spec.network.tls.is_none_or(|tls| !tls.enabled), "{output}");
    assert!(!output.contains("untrusted"), "{output}");
    let roots = lines.iter().find_map(|line| line.strip_prefix("roots "));
    let split = lines.iter().find_map(|line| line.strip_prefix("split "));
    assert!(roots.is_some_and(|count| count != "0"), "{output}");
    // fbkd wrote each root to a file of its own, so the hash links aren't only the image's.
    assert_eq!(split, roots, "{output}");
    for var in [
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ] {
        assert!(
            lines.contains(&format!("{var}={bundle}").as_str()),
            "{output}"
        );
    }
    assert_eq!(lines.last(), Some(&"644"), "{output}");
}

/// VeriSign's legacy Class 3 root, which the Windows root store still holds. It names itself as
/// its issuer, but it's signed with MD2, which OpenSSL 3 and Node can't verify, so Node ignores
/// it in `NODE_EXTRA_CA_CERTS` and Claude Code warns about it.
const MD2_ROOT: &str = "-----BEGIN CERTIFICATE-----
MIICPDCCAaUCEHC65B0Q2Sk0tjjKewPMur8wDQYJKoZIhvcNAQECBQAwXzELMAkG
A1UEBhMCVVMxFzAVBgNVBAoTDlZlcmlTaWduLCBJbmMuMTcwNQYDVQQLEy5DbGFz
cyAzIFB1YmxpYyBQcmltYXJ5IENlcnRpZmljYXRpb24gQXV0aG9yaXR5MB4XDTk2
MDEyOTAwMDAwMFoXDTI4MDgwMTIzNTk1OVowXzELMAkGA1UEBhMCVVMxFzAVBgNV
BAoTDlZlcmlTaWduLCBJbmMuMTcwNQYDVQQLEy5DbGFzcyAzIFB1YmxpYyBQcmlt
YXJ5IENlcnRpZmljYXRpb24gQXV0aG9yaXR5MIGfMA0GCSqGSIb3DQEBAQUAA4GN
ADCBiQKBgQDJXFme8huKARS0EN8EQNvjV69qRUCPhAwL0TPZ2RHP7gJYHyX3KqhE
BarsAx94f56TuZoAqiN91qyFomNFx3InzPRMxnVx0jnvT0Lwdd8KkMaOIG+YD/is
I19wKTakyYbnsZogy1Olhec9vn2a/iRFM9x2Fe0PonFkTGUugWhFpwIDAQABMA0G
CSqGSIb3DQEBAgUAA4GBALtMEivPLCYATxQT3ab7/AoRhIzzKBxnki98tsX63/Do
lbwdj2wsqFHMc9ikwFPwTtYmwHYBV4GSXiHx0bH/59AhWM1pF+NEHJwZRDmJXNyc
AA9WjQKZ7aKQRUzkuxCkPfAyAw7xzvjoyVGM5mKf5p/AfbdynMk2OmufTqj/ZA1k
-----END CERTIFICATE-----
";

/// Prints a line `<label> <certificates> <copies of the root>` for the system bundle, the host's
/// roots, the interception CA, Firebrick's bundle and Firebrick's files in the certificate
/// directory, where `$1` is the first base64 line of the root, which holds its serial number. A
/// file that doesn't exist counts as empty.
const CERT_COUNTS_SCRIPT: &str = r#"key=$1
count() {
  echo "$(cat "$@" 2>/dev/null | grep -c 'BEGIN CERTIFICATE') $(cat "$@" 2>/dev/null | grep -c -e "$key")"
}
echo "system $(count /etc/ssl/certs/ca-certificates.crt)"
echo "host-cas $(count /.msb/tls/host-cas.pem)"
echo "ca $(count /.msb/tls/ca.pem)"
echo "bundle $(count /etc/firebrick/ca-certificates.crt)"
echo "dir $(count /etc/ssl/certs/firebrick-*.pem)"
sleep 1
"#;

/// The certificates in each file that [`CERT_COUNTS_SCRIPT`] counts, and how many of them are
/// [`MD2_ROOT`].
#[derive(Debug)]
struct CertCounts(BTreeMap<String, (usize, usize)>);

impl CertCounts {
    /// Returns the counts of the file with the label, or panics with the script's output.
    fn of(&self, label: &str) -> (usize, usize) {
        *self
            .0
            .get(label)
            .unwrap_or_else(|| panic!("no {label} in {self:?}"))
    }

    /// Returns the certificates and the copies of the root in the files that fbkd builds
    /// Firebrick's bundle from.
    fn sources(&self) -> (usize, usize) {
        ["system", "host-cas", "ca"]
            .map(|label| self.of(label))
            .into_iter()
            .fold((0, 0), |(all, md2), (a, m)| (all + a, md2 + m))
    }
}

/// Counts the certificates in the sandbox's bundles, see [`CERT_COUNTS_SCRIPT`].
async fn cert_counts(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> CertCounts {
    let key = MD2_ROOT.lines().nth(1).unwrap();
    let script = &["-c", CERT_COUNTS_SCRIPT, "cert-counts", key];
    let (output, _) = run_command(client, name, "sh", script).await;
    let counts = lines_of(&output)
        .into_iter()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let label = words.next()?.to_string();
            let all = words.next()?.parse().ok()?;
            let md2 = words.next()?.parse().ok()?;
            Some((label, (all, md2)))
        })
        .collect();

    CertCounts(counts)
}

#[tokio::test]
async fn the_bundle_leaves_out_a_root_whose_self_signature_doesnt_verify() {
    let name: &str = &sandbox_name("network-md2-root");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-md2-root").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network: Some(allow_policy(false, &[])),
        ..start_request(name)
    };
    start_and_wait(&mut client, request.clone()).await;
    // The guest agent appends the host's roots to the system bundle the same way.
    let append = "printf '%s' \"$1\" >> /etc/ssl/certs/ca-certificates.crt";
    run_command(&mut client, name, "sh", &["-c", append, "append", MD2_ROOT]).await;
    stop_sandbox(&mut client, name).await;
    start_and_wait(&mut client, request).await;
    let counts = cert_counts(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    // The root is still in the system bundle, so fbkd read it there, but left out every copy
    // and kept every other certificate.
    let (all, md2) = counts.sources();
    assert!(counts.of("system").1 >= 1, "{counts:?}");
    assert_eq!(counts.of("bundle"), (all - md2, 0), "{counts:?}");
    // The directory gets the host's roots and the interception CA, without the root. On a host
    // whose store holds it, such as Windows, `host-cas.pem` brings a copy along.
    let (host, host_md2) = counts.of("host-cas");
    let (ca, ca_md2) = counts.of("ca");
    assert_eq!(
        counts.of("dir"),
        (host + ca - host_md2 - ca_md2, 0),
        "{counts:?}"
    );
}

/// An image without Debian's bundle path, `/etc/ssl/certs/ca-certificates.crt`.
const FEDORA_IMAGE: &str = "fedora:42";

#[tokio::test]
async fn the_bundle_variables_work_on_an_image_with_another_bundle_path() {
    let name: &str = &sandbox_name("network-fedora");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-fedora").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: FEDORA_IMAGE.to_string(),
        network: Some(allow_policy(false, &[])),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;

    // curl reads `CURL_CA_BUNDLE`, which names Firebrick's bundle.
    let script = "echo \"$CURL_CA_BUNDLE\"; \
                  curl -sS -o /dev/null -w '%{http_code}\\n' https://example.com 2>&1; sleep 1";
    let (output, _) = run_command(&mut client, name, "sh", &["-c", script]).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(
        lines_of(&output),
        ["/etc/firebrick/ca-certificates.crt", "200"],
        "{output}"
    );
}

/// Connects to `example.com` with OpenSSL, trusting only the hashed certificates in
/// `/etc/ssl/certs` and not the bundle, and returns the issuer and the verification result.
async fn verify_with_cert_dir(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> String {
    let script = "echo | openssl s_client -connect example.com:443 -servername example.com \
                  -no-CAfile -no-CAstore -CApath /etc/ssl/certs 2>&1 \
                  | grep -E 'issuer=|Verify return'; sleep 1";
    let (output, _) = run_command(client, name, "sh", &["-c", script]).await;

    output
}

/// Downloads a JDK into the sandbox and requests the URL with Java's HTTP client, see
/// [`JAVA_FETCH_SCRIPT`]. Returns the output and the exit code.
async fn java_fetch(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    url: &str,
) -> (String, i32) {
    run_command(
        client,
        name,
        "sh",
        &["-c", JAVA_FETCH_SCRIPT, "java-fetch", url],
    )
    .await
}

/// Returns the mode of the sandbox's Java trust store in octal, or why `stat` couldn't read it.
async fn java_trust_store_mode(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> String {
    let script = "stat -c %a /etc/ssl/certs/java/firebrick.p12 2>&1; sleep 1";
    let (output, _) = run_command(client, name, "sh", &["-c", script]).await;

    output
}

#[tokio::test]
async fn enforced_sandbox_without_openssl_starts_and_says_why_java_has_no_trust_store() {
    let name: &str = &sandbox_name("network-no-openssl");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-no-openssl").await;
    let mut client = daemon.client().await;
    // The test image has no openssl.
    let request = StartSandboxRequest {
        network: Some(allow_policy(true, &["example.com"])),
        ..start_request(name)
    };
    let started = start(&mut client, request).await;
    let spec = sandbox_spec(name).await;
    let counts = cert_counts(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    // Without openssl fbkd can't check the certificates, so its bundle keeps every one.
    assert_eq!(counts.of("bundle"), counts.sources(), "{counts:?}");
    let error = started.expect("the start failed").java_trust_store_error;
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("openssl is not installed")),
        "{error:?}"
    );
    assert_eq!(
        env::stored(&spec)
            .get("JAVA_TOOL_OPTIONS")
            .map(String::as_str),
        Some(JAVA_TRUST_STORE_OPTIONS)
    );
}

#[tokio::test]
async fn update_network_with_enforcement_keeps_the_java_trust_store_of_a_running_sandbox() {
    let name: &str = &sandbox_name("update-java");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-java").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;
    let before = kept_settings(&mut client, name).await;

    let network = allow_policy(true, &["example.com"]);
    assert!(update_network(&mut client, name, network).await.unwrap());

    let after = kept_settings(&mut client, name).await;
    let mode = java_trust_store_mode(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    // A sandbox with a network has the variables and the store with and without interception.
    assert_eq!(before.trust_env, trust_env());
    assert_eq!(after.trust_env, trust_env());
    assert_eq!(mode.trim(), "644");
}

#[tokio::test]
async fn sandbox_without_a_network_gets_no_trust_variables() {
    let name: &str = &sandbox_name("network-no-java");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-no-java").await;
    let mut client = daemon.client().await;
    // The curl image has OpenSSL 3.2 or newer, so it could build the store.
    start_curl_sandbox(&mut client, name, Some(disabled_network())).await;
    let mode = java_trust_store_mode(&mut client, name).await;
    let spec = sandbox_spec(name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(
        spec.env
            .iter()
            .all(|var| !TRUST_VARS.contains(&var.key.as_str())),
        "{:?}",
        spec.env
    );
    assert!(mode.contains("No such file or directory"), "{mode}");
}

#[tokio::test]
async fn enforced_network_policy_allows_and_denies_ip_addresses() {
    let name: &str = &sandbox_name("network-ip");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("network-ip").await;
    let mut client = daemon.client().await;
    // Cloudflare's resolvers answer plain HTTP on their addresses.
    start_enforced_sandbox(
        &mut client,
        name,
        &["1.0.0.0/24", "1.1.1.0/24"],
        &["1.1.1.1"],
    )
    .await;

    let allowed = fetch(&mut client, name, "http://1.0.0.1").await;
    let denied = fetch(&mut client, name, "http://1.1.1.1").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(!allowed.trim_end().ends_with("000"), "{allowed:?}");
    assert!(denied.trim_end().ends_with("000"), "{denied:?}");
}

#[tokio::test]
async fn start_sandbox_rejects_invalid_network_rule() {
    let daemon = TestDaemon::start("network-invalid").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        network: Some(NetworkPolicy {
            enforce: true,
            allow: vec!["github.com:443".to_string()],
            ..Default::default()
        }),
        ..start_request(&sandbox_name("network-invalid"))
    };

    let status = start(&mut client, request).await.unwrap_err();

    daemon.stop().await;

    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("github.com:443"), "{status:?}");
}

/// Asks the daemon to replace the egress rules of the sandbox. Returns whether it recreated the
/// sandbox.
async fn update_network(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    network: NetworkPolicy,
) -> Result<bool, tonic::Status> {
    client
        .update_network(UpdateNetworkRequest {
            name: name.to_string(),
            network: Some(network),
        })
        .await
        .map(|response| response.into_inner().updated)
}

/// Returns the id of the sandbox's current boot, which changes when it is recreated.
async fn boot_id(client: &mut SandboxManagementServiceClient<Channel>, name: &str) -> String {
    let (output, _) = run_command(client, name, "cat", &["/proc/sys/kernel/random/boot_id"]).await;

    output
}

/// Returns a network policy with the allow rules and no deny rules.
fn allow_policy(enforce: bool, allow: &[&str]) -> NetworkPolicy {
    NetworkPolicy {
        enforce,
        allow: allow.iter().map(ToString::to_string).collect(),
        ..Default::default()
    }
}

/// Returns the network settings that remove the sandbox's network device.
fn disabled_network() -> NetworkPolicy {
    NetworkPolicy {
        enabled: Some(false),
        ..Default::default()
    }
}

/// Writes a marker file to the root disk and one to the Docker disk of the sandbox.
async fn write_markers(client: &mut SandboxManagementServiceClient<Channel>, name: &str) {
    let script = "echo kept > /var/tmp/marker && echo kept > /var/lib/docker/marker";
    let (output, code) = run_command(client, name, "sh", &["-c", script]).await;

    assert_eq!(code, 0, "failed to write markers: {output:?}");
}

/// Returns the contents of the marker files written by `write_markers`.
async fn read_markers(client: &mut SandboxManagementServiceClient<Channel>, name: &str) -> String {
    let (output, _) = run_command(
        client,
        name,
        "cat",
        &["/var/tmp/marker", "/var/lib/docker/marker"],
    )
    .await;

    output
}

/// The settings of a sandbox that updating its network rules must keep.
#[derive(Debug, PartialEq)]
struct KeptSettings {
    hostname: String,
    workspace_host_path: String,
    workspace_path: String,
    cpus: u8,
    memory_mib: u32,
    init: bool,
    docker_disk_mib: Option<u32>,
    clipboard_route: bool,
    /// The variables from the spec, without the [`TRUST_VARS`].
    env: BTreeMap<String, String>,
    /// The [`TRUST_VARS`] the sandbox has.
    trust_env: BTreeMap<String, String>,
}

/// The variables fbkd gives a sandbox with a network so its clients trust the host's roots and
/// the TLS interception CA.
const TRUST_VARS: [&str; 5] = [
    "JAVA_TOOL_OPTIONS",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

/// The [`TRUST_VARS`] with the values fbkd gives them.
fn trust_env() -> BTreeMap<String, String> {
    let bundle = "/etc/firebrick/ca-certificates.crt";
    TRUST_VARS
        .iter()
        .map(|&name| {
            let value = if name == "JAVA_TOOL_OPTIONS" {
                JAVA_TRUST_STORE_OPTIONS
            } else {
                bundle
            };
            (name.to_string(), value.to_string())
        })
        .collect()
}

async fn kept_settings(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> KeptSettings {
    let sandbox = get_sandbox(client, name).await;
    let spec = sandbox_spec(name).await;

    KeptSettings {
        hostname: sandbox.hostname,
        workspace_host_path: sandbox.workspace_host_path,
        workspace_path: sandbox.workspace_path,
        cpus: spec.resources.cpus,
        memory_mib: spec.resources.memory_mib,
        init: spec.init.is_some(),
        docker_disk_mib: docker_disk_mib(&spec),
        clipboard_route: has_clipboard_route(name, &spec),
        env: env::stored(&spec),
        trust_env: BTreeMap::new(),
    }
    .with_trust_env_apart()
}

impl KeptSettings {
    /// Moves the [`TRUST_VARS`] from the variables to their own field.
    fn with_trust_env_apart(mut self) -> Self {
        self.trust_env = TRUST_VARS
            .iter()
            .filter_map(|&name| Some((name.to_string(), self.env.remove(name)?)))
            .collect();
        self
    }
}

/// Asserts that a sandbox recreated without TLS interception kept its settings, including the
/// trust variables, because its clients still trust the host's roots.
fn assert_kept_with_trust_env(after: KeptSettings, before: KeptSettings) {
    assert_eq!(before.trust_env, trust_env());
    assert_eq!(after, before);
}

/// Asserts that a recreated sandbox kept its settings, including its clipboard route.
fn assert_kept_with_clipboard(after: &KeptSettings, before: &KeptSettings) {
    assert!(before.clipboard_route, "the sandbox had no clipboard route");
    assert_eq!(
        before.env,
        env_map(TEST_ENV),
        "the sandbox had other variables"
    );
    assert_eq!(after, before);
}

/// What a sandbox looks like right after its network rules were updated.
struct AfterUpdate {
    status: Option<SandboxStatus>,
    settings: KeptSettings,
    stored_network: String,
    snapshots: Vec<String>,
}

async fn after_update(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> AfterUpdate {
    AfterUpdate {
        status: sandbox_status(client, name).await,
        settings: kept_settings(client, name).await,
        stored_network: format!("{:?}", sandbox_spec(name).await.network),
        snapshots: leftover_snapshots(name).await,
    }
}

/// Returns whether `snapshot` is the name of a snapshot, or of its group, that updating the
/// network rules of the sandbox or upgrading it made.
fn is_recreate_snapshot(name: &str, snapshot: &str) -> bool {
    ["network", "upgrade"]
        .iter()
        .any(|kind| snapshot.starts_with(&format!("firebrick-{kind}-{name}-")))
}

/// Returns the snapshots that updating the sandbox's network rules or upgrading it left behind.
async fn network_snapshots(name: &str) -> Vec<Checkpoint> {
    Checkpoint::list()
        .await
        .expect("failed to list snapshots")
        .into_iter()
        .filter(|snapshot| {
            snapshot
                .name()
                .is_some_and(|n| is_recreate_snapshot(name, n))
        })
        .collect()
}

/// Returns the snapshot groups that updating the sandbox's network rules or upgrading it left
/// behind. Each recreate captures into a group of its own, named like its snapshot.
///
/// `Snapshot::list` opens every group in the shared microsandbox home, and fails when a test
/// running in parallel removes one of its own groups in the meantime, so a group that vanished
/// lists again.
async fn network_snapshot_groups(name: &str) -> Vec<Snapshot> {
    let groups = match Snapshot::list().await {
        Err(MicrosandboxError::SnapshotNotFound(_)) => Snapshot::list().await,
        listed => listed,
    };

    groups
        .expect("failed to list snapshot groups")
        .into_iter()
        .filter(|group| is_recreate_snapshot(name, group.name()))
        .collect()
}

/// Returns the names of the snapshots and snapshot groups that updating the sandbox's network
/// rules or upgrading it left behind, so an empty group left after its snapshot counts too.
async fn leftover_snapshots(name: &str) -> Vec<String> {
    let snapshots = network_snapshots(name).await;
    let snapshots = snapshots.iter().filter_map(|snapshot| snapshot.name());
    let groups = network_snapshot_groups(name).await;
    let mut names: Vec<String> = snapshots
        .chain(groups.iter().map(Snapshot::name))
        .map(ToString::to_string)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Removes the sandbox like `remove_sandbox`, and the snapshot groups a failed update of its
/// network rules kept, with their snapshots.
async fn remove_sandbox_and_snapshots(name: &str) {
    remove_sandbox(name).await;

    for group in network_snapshot_groups(name).await {
        let _ = group.remove().await;
    }
}

/// Returns a store in the directory with the test secret `FIREBRICK_IT_TOKEN`.
fn store_with_test_secret(dir: &Path) -> SecretStore {
    let store = SecretStore::new(dir.join("secrets.yml"));
    store.set(test_secret("FIREBRICK_IT_TOKEN")).unwrap();

    store
}

/// Starts the existing sandbox and waits until it runs.
async fn start_existing(client: &mut SandboxManagementServiceClient<Channel>, name: &str) {
    let request = StartSandboxRequest {
        name: name.to_string(),
        ..Default::default()
    };

    start_and_wait(client, request).await;
}

/// Returns the request of a sandbox with curl that allows `example.com` and shares the host
/// clipboard.
fn clipboard_curl_request(name: &str) -> StartSandboxRequest {
    StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network: Some(allow_policy(true, &["example.com"])),
        clipboard: Some(true),
        env: Some(env_vars(TEST_ENV)),
        ..start_request(name)
    }
}

#[tokio::test]
async fn update_network_of_running_sandbox_keeps_its_disk_and_settings() {
    let name: &str = &sandbox_name("update-running");
    remove_sandbox_and_snapshots(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = store_with_test_secret(dir.path());
    let daemon = TestDaemon::start_with_secrets("update-running", store).await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, clipboard_curl_request(name)).await;
    write_markers(&mut client, name).await;
    let before = kept_settings(&mut client, name).await;
    let denied = fetch(&mut client, name, "https://example.org").await;

    let network = allow_policy(true, &["example.com", "example.org"]);
    assert!(update_network(&mut client, name, network).await.unwrap());

    let after = after_update(&mut client, name).await;
    let markers = read_markers(&mut client, name).await;
    let allowed = fetch(&mut client, name, "https://example.org").await;
    let secret = print_env(&mut client, name, "FIREBRICK_IT_TOKEN").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(denied.trim_end().ends_with("403"), "{denied:?}");
    assert_eq!(after.status, Some(SandboxStatus::Running));
    assert_kept_with_clipboard(&after.settings, &before);
    assert!(
        after.stored_network.contains("example.org"),
        "{}",
        after.stored_network
    );
    assert!(after.snapshots.is_empty(), "{:?}", after.snapshots);
    assert_eq!(markers, "kept\r\nkept\r\n");
    assert!(allowed.trim_end().ends_with("200"), "{allowed:?}");
    assert!(secret.contains("$MSB_FIREBRICK_IT_TOKEN"), "{secret:?}");
}

#[tokio::test]
async fn update_network_removes_its_snapshot_after_a_reader_releases_it() {
    let name: &str = &sandbox_name("update-leased");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-leased").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    let reader = hold_snapshot_leases(name, Duration::from_secs(3));

    let updated = update_network(&mut client, name, allow_policy(true, &["example.com"])).await;
    let held = reader.join();
    let snapshots = leftover_snapshots(name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(held.is_ok(), "the reader failed to hold the snapshot");
    assert!(matches!(updated, Ok(true)), "{updated:?}");
    assert!(snapshots.is_empty(), "{snapshots:?}");
}

/// Returns the directory microsandbox keeps snapshot groups in.
fn snapshots_dir() -> PathBuf {
    microsandbox::config::config()
        .unwrap()
        .home()
        .join("snapshots")
}

/// Waits in a thread until updating the network rules of the sandbox has captured a snapshot,
/// in a group of its own named like the snapshot, then holds a reader lease on each of the
/// group's entries for `hold`, like a concurrent microsandbox operation that reads it.
fn hold_snapshot_leases(name: &str, hold: Duration) -> std::thread::JoinHandle<()> {
    let prefix = format!("firebrick-network-{name}-");

    std::thread::spawn(move || {
        let leases_dir = wait_for_group_leases(&prefix);

        let leases: Vec<std::fs::File> = std::fs::read_dir(leases_dir)
            .unwrap()
            .map(|entry| std::fs::File::open(entry.unwrap().path()).unwrap())
            .collect();

        for lease in &leases {
            lease.lock_shared().unwrap();
        }

        std::thread::sleep(hold);
    })
}

/// Waits until a snapshot group whose name starts with `prefix` holds the lease of a snapshot,
/// and returns its lease directory.
fn wait_for_group_leases(prefix: &str) -> PathBuf {
    let deadline = std::time::Instant::now() + STATUS_TIMEOUT;

    loop {
        if let Some(dir) = leases_of_group(&snapshots_dir(), prefix) {
            return dir;
        }
        assert!(std::time::Instant::now() < deadline, "no snapshot appeared");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Returns the lease directory of the snapshot group whose name starts with `prefix`, once it
/// holds the lease of a snapshot.
fn leases_of_group(root: &Path, prefix: &str) -> Option<PathBuf> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
        .map(|entry| entry.path().join(".msb-leases"))
        .find(|leases| std::fs::read_dir(leases).is_ok_and(|mut entries| entries.next().is_some()))
}

#[tokio::test]
async fn update_network_of_stopped_sandbox_keeps_it_stopped() {
    let name: &str = &sandbox_name("update-stopped");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-stopped").await;
    let mut client = daemon.client().await;
    start_enforced_sandbox(&mut client, name, &["example.com"], &[]).await;
    write_markers(&mut client, name).await;
    let before = kept_settings(&mut client, name).await;
    stop_sandbox(&mut client, name).await;

    let network = allow_policy(false, &["example.com"]);
    assert!(update_network(&mut client, name, network).await.unwrap());

    let after = after_update(&mut client, name).await;
    start_existing(&mut client, name).await;
    let markers = read_markers(&mut client, name).await;
    // Without enforcement, the rules no longer deny anything.
    let unrestricted = fetch(&mut client, name, "https://example.org").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(after.status, Some(SandboxStatus::Stopped));
    assert_kept_with_trust_env(after.settings, before);
    // Without enforcement, microsandbox gets no policy with the rules.
    assert!(
        !after.stored_network.contains("example.com"),
        "{}",
        after.stored_network
    );
    assert!(after.snapshots.is_empty(), "{:?}", after.snapshots);
    assert_eq!(markers, "kept\r\nkept\r\n");
    assert!(unrestricted.trim_end().ends_with("200"), "{unrestricted:?}");
}

/// Returns the resolved paths of the snapshots that the network updates of the sandbox kept.
async fn network_snapshot_paths(name: &str) -> Vec<PathBuf> {
    network_snapshots(name)
        .await
        .iter()
        .filter_map(|snapshot| snapshot.path().ok())
        .filter_map(|path| dunce::canonicalize(path).ok())
        .collect()
}

/// Returns the message of a failed update with the snapshot it names resolved. The daemon names
/// it under the unresolved `MSB_HOME`, which goes through the `/tmp` symlink on macOS, while
/// `Checkpoint::path` returns the resolved path.
fn resolve_kept_snapshot(message: &str) -> String {
    const KEPT: &str = "; the sandbox was kept as snapshot ";

    match message.split_once(KEPT) {
        Some((head, path)) => match dunce::canonicalize(path) {
            Ok(path) => format!("{head}{KEPT}{}", path.display()),
            Err(_) => message.to_string(),
        },
        None => message.to_string(),
    }
}

#[tokio::test]
async fn failed_recreate_keeps_the_snapshot_and_names_it() {
    let name: &str = &sandbox_name("update-failed");
    remove_sandbox_and_snapshots(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = store_with_test_secret(dir.path());
    let daemon = TestDaemon::start_with_secrets("update-failed", store).await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    // The recreate loads the secrets, so a store it can't read makes it fail.
    std::fs::write(dir.path().join("secrets.yml"), "not: [valid").unwrap();

    let status = update_network(&mut client, name, allow_policy(true, &["example.org"]))
        .await
        .unwrap_err();

    let exists = records::get(name).await.is_ok();
    let paths = network_snapshot_paths(name).await;
    let message = resolve_kept_snapshot(status.message());

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert_eq!(status.code(), Code::Internal);
    assert!(!exists, "the half-created sandbox should be removed");
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert_eq!(
        message,
        format!(
            "failed to update the network rules of {name}; the sandbox was kept as snapshot {}",
            paths[0].display()
        )
    );
}

#[tokio::test]
async fn update_network_finishes_when_the_client_disconnects() {
    let name: &str = &sandbox_name("update-disconnect");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-disconnect").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    let network = allow_policy(true, &["example.com"]);

    // Recreating the sandbox takes seconds, so the client gives up while it runs.
    let cancelled = tokio::time::timeout(
        Duration::from_millis(100),
        update_network(&mut client.clone(), name, network.clone()),
    )
    .await;
    // Waits for the cancelled update, which holds the sandbox's lock.
    let again = update_network(&mut client, name, network).await;
    let snapshots = leftover_snapshots(name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(cancelled.is_err(), "the update finished within 100 ms");
    assert_eq!(again.map_err(|status| status.to_string()), Ok(false));
    assert!(snapshots.is_empty(), "{snapshots:?}");
}

#[tokio::test]
async fn update_network_can_update_the_same_sandbox_again() {
    let name: &str = &sandbox_name("update-twice");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-twice").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let first = update_network(&mut client, name, allow_policy(true, &["example.org"])).await;
    let second = update_network(&mut client, name, allow_policy(true, &["example.com"])).await;
    let after = after_update(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(matches!(first, Ok(true)), "{first:?}");
    assert!(matches!(second, Ok(true)), "{second:?}");
    assert_eq!(after.status, Some(SandboxStatus::Running));
    assert!(
        after.stored_network.contains("example.com"),
        "{}",
        after.stored_network
    );
    assert!(
        !after.stored_network.contains("example.org"),
        "{}",
        after.stored_network
    );
    assert!(after.snapshots.is_empty(), "{:?}", after.snapshots);
}

#[tokio::test]
async fn update_network_with_the_rules_the_sandbox_has_leaves_it_alone() {
    let name: &str = &sandbox_name("update-unchanged");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-unchanged").await;
    let mut client = daemon.client().await;
    start_enforced_sandbox(&mut client, name, &["example.com"], &[]).await;
    let boot = boot_id(&mut client, name).await;

    let same = update_network(&mut client, name, allow_policy(true, &["example.com"])).await;
    let same_boot = boot_id(&mut client, name).await;
    let disabled = update_network(&mut client, name, allow_policy(false, &["example.com"])).await;
    // Rules that aren't enforced don't change the sandbox.
    let still_disabled =
        update_network(&mut client, name, allow_policy(false, &["example.org"])).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(matches!(same, Ok(false)), "{same:?}");
    assert_eq!(same_boot, boot);
    assert!(matches!(disabled, Ok(true)), "{disabled:?}");
    assert!(matches!(still_disabled, Ok(false)), "{still_disabled:?}");
}

/// Starts a sandbox from the curl image with the network settings and waits until it runs.
async fn start_curl_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    network: Option<NetworkPolicy>,
) {
    let request = StartSandboxRequest {
        image: CURL_IMAGE.to_string(),
        network,
        ..start_request(name)
    };

    start_and_wait(client, request).await;
}

#[tokio::test]
async fn disabled_network_blocks_connections_until_it_is_enabled() {
    let name: &str = &sandbox_name("network-disabled");
    remove_sandbox_and_snapshots(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = store_with_test_secret(dir.path());
    let daemon = TestDaemon::start_with_secrets("network-disabled", store).await;
    let mut client = daemon.client().await;
    start_curl_sandbox(&mut client, name, Some(disabled_network())).await;
    write_markers(&mut client, name).await;
    let before = kept_settings(&mut client, name).await;

    let (_, resolved) = run_command(&mut client, name, "getent", &["hosts", "example.com"]).await;
    let offline = fetch(&mut client, name, "http://1.1.1.1").await;
    let enabled = update_network(&mut client, name, NetworkPolicy::default()).await;
    let after = after_update(&mut client, name).await;
    let markers = read_markers(&mut client, name).await;
    let online = fetch(&mut client, name, "https://example.com").await;
    let secret = print_env(&mut client, name, "FIREBRICK_IT_TOKEN").await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert_ne!(resolved, 0, "example.com resolved without a network");
    assert!(offline.trim_end().ends_with("000"), "{offline:?}");
    assert!(matches!(enabled, Ok(true)), "{enabled:?}");
    assert_eq!(after.status, Some(SandboxStatus::Running));
    // Enabling the network gives the sandbox the trust variables.
    assert_eq!(
        after.settings,
        KeptSettings {
            trust_env: trust_env(),
            ..before
        }
    );
    assert!(after.snapshots.is_empty(), "{:?}", after.snapshots);
    assert_eq!(markers, "kept\r\nkept\r\n");
    assert!(online.trim_end().ends_with("200"), "{online:?}");
    assert!(secret.contains("$MSB_FIREBRICK_IT_TOKEN"), "{secret:?}");
}

#[tokio::test]
async fn update_network_disables_the_network_once() {
    let name: &str = &sandbox_name("network-disable");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("network-disable").await;
    let mut client = daemon.client().await;
    start_curl_sandbox(&mut client, name, None).await;
    let before = kept_settings(&mut client, name).await;

    let disabled = update_network(&mut client, name, disabled_network()).await;
    let after = kept_settings(&mut client, name).await;
    let offline = fetch(&mut client, name, "http://1.1.1.1").await;
    // A disabled network ignores its rules, so changing them doesn't recreate the sandbox.
    let still_disabled = update_network(
        &mut client,
        name,
        NetworkPolicy {
            enforce: true,
            ..disabled_network()
        },
    )
    .await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(matches!(disabled, Ok(true)), "{disabled:?}");
    // Without a network the sandbox loses the trust variables and keeps the rest.
    assert_eq!(before.trust_env, trust_env());
    assert_eq!(
        after,
        KeptSettings {
            trust_env: BTreeMap::new(),
            ..before
        }
    );
    assert!(offline.trim_end().ends_with("000"), "{offline:?}");
    assert!(matches!(still_disabled, Ok(false)), "{still_disabled:?}");
}

#[tokio::test]
async fn update_network_refuses_a_paused_sandbox() {
    let name: &str = &sandbox_name("update-paused");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("update-paused").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    let sb = records::get(name).await.unwrap();
    pause(&sb).await.unwrap();

    let status = update_network(&mut client, name, allow_policy(true, &["example.org"])).await;
    let paused = sandbox_status(&mut client, name).await;

    resume(&sb).await.unwrap();
    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    let status = status.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        format!("sandbox {name} is paused; stop it before updating its network rules")
    );
    assert_eq!(paused, Some(SandboxStatus::Paused));
}

// Windows has no `kill -STOP`, which these tests freeze the runtime of a sandbox with.
#[cfg(unix)]
#[tokio::test]
async fn paused_sandbox_with_a_slow_runtime_is_not_reported_running() {
    let name: &str = &sandbox_name("paused-slow");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("paused-slow").await;
    let mut client = daemon.client().await;
    let (sb, pid) = start_paused_sandbox(&mut client, name).await;

    let listed = slowed(name, sandbox_status(&mut client, name)).await;
    let got = slowed(name, get_status(&mut client, name)).await;
    let policy = allow_policy(true, &["example.org"]);
    let updated = slowed(name, update_network(&mut client, name, policy)).await;
    let upgraded = slowed(name, upgrade(&mut client, name, UPGRADE_IMAGE)).await;
    let kept = runtime_pid(name).await;

    resume(&sb).await.unwrap();
    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert_eq!(listed.0, Some(SandboxStatus::Paused));
    assert_eq!(got.0, Ok(SandboxStatus::Paused));
    assert_eq!(code(updated.0), Code::FailedPrecondition);
    assert_eq!(code(upgraded.0), Code::FailedPrecondition);
    // Each request waited for the runtime, so it asked while the runtime was stopped.
    for elapsed in [listed.1, got.1, updated.1, upgraded.1] {
        assert!(elapsed >= SLOW_RUNTIME, "answered in {elapsed:?}");
    }
    assert_eq!(kept, pid, "the paused sandbox was replaced");
}

#[cfg(unix)]
#[tokio::test]
async fn paused_sandbox_with_a_hung_runtime_is_listed_as_unknown_and_not_replaced() {
    let name: &str = &sandbox_name("paused-hung");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("paused-hung").await;
    let (mut list_client, mut get_client) = (daemon.client().await, daemon.client().await);
    let mut client = daemon.client().await;
    let (sb, pid) = start_paused_sandbox(&mut client, name).await;

    let requests = async {
        tokio::join!(
            sandbox_status(&mut list_client, name),
            get_status(&mut get_client, name),
            update_network(&mut client, name, allow_policy(true, &["example.org"])),
        )
    };
    let ((listed, got, updated), _) = frozen(name, HUNG_RUNTIME, requests).await;
    let kept = runtime_pid(name).await;

    resume(&sb).await.unwrap();
    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert_eq!(listed, Some(SandboxStatus::Unknown));
    assert_eq!(got, Err(Code::Internal));
    assert_eq!(code(updated), Code::Internal);
    assert_eq!(kept, pid, "the paused sandbox was replaced");
}

/// Starts a sandbox and pauses it, and returns it with the id of its runtime process.
#[cfg(unix)]
async fn start_paused_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> (SandboxRecord, i32) {
    start_running_sandbox(client, name).await;
    let sb = records::get(name).await.unwrap();
    pause(&sb).await.unwrap();

    (sb, runtime_pid(name).await)
}

/// How long a test stops a sandbox's runtime to make it miss the 250 ms microsandbox gives it
/// to report whether the sandbox is paused, as on a busy host.
#[cfg(unix)]
const SLOW_RUNTIME: Duration = Duration::from_secs(1);

/// How long a test stops a sandbox's runtime to make it miss the 10 s the daemon gives it to
/// report whether the sandbox is paused.
#[cfg(unix)]
const HUNG_RUNTIME: Duration = Duration::from_secs(12);

/// Returns the status the daemon reports for the sandbox, or the code it fails with.
#[cfg(unix)]
async fn get_status(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> Result<SandboxStatus, Code> {
    client
        .get_sandbox(GetSandboxRequest {
            name: name.to_string(),
        })
        .await
        .map(|response| response.into_inner().status())
        .map_err(|status| status.code())
}

/// Returns the code of a failed request.
#[cfg(unix)]
fn code<T: std::fmt::Debug>(result: Result<T, Status>) -> Code {
    result.expect_err("the request succeeded").code()
}

/// Returns the id of the process that runs the sandbox, which changes when it's replaced.
#[cfg(unix)]
async fn runtime_pid(name: &str) -> i32 {
    records::get(name)
        .await
        .unwrap()
        .local_state()
        .and_then(|local| local.pid)
        .expect("sandbox has no runtime process")
}

/// How often a test sends a pause or resume that microsandbox didn't send.
const CONTROL_ATTEMPTS: u32 = 5;

/// Pauses the sandbox, see [`send_control`].
async fn pause(sb: &SandboxRecord) -> MicrosandboxResult<()> {
    send_control(|| sb.pause()).await
}

/// Resumes the sandbox, see [`send_control`].
async fn resume(sb: &SandboxRecord) -> MicrosandboxResult<()> {
    send_control(|| sb.resume()).await
}

/// Sends a pause or resume to the sandbox's runtime, again when microsandbox didn't send it.
/// A failed request from another task, such as the daemon's, closes microsandbox's shared
/// connection to the runtime, and a request on it then fails with `Closed` before it's sent.
/// Only such unsent requests are retried, so the runtime never gets one twice. microsandbox
/// doesn't export the delivery of the error, so it's read from the message.
async fn send_control<F, Fut>(mut request: F) -> MicrosandboxResult<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = MicrosandboxResult<()>>,
{
    let mut attempt = 1;

    loop {
        match request().await {
            Err(err @ MicrosandboxError::ControlClient(_))
                if attempt < CONTROL_ATTEMPTS && err.to_string().contains("delivery: NotSent") =>
            {
                attempt += 1;
                sleep(POLL_INTERVAL).await;
            }
            result => return result,
        }
    }
}

/// Runs the request while the sandbox's runtime is stopped for [`SLOW_RUNTIME`], see [`frozen`].
#[cfg(unix)]
async fn slowed<T>(name: &str, request: impl Future<Output = T>) -> (T, Duration) {
    frozen(name, SLOW_RUNTIME, request).await
}

/// Runs the request while the sandbox's runtime process is stopped for the time, and returns
/// its result and how long it took.
#[cfg(unix)]
async fn frozen<T>(
    name: &str,
    freeze: Duration,
    request: impl Future<Output = T>,
) -> (T, Duration) {
    let pid = runtime_pid(name).await.to_string();
    signal_process("STOP", &pid).await;
    let start = Instant::now();

    let request = async { (request.await, start.elapsed()) };
    let thaw = async {
        sleep(freeze).await;
        signal_process("CONT", &pid).await;
    };
    let (result, ()) = tokio::join!(request, thaw);

    result
}

/// Sends the signal to the process with `kill`.
#[cfg(unix)]
async fn signal_process(signal: &str, pid: &str) {
    let status = tokio::process::Command::new("kill")
        .args([format!("-{signal}").as_str(), pid])
        .status()
        .await
        .expect("failed to run kill");

    assert!(status.success(), "kill -{signal} {pid} failed");
}

/// Image upgrade tests create their sandboxes from, before they upgrade them to
/// [`UPGRADE_IMAGE`].
const OLD_IMAGE: &str = "alpine:3.21";

/// Image upgrade tests upgrade their sandboxes to. busybox in alpine has `nc`.
const UPGRADE_IMAGE: &str = "alpine:3.22";

/// Asks the daemon to upgrade the sandbox to the image and reads the stream to the end. Returns
/// the result of the upgrade, or the status the stream ended with. Fails when a message follows
/// the result.
async fn upgrade(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    image: &str,
) -> Result<SandboxUpgraded, Status> {
    let request = UpgradeSandboxRequest {
        name: name.to_string(),
        image: image.to_string(),
    };
    let mut stream = client.upgrade_sandbox(request).await?.into_inner();

    while let Some(UpgradeSandboxResponse { message }) = stream.message().await? {
        if let Some(upgrade_sandbox_response::Message::Upgraded(upgraded)) = message {
            let rest = stream.message().await?;
            assert_eq!(rest, None, "the stream continued after the upgrade");
            return Ok(upgraded);
        }
    }

    panic!("the upgrade stream ended without a result");
}

/// Succeeds when neither marker file of `write_markers` exists.
const NO_MARKERS: &str = "test ! -e /var/tmp/marker && test ! -e /var/lib/docker/marker";

/// Returns the names of the probe sandboxes an upgrade of the sandbox left behind.
async fn leftover_probes(name: &str) -> Vec<String> {
    Sandbox::list_with(|opt| opt.label(sandboxes::PROBE_LABEL, name))
        .await
        .expect("failed to list probe sandboxes")
        .sandboxes
        .iter()
        .map(|sb| sb.name().to_string())
        .collect()
}

/// Returns the version of alpine the sandbox runs.
async fn alpine_release(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> String {
    let (output, _) = run_command(client, name, "cat", &["/etc/alpine-release"]).await;

    output
}

/// Returns the start request of a sandbox from [`OLD_IMAGE`].
fn old_image_request(name: &str) -> StartSandboxRequest {
    StartSandboxRequest {
        image: OLD_IMAGE.to_string(),
        ..start_request(name)
    }
}

/// Returns the labels firebrick stores with the sandbox, such as its host name, ports, mise
/// setting and egress rules.
async fn firebrick_labels(name: &str) -> Vec<(String, String)> {
    sandbox_spec(name)
        .await
        .labels
        .into_iter()
        .filter(|(key, _)| key.starts_with("firebrick."))
        .collect()
}

/// What a sandbox looks like right after an upgrade.
struct AfterUpgrade {
    update: AfterUpdate,
    labels: Vec<(String, String)>,
    release: String,
    /// The output and exit code of a check that the marker files are gone.
    fresh_disks: (String, i32),
    secret: String,
    greeting: String,
    probes: Vec<String>,
}

async fn after_upgrade(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> AfterUpgrade {
    AfterUpgrade {
        update: after_update(client, name).await,
        labels: firebrick_labels(name).await,
        release: alpine_release(client, name).await,
        fresh_disks: run_command(client, name, "sh", &["-c", NO_MARKERS]).await,
        secret: print_env(client, name, "FIREBRICK_IT_TOKEN").await,
        greeting: print_env(client, name, "FIREBRICK_IT_GREETING").await,
        probes: leftover_probes(name).await,
    }
}

/// Starts a sandbox from [`OLD_IMAGE`] that allows `example.com`, forwards the host port,
/// shares the host clipboard and has marker files on its root and Docker disks.
async fn start_old_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    host: u16,
) {
    let request = StartSandboxRequest {
        network: Some(allow_policy(true, &["example.com"])),
        ports: Some(forward_ports(host, GUEST_PORT)),
        clipboard: Some(true),
        env: Some(env_vars(TEST_ENV)),
        ..old_image_request(name)
    };

    start_with_ports(client, request).await;
    write_markers(client, name).await;
}

#[tokio::test]
async fn upgrade_of_running_sandbox_moves_it_to_the_new_image_and_keeps_its_settings() {
    let name: &str = &sandbox_name("upgrade-running");
    remove_sandbox_and_snapshots(name).await;

    let dir = tempfile::tempdir().unwrap();
    let store = store_with_test_secret(dir.path());
    let daemon = TestDaemon::start_with_secrets("upgrade-running", store).await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    start_old_sandbox(&mut client, name, host).await;
    let (before, labels) = (
        kept_settings(&mut client, name).await,
        firebrick_labels(name).await,
    );

    let upgraded = upgrade(&mut client, name, UPGRADE_IMAGE).await;

    let after = after_upgrade(&mut client, name).await;
    check_forward_both_ways(&mut client, name, host).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    let expected = SandboxUpgraded {
        upgraded: true,
        old_image: OLD_IMAGE.to_string(),
        new_image: UPGRADE_IMAGE.to_string(),
    };
    assert_eq!(upgraded.unwrap(), expected);
    assert_upgraded_and_kept(&after, &before, &labels);
}

/// Asserts that the sandbox runs the new image with fresh disks after the upgrade, and kept
/// its settings, labels, egress rules and secrets.
fn assert_upgraded_and_kept(
    after: &AfterUpgrade,
    before: &KeptSettings,
    labels: &[(String, String)],
) {
    assert_eq!(after.update.status, Some(SandboxStatus::Running));
    assert_kept_with_clipboard(&after.update.settings, before);
    let image_label = |image: &str| (sandboxes::IMAGE_LABEL.to_string(), image.to_string());
    assert!(labels.contains(&image_label(OLD_IMAGE)), "{labels:?}");
    let clipboard_label = (clipboard::ENABLED_LABEL.to_string(), "true".to_string());
    assert!(labels.contains(&clipboard_label), "{labels:?}");
    assert!(
        after.labels.contains(&image_label(UPGRADE_IMAGE)),
        "{:?}",
        after.labels
    );
    assert_eq!(after.labels, with_image_label(labels, UPGRADE_IMAGE));
    let network = &after.update.stored_network;
    assert!(network.contains("example.com"), "{network}");
    assert!(
        after.update.snapshots.is_empty(),
        "{:?}",
        after.update.snapshots
    );
    assert!(after.release.starts_with("3.22"), "{:?}", after.release);
    // The root filesystem and the Docker disk start out fresh.
    assert_eq!(after.fresh_disks.1, 0, "{:?}", after.fresh_disks.0);
    assert!(after.probes.is_empty(), "{:?}", after.probes);
    assert!(
        after.secret.contains("$MSB_FIREBRICK_IT_TOKEN"),
        "{:?}",
        after.secret
    );
    assert_eq!(after.greeting, "$HOME");
}

/// Returns the labels with the image label set to the image, as an upgrade to it leaves them.
fn with_image_label(labels: &[(String, String)], image: &str) -> Vec<(String, String)> {
    labels
        .iter()
        .map(|(key, value)| match key.as_str() {
            sandboxes::IMAGE_LABEL => (key.clone(), image.to_string()),
            _ => (key.clone(), value.clone()),
        })
        .collect()
}

/// Creates a sandbox from [`OLD_IMAGE`] with a root disk of `root`, upgrades it, and returns
/// the size of its root file system and the notice of a start with `root` afterwards.
async fn upgraded_root_disk(
    test: &str,
    root: &str,
) -> (u32, Option<(root_disk_notice::Reason, u32, u32)>) {
    let name: &str = &sandbox_name(test);
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start(test).await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: OLD_IMAGE.to_string(),
        ..root_disk_request(name, root)
    };
    start_and_wait(&mut client, request).await;

    let upgraded = upgrade(&mut client, name, UPGRADE_IMAGE).await;
    wait_for_status(&mut client, name, SandboxStatus::Running).await;
    let size = root_fs_mib(&mut client, name).await;
    let started = start(&mut client, root_disk_request(name, root))
        .await
        .unwrap();

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(upgraded.expect("failed to upgrade the sandbox").upgraded);
    (size, notice_of(&started))
}

#[tokio::test]
async fn upgrade_keeps_a_root_disk_larger_than_the_default() {
    let (size, notice) = upgraded_root_disk("upgrade-root-large", "32 GiB").await;

    assert_fills_disk(size, 32 * 1024);
    assert_eq!(notice, None);
}

#[tokio::test]
async fn upgrade_raises_a_smaller_root_disk_to_the_default() {
    let (size, notice) = upgraded_root_disk("upgrade-root-small", "8 GiB").await;

    assert_fills_disk(size, 16 * 1024);
    assert_eq!(
        notice,
        Some((root_disk_notice::Reason::ShrinkUnsupported, 8192, 16384))
    );
}

#[tokio::test]
async fn upgrade_keeps_the_read_only_dotfiles_mount() {
    let name: &str = &sandbox_name("upgrade-dotfiles");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("upgrade-dotfiles").await;
    let mut client = daemon.client().await;
    let dotfiles = dotfiles_dir();
    let request = StartSandboxRequest {
        mise_config: dunce::canonicalize(dotfiles.path())
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        ..old_image_request(name)
    };
    start_and_wait(&mut client, request).await;

    let upgraded = upgrade(&mut client, name, UPGRADE_IMAGE).await;

    assert!(upgraded.expect("failed to upgrade the sandbox").upgraded);
    assert_dotfiles_mount_is_read_only(&mut client, name, dotfiles.path()).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;
}

#[tokio::test]
async fn upgrade_of_stopped_sandbox_keeps_it_stopped() {
    let name: &str = &sandbox_name("upgrade-stopped");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("upgrade-stopped").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, old_image_request(name)).await;
    let before = kept_settings(&mut client, name).await;
    stop_sandbox(&mut client, name).await;

    let upgraded = upgrade(&mut client, name, UPGRADE_IMAGE).await;

    let after = after_update(&mut client, name).await;
    start_existing(&mut client, name).await;
    let release = alpine_release(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(upgraded.unwrap().upgraded);
    assert_eq!(after.status, Some(SandboxStatus::Stopped));
    assert_eq!(after.settings, before);
    assert!(after.snapshots.is_empty(), "{:?}", after.snapshots);
    assert!(release.starts_with("3.22"), "{release:?}");
}

#[tokio::test]
async fn upgrade_to_the_image_the_sandbox_has_leaves_it_alone() {
    let name: &str = &sandbox_name("upgrade-same");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("upgrade-same").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: UPGRADE_IMAGE.to_string(),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;
    let boot_before = boot_id(&mut client, name).await;

    let upgraded = upgrade(&mut client, name, UPGRADE_IMAGE).await;

    let boot_after = boot_id(&mut client, name).await;
    let probes = leftover_probes(name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert_eq!(
        upgraded.unwrap(),
        SandboxUpgraded {
            upgraded: false,
            old_image: UPGRADE_IMAGE.to_string(),
            new_image: UPGRADE_IMAGE.to_string(),
        }
    );
    assert_eq!(boot_after, boot_before);
    assert!(probes.is_empty(), "{probes:?}");
}

#[tokio::test]
async fn upgrade_to_an_unknown_image_leaves_the_sandbox_running() {
    let name: &str = &sandbox_name("upgrade-unknown");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("upgrade-unknown").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, old_image_request(name)).await;
    let boot_before = boot_id(&mut client, name).await;

    let status = upgrade(&mut client, name, "alpine:0.0.404").await;

    let running = sandbox_status(&mut client, name).await;
    let boot_after = boot_id(&mut client, name).await;
    let release = alpine_release(&mut client, name).await;
    let probes = leftover_probes(name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(probes.is_empty(), "{probes:?}");
    let status = status.unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    assert_eq!(
        status.message(),
        "failed to create sandbox: image alpine:0.0.404 doesn't exist"
    );
    assert_eq!(running, Some(SandboxStatus::Running));
    assert_eq!(boot_after, boot_before);
    assert!(release.starts_with("3.21"), "{release:?}");
}

#[tokio::test]
async fn upgrade_refuses_a_paused_sandbox() {
    let name: &str = &sandbox_name("upgrade-paused");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("upgrade-paused").await;
    let mut client = daemon.client().await;
    start_and_wait(&mut client, old_image_request(name)).await;
    let sb = records::get(name).await.unwrap();
    pause(&sb).await.unwrap();

    let status = upgrade(&mut client, name, UPGRADE_IMAGE).await;
    let paused = sandbox_status(&mut client, name).await;

    resume(&sb).await.unwrap();
    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    let status = status.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        format!("sandbox {name} is paused; stop it before upgrading")
    );
    assert_eq!(paused, Some(SandboxStatus::Paused));
}

/// Returns a host port that nothing listens on at the moment.
async fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();

    listener.local_addr().unwrap().port()
}

/// Returns the ports message that forwards the host port to the guest port.
fn forward_ports(host: u16, guest: u16) -> PortForwards {
    PortForwards {
        ports: vec![PortForward {
            host: host.into(),
            guest: guest.into(),
        }],
    }
}

/// Connects to the forwarded host port until the guest listens, sends `sent` and returns once
/// the guest answers with `expected`. A connection closes right away while nothing listens in
/// the guest.
async fn exchange_through_forward(host: u16, sent: &[u8], expected: &str) {
    let deadline = Instant::now() + STATUS_TIMEOUT;

    while Instant::now() < deadline {
        if received_reply(host, sent, expected).await {
            return;
        }

        sleep(POLL_INTERVAL).await;
    }

    panic!("the guest never answered {expected:?} on localhost:{host}");
}

/// Sends the bytes over a new connection to the host port and returns whether the reply
/// contains `expected` before the connection closes.
async fn received_reply(host: u16, sent: &[u8], expected: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", host)).await else {
        return false;
    };
    let _ = stream.write_all(sent).await;
    let mut received = Vec::new();
    let mut buffer = [0; 256];

    while let Ok(Ok(count @ 1..)) =
        tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buffer)).await
    {
        received.extend_from_slice(&buffer[..count]);

        if String::from_utf8_lossy(&received).contains(expected) {
            return true;
        }
    }

    false
}

/// Reads session output until it contains `expected`.
async fn wait_for_output(responses: &mut Streaming<AttachResponse>, expected: &str) {
    let mut output = Vec::new();

    while !String::from_utf8_lossy(&output).contains(expected) {
        let response = tokio::time::timeout(STATUS_TIMEOUT, responses.message())
            .await
            .expect("the session printed nothing in time")
            .expect("attach stream failed")
            .expect("the session ended before printing the expected output");

        if let Some(attach_response::Message::Output(data)) = response.message {
            output.extend(data);
        }
    }
}

/// Port the guest server listens on in the port forwarding test.
const GUEST_PORT: u16 = 4000;

/// Runs `nc -l` on the guest port and checks that bytes go both ways between it and a
/// connection to the forwarded host port.
async fn check_forward_both_ways(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    host: u16,
) {
    // nc sends its input to the connection and prints what it receives.
    let port = GUEST_PORT.to_string();
    let (tx, mut responses) = open_session(
        client,
        attach_start(sandbox, "nc", &["-l", "-p", &port], DEFAULT_SIZE),
    )
    .await;
    tx.send(attach_input(b"from-guest\n")).await.unwrap();

    exchange_through_forward(host, b"from-host\n", "from-guest").await;
    wait_for_output(&mut responses, "from-host").await;
}

/// Starts the sandbox with the request, waits until it runs and returns the daemon's response.
async fn start_with_ports(
    client: &mut SandboxManagementServiceClient<Channel>,
    request: StartSandboxRequest,
) -> SandboxStarted {
    let name = request.name.clone();
    let started = start(client, request)
        .await
        .expect("failed to start sandbox");
    wait_for_status(client, &name, SandboxStatus::Running).await;

    started
}

#[tokio::test]
async fn forwards_host_port_to_sandbox_and_closes_removed_port() {
    let name: &str = &sandbox_name("port-forward");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-forward").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    let request = StartSandboxRequest {
        // busybox in alpine has `nc`.
        image: "alpine:3.22".to_string(),
        ports: Some(forward_ports(host, GUEST_PORT)),
        ..start_request(name)
    };

    let started = start_with_ports(&mut client, request.clone()).await;
    check_forward_both_ways(&mut client, name, host).await;
    let restarted = start_with_ports(
        &mut client,
        StartSandboxRequest {
            ports: Some(PortForwards::default()),
            ..request
        },
    )
    .await;
    let closed = TcpStream::connect(("127.0.0.1", host)).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(started.forwards, forward_ports(host, GUEST_PORT).ports);
    assert!(started.failed_forwards.is_empty());
    assert!(restarted.forwards.is_empty());
    assert!(closed.is_err(), "localhost:{host} should be closed");
}

/// A TLS echo server on [`GUEST_PORT`] with the certificate and key in `/tmp/guest.pem`, which
/// offers only HTTP/1.1, answers the first message of one connection in upper case and exits,
/// so its session ends before the daemon stops.
const TLS_ECHO_SERVER: &str = "
import socket, ssl
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain('/tmp/guest.pem')
context.set_alpn_protocols(['http/1.1'])
server = socket.socket()
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(('127.0.0.1', 4000))
server.listen()
connection, _ = server.accept()
tls = context.wrap_socket(connection, server_side=True)
tls.sendall(tls.recv(100).upper())
tls.close()
";

/// Writes a self-signed certificate and its key to `/tmp/guest.pem` in the sandbox, as a dev
/// server's own certificate.
async fn write_guest_certificate(name: &str) {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("failed to generate the guest certificate");
    let pem = format!(
        "{}{}",
        generated.cert.pem(),
        generated.signing_key.serialize_pem()
    );
    let sb = records::get(name)
        .await
        .expect("failed to get the sandbox")
        .connect()
        .await
        .expect("failed to connect to the sandbox");
    let output = sb
        .exec_with("sh", |exec| {
            exec.args(["-c", "cat > /tmp/guest.pem"])
                .stdin_bytes(pem.into_bytes())
        })
        .await
        .expect("failed to write the guest certificate");

    assert!(output.status().success, "{:?}", output.stderr());
}

/// How long a TLS handshake or reply through a forward may take.
const TLS_TIMEOUT: Duration = Duration::from_secs(30);

/// Connects to the host port with TLS, trusting only `roots` and offering HTTP/2 and HTTP/1.1,
/// sends the message and returns the negotiated protocol and the reply.
async fn tls_exchange(host: u16, roots: rustls::RootCertStore, message: &[u8]) -> (String, String) {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", host)).await.unwrap();

    let mut stream = tokio::time::timeout(TLS_TIMEOUT, connector.connect(name, tcp))
        .await
        .expect("the TLS handshake through the forward timed out")
        .expect("the client should trust the forward's certificate");
    let protocol = String::from_utf8_lossy(stream.get_ref().1.alpn_protocol().unwrap_or_default())
        .into_owned();
    stream.write_all(message).await.unwrap();
    let mut reply = Vec::new();
    let read = tokio::time::timeout(TLS_TIMEOUT, stream.read_to_end(&mut reply)).await;
    assert!(
        read.is_ok(),
        "the reply through the forward timed out: {reply:?}"
    );

    (protocol, String::from_utf8_lossy(&reply).into_owned())
}

#[tokio::test]
async fn forward_bridges_tls_to_an_https_server_in_the_sandbox() {
    let name: &str = &sandbox_name("port-tls");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-tls").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    let request = StartSandboxRequest {
        image: PYTHON_IMAGE.to_string(),
        ports: Some(forward_ports(host, GUEST_PORT)),
        ..start_request(name)
    };
    start_with_ports(&mut client, request).await;
    write_guest_certificate(name).await;
    let _server = open_session(
        &mut client,
        attach_start(name, "python3", &["-c", TLS_ECHO_SERVER], DEFAULT_SIZE),
    )
    .await;
    wait_for_listener(&mut client, name, GUEST_PORT).await;

    let (protocol, reply) = tls_exchange(host, daemon.ca.clone(), b"secure").await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(protocol, "http/1.1");
    assert_eq!(reply, "SECURE");
}

/// Lists the ports of the sandbox.
async fn list_ports(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> Result<ListPortsResponse, Status> {
    let request = ListPortsRequest {
        name: name.to_string(),
    };

    client.list_ports(request).await.map(|r| r.into_inner())
}

/// Lists the ports of the sandbox until the guest port listens, and returns its listener.
async fn wait_for_listener(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    port: u16,
) -> GuestListener {
    let deadline = Instant::now() + STATUS_TIMEOUT;

    while Instant::now() < deadline {
        let response = list_ports(client, name)
            .await
            .expect("failed to list ports");
        assert_eq!(response.listeners_error, None);

        if let Some(listener) = response
            .listeners
            .into_iter()
            .find(|l| l.port == u32::from(port))
        {
            return listener;
        }

        sleep(POLL_INTERVAL).await;
    }

    panic!("port {port} never listened in sandbox {name}");
}

/// Starts an alpine sandbox that forwards the host port to a guest port nothing listens on,
/// and runs `nc -l` on `127.0.0.1:`[`GUEST_PORT`] in it. Returns the session, which keeps nc running.
async fn start_with_listener(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    host: u16,
) -> (mpsc::Sender<AttachRequest>, Streaming<AttachResponse>) {
    let request = StartSandboxRequest {
        // busybox in alpine has `nc`, `cat` and `ls`, but no `ss`.
        image: "alpine:3.22".to_string(),
        ports: Some(forward_ports(host, GUEST_PORT + 1)),
        ..start_request(name)
    };
    start_with_ports(client, request).await;

    // nc listens on the guest's loopback until a connection arrives, which nothing makes.
    let port = GUEST_PORT.to_string();
    let args = ["-l", "-s", "127.0.0.1", "-p", &port];
    open_session(client, attach_start(name, "nc", &args, DEFAULT_SIZE)).await
}

#[tokio::test]
async fn lists_the_ports_listening_in_the_guest_and_the_stored_forwards() {
    let name: &str = &sandbox_name("port-ls");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-ls").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    let _session = start_with_listener(&mut client, name, host).await;
    let listener = wait_for_listener(&mut client, name, GUEST_PORT).await;
    let running = list_ports(&mut client, name).await.unwrap();
    stop_sandbox(&mut client, name).await;
    let stopped = list_ports(&mut client, name).await.unwrap();
    let missing = list_ports(&mut client, &sandbox_name("port-ls-missing")).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(listener.process, "nc");
    assert!(listener.pid.is_some_and(|pid| pid > 1), "{listener:?}");
    assert_eq!(listener.addresses, ["127.0.0.1"]);
    assert!(running.running);
    assert_eq!(running.listeners_error, None);
    assert!(!running.listeners_truncated);
    assert_eq!(running.forwards, forward_ports(host, GUEST_PORT + 1).ports);
    let unforwarded = u32::from(GUEST_PORT + 1);
    assert!(!running.listeners.iter().any(|l| l.port == unforwarded));
    assert!(!stopped.running);
    assert_eq!(stopped.listeners_error, None);
    assert_eq!(stopped.forwards, running.forwards);
    assert!(stopped.listeners.is_empty());
    assert_eq!(missing.unwrap_err().code(), Code::NotFound);
}

#[tokio::test]
async fn forwards_ports_to_sandbox_without_network() {
    let name: &str = &sandbox_name("port-forward-offline");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-forward-offline").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    let request = StartSandboxRequest {
        // busybox in alpine has `nc`.
        image: "alpine:3.22".to_string(),
        network: Some(disabled_network()),
        ports: Some(forward_ports(host, GUEST_PORT)),
        ..start_request(name)
    };

    let started = start_with_ports(&mut client, request).await;
    // The forwards go through microsandbox's SSH server, which needs no guest network.
    check_forward_both_ways(&mut client, name, host).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(started.failed_forwards.is_empty());
}

#[tokio::test]
async fn update_network_keeps_extra_mounts_and_port_forwards() {
    let name: &str = &sandbox_name("update-mounts-ports");
    remove_sandbox_and_snapshots(name).await;

    let readonly = test_mount_dir(name, "ro");
    std::fs::write(readonly.join("from-host.txt"), "hello from host").unwrap();
    let daemon = TestDaemon::start("update-mounts-ports").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    let request = StartSandboxRequest {
        // busybox in alpine has `nc`.
        image: "alpine:3.22".to_string(),
        mounts: vec![mount(&readonly, "/mnt/ro", true)],
        ports: Some(forward_ports(host, GUEST_PORT)),
        ..start_request(name)
    };
    start_with_ports(&mut client, request).await;

    let updated = update_network(&mut client, name, allow_policy(true, &["example.org"])).await;
    let script = "cat /mnt/ro/from-host.txt && ! touch /mnt/ro/from-guest.txt";
    let (output, code) = run_command(&mut client, name, "sh", &["-c", script]).await;
    check_forward_both_ways(&mut client, name, host).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;
    let _ = std::fs::remove_dir_all(readonly);

    assert!(matches!(updated, Ok(true)), "{updated:?}");
    assert_eq!(code, 0, "unexpected output: {output:?}");
    assert!(output.contains("hello from host"), "{output:?}");
    assert!(output.contains("Read-only file system"), "{output:?}");
}

/// Writes a line to the URL relay's FIFO in the sandbox, waiting until the relay created it.
/// The test image has no `firebrick-open` stand-in, so this writes to the FIFO directly.
async fn write_to_relay(
    client: &mut SandboxManagementServiceClient<Channel>,
    sandbox: &str,
    line: &str,
) {
    let script = format!(
        "for i in $(seq 100); do [ -p {fifo} ] && break; sleep 0.1; done; \
         timeout 5 sh -c 'printf \"%s\\n\" \"$1\" > {fifo}' _ \"$1\"",
        fifo = open::FIFO_PATH
    );
    let (output, code) = run_command(client, sandbox, "sh", &["-c", &script, "_", line]).await;

    assert_eq!(code, 0, "failed to write to the relay: {output:?}");
}

/// Waits until the daemon opened the URLs.
async fn wait_for_opened(daemon: &TestDaemon, expected: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(10);

    while daemon.opener.urls() != expected {
        assert!(
            Instant::now() < deadline,
            "expected {expected:?} to be opened, got {:?}",
            daemon.opener.urls()
        );
        sleep(POLL_INTERVAL).await;
    }
}

/// Counts the URL relays that run in the sandbox.
async fn relay_count(client: &mut SandboxManagementServiceClient<Channel>, sandbox: &str) -> usize {
    // Matches open::RELAY_NAME; the bracket keeps it from matching this command's own grep.
    let script = "grep -l -a -- 'firebrick-open-rela[y]' /proc/[0-9]*/cmdline 2>/dev/null | wc -l";
    let (output, code) = run_command(client, sandbox, "sh", &["-c", script]).await;

    assert_eq!(code, 0, "failed to count relays: {output:?}");
    output.trim().parse().expect("relay count isn't a number")
}

#[tokio::test]
async fn opens_urls_from_the_sandbox_on_the_host() {
    let name: &str = &sandbox_name("open-url");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("open-url").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    write_to_relay(&mut client, name, "file:///etc/passwd").await;
    write_to_relay(&mut client, name, "https://example.com").await;
    wait_for_opened(&daemon, &["https://example.com/"]).await;

    // Starting the sandbox again and attaching more sessions reuses the relay.
    start_running_sandbox(&mut client, name).await;
    run_command(&mut client, name, "true", &[]).await;
    assert_eq!(relay_count(&mut client, name).await, 1);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn url_relay_comes_back_after_restart() {
    let name: &str = &sandbox_name("open-url-restart");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("open-url-restart").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    restart_sandbox(&mut client, name).await;
    write_to_relay(&mut client, name, "https://example.com/after-restart").await;
    wait_for_opened(&daemon, &["https://example.com/after-restart"]).await;
    assert_eq!(relay_count(&mut client, name).await, 1);

    daemon.stop().await;
    remove_sandbox(name).await;
}

#[tokio::test]
async fn url_relay_follows_updated_network_rules() {
    let name: &str = &sandbox_name("open-url-network");
    remove_sandbox_and_snapshots(name).await;

    let daemon = TestDaemon::start("open-url-network").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;

    let updated = update_network(&mut client, name, allow_policy(true, &["example.org"])).await;
    write_to_relay(&mut client, name, "https://example.com/not-allowed").await;
    write_to_relay(&mut client, name, "http://10.0.0.1:3000/").await;
    write_to_relay(&mut client, name, "https://example.org/allowed").await;
    wait_for_opened(&daemon, &["https://example.org/allowed"]).await;
    let relays = relay_count(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(matches!(updated, Ok(true)), "{updated:?}");
    assert_eq!(relays, 1);
}

/// Returns a URL that sends the browser back to `localhost:<port>`, as an OAuth login does.
fn login_url(port: u16) -> String {
    format!("https://example.com/login?redirect_uri=http%3A%2F%2Flocalhost%3A{port}%2Fcb")
}

#[tokio::test]
async fn forwards_the_callback_port_of_an_opened_url() {
    let name: &str = &sandbox_name("open-url-callback");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("open-url-callback").await;
    let mut client = daemon.client().await;
    start_alpine_sandbox(&mut client, name).await;
    let port = free_port().await;
    let (tx, mut responses) = open_session(
        &mut client,
        attach_start(name, "nc", &["-l", "-p", &port.to_string()], DEFAULT_SIZE),
    )
    .await;
    tx.send(attach_input(b"from-guest\n")).await.unwrap();

    write_to_relay(&mut client, name, &login_url(port)).await;
    wait_for_opened(&daemon, &[&login_url(port)]).await;
    exchange_through_forward(port, b"from-host\n", "from-guest").await;
    wait_for_output(&mut responses, "from-host").await;
    stop_sandbox(&mut client, name).await;
    let closed = TcpStream::connect(("127.0.0.1", port)).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(
        closed.is_err(),
        "localhost:{port} should close with the sandbox"
    );
}

/// Asks the daemon to forward the host port to the guest port of the sandbox.
async fn forward_port(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    host: u16,
    guest: u16,
) -> Result<ForwardPortResponse, tonic::Status> {
    let request = ForwardPortRequest {
        name: name.to_string(),
        port: Some(PortForward {
            host: host.into(),
            guest: guest.into(),
        }),
    };

    client.forward_port(request).await.map(|r| r.into_inner())
}

/// Asks the daemon to remove the forward of the host port from the sandbox.
async fn remove_port(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    host: u16,
) -> Result<RemovePortResponse, tonic::Status> {
    let request = RemovePortRequest {
        name: name.to_string(),
        host: host.into(),
    };

    client.remove_port(request).await.map(|r| r.into_inner())
}

/// Returns the ports label microsandbox stores for the sandbox.
async fn ports_label(name: &str) -> Option<String> {
    sandbox_spec(name)
        .await
        .labels
        .get(firebrick_daemon::forward::PORTS_LABEL)
        .cloned()
}

/// Starts an alpine sandbox, whose busybox has `nc`, and waits until it runs.
async fn start_alpine_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> StartSandboxRequest {
    let request = StartSandboxRequest {
        image: "alpine:3.22".to_string(),
        ..start_request(name)
    };
    start_with_ports(client, request.clone()).await;

    request
}

#[tokio::test]
async fn forward_port_and_remove_port_change_forwards_of_running_sandbox() {
    let name: &str = &sandbox_name("port-live");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-live").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    start_alpine_sandbox(&mut client, name).await;

    let forwarded = forward_port(&mut client, name, host, GUEST_PORT).await;
    check_forward_both_ways(&mut client, name, host).await;
    let removed = remove_port(&mut client, name, host).await;
    let closed = TcpStream::connect(("127.0.0.1", host)).await;
    let label = ports_label(name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(forwarded.unwrap().running);
    assert!(removed.unwrap().running);
    assert!(closed.is_err(), "localhost:{host} should be closed");
    assert_eq!(label.as_deref(), Some(""));
}

#[tokio::test]
async fn port_rpcs_reject_busy_and_unknown_ports_without_changing_the_label() {
    let name: &str = &sandbox_name("port-errors");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-errors").await;
    let mut client = daemon.client().await;
    let busy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let busy_port = busy.local_addr().unwrap().port();
    start_alpine_sandbox(&mut client, name).await;

    let busy_status = forward_port(&mut client, name, busy_port, GUEST_PORT).await;
    let unknown_status = remove_port(&mut client, name, busy_port).await;
    let label = ports_label(name).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    let busy_status = busy_status.unwrap_err();
    assert_eq!(
        busy_status.code(),
        Code::FailedPrecondition,
        "{busy_status:?}"
    );
    let unknown_status = unknown_status.unwrap_err();
    assert_eq!(unknown_status.code(), Code::NotFound, "{unknown_status:?}");
    assert_eq!(
        unknown_status.message(),
        format!("port {busy_port} isn't forwarded for sandbox {name}")
    );
    assert_eq!(label.as_deref(), Some(""));
}

#[tokio::test]
async fn forward_port_on_stopped_sandbox_opens_when_it_starts() {
    let name: &str = &sandbox_name("port-stopped");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-stopped").await;
    let mut client = daemon.client().await;
    let host = free_port().await;
    let request = start_alpine_sandbox(&mut client, name).await;
    stop_sandbox(&mut client, name).await;

    let forwarded = forward_port(&mut client, name, host, GUEST_PORT).await;
    let closed_while_stopped = TcpStream::connect(("127.0.0.1", host)).await;
    // Without ports, starting keeps the stored ones.
    let started = start_with_ports(&mut client, request).await;
    check_forward_both_ways(&mut client, name, host).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(!forwarded.unwrap().running);
    assert!(closed_while_stopped.is_err());
    assert_eq!(started.forwards, forward_ports(host, GUEST_PORT).ports);
}

#[tokio::test]
async fn forward_port_fails_for_a_stored_port_that_is_still_busy() {
    let name: &str = &sandbox_name("port-stored-busy");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("port-stored-busy").await;
    let mut client = daemon.client().await;
    let busy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let busy_port = busy.local_addr().unwrap().port();
    let request = StartSandboxRequest {
        image: "alpine:3.22".to_string(),
        ports: Some(forward_ports(busy_port, GUEST_PORT)),
        ..start_request(name)
    };
    let started = start_with_ports(&mut client, request).await;

    let status = forward_port(&mut client, name, busy_port, GUEST_PORT).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(started.failed_forwards.len(), 1);
    let status = status.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
}

/// Returns the host socket fbkd listens on for the sandbox's network log, a pipe on Windows.
fn netlog_socket(name: &str) -> PathBuf {
    let dir = firebrick_utils::netlog_socket_dir()
        .expect("can't name the network log endpoints")
        .expect("set XDG_RUNTIME_DIR to an absolute path for the network log tests on Linux");
    ipc::endpoint(&dir, name).expect("the sandbox name is too long for an endpoint")
}

/// Returns the file fbkd records the sandbox's network activity in.
fn netlog_record(name: &str) -> PathBuf {
    firebrick_utils::network_log_dir()
        .expect("no state directory for network records")
        .join(format!("{name}.json"))
}

/// Whether the sandbox has a stream route from the network log port to its socket.
async fn has_netlog_route(name: &str) -> bool {
    sandbox_spec(name).await.vsock.routes.iter().any(|route| {
        route.port == netlog::GUEST_PORT
            && route.socket_type == VsockSocketType::Stream
            && route.host_socket == netlog_socket(name)
    })
}

/// Writes the lines to the sandbox's network log socket, as the logger in the guest does.
async fn write_netlog_lines(name: &str, lines: &[&str]) {
    let mut stream = ipc::connect(&netlog_socket(name))
        .await
        .expect("fbkd doesn't listen on the network log socket");

    stream
        .write_all(format!("{}\n", lines.join("\n")).as_bytes())
        .await
        .unwrap();
}

/// Waits until the sandbox's record file has the expected number of DNS and connection
/// entries, and returns it.
async fn wait_for_record(name: &str, dns: usize, connections: usize) -> netlog::Record {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut record = read_record(name);

    while record.as_ref().map(|r| (r.dns.len(), r.connections.len())) != Some((dns, connections)) {
        assert!(Instant::now() < deadline, "record of {name}: {record:?}");
        sleep(POLL_INTERVAL).await;
        record = read_record(name);
    }

    record.unwrap()
}

/// Reads the sandbox's record file, if it exists and parses.
fn read_record(name: &str) -> Option<netlog::Record> {
    let content = std::fs::read(netlog_record(name)).ok()?;

    serde_json::from_slice(&content).ok()
}

const DNS_LINE: &str = r#"{"kind":"dns","name":"example.com","addresses":["93.184.215.14"],"at":"2026-10-11T14:02:11Z"}"#;
const CONNECT_LINE: &str = r#"{"kind":"connect","protocol":"tcp","ip":"93.184.215.14","port":443}"#;

#[tokio::test]
async fn network_log_records_lines_across_restarts_until_the_sandbox_is_removed() {
    let name: &str = &sandbox_name("netlog");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("netlog").await;
    let mut client = daemon.client().await;
    start_running_sandbox(&mut client, name).await;
    let routed = has_netlog_route(name).await;
    write_netlog_lines(
        name,
        &[DNS_LINE, "not json", &"x".repeat(5000), CONNECT_LINE],
    )
    .await;
    let before = wait_for_record(name, 1, 1).await;
    daemon.stop().await;

    let daemon = TestDaemon::start_restoring_listeners("netlog-restarted").await;
    let mut client = daemon.client().await;
    write_netlog_lines(name, &[DNS_LINE]).await;
    let after = wait_for_record_count(name, 2).await;
    remove_with_force(&mut client, name).await;
    let socket_left = netlog_socket(name).exists();
    let record_left = netlog_record(name).exists();

    daemon.stop().await;
    remove_sandbox(name).await;

    assert!(routed, "sandbox has no network log route");
    assert_eq!(before.dns[0].name, "example.com");
    assert_eq!(before.connections[0].ports, [443].into());
    assert_eq!(after.dns[0].first_seen, before.dns[0].first_seen);
    assert!(!socket_left, "the network log socket is left");
    assert!(!record_left, "the network record is left");
}

/// Waits until the DNS entry of the sandbox's record has the count.
async fn wait_for_record_count(name: &str, count: u64) -> netlog::Record {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut record = read_record(name);

    while record.as_ref().and_then(|r| r.dns.first()).map(|e| e.count) != Some(count) {
        assert!(Instant::now() < deadline, "record of {name}: {record:?}");
        sleep(POLL_INTERVAL).await;
        record = read_record(name);
    }

    record.unwrap()
}

/// Removes the sandbox through the daemon, stopping it first.
async fn remove_with_force(client: &mut SandboxManagementServiceClient<Channel>, name: &str) {
    client
        .remove_sandbox(RemoveSandboxRequest {
            name: name.to_string(),
            force: true,
        })
        .await
        .expect("failed to remove sandbox");
}

#[tokio::test]
async fn update_network_adds_the_network_log_route_to_a_sandbox_without_one() {
    let name: &str = &sandbox_name("netlog-update");
    remove_sandbox_and_snapshots(name).await;
    // Like a sandbox fbkd created before network logging, with a Docker disk but no route. A
    // detached sandbox keeps running when its handle is dropped.
    let _ = Sandbox::builder(name)
        .image(TEST_IMAGE)
        .volume("/var/lib/docker", |m| m.owned_with(|v| v.disk().size(1024)))
        .detached(true)
        .create()
        .await
        .expect("failed to create sandbox without a route");
    let routed_before = has_netlog_route(name).await;

    let daemon = TestDaemon::start("netlog-update").await;
    let mut client = daemon.client().await;
    let activity_before = list_network_activity(&mut client, name).await;
    let updated = update_network(&mut client, name, allow_policy(true, &["example.com"])).await;
    let routed_after = has_netlog_route(name).await;
    let listening = ipc::is_served(&netlog_socket(name)).await;
    let activity_after = list_network_activity(&mut client, name).await;

    daemon.stop().await;
    remove_sandbox_and_snapshots(name).await;

    assert!(!routed_before);
    let status = activity_before.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    assert_eq!(activity_after.unwrap(), []);
    assert!(updated.unwrap());
    assert!(routed_after, "recreated sandbox has no network log route");
    assert!(listening, "fbkd doesn't listen for the recreated sandbox");
}

/// Returns the network activity the daemon recorded for the sandbox.
async fn list_network_activity(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
) -> Result<Vec<NetworkActivity>, Status> {
    client
        .list_network_activity(ListNetworkActivityRequest {
            name: name.to_string(),
        })
        .await
        .map(|response| response.into_inner().entries)
}

/// Waits until the daemon reports `count` entries of network activity for the sandbox, and
/// returns them.
async fn wait_for_activity(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    count: usize,
) -> Vec<NetworkActivity> {
    let deadline = Instant::now() + Duration::from_secs(10);

    loop {
        let entries = list_network_activity(client, name)
            .await
            .expect("failed to list the network activity");

        if entries.len() == count {
            return entries;
        }

        assert!(Instant::now() < deadline, "activity of {name}: {entries:?}");
        sleep(POLL_INTERVAL).await;
    }
}

/// Returns the entry of the kind, failing when there's none.
fn entry_of_kind(entries: &[NetworkActivity], kind: NetworkActivityKind) -> &NetworkActivity {
    entries
        .iter()
        .find(|entry| entry.kind() == kind)
        .unwrap_or_else(|| panic!("no {kind:?} entry in {entries:?}"))
}

#[tokio::test]
async fn list_network_activity_returns_the_recorded_events_with_the_policy() {
    let name: &str = &sandbox_name("activity");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("activity").await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        network: Some(allow_policy(true, &["example.com"])),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;
    let empty = list_network_activity(&mut client, name).await;
    write_netlog_lines(name, &[DNS_LINE, CONNECT_LINE]).await;
    let entries = wait_for_activity(&mut client, name, 2).await;

    daemon.stop().await;
    remove_sandbox(name).await;

    assert_eq!(empty.unwrap(), []);
    let dns = entry_of_kind(&entries, NetworkActivityKind::Dns);
    let tcp = entry_of_kind(&entries, NetworkActivityKind::Tcp);
    assert_eq!(dns.destination, "example.com");
    assert_eq!(dns.addresses, ["93.184.215.14"]);
    assert_eq!(dns.count, 1);
    assert!(dns.allowed, "example.com is allowed by a domain rule");
    assert_eq!(tcp.destination, "93.184.215.14");
    assert_eq!(tcp.ports, [443]);
    assert!(!tcp.allowed, "no IP rule allows 93.184.215.14");
}

/// Returns the host socket fbkd listens on for the sandbox's clipboard, a pipe on Windows.
fn clipboard_socket(name: &str) -> PathBuf {
    let dir = firebrick_utils::clipboard_socket_dir()
        .expect("can't name the clipboard endpoints")
        .expect("set XDG_RUNTIME_DIR to an absolute path for the clipboard tests on Linux");
    ipc::endpoint(&dir, name).expect("the sandbox name is too long for an endpoint")
}

/// Whether the sandbox has a stream route from the clipboard port to its socket.
fn has_clipboard_route(name: &str, spec: &SandboxSpec) -> bool {
    spec.vsock.routes.iter().any(|route| {
        route.port == clipboard::GUEST_PORT
            && route.socket_type == VsockSocketType::Stream
            && route.host_socket == clipboard_socket(name)
    })
}

/// An image with `python3`, which the `wl-paste` and `xclip` stand-ins run on.
const PYTHON_IMAGE: &str = "python:3.13-slim-trixie";

/// The stand-in of the `firebrick-base` image.
const CLIPBOARD_STAND_IN: &[u8] = include_bytes!("../../../image/firebrick-clipboard");

/// Installs the stand-in as `wl-paste`, `wl-copy` and `xclip`, like the `firebrick-base` image
/// does.
async fn install_clipboard_stand_in(sb: &Sandbox) {
    let script = "cat > /usr/local/bin/firebrick-clipboard \
        && chmod 755 /usr/local/bin/firebrick-clipboard \
        && ln -sf firebrick-clipboard /usr/local/bin/wl-paste \
        && ln -sf firebrick-clipboard /usr/local/bin/wl-copy \
        && ln -sf firebrick-clipboard /usr/local/bin/xclip";
    let output = sb
        .exec_with("sh", |exec| {
            exec.args(["-c", script]).stdin_bytes(CLIPBOARD_STAND_IN)
        })
        .await
        .expect("failed to install the stand-in");

    assert!(output.status().success, "{:?}", output.stderr());
}

/// The exit code, stdout and stderr of a command.
type Pasted = (i32, Vec<u8>, String);

/// Runs the shell command in the sandbox without a terminal, so binary output stays intact.
async fn paste(sb: &Sandbox, command: &str) -> Pasted {
    let output = sb
        .exec("sh", ["-c", command])
        .await
        .expect("failed to run the stand-in");

    (
        output.status().code,
        output.stdout_bytes().to_vec(),
        String::from_utf8_lossy(output.stderr_bytes()).into_owned(),
    )
}

/// Returns a successful paste of the output.
fn pasted(stdout: &[u8]) -> Pasted {
    (0, stdout.to_vec(), String::new())
}

/// Creates a sandbox from [`PYTHON_IMAGE`] with the clipboard setting and the stand-in.
async fn start_clipboard_sandbox(
    client: &mut SandboxManagementServiceClient<Channel>,
    name: &str,
    clipboard: bool,
) -> Sandbox {
    let request = StartSandboxRequest {
        image: PYTHON_IMAGE.to_string(),
        clipboard: Some(clipboard),
        ..start_request(name)
    };
    start_and_wait(client, request).await;
    let sb = records::get(name)
        .await
        .expect("failed to get the sandbox")
        .connect()
        .await
        .expect("failed to connect to the sandbox");
    install_clipboard_stand_in(&sb).await;

    sb
}

#[tokio::test]
async fn stand_ins_paste_the_host_clipboard_in_a_sandbox_with_the_setting() {
    let name: &str = &sandbox_name("clipboard");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("clipboard").await;
    let mut client = daemon.client().await;
    let sb = start_clipboard_sandbox(&mut client, name, true).await;
    let (spec, label) = (sandbox_spec(name).await, firebrick_labels(name).await);

    let mut pastes = Vec::new();
    for (command, _) in PASTES {
        pastes.push(paste(&sb, command).await);
    }
    let primary = paste(&sb, "xclip -selection primary -o").await;
    daemon.stop().await;
    // The route stays, but nothing listens on it anymore.
    let unreachable = paste(&sb, "wl-paste").await;
    remove_sandbox(name).await;

    let enabled = (clipboard::ENABLED_LABEL.to_string(), "true".to_string());
    assert!(label.contains(&enabled), "{label:?}");
    assert!(has_clipboard_route(name, &spec));
    let expected: Vec<Pasted> = PASTES.iter().map(|(_, out)| pasted(out)).collect();
    assert_eq!(pastes, expected);
    assert_eq!(primary, (2, vec![], XCLIP_USAGE.to_string()));
    let message = "wl-paste: couldn't reach the host clipboard\n";
    assert_eq!(unreachable, (1, vec![], message.to_string()));
}

/// What `xclip` prints for a form the stand-in doesn't support.
const XCLIP_USAGE: &str = "xclip: only these forms are supported: xclip -selection clipboard|c \
                           -o [-t UTF8_STRING|STRING|text/plain|image/png|TARGETS], or xclip \
                           -selection clipboard|c [-i] [-t UTF8_STRING|STRING|text/plain|\
                           image/png]\n";

/// What `wl-copy` prints for a form the stand-in doesn't support.
const WL_COPY_USAGE: &str = "wl-copy: only these forms are supported: wl-copy [--type|-t \
                             text/plain|text/plain;charset=utf-8|image/png] [text...]\n";

/// Runs the shell command in the sandbox with the input on its stdin, without a terminal.
async fn copy(sb: &Sandbox, command: &str, input: &[u8]) -> Pasted {
    let output = sb
        .exec_with("sh", |exec| {
            exec.args(["-c", command]).stdin_bytes(input.to_vec())
        })
        .await
        .expect("failed to run the stand-in");

    (
        output.status().code,
        output.stdout_bytes().to_vec(),
        String::from_utf8_lossy(output.stderr_bytes()).into_owned(),
    )
}

/// The stand-in commands that copy, their input, and what they set the host clipboard to.
const COPIES: [(&str, &[u8], Kind, &[u8]); 6] = [
    (
        "wl-copy",
        b"copied in the sandbox\n",
        Kind::Text,
        b"copied in the sandbox\n",
    ),
    ("wl-copy argument text", b"", Kind::Text, b"argument text"),
    (
        "wl-copy --type image/png",
        CLIPBOARD_PNG,
        Kind::Png,
        CLIPBOARD_PNG,
    ),
    ("xclip -selection clipboard", b"notes", Kind::Text, b"notes"),
    (
        "xclip -selection clipboard -i -t UTF8_STRING",
        "héllo".as_bytes(),
        Kind::Text,
        "héllo".as_bytes(),
    ),
    (
        "xclip -selection c -t image/png",
        CLIPBOARD_PNG,
        Kind::Png,
        CLIPBOARD_PNG,
    ),
];

#[tokio::test]
async fn stand_ins_copy_to_the_host_clipboard_in_a_sandbox_with_the_setting() {
    let name: &str = &sandbox_name("clipboard-copy");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("clipboard-copy").await;
    let mut client = daemon.client().await;
    let sb = start_clipboard_sandbox(&mut client, name, true).await;
    let labels = firebrick_labels(name).await;

    let mut copies = Vec::new();
    for (command, input, _, _) in COPIES {
        copies.push(copy(&sb, command, input).await);
    }
    let copied = daemon.copied();
    daemon.stop().await;
    let unreachable = copy(&sb, "wl-copy", b"text").await;
    remove_sandbox(name).await;

    let copy_label = (clipboard::COPY_LABEL.to_string(), "true".to_string());
    assert!(labels.contains(&copy_label), "{labels:?}");
    assert_eq!(copies, vec![pasted(b""); COPIES.len()]);
    let expected: Vec<(Kind, Vec<u8>)> = COPIES
        .iter()
        .map(|(_, _, kind, content)| (*kind, content.to_vec()))
        .collect();
    assert_eq!(copied, expected);
    let message = "wl-copy: couldn't reach the host clipboard\n";
    assert_eq!(unreachable, (1, vec![], message.to_string()));
}

#[tokio::test]
async fn sandbox_created_before_copying_can_paste_but_not_copy_after_fbkd_restarts() {
    let name: &str = &sandbox_name("clipboard-paste-only");
    remove_sandbox(name).await;
    // Like a sandbox fbkd created with `clipboard: true` before copying existed: the clipboard
    // label, route and marker, but no copy label.
    let routes = Clipboards::from_env(Arc::new(FakeClipboard {
        content: Mutex::new(FakeContent::Empty),
        written: Mutex::new(Vec::new()),
    }));
    let builder = Sandbox::builder(name)
        .image(PYTHON_IMAGE)
        .label(clipboard::ENABLED_LABEL, "true");
    let sb = routes
        .add_route(builder, name)
        .detached(true)
        .create()
        .await
        .expect("failed to create a paste-only sandbox");
    install_clipboard_stand_in(&sb).await;

    let daemon = TestDaemon::start_restoring_listeners("clipboard-paste-only").await;
    let copy_attempt = copy(&sb, "wl-copy", b"text").await;
    let pasted_text = paste(&sb, "wl-paste --no-newline").await;
    let copied = daemon.copied();

    daemon.stop().await;
    remove_sandbox(name).await;

    let message = "wl-copy: this sandbox was created before copying to the host clipboard was \
                   supported; recreate the sandbox to copy\n";
    assert_eq!(copy_attempt, (1, vec![], message.to_string()));
    assert_eq!(pasted_text, pasted(CLIPBOARD_TEXT));
    assert!(copied.is_empty(), "{copied:?}");
}

/// The stand-in commands that can't copy, their input, and what they exit with and print.
const COPY_ERRORS: [(&str, &[u8], i32, &str); 7] = [
    // The stand-in stops reading at the limit, so the content comes from a pipe in the
    // guest that may be left unread.
    (
        "head -c 1048577 /dev/zero | wl-copy",
        b"",
        1,
        "wl-copy: the content is larger than 1 MiB\n",
    ),
    (
        "head -c 10485761 /dev/zero | wl-copy -t image/png",
        b"",
        1,
        "wl-copy: the content is larger than 10 MiB\n",
    ),
    (
        "wl-copy",
        b"\xff\xfe",
        1,
        "wl-copy: the content isn't valid UTF-8 text\n",
    ),
    (
        "xclip -selection clipboard -t image/png",
        b"GIF89a",
        1,
        "xclip: the content isn't valid image/png\n",
    ),
    ("wl-copy --clear", b"", 2, WL_COPY_USAGE),
    ("wl-copy --type image/jpeg", b"", 2, WL_COPY_USAGE),
    ("xclip -selection primary -i", b"text", 2, XCLIP_USAGE),
];

#[tokio::test]
async fn stand_ins_report_what_keeps_them_from_copying() {
    let name: &str = &sandbox_name("clipboard-copy-errors");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("clipboard-copy-errors").await;
    let mut client = daemon.client().await;
    let sb = start_clipboard_sandbox(&mut client, name, true).await;
    let mut errors = Vec::new();
    for (command, input, _, _) in COPY_ERRORS {
        errors.push(copy(&sb, command, input).await);
    }
    daemon.set_clipboard(FakeContent::Unavailable(Cause::Failed));
    let unavailable = copy(&sb, "wl-copy", b"text").await;
    daemon.set_clipboard(FakeContent::Full);
    // More copies than fbkd takes within its window, counting the ones above that reached it.
    let flood = "for i in 1 2 3 4 5 6 7 8 9 10 11; do echo $i | wl-copy; done";
    let (_, _, flooded) = copy(&sb, flood, b"").await;
    let copied = daemon.copied();

    daemon.stop().await;
    remove_sandbox(name).await;

    let expected: Vec<Pasted> = COPY_ERRORS
        .iter()
        .map(|(_, _, status, message)| (*status, vec![], message.to_string()))
        .collect();
    assert_eq!(errors, expected);
    let message = "wl-copy: the host clipboard isn't available\n";
    assert_eq!(unavailable, (1, vec![], message.to_string()));
    let busy = "wl-copy: too many copies; try again later";
    assert!(!flooded.is_empty(), "every copy of the flood was taken");
    assert!(flooded.lines().all(|line| line == busy), "{flooded}");
    assert!(copied.len() <= clipboard::MAX_COPIES, "{}", copied.len());
}

/// The stand-in commands that paste the [`FakeClipboard`], and what they print.
const PASTES: [(&str, &[u8]); 7] = [
    ("wl-paste", b"hello from the host\n"),
    ("wl-paste --no-newline", CLIPBOARD_TEXT),
    (
        "wl-paste --list-types",
        b"text/plain;charset=utf-8\nimage/png\n",
    ),
    ("wl-paste --type image/png", CLIPBOARD_PNG),
    (
        "xclip -selection clipboard -t TARGETS -o",
        b"TARGETS\nUTF8_STRING\nimage/png\n",
    ),
    ("xclip -selection c -o", CLIPBOARD_TEXT),
    ("xclip -selection clipboard -t image/png -o", CLIPBOARD_PNG),
];

/// What `wl-paste` prints in a sandbox without the clipboard setting.
const OFF_MESSAGE: &str = "wl-paste: clipboard sharing is off for this sandbox; set clipboard: \
                           true in .firebrick.yml and recreate the sandbox\n";

#[tokio::test]
async fn sandbox_without_the_setting_has_no_clipboard_route() {
    let name: &str = &sandbox_name("clipboard-off");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("clipboard-off").await;
    let mut client = daemon.client().await;
    let sb = start_clipboard_sandbox(&mut client, name, false).await;
    let (spec, labels) = (sandbox_spec(name).await, firebrick_labels(name).await);

    let off = paste(&sb, "wl-paste").await;
    let copy_off = copy(&sb, "wl-copy", b"text").await;
    // Root in the guest can't ask fbkd either: the sandbox has no route to it.
    let direct = paste(&sb, ASK_FBKD_DIRECTLY).await;
    let copied = daemon.copied();

    daemon.stop().await;
    remove_sandbox(name).await;

    let labeled = labels
        .iter()
        .any(|(key, _)| key == clipboard::ENABLED_LABEL);
    assert!(!labeled, "{labels:?}");
    assert!(!has_clipboard_route(name, &spec));
    assert_eq!(off, (1, vec![], OFF_MESSAGE.to_string()));
    let copy_off_message = OFF_MESSAGE.replacen("wl-paste", "wl-copy", 1);
    assert_eq!(copy_off, (1, vec![], copy_off_message));
    assert!(copied.is_empty(), "{copied:?}");
    assert_eq!(
        (direct.0, direct.1.as_slice()),
        (1, &b"connection failed"[..]),
        "{direct:?}"
    );
}

/// Asks for the clipboard text on the clipboard port without the stand-in. Prints the answer,
/// or `connection failed` and exits 1 when the connection fails or closes without one.
const ASK_FBKD_DIRECTLY: &str = "python3 -c '
import socket, sys
try:
    s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect((2, 52001))
    s.sendall(b\"text\\n\")
    answer = s.recv(100)
except OSError:
    answer = b\"\"
sys.stdout.buffer.write(answer or b\"connection failed\")
sys.exit(0 if answer else 1)
'";

/// What the stand-in prints for each content of the fake clipboard that it can't paste.
const PASTE_ERRORS: [(FakeContent, &str, &str); 5] = [
    (
        FakeContent::Empty,
        "wl-paste",
        "wl-paste: the clipboard holds no text\n",
    ),
    (
        FakeContent::Empty,
        "wl-paste --list-types",
        "wl-paste: the clipboard is empty\n",
    ),
    (
        FakeContent::Large,
        "wl-paste --type image/png",
        "wl-paste: the clipboard content is larger than 10 MiB\n",
    ),
    (
        FakeContent::Unavailable(Cause::NoDisplay),
        "xclip -selection clipboard -o",
        "xclip: the host clipboard isn't available; fbkd has no display, so stop it and run \
         fbk from your desktop session\n",
    ),
    (
        FakeContent::Unavailable(Cause::Failed),
        "wl-paste",
        "wl-paste: the host clipboard isn't available\n",
    ),
];

#[tokio::test]
async fn stand_ins_report_what_keeps_them_from_pasting() {
    let name: &str = &sandbox_name("clipboard-errors");
    remove_sandbox(name).await;

    let daemon = TestDaemon::start("clipboard-errors").await;
    let mut client = daemon.client().await;
    let sb = start_clipboard_sandbox(&mut client, name, true).await;
    let mut errors = Vec::new();
    for (content, command, _) in PASTE_ERRORS {
        daemon.set_clipboard(content);
        errors.push(paste(&sb, command).await);
    }

    daemon.stop().await;
    remove_sandbox(name).await;

    let expected: Vec<Pasted> = PASTE_ERRORS
        .iter()
        .map(|(_, _, message)| (1, vec![], message.to_string()))
        .collect();
    assert_eq!(errors, expected);
}

/// The `firebrick-base` image's stand-in for runc, Docker's default runtime there (ADR 0068).
const RUNC_WRAPPER: &[u8] = include_bytes!("../../../image/firebrick-runc");

/// Installs the wrapper from stdin and a fake `/usr/bin/runc` that records its arguments, writes
/// `$1` as a container's `config.json` and runs the wrapper with the runc command `$2` on it.
/// The container's root filesystem has its own CA bundle at `/cacert.pem`, an absolute symlink
/// to it at `/link.pem`, and a relative symlink at `/escape.pem` that climbs to `/etc/hostname`,
/// which only the VM has; with the `system` flag in `$3` it also has a system bundle in
/// `/etc/ssl/certs`, with the `pki` flag `/etc/ssl/certs` is a symlink to an empty
/// `/etc/pki/tls/certs`, as on Fedora, and with the `pkionly` flag it has only the latter. With
/// the `kind` flag it is a kind node, with `/kind/version` and its runc at
/// `/usr/local/sbin/runc`, and with the `python` flag it has `/usr/bin/python3`. A
/// volume with a CA bundle sits at `/tmp/volume`. The Java trust store exists unless `$3` has
/// the `nostore` flag. Like the real runc, the fake creates the mount points in `/etc/firebrick`
/// on `run`, and then it exits with 3. Prints the arguments runc got and its exit code unless
/// it's 0, then the container's variables and mounts, or the file itself when it isn't JSON
/// anymore, what each merged bundle holds before the CAs, whether each copy for a kind node
/// equals the file of the VM at its destination, and `stubs left` when the mount
/// points are still there.
const RUNC_CREATE_SCRIPT: &str = r#"set -e
cat > /usr/local/sbin/firebrick-runc
chmod 755 /usr/local/sbin/firebrick-runc
cat > /usr/bin/runc <<'RUNC'
#!/bin/sh
echo "$*" > /tmp/runc-args
case " $* " in
  *" run "*)
    mkdir -p /tmp/bundle/rootfs/etc/firebrick
    : > /tmp/bundle/rootfs/etc/firebrick/ca-certificates.crt
    : > /tmp/bundle/rootfs/etc/firebrick/firebrick.p12
    exit 3 ;;
esac
RUNC
chmod 755 /usr/bin/runc
store=/etc/ssl/certs/java/firebrick.p12
case " $3 " in
  *" nostore "*) rm -f "$store" ;;
  *) [ -f "$store" ] || { mkdir -p "${store%/*}"; touch "$store"; } ;;
esac
rm -rf /tmp/bundle /tmp/volume
mkdir -p /tmp/bundle/rootfs /tmp/volume
printf 'IMAGE CA' > /tmp/bundle/rootfs/cacert.pem
ln -s /cacert.pem /tmp/bundle/rootfs/link.pem
ln -s ../../../../etc/hostname /tmp/bundle/rootfs/escape.pem
printf 'VOLUME CA\n' > /tmp/volume/ca.pem
case " $3 " in
  *" system "*)
    mkdir -p /tmp/bundle/rootfs/etc/ssl/certs
    printf 'SYSTEM CA' > /tmp/bundle/rootfs/etc/ssl/certs/ca-certificates.crt ;;
esac
case " $3 " in
  *" pki "*)
    mkdir -p /tmp/bundle/rootfs/etc/ssl /tmp/bundle/rootfs/etc/pki/tls/certs
    ln -s ../pki/tls/certs /tmp/bundle/rootfs/etc/ssl/certs ;;
  *" pkionly "*) mkdir -p /tmp/bundle/rootfs/etc/pki/tls/certs ;;
esac
case " $3 " in
  *" kind "*)
    mkdir -p /tmp/bundle/rootfs/kind /tmp/bundle/rootfs/usr/local/sbin
    printf 'v1.34.0' > /tmp/bundle/rootfs/kind/version
    printf 'NODE RUNC' > /tmp/bundle/rootfs/usr/local/sbin/runc ;;
esac
case " $3 " in
  *" python "*)
    mkdir -p /tmp/bundle/rootfs/usr/bin
    printf 'PYTHON' > /tmp/bundle/rootfs/usr/bin/python3.11
    ln -s python3.11 /tmp/bundle/rootfs/usr/bin/python3 ;;
esac
printf '%s' "$1" > /tmp/bundle/config.json
code=0
/usr/local/sbin/firebrick-runc --root /run/runc $2 ctr || code=$?
cat /tmp/runc-args
[ "$code" = 0 ] || echo "exit $code"
python3 - <<'PY'
import json
import os
import re

PEM = r"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----"
# The certificates of the CA files, the interception CA first.
blocks = []
for path in ("/.msb/tls/ca.pem", "/.msb/tls/host-cas.pem"):
    if os.path.exists(path):
        blocks += re.findall(PEM, open(path).read(), re.S)


def own_part(content):
    """Returns what the merged bundle holds before the CAs when it ends in exactly their
    certificates, each starting a line of its own, or "without the CA" otherwise."""
    start = content.find(blocks[0]) if blocks else -1
    if start < 0:
        return "without the CA"
    tail = content[start:]
    begins = [start + found.start() for found in re.finditer("-----BEGIN", tail)]
    on_own_lines = all(i == 0 or content[i - 1] == "\n" for i in begins)
    if re.findall(PEM, tail, re.S) != blocks or not on_own_lines:
        return "without the CA"
    return content[:start].strip()


try:
    config = json.load(open("/tmp/bundle/config.json"))
except ValueError:
    print(open("/tmp/bundle/config.json").read())
    raise SystemExit
for var in config["process"]["env"]:
    print(var)
for mount in config.get("mounts", []):
    print(mount["source"], mount["destination"], ",".join(mount["options"]))
    if mount["source"].startswith("/tmp/bundle/firebrick-ca"):
        print("merged:", own_part(open(mount["source"]).read()))
    if mount["source"].startswith("/tmp/bundle/firebrick-node-"):
        same = open(mount["source"], "rb").read() == open(mount["destination"], "rb").read()
        print("copy:", "same" if same else "different")
PY
[ ! -e /tmp/bundle/rootfs/etc/firebrick ] || echo "stubs left"
"#;

/// A container's config with its own `JAVA_TOOL_OPTIONS`, `CURL_CA_BUNDLE` and `SSL_CERT_FILE`
/// naming its own bundle, directly and through a symlink, and `REQUESTS_CA_BUNDLE` and
/// `NODE_EXTRA_CA_CERTS` naming files it doesn't have.
const CONTAINER_CONFIG: &str = r#"{"root":{"path":"rootfs"},"process":{"env":["PATH=/usr/bin","CURL_CA_BUNDLE=/cacert.pem","SSL_CERT_FILE=/link.pem","REQUESTS_CA_BUNDLE=/missing.pem","NODE_EXTRA_CA_CERTS=/escape.pem","JAVA_TOOL_OPTIONS=-Xmx1g"]},"mounts":[]}"#;

/// A container's config with a Java trust store of its own and no CA variables.
const OWN_STORE_CONFIG: &str = r#"{"root":{"path":"rootfs"},"process":{"env":["JAVA_TOOL_OPTIONS=-Djavax.net.ssl.trustStore=/own.p12"]},"mounts":[]}"#;

/// A container's config with `/tmp/volume` mounted at `/certs`, `SSL_CERT_FILE` naming the
/// bundle in it, `CURL_CA_BUNDLE` naming a file the volume doesn't have, a
/// `REQUESTS_CA_BUNDLE` without a value, and no `JAVA_TOOL_OPTIONS`.
const VOLUME_CONFIG: &str = r#"{"root":{"path":"rootfs"},"process":{"env":["SSL_CERT_FILE=/certs/ca.pem","CURL_CA_BUNDLE=/certs/missing.pem","REQUESTS_CA_BUNDLE"]},"mounts":[{"destination":"/certs","type":"bind","source":"/tmp/volume","options":["rbind"]}]}"#;

/// A container's config with `/tmp/volume` mounted over its certificate directory and no
/// variables.
const CERT_DIR_MOUNT_CONFIG: &str = r#"{"root":{"path":"rootfs"},"process":{"env":[]},"mounts":[{"destination":"/etc/ssl/certs","type":"bind","source":"/tmp/volume","options":["rbind"]}]}"#;

/// A container's config without variables or mounts.
const NODE_CONFIG: &str = r#"{"root":{"path":"rootfs"},"process":{"env":[]},"mounts":[]}"#;

/// The trust store options the wrapper adds to a container's `JAVA_TOOL_OPTIONS`.
const CONTAINER_STORE_OPTIONS: &str = "-Djavax.net.ssl.trustStore=/etc/firebrick/firebrick.p12 \
     -Djavax.net.ssl.trustStorePassword=changeit";

/// The runc command that creates the container in `/tmp/bundle`.
const CREATE: &str = "create --bundle /tmp/bundle";

/// The arguments the wrapper hands to runc for the command.
fn runc_args(command: &str) -> String {
    format!("--root /run/runc {command} ctr")
}

/// Starts a sandbox from [`PYTHON_IMAGE`] with the network, and runs [`RUNC_CREATE_SCRIPT`] in
/// it with each config, runc command and flags. Returns the stdout and stderr of each run.
async fn runc_create(
    name: &str,
    network: NetworkPolicy,
    cases: &[(&str, &str, &str)],
) -> Vec<(String, String)> {
    remove_sandbox(name).await;
    let daemon = TestDaemon::start(name).await;
    let mut client = daemon.client().await;
    let request = StartSandboxRequest {
        image: PYTHON_IMAGE.to_string(),
        network: Some(network),
        ..start_request(name)
    };
    start_and_wait(&mut client, request).await;
    let sb = records::get(name)
        .await
        .expect("failed to get the sandbox")
        .connect()
        .await
        .expect("failed to connect to the sandbox");

    let mut outputs = Vec::new();
    for (config, command, flags) in cases {
        let output = sb
            .exec_with("sh", |exec| {
                exec.args([
                    "-c",
                    RUNC_CREATE_SCRIPT,
                    "runc-create",
                    config,
                    command,
                    flags,
                ])
                .user("root")
                .stdin_bytes(RUNC_WRAPPER)
            })
            .await
            .expect("failed to run the wrapper");
        let stderr = String::from_utf8_lossy(output.stderr_bytes()).into_owned();
        assert!(output.status().success, "{stderr}");
        let stdout = String::from_utf8_lossy(output.stdout_bytes()).into_owned();
        outputs.push((stdout, stderr));
    }

    daemon.stop().await;
    remove_sandbox(name).await;

    outputs
}

/// The output for [`CONTAINER_CONFIG`] when the wrapper changed nothing.
fn unchanged_container(args: &str) -> [&str; 7] {
    [
        args,
        "PATH=/usr/bin",
        "CURL_CA_BUNDLE=/cacert.pem",
        "SSL_CERT_FILE=/link.pem",
        "REQUESTS_CA_BUNDLE=/missing.pem",
        "NODE_EXTRA_CA_CERTS=/escape.pem",
        "JAVA_TOOL_OPTIONS=-Xmx1g",
    ]
}

/// The output for [`CONTAINER_CONFIG`] created from an image with a system bundle when the
/// wrapper lets the container trust the CAs.
fn trusting_container(args: &str) -> Vec<String> {
    let bundle = "/etc/firebrick/ca-certificates.crt";
    let options = "rbind,ro,nosuid,nodev";
    vec![
        args.to_string(),
        "PATH=/usr/bin".to_string(),
        // The container's own bundle gets the CAs appended once, also through a symlink.
        "CURL_CA_BUNDLE=/cacert.pem".to_string(),
        "SSL_CERT_FILE=/link.pem".to_string(),
        // Files the container doesn't have, also through a symlink that climbs out of its root
        // filesystem to a file only the VM has, are replaced by Firebrick's bundle.
        format!("REQUESTS_CA_BUNDLE={bundle}"),
        format!("NODE_EXTRA_CA_CERTS={bundle}"),
        format!("JAVA_TOOL_OPTIONS=-Xmx1g {CONTAINER_STORE_OPTIONS}"),
        // Firebrick's bundle keeps the image's system CAs.
        format!("/tmp/bundle/firebrick-ca-0.pem {bundle} {options}"),
        "merged: SYSTEM CA".to_string(),
        format!("/tmp/bundle/firebrick-ca-1.pem /cacert.pem {options}"),
        "merged: IMAGE CA".to_string(),
        // Programs that ignore the variables, such as containerd that systemd starts in a kind
        // node, find the CAs in the certificate directory, where Go loads every file.
        format!("/tmp/bundle/firebrick-cas.pem /etc/ssl/certs/firebrick-cas.pem {options}"),
        "merged:".to_string(),
        format!("/etc/ssl/certs/java/firebrick.p12 /etc/firebrick/firebrick.p12 {options}"),
    ]
}

#[tokio::test]
async fn runc_wrapper_lets_containers_trust_the_tls_interception_ca() {
    let name: &str = &sandbox_name("runc-trust");
    let cases = [
        (CONTAINER_CONFIG, CREATE, "system"),
        ("not json", CREATE, ""),
        (OWN_STORE_CONFIG, "create -b=/tmp/bundle", "pki"),
        (VOLUME_CONFIG, "create -b /tmp/bundle", "nostore"),
        (CONTAINER_CONFIG, "start --bundle /tmp/bundle", ""),
        (CONTAINER_CONFIG, "run --bundle /tmp/bundle", "system"),
        (CONTAINER_CONFIG, "run -d --bundle /tmp/bundle", "system"),
        (CERT_DIR_MOUNT_CONFIG, CREATE, "system nostore"),
        (OWN_STORE_CONFIG, "create -b=/tmp/bundle", "pkionly"),
        (CERT_DIR_MOUNT_CONFIG, CREATE, "pki nostore"),
        (NODE_CONFIG, CREATE, "kind python"),
        (NODE_CONFIG, CREATE, "kind"),
        (NODE_CONFIG, "run --bundle /tmp/bundle", "kind python"),
    ];
    let outputs = runc_create(name, allow_policy(true, &["example.com"]), &cases).await;

    let bundle = "/etc/firebrick/ca-certificates.crt";
    let options = "rbind,ro,nosuid,nodev";
    let guest_bundle = format!("{bundle} {bundle} {options}");
    let store = format!("/etc/ssl/certs/java/firebrick.p12 /etc/firebrick/firebrick.p12 {options}");
    let trusting = trusting_container(&runc_args(CREATE));
    assert_eq!(lines_of(&outputs[0].0), trusting);
    assert_eq!(outputs[0].1, "");
    // A config it can't edit still reaches runc unchanged, with the reason on stderr.
    let create = runc_args(CREATE);
    assert_eq!(lines_of(&outputs[1].0), [create.as_str(), "not json"]);
    assert!(
        outputs[1]
            .1
            .starts_with("firebrick-runc: the container doesn't trust the host's root CAs and the TLS interception CA: "),
        "{}",
        outputs[1].1
    );
    // Without a system bundle in the image, Firebrick's bundle is the guest's, a trust store of
    // the container's own wins, and the CAs go in the directory a symlinked certificate
    // directory points at.
    let own_store = [
        runc_args("create -b=/tmp/bundle"),
        "JAVA_TOOL_OPTIONS=-Djavax.net.ssl.trustStore=/own.p12".to_string(),
        format!("SSL_CERT_FILE={bundle}"),
        format!("REQUESTS_CA_BUNDLE={bundle}"),
        format!("CURL_CA_BUNDLE={bundle}"),
        format!("NODE_EXTRA_CA_CERTS={bundle}"),
        guest_bundle.clone(),
        format!("/tmp/bundle/firebrick-cas.pem /etc/pki/tls/certs/firebrick-cas.pem {options}"),
        "merged:".to_string(),
        store,
    ];
    assert_eq!(lines_of(&outputs[2].0), own_store);
    // A bundle in a mount gets the CA appended, and without a Java trust store in the VM the
    // container gets no Java options.
    let volume = [
        runc_args("create -b /tmp/bundle"),
        "SSL_CERT_FILE=/certs/ca.pem".to_string(),
        format!("CURL_CA_BUNDLE={bundle}"),
        format!("REQUESTS_CA_BUNDLE={bundle}"),
        format!("NODE_EXTRA_CA_CERTS={bundle}"),
        "/tmp/volume /certs rbind".to_string(),
        guest_bundle,
        format!("/tmp/bundle/firebrick-ca-0.pem /certs/ca.pem {options}"),
        "merged: VOLUME CA".to_string(),
    ];
    assert_eq!(lines_of(&outputs[3].0), volume);
    // Other runc commands leave the config alone.
    let start = runc_args("start --bundle /tmp/bundle");
    assert_eq!(lines_of(&outputs[4].0), unchanged_container(&start));
    // A foreground `run`, as BuildKit runs build steps, gets the same edits except the file in
    // the certificate directory, which steps that rebuild it can't remove, passes on runc's exit
    // code and removes the mount points runc created before the step's layer is saved.
    let mut ran = trusting.clone();
    ran.retain(|line| !line.contains("firebrick-cas.pem") && line != "merged:");
    ran[0] = runc_args("run --bundle /tmp/bundle");
    ran.insert(1, "exit 3".to_string());
    assert_eq!(lines_of(&outputs[5].0), ran);
    // A detached container still uses them.
    assert_eq!(lines_of(&outputs[6].0).last(), Some(&"stubs left"));
    // A certificate directory in a mount gets no CAs, so runc doesn't create a file in the
    // mount's source.
    let mounted_dir = [
        runc_args(CREATE),
        format!("SSL_CERT_FILE={bundle}"),
        format!("REQUESTS_CA_BUNDLE={bundle}"),
        format!("CURL_CA_BUNDLE={bundle}"),
        format!("NODE_EXTRA_CA_CERTS={bundle}"),
        "/tmp/volume /etc/ssl/certs rbind".to_string(),
        format!("{bundle} {bundle} {options}"),
    ];
    assert_eq!(lines_of(&outputs[7].0), mounted_dir);
    // An image with only `/etc/pki/tls/certs` gets the CAs there.
    assert_eq!(lines_of(&outputs[8].0), own_store);
    // A mount over the symlink to the certificate directory covers the directory too.
    assert_eq!(lines_of(&outputs[9].0), mounted_dir);
    // A kind node runs its pods through the wrapper too: the directory with the node's own runc
    // is mounted where the wrapper runs it from before the wrapper covers it, and the node gets
    // copies of the CAs and the Java trust store at the paths of the VM, which outlive fbkd
    // replacing them. The host's root CAs depend on the host, so they are left out.
    let store_path = "/etc/ssl/certs/java/firebrick.p12";
    let kind_node = [
        runc_args(CREATE),
        format!("SSL_CERT_FILE={bundle}"),
        format!("REQUESTS_CA_BUNDLE={bundle}"),
        format!("CURL_CA_BUNDLE={bundle}"),
        format!("NODE_EXTRA_CA_CERTS={bundle}"),
        format!("JAVA_TOOL_OPTIONS={CONTAINER_STORE_OPTIONS}"),
        format!("{bundle} {bundle} {options}"),
        format!("{store_path} /etc/firebrick/firebrick.p12 {options}"),
        format!("/tmp/bundle/rootfs/usr/local/sbin /usr/lib/firebrick-runc {options}"),
        format!("/usr/local/sbin/firebrick-runc /usr/local/sbin/runc {options}"),
        format!("/tmp/bundle/firebrick-node-ca.pem /.msb/tls/ca.pem {options}"),
        "copy: same".to_string(),
        format!("/tmp/bundle/firebrick-node-firebrick.p12 {store_path} {options}"),
        "copy: same".to_string(),
    ];
    let all_lines = lines_of(&outputs[10].0);
    let host_cas = all_lines
        .iter()
        .position(|line| line.contains(" /.msb/tls/host-cas.pem "));
    let node_lines: Vec<&str> = all_lines
        .iter()
        .enumerate()
        .filter(|(i, _)| host_cas.is_none_or(|at| *i != at && *i != at + 1))
        .map(|(_, line)| *line)
        .collect();
    assert_eq!(node_lines, kind_node);
    // Without python3 in the node, or in a build step, the node's runc stays.
    for output in &outputs[11..] {
        assert!(!output.0.contains("/usr/local/sbin/runc"), "{}", output.0);
    }
}

#[tokio::test]
async fn runc_wrapper_lets_containers_trust_the_host_cas_without_tls_interception() {
    let name: &str = &sandbox_name("runc-plain");
    let network = allow_policy(false, &["example.com"]);
    let outputs = runc_create(name, network, &[(CONTAINER_CONFIG, CREATE, "system")]).await;

    assert_eq!(
        lines_of(&outputs[0].0),
        trusting_container(&runc_args(CREATE))
    );
    assert_eq!(outputs[0].1, "");
}

#[tokio::test]
async fn runc_wrapper_leaves_containers_alone_without_a_network() {
    let name: &str = &sandbox_name("runc-offline");
    let cases = [(CONTAINER_CONFIG, CREATE, "system nostore")];
    let outputs = runc_create(name, disabled_network(), &cases).await;

    assert_eq!(
        lines_of(&outputs[0].0),
        unchanged_container(&runc_args(CREATE))
    );
    assert_eq!(outputs[0].1, "");
}
