//! The status of sandboxes as microsandbox reports it, and listing them, retrying when a
//! sandbox disappears while microsandbox lists them.

use super::SandboxInfo;
use super::error::SandboxError;
use crate::records;
use microsandbox::MicrosandboxError;
use microsandbox::sandbox::{SandboxRecord, SandboxStatus};
use std::path::Path;
use std::time::Duration;
use tokio::time::{sleep, timeout};

/// How long the runtime of a running sandbox gets to report whether the sandbox is paused.
const PAUSE_STATE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait before asking the runtime of a sandbox again whether it's paused.
const PAUSE_STATE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// The action of an upgrade, for [`refuse_paused`].
pub(super) const UPGRADING: &str = "upgrading";

/// The action of a network change, for [`refuse_paused`].
pub(super) const UPDATING_NETWORK: &str = "updating its network rules";

/// Fails with `FailedPrecondition` when the sandbox is paused, because a recreated sandbox
/// can't be paused again. `action` names what the caller was about to do, such as
/// [`UPGRADING`].
pub(super) async fn refuse_paused(sb: &SandboxRecord, action: &str) -> Result<(), SandboxError> {
    if current_status(sb).await? != SandboxStatus::Paused {
        return Ok(());
    }

    Err(paused(sb.name(), action))
}

/// Returns the error for a paused sandbox that can't be changed. It tells the user to stop
/// the sandbox, because `fbk` has no resume command and can't start a paused sandbox.
fn paused(name: &str, action: &str) -> SandboxError {
    SandboxError::failed_precondition(format!("sandbox {name} is paused; stop it before {action}"))
}

/// Returns the sandbox with the name.
pub(super) async fn get_sandbox(name: &str) -> Result<SandboxRecord, SandboxError> {
    records::get(name).await.map_err(|err| match err {
        MicrosandboxError::SandboxNotFound(_) => {
            SandboxError::not_found("couldn't find specified sandbox")
        }
        err => {
            tracing::error!(error = ?err, "failed to get sandbox {name}");
            SandboxError::internal("failed to get sandbox")
        }
    })
}

/// Stops the sandbox gracefully, and kills it when it hasn't stopped within `timeout`.
pub async fn stop_or_kill(sb: &SandboxRecord, timeout: Duration) -> Result<(), MicrosandboxError> {
    match sb.stop_with_timeout(timeout).await {
        Err(MicrosandboxError::StopTimeout { .. }) => {
            tracing::warn!(
                "sandbox {} didn't stop within {timeout:?}; killing it",
                sb.name()
            );
            sb.kill().await
        }
        result => result,
    }
}

/// Returns the status of the sandbox, see [`observed_status`]. Fails when the runtime doesn't
/// report whether the sandbox is paused, instead of guessing.
pub(super) async fn current_status(sb: &SandboxRecord) -> Result<SandboxStatus, SandboxError> {
    observed_status(sb).await?.ok_or_else(|| {
        SandboxError::internal(format!(
            "the runtime of sandbox {} didn't report whether it's paused; try again, or stop \
             and start the sandbox",
            sb.name()
        ))
    })
}

/// Returns the status of the sandbox. microsandbox reports a paused sandbox as running when its
/// runtime doesn't say within 250 ms that it's paused, which happens on a busy host, so this
/// asks the runtime of a running sandbox again and waits up to [`PAUSE_STATE_TIMEOUT`]. Returns
/// `None` when the runtime doesn't answer in time.
async fn observed_status(sb: &SandboxRecord) -> Result<Option<SandboxStatus>, SandboxError> {
    match timeout(PAUSE_STATE_TIMEOUT, ask_pause_state(sb)).await {
        Ok(status) => status.map(Some),
        Err(_) => {
            tracing::error!(
                "the runtime of sandbox {} didn't report within {PAUSE_STATE_TIMEOUT:?} whether \
                 it's paused",
                sb.name()
            );
            Ok(None)
        }
    }
}

/// Returns the info of a listed sandbox, without a status when its runtime doesn't report
/// whether it's paused, or `None` when it was removed after it was listed.
pub(super) async fn listed_info(sb: &SandboxRecord) -> Result<Option<SandboxInfo>, SandboxError> {
    match observed_status(sb).await {
        Ok(status) => Ok(Some(SandboxInfo::of(sb, status))),
        Err(SandboxError::NotFound(_)) => {
            tracing::info!("sandbox {} was removed while listing it", sb.name());
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Asks the runtime of a running sandbox whether it's paused until it answers or the sandbox
/// stops. microsandbox closes its connection to the runtime when a request fails, and only
/// the next request opens a new one, so a failed request is retried. Each retry gets the
/// sandbox again, because it may have stopped, been removed or been replaced in the meantime,
/// and microsandbox refuses requests through the handle of a replaced sandbox.
async fn ask_pause_state(sb: &SandboxRecord) -> Result<SandboxStatus, SandboxError> {
    if let Some(status) = try_pause_state(sb).await {
        return Ok(status);
    }

    loop {
        sleep(PAUSE_STATE_RETRY_INTERVAL).await;

        if let Some(status) = try_pause_state(&get_sandbox(sb.name()).await?).await {
            return Ok(status);
        }
    }
}

/// Returns the status of the sandbox, asking its runtime once whether it's paused when
/// microsandbox reports it as running. Returns `None` when that request fails.
async fn try_pause_state(sb: &SandboxRecord) -> Option<SandboxStatus> {
    let status = sb.status_snapshot();

    if status != SandboxStatus::Running {
        return Some(status);
    }

    let name = sb.name();

    match sb.pause_state().await {
        Ok(state) if state.paused || state.recovery_required => Some(SandboxStatus::Paused),
        Ok(_) => Some(SandboxStatus::Running),
        // A runtime without a control endpoint, such as one whose control listener failed to
        // start, can't be paused either, because pausing goes through the same endpoint.
        Err(err @ MicrosandboxError::Runtime(_)) => {
            tracing::debug!("sandbox {name} runs without a pause control: {err}");
            Some(SandboxStatus::Running)
        }
        Err(err) => {
            tracing::debug!("failed to read the pause state of sandbox {name}: {err}");
            None
        }
    }
}

/// Whether microsandbox refuses to remove a sandbox with the status because it's still running.
pub(super) fn is_live(status: SandboxStatus) -> bool {
    matches!(
        status,
        SandboxStatus::Starting
            | SandboxStatus::Running
            | SandboxStatus::Draining
            | SandboxStatus::Paused
    )
}

/// Returns every sandbox, following the list cursor across pages. Fails when microsandbox
/// can't read one of them (see [`list_all`]), for callers that need every sandbox, such as
/// the SSH config or a secret change.
pub(super) async fn list_all_sandboxes() -> Result<Vec<SandboxRecord>, SandboxError> {
    list_readable_sandboxes().await?.complete()
}

/// Returns the sandboxes microsandbox can read, and the names of the ones it can't, for
/// callers that can do without the unreadable ones.
pub(super) async fn list_readable_sandboxes() -> Result<Listing<SandboxRecord>, SandboxError> {
    list_readable().await.map_err(|err| {
        tracing::error!(error = ?err, "failed to list sandboxes");
        SandboxError::internal("failed to list sandboxes")
    })
}

/// How often a listing starts over when a sandbox disappears while it runs.
const LIST_ATTEMPTS: u32 = 5;

/// The prefix of the names microsandbox gives the sandboxes it retains internally, which its
/// listing leaves out.
const RETAINED_PREFIX: &str = ".msb-retained-";

/// The sandboxes of a listing, and the names of the ones microsandbox couldn't read.
#[derive(Debug)]
pub(super) struct Listing<T> {
    /// The sandboxes microsandbox could read.
    pub sandboxes: Vec<T>,
    /// The names of the sandboxes microsandbox couldn't read.
    pub unreadable: Vec<String>,
}

impl<T> Listing<T> {
    /// Returns the sandboxes, or fails with `FailedPrecondition` naming the unreadable ones,
    /// because the caller needs every sandbox.
    pub(super) fn complete(self) -> Result<Vec<T>, SandboxError> {
        if self.unreadable.is_empty() {
            return Ok(self.sandboxes);
        }

        Err(SandboxError::failed_precondition(format!(
            "can't read sandbox {}; see the daemon log",
            self.unreadable.join(", ")
        )))
    }
}

/// Returns every sandbox in the microsandbox home that microsandbox can read, following the
/// list cursor across pages.
///
/// microsandbox reconciles each sandbox of a page with its runtime state after reading the
/// page, so a sandbox that another process removes in between fails the listing with
/// `SandboxNotFound`. The listing then starts over, up to [`LIST_ATTEMPTS`] times.
///
/// On Windows, a sandbox whose recorded PID now belongs to a process the user may not open
/// fails the whole listing with `PermissionDenied` (#352). The sandboxes are then read one by
/// one, leaving out and logging the ones that fail.
pub async fn list_all() -> Result<Vec<SandboxRecord>, MicrosandboxError> {
    Ok(list_readable().await?.sandboxes)
}

/// Lists the sandboxes like [`list_all`], and returns the names of the ones it left out.
async fn list_readable() -> Result<Listing<SandboxRecord>, MicrosandboxError> {
    list_or_get_each(
        || retry_while_not_found(list_pages),
        read_sandbox_names,
        |name| async move { records::get(&name).await },
    )
    .await
}

/// Reads the names of the sandboxes from microsandbox's sandboxes directory, on a blocking
/// thread.
async fn read_sandbox_names() -> Result<Vec<String>, MicrosandboxError> {
    let dir = microsandbox::config::config()?.sandboxes_dir();

    tokio::task::spawn_blocking(move || sandbox_names(&dir))
        .await
        .map_err(|err| MicrosandboxError::Runtime(format!("failed to read sandbox names: {err}")))?
        .map_err(MicrosandboxError::from)
}

/// Returns the sandboxes of `list`. When it fails because microsandbox may not check the
/// runtime of a sandbox (#352), gets each sandbox in `names` with `get` instead, skipping
/// the ones that were removed in the meantime and reporting the ones that fail. Fails with
/// the error of `list` on any other error, and when there are no names to read.
///
/// The steps are passed in so the tests can make the listing fail as it does on Windows.
async fn list_or_get_each<T, L, LFut, N, NFut, G, GFut>(
    list: L,
    names: N,
    get: G,
) -> Result<Listing<T>, MicrosandboxError>
where
    L: FnOnce() -> LFut,
    LFut: Future<Output = Result<Vec<T>, MicrosandboxError>>,
    N: FnOnce() -> NFut,
    NFut: Future<Output = Result<Vec<String>, MicrosandboxError>>,
    G: Fn(String) -> GFut,
    GFut: Future<Output = Result<T, MicrosandboxError>>,
{
    let list_err = match list().await {
        Ok(sandboxes) => {
            return Ok(Listing {
                sandboxes,
                unreadable: vec![],
            });
        }
        Err(err) if is_permission_denied(&err) => err,
        Err(err) => return Err(err),
    };
    tracing::warn!(error = ?list_err, "failed to list sandboxes; reading them one by one");

    match names().await {
        Ok(names) if !names.is_empty() => get_each(names, get).await,
        Ok(_) => Err(list_err),
        Err(err) => {
            tracing::error!(error = ?err, "failed to read the names of the sandboxes");
            Err(list_err)
        }
    }
}

/// Tells whether the error is the `PermissionDenied` microsandbox fails with when it may not
/// open the process with a sandbox's recorded PID.
fn is_permission_denied(err: &MicrosandboxError) -> bool {
    matches!(err, MicrosandboxError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Gets each sandbox in `names`, skipping the removed ones and reporting the ones that fail.
async fn get_each<T, G, GFut>(names: Vec<String>, get: G) -> Result<Listing<T>, MicrosandboxError>
where
    G: Fn(String) -> GFut,
    GFut: Future<Output = Result<T, MicrosandboxError>>,
{
    let mut listing = Listing {
        sandboxes: vec![],
        unreadable: vec![],
    };

    for name in names {
        match get(name.clone()).await {
            Ok(sandbox) => listing.sandboxes.push(sandbox),
            Err(MicrosandboxError::SandboxNotFound(_)) => {}
            Err(err) => {
                tracing::error!(
                    error = ?err,
                    "failed to read sandbox {name}; it's listed with an unknown status"
                );
                listing.unreadable.push(name);
            }
        }
    }

    Ok(listing)
}

/// Returns the names of the sandboxes with a directory in `sandboxes_dir`, sorted, without
/// the ones microsandbox retains internally, and logs the ones that aren't UTF-8.
fn sandbox_names(sandboxes_dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = vec![];

    for entry in std::fs::read_dir(sandboxes_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        match entry.file_name().into_string() {
            Ok(name) if name.starts_with(RETAINED_PREFIX) => {}
            Ok(name) => names.push(name),
            Err(name) => tracing::warn!("skipping sandbox directory {name:?}: not UTF-8"),
        }
    }

    names.sort();
    Ok(names)
}

/// Lists every page of sandboxes once.
async fn list_pages() -> Result<Vec<SandboxRecord>, MicrosandboxError> {
    let mut sandboxes = vec![];
    let mut next_cursor: Option<String> = None;

    loop {
        let (page, cursor) = records::list_with(|opt| match next_cursor.take() {
            Some(cursor) => opt.cursor(cursor),
            None => opt,
        })
        .await?;

        sandboxes.extend(page);

        if cursor.is_none() {
            break;
        }

        next_cursor = cursor;
    }

    Ok(sandboxes)
}

/// Runs the listing again while it fails because a sandbox disappeared during it, up to
/// [`LIST_ATTEMPTS`] times in total.
pub(super) async fn retry_while_not_found<T, F, Fut>(mut listing: F) -> Result<T, MicrosandboxError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, MicrosandboxError>>,
{
    let mut attempt = 1;

    loop {
        match listing().await {
            Err(MicrosandboxError::SandboxNotFound(name)) if attempt < LIST_ATTEMPTS => {
                tracing::debug!(
                    "sandbox {name} disappeared while listing sandboxes; listing again"
                );
                attempt += 1;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Returns a listing that fails with each error in turn, then succeeds, and counts its calls.
    fn listing_failing_with(
        errors: Vec<MicrosandboxError>,
    ) -> (
        Arc<std::sync::atomic::AtomicU32>,
        impl FnMut() -> std::future::Ready<Result<(), MicrosandboxError>>,
    ) {
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = calls.clone();
        let mut errors = errors.into_iter();
        let listing = move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(errors.next().map_or(Ok(()), Err))
        };

        (calls, listing)
    }

    #[test]
    fn paused_upgrade_tells_the_user_to_stop_the_sandbox() {
        assert_eq!(
            paused("demo", UPGRADING),
            SandboxError::FailedPrecondition(
                "sandbox demo is paused; stop it before upgrading".to_string()
            )
        );
    }

    #[test]
    fn paused_network_change_tells_the_user_to_stop_the_sandbox() {
        assert_eq!(
            paused("demo", UPDATING_NETWORK),
            SandboxError::FailedPrecondition(
                "sandbox demo is paused; stop it before updating its network rules".to_string()
            )
        );
    }

    fn not_found() -> MicrosandboxError {
        MicrosandboxError::SandboxNotFound("removed".into())
    }

    #[tokio::test]
    async fn listing_starts_over_when_a_sandbox_disappears_during_it() {
        let (calls, listing) = listing_failing_with(vec![not_found(), not_found()]);

        assert!(retry_while_not_found(listing).await.is_ok());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn listing_gives_up_after_the_last_attempt() {
        let errors = (0..LIST_ATTEMPTS).map(|_| not_found()).collect();
        let (calls, listing) = listing_failing_with(errors);

        assert!(matches!(
            retry_while_not_found(listing).await,
            Err(MicrosandboxError::SandboxNotFound(_))
        ));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            LIST_ATTEMPTS
        );
    }

    fn permission_denied() -> MicrosandboxError {
        std::io::Error::from(std::io::ErrorKind::PermissionDenied).into()
    }

    /// Gets the sandbox with the name, failing for `unreadable` and `removed`.
    fn get_by_name(name: String) -> std::future::Ready<Result<String, MicrosandboxError>> {
        std::future::ready(match name.as_str() {
            "unreadable" => Err(permission_denied()),
            "removed" => Err(not_found()),
            _ => Ok(name),
        })
    }

    /// Lists nothing, failing with `PermissionDenied` as microsandbox does on Windows (#352).
    fn denied_listing() -> std::future::Ready<Result<Vec<String>, MicrosandboxError>> {
        std::future::ready(Err(permission_denied()))
    }

    /// Returns the names, for the fallback of a failed listing.
    fn names_of(
        names: &[&str],
    ) -> impl FnOnce() -> std::future::Ready<Result<Vec<String>, MicrosandboxError>> {
        let names = names.iter().map(|name| name.to_string()).collect();
        move || std::future::ready(Ok(names))
    }

    /// Lists nothing, failing with another error than `PermissionDenied`.
    fn broken_listing() -> std::future::Ready<Result<Vec<String>, MicrosandboxError>> {
        std::future::ready(Err(MicrosandboxError::Runtime("broken".into())))
    }

    /// Fails the test: only a listing that fails with `PermissionDenied` needs the names.
    fn names_not_needed() -> std::future::Ready<Result<Vec<String>, MicrosandboxError>> {
        panic!("only a denied listing falls back to the names")
    }

    #[tokio::test]
    async fn listing_that_succeeds_doesnt_get_sandboxes_by_name() {
        let listing = list_or_get_each(
            || std::future::ready(Ok(vec!["listed".to_string()])),
            names_not_needed,
            get_by_name,
        )
        .await
        .unwrap();

        assert_eq!(listing.sandboxes, ["listed"]);
        assert_eq!(listing.unreadable, Vec::<String>::new());
    }

    #[tokio::test]
    async fn denied_listing_gets_each_sandbox_and_reports_the_unreadable_ones() {
        let listing = list_or_get_each(
            denied_listing,
            names_of(&["first", "unreadable", "removed", "last"]),
            get_by_name,
        )
        .await
        .unwrap();

        assert_eq!(listing.sandboxes, ["first", "last"]);
        assert_eq!(listing.unreadable, ["unreadable"]);
    }

    #[tokio::test]
    async fn listing_that_fails_otherwise_returns_its_error_without_getting_sandboxes() {
        let result = list_or_get_each(broken_listing, names_not_needed, get_by_name).await;

        assert!(matches!(result, Err(MicrosandboxError::Runtime(_))));
    }

    #[tokio::test]
    async fn denied_listing_returns_its_error_when_the_names_cant_be_read() {
        let result = list_or_get_each(
            denied_listing,
            || std::future::ready(Err(MicrosandboxError::Runtime("no home".into()))),
            get_by_name,
        )
        .await;

        assert!(matches!(result, Err(MicrosandboxError::Io(_))));
    }

    #[tokio::test]
    async fn denied_listing_returns_its_error_when_there_are_no_names() {
        let result = list_or_get_each(denied_listing, names_of(&[]), get_by_name).await;

        assert!(matches!(result, Err(MicrosandboxError::Io(_))));
    }

    #[test]
    fn complete_listing_returns_the_sandboxes() {
        let listing = Listing {
            sandboxes: vec!["first"],
            unreadable: vec![],
        };

        assert_eq!(listing.complete().unwrap(), ["first"]);
    }

    #[test]
    fn listing_with_unreadable_sandboxes_isnt_complete() {
        let listing = Listing {
            sandboxes: vec!["first"],
            unreadable: vec!["stale".to_string(), "other".to_string()],
        };

        assert!(matches!(
            listing.complete(),
            Err(SandboxError::FailedPrecondition(message)) if message.contains("stale, other")
        ));
    }

    #[test]
    fn sandbox_names_are_the_directories_except_retained_ones() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["beta", "alpha", ".msb-retained-1-alpha"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("stray-file"), "").unwrap();

        assert_eq!(sandbox_names(dir.path()).unwrap(), ["alpha", "beta"]);
    }

    #[test]
    fn sandbox_names_fail_without_a_sandboxes_directory() {
        let dir = tempfile::tempdir().unwrap();

        assert!(sandbox_names(&dir.path().join("sandboxes")).is_err());
    }

    #[tokio::test]
    async fn listing_returns_other_errors_without_retrying() {
        let error = MicrosandboxError::Runtime("broken".into());
        let (calls, listing) = listing_failing_with(vec![error]);

        assert!(matches!(
            retry_while_not_found(listing).await,
            Err(MicrosandboxError::Runtime(_))
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
