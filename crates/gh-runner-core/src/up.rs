//! `gh-runner up`: clean up leftovers, list the repositories to serve, then admit runners for
//! their queued jobs until stopped.

use crate::admission::{Admission, Confirmation, RunnerId};
use crate::config::{RepositoryName, Size};
use crate::demand::{self, Job, RepositoryDemand};
use crate::error_chain;
use crate::github::{
    GitHub, GitHubError, ListedRepository, ListedRunner, Listing, PageCache, Repository,
    RepositoryId,
};
use crate::package::Packages;
use crate::provider::BoxFuture;
#[cfg(unix)]
use crate::ps;
use crate::records::{self, Records, RecordsError, RegistrationRecord};
use crate::report::Reporter;
use crate::runner::{
    self, Context, Event, LEFT_REGISTRATION_INTERVAL, Providers, Question, QuestionKind, Stop,
    VmDeletion,
};
use crate::scope::{CONFIRM_INTERVAL, Counted, Held, Next, STALE_LISTING, Scope};
use crate::selection::{Selection, SelectionError, Serving};
use crate::ssh::{Ssh, SshError};
use crate::status::{LabelQueue, Phase, PhaseChange, Stage, Status, VmStatus, age};
use std::collections::HashMap;
use std::future::Future;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time::Instant;

/// A reason `gh-runner up` stopped with an error.
#[derive(Debug, thiserror::Error)]
pub enum UpError {
    /// A repository that a runner kind without consent serves, holds or names exactly is
    /// public, at startup or since.
    #[error(
        "{repository} is public, and a runner that does not list its id {id} in \
         `public_repositories` names, serves or holds it; pull requests from forks could run \
         code on this machine"
    )]
    PublicRepository {
        /// The public repository.
        repository: RepositoryName,
        /// Its id, which `public_repositories` takes.
        id: u64,
    },
    /// A repository named exactly, by a pattern or `--repo`, or one with runners, is missing
    /// from the repositories the `gh` login can see, or is not private, or the login does not
    /// administer it.
    #[error("{repository} is not a private repository that the `gh` login administers")]
    IneligibleRepository {
        /// The repository.
        repository: RepositoryName,
    },
    /// No listing of the repositories completed for a while, during which runners existed,
    /// so a repository could have turned public unnoticed.
    #[error(
        "listing the repositories of the `gh` login failed for {} minutes while runners existed",
        STALE_LISTING.as_secs() / 60
    )]
    StaleListing,
    /// A runner kind that may serve the repository `--repo` names does not fit the budgets.
    #[error(transparent)]
    Selection(#[from] SelectionError),
    /// A GitHub request failed during startup.
    #[error(transparent)]
    GitHub(#[from] GitHubError),
    /// The data directory, its lock, or the cleanup records failed.
    #[error(transparent)]
    Records(#[from] RecordsError),
    /// The SSH key pair could not be generated.
    #[error("failed to prepare the SSH key")]
    Ssh(#[from] SshError),
    /// The signal handlers could not be installed.
    #[error("failed to listen for interrupts")]
    Signals(#[source] std::io::Error),
    /// The socket of `gh-runner ps` could not be bound, so nothing is admitted.
    #[error("failed to listen for `gh-runner ps` on {path}")]
    Endpoint {
        /// The socket.
        path: std::path::PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// The directory for runner logs could not be created.
    #[error("failed to create {path}")]
    Logs {
        /// The directory.
        path: std::path::PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// VMs an earlier run left behind could not be deleted, so nothing is admitted.
    #[error(
        // thiserror takes a plain format string, so `indoc!` cannot write it.
        // ast-grep-ignore: rust-multiline-string-needs-indoc
        "VMs an earlier run left behind could not be deleted; delete them, then start again:\n{vms}"
    )]
    UndeletedVms {
        /// One line per VM, naming its provider, name and location.
        vms: String,
    },
    /// The cleanup of what an earlier run left did not finish within
    /// [`STARTUP_CLEANUP_BUDGET`], so nothing is admitted.
    #[error(
        "the cleanup of what an earlier run left did not finish within {}, so nothing was admitted",
        age(STARTUP_CLEANUP_BUDGET.as_secs())
    )]
    CleanupTimedOut,
    /// Some VMs or registrations could not be deleted; the next start tries again.
    #[error("{count} VMs or runner registrations could not be cleaned up; the next start retries")]
    Leftovers {
        /// The number of records left.
        count: usize,
    },
}

/// How long a shutdown waits for the runner tasks, including its last attempts to delete VMs,
/// before it cancels the tasks still running.
const DRAIN_BUDGET: Duration = Duration::from_mins(2);

/// How long a shutdown keeps trying to delete VMs and runner registrations once every runner
/// task has ended or was cancelled.
const FINAL_CLEANUP_BUDGET: Duration = Duration::from_mins(1);

/// How long the cleanup of what an earlier run left may take at startup, as a hung provider
/// command or GitHub request must not keep `up` from ending.
const STARTUP_CLEANUP_BUDGET: Duration = Duration::from_mins(2);

/// The time between two listings of the repositories.
const LISTING_INTERVAL: Duration = Duration::from_secs(30);

/// How long to wait between two tries to delete the remaining registrations from a stop on.
const REGISTRATION_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Prints each runner kind left out, then each one this run starts runners for, with its label
/// and VM, and the public repositories it may serve.
fn print_runner_kinds(selection: &Selection, reporter: &Reporter) {
    for skipped in selection.skipped() {
        reporter.detail(format!("skipped: {skipped}"));
    }
    for kind in selection.kinds() {
        reporter.detail(format!(
            "runs-on: {}  ({} image {}, {} CPUs, {} memory)",
            kind.label, kind.provider, kind.image, kind.cpus, kind.memory
        ));
        if !kind.public_repositories.is_empty() {
            let ids: Vec<String> = kind
                .public_repositories
                .iter()
                .map(u64::to_string)
                .collect();
            reporter.print(format!(
                "runs-on: {} may serve the public repositories {}; a pull request from a fork \
                 can run code in its VMs",
                kind.label,
                ids.join(", ")
            ));
        }
    }
}

/// Runs `gh-runner up` for the runner kinds of `selection` until SIGINT or SIGTERM, then
/// deletes every VM and registration.
///
/// It listens for interrupts first, then takes the GitHub token from `gh auth token`, or else
/// `env_token`, the value of `GH_TOKEN`.
/// It takes the locks that keep a second `up` on its data directory or of this user away,
/// deletes whatever an earlier run left behind within [`STARTUP_CLEANUP_BUDGET`], and lists
/// the repositories the `gh` login can see before admitting runners: every exactly named
/// repository must be private and administered by the login, and so must the one `--repo`
/// names, whose id it then serves alone.
/// The safety rule checks the registrations an earlier run left against the whole config,
/// whatever kinds `selection` starts.
/// From the start until it returns, it prints its messages through `reporter`, publishes its
/// status there, and on Unix serves both to `gh-runner ps`.
/// The safety rule of [`Scope::check`] stops it as an interrupt does, for example when a
/// repository it serves turns public.
/// A stop during the token lookup, the startup cleanup or the startup listing admits nothing.
/// From the stop on, `up` alone deletes the runner registrations, alongside the drain.
/// Runner tasks still running [`DRAIN_BUDGET`] after the stop began are cancelled, and the
/// cleanup after the drain deletes their VMs and registrations too.
/// The first interrupt only stops it, also after the safety rule stopped it, and the second
/// exits the process at once and leaves the cleanup to the next start.
///
/// # Errors
///
/// Returns [`UpError::UndeletedVms`] when VMs an earlier run left behind cannot be deleted,
/// [`UpError::CleanupTimedOut`] or [`UpError::Leftovers`] when that cleanup does not finish
/// within its budget, [`UpError::PublicRepository`], [`UpError::IneligibleRepository`] or
/// [`UpError::StaleListing`] when the safety rule stops it, [`UpError::Endpoint`] when the
/// socket of `gh-runner ps` cannot be bound, after that cleanup, [`UpError::Leftovers`] when
/// some VMs or registrations could not be deleted at the end, and the other variants when
/// startup fails.
pub async fn up(
    selection: Selection,
    providers: Providers,
    env_token: Option<String>,
    reporter: Arc<Reporter>,
) -> Result<(), UpError> {
    // Listening comes before the token lookup, so an interrupt drops the lookup, which kills
    // `gh`.
    let shutdown = watch::Sender::new(Stop::None);
    watch_signals(shutdown.clone())?;
    reporter.publish(Status {
        stage: Stage::Starting,
        host: host_name(),
        cpu_budget: u64::from(selection.config().cpu_budget.get()),
        memory_budget: selection.config().memory_budget,
        skipped: selection.skipped().to_vec(),
        ..Status::default()
    });
    let token = runner::until_shutdown(&mut shutdown.subscribe(), crate::github::token(env_token))
        .await
        .transpose()?;
    let Some(token) = token else {
        return Ok(());
    };
    let data_directory = records::data_directory()?;
    #[cfg(unix)]
    let runtime_directory = records::runtime_directory()?;
    run(
        selection,
        providers,
        token,
        reporter,
        &shutdown,
        &data_directory,
        #[cfg(unix)]
        &runtime_directory,
    )
    .await
}

/// Runs `up` once it has its token, until `shutdown` is set, with its files in
/// `data_directory` and, on Unix, its lock and socket in `runtime_directory`.
async fn run(
    selection: Selection,
    providers: Providers,
    token: String,
    reporter: Arc<Reporter>,
    shutdown: &watch::Sender<Stop>,
    data_directory: &Path,
    #[cfg(unix)] runtime_directory: &Path,
) -> Result<(), UpError> {
    // Startup
    // Each lock sits beside what it guards: the data directory's the cleanup records, the
    // runtime directory's the socket of `gh-runner ps`, which it replaces when stale.
    let _records_lock = records::lock(data_directory)?;
    #[cfg(unix)]
    let _runtime_lock = records::lock_runtime(runtime_directory)?;
    #[cfg(unix)]
    let endpoint = ps::serve(runtime_directory, &reporter).map_err(|source| UpError::Endpoint {
        path: ps::socket(runtime_directory),
        source,
    });
    let logs = data_directory.join("logs");
    std::fs::create_dir_all(&logs).map_err(|source| UpError::Logs {
        path: logs.clone(),
        source,
    })?;
    // The key's lock can wait for an `image build` that writes the key, which must not hold up
    // the runtime that also takes the interrupts.
    let ssh = tokio::task::spawn_blocking({
        let data_directory = data_directory.to_owned();
        move || Ssh::prepare(&data_directory)
    })
    .await
    .unwrap_or_else(|err| std::panic::resume_unwind(err.into_panic()))?;
    let context = Arc::new(Context {
        providers,
        github: GitHub::new(token)?,
        records: Records::load(data_directory)?,
        ssh,
        packages: Packages::new(data_directory),
        host: host_name(),
        logs,
        selection,
        reporter,
        refusals: parking_lot::Mutex::default(),
    });
    context.reporter.detail(format!(
        "guest images authorize the SSH key {}",
        context.ssh.public_key_path().display()
    ));

    // A socket that cannot be bound keeps `up` from admitting anything, but not from the
    // cleanup a crash left, which would otherwise never run while the socket's path stays
    // unusable.
    let mut pending = match clean_up_at_start(&context, shutdown).await {
        ControlFlow::Continue(pending) => pending,
        ControlFlow::Break(stopped) => return stopped,
    };
    #[cfg(unix)]
    let _endpoint = endpoint?;
    publish(&context, Stage::Starting, Vec::new());

    print_runner_kinds(&context.selection, &context.reporter);
    // The repositories to serve, listed after the cleanup, so the records it left count as
    // runners for the safety rule.
    let held: Vec<Held> = context
        .records
        .registrations()
        .iter()
        .map(|registration| Held::record(context.selection.config(), registration))
        .collect();
    // Startup holds no runners yet, so the whole listing is checked at its end.
    let listing = runner::until_shutdown(
        &mut shutdown.subscribe(),
        context.github.list_repositories(|_| {}),
    )
    .await;
    let stopped = if let Some(listing) = listing
        && *shutdown.borrow() == Stop::None
    {
        let Serving { kinds, pinned } = context.selection.serve(&listing, &context.reporter)?;
        let mut scope = Scope::new(kinds, pinned, &context.reporter, Instant::now());
        scope.apply(&listing, &held, Instant::now())?;
        if let Some(err) = listing.error {
            return Err(err.into());
        }
        scope.check_exact()?;
        context
            .reporter
            .detail("waiting for queued jobs; press Ctrl-C to stop");
        let admission = admit_until_shutdown(&context, shutdown, scope);
        let stopped = clean_up_from_stop(&context, shutdown, admission).await;
        pending = stopped.pending;
        stopped.reason
    } else {
        Ok(())
    };

    report_leftovers(&context, &pending, stopped)
}

/// Reports each VM and registration left, and returns `stopped`, the reason `up` stopped,
/// unless something is left.
///
/// The VMs `pending` names were not found by the latest cleanup, and their records stay only
/// as their launch may still create them, so they do not count as left.
/// A reason other than an interrupt was reported when `up` stopped, so it comes before the
/// reports of what is left.
fn report_leftovers(
    context: &Context,
    pending: &[String],
    stopped: Result<(), UpError>,
) -> Result<(), UpError> {
    let mut vms = context.records.vms();
    vms.retain(|vm| !pending.contains(&vm.name));
    let registrations = context.records.registrations();
    for vm in &vms {
        context.reporter.eprint(format!(
            "not cleaned up: {} VM {}; the next start retries",
            vm.provider, vm.name
        ));
    }
    for registration in &registrations {
        context.reporter.eprint(format!(
            "not cleaned up: runner registration {} in {}; the next start retries",
            registration.name, registration.repository.name
        ));
    }
    let count = vms.len() + registrations.len();
    if count == 0 {
        stopped
    } else {
        Err(UpError::Leftovers { count })
    }
}

/// Runs [`delete_leftovers`] within [`STARTUP_CLEANUP_BUDGET`] and until a shutdown, and
/// returns the names of the VMs it did not find whose launch may still create them, or the
/// result of `up` when the cleanup stops it.
///
/// The budget and an interrupt drop the cleanup, which is safe, as a record goes only once its
/// VM is gone; `up` then reports what is recorded.
async fn clean_up_at_start(
    context: &Context,
    shutdown: &watch::Sender<Stop>,
) -> ControlFlow<Result<(), UpError>, Vec<String>> {
    let mut pending = Vec::new();
    let cleanup = tokio::time::timeout(
        STARTUP_CLEANUP_BUDGET,
        delete_leftovers(context, &mut pending),
    );
    let cleaned = runner::until_shutdown(&mut shutdown.subscribe(), cleanup).await;
    match cleaned {
        Some(Ok(Ok(()))) => ControlFlow::Continue(pending),
        Some(Ok(Err(err))) => ControlFlow::Break(Err(err)),
        // The budget is spent
        Some(Err(_)) => {
            let err = UpError::CleanupTimedOut;
            context.reporter.eprint(err.to_string());
            ControlFlow::Break(report_leftovers(context, &pending, Err(err)))
        }
        // An interrupt
        None => ControlFlow::Break(report_leftovers(context, &pending, Ok(()))),
    }
}

/// Deletes the VMs and registrations an earlier run left behind, whatever the repositories'
/// visibility, and adds to `pending` the names of the VMs it did not find whose launch may
/// still create them.
///
/// # Errors
///
/// Returns [`UpError::UndeletedVms`] when a VM may still be there: it would hold CPUs and
/// memory the budgets do not know about, so nothing may start.
/// A VM in `pending` is not there, and does not count.
async fn delete_leftovers(context: &Context, pending: &mut Vec<String>) -> Result<(), UpError> {
    let started = Instant::now();
    let show_progress = || {
        publish(
            context,
            Stage::CleaningUpLeftovers,
            recorded_vms(context, Phase::Removing, started),
        );
    };
    let registrations = context.records.registrations();
    if !context.records.vms().is_empty() || !registrations.is_empty() {
        show_progress();
    }
    // The VMs go first, so a 404 for the registration of a deleted VM drops its record.
    delete_vms(context, pending, &show_progress).await;
    for registration in registrations {
        if let Err(reason) =
            runner::resolve_registration(context, &registration, runner::unix_now()).await
        {
            context.reporter.vm_eprint(&registration.name, reason);
        }
        show_progress();
    }
    let undeleted: Vec<String> = context
        .records
        .vms()
        .into_iter()
        .filter(|vm| !pending.contains(&vm.name))
        .map(|vm| {
            let location = vm
                .location
                .as_deref()
                .map(|location| format!(" in {location}"))
                .unwrap_or_default();
            format!("  {} VM {}{location}", vm.provider, vm.name)
        })
        .collect();
    if undeleted.is_empty() {
        Ok(())
    } else {
        Err(UpError::UndeletedVms {
            vms: undeleted.join("\n"),
        })
    }
}

/// Tries once to delete each recorded VM, calling `show_progress` after each, and adds to
/// `pending` the name of each VM it did not find whose launch may still create it.
///
/// No runner task may run meanwhile, as it owns its VM's record.
async fn delete_vms(context: &Context, pending: &mut Vec<String>, show_progress: &impl Fn()) {
    for vm in context.records.vms() {
        match runner::delete_vm(context, &vm).await {
            VmDeletion::Gone => {}
            VmDeletion::Pending => pending.push(vm.name),
            VmDeletion::Failed(reason) => context
                .reporter
                .vm_eprint(&vm.name, format!("deleting the VM failed: {reason}")),
        }
        show_progress();
    }
}

/// How `up` ended once it served: why it stopped, and the VMs the cleanup after the drain did
/// not find whose launch may still create them.
struct Stopped {
    /// The safety rule's error, or `Ok` after an interrupt.
    reason: Result<(), UpError>,
    pending: Vec<String>,
}

/// Runs `admission`, the admission loop with its drain, and cleans up from the stop on.
///
/// From the stop on, `up` alone deletes registrations, each in a loop of its own that this polls
/// alongside the drain and through the cleanup after it.
/// That cleanup also deletes every VM still recorded, those of cancelled runners included, and
/// ends within [`FINAL_CLEANUP_BUDGET`], once nothing is left to try.
async fn clean_up_from_stop(
    context: &Context,
    shutdown: &watch::Sender<Stop>,
    admission: impl Future<Output = Result<(), UpError>>,
) -> Stopped {
    // The loop of each registration `up` deletes, by the name of its runner
    let mut settling = HashMap::new();
    let mut stop = shutdown.subscribe();
    // Once none is left, the drain stops looking; the cleanup after it looks again.
    let mut swept = false;
    tokio::pin!(admission);
    let reason = loop {
        tokio::select! {
            reason = &mut admission => break reason,
            more = async {
                runner::stopping(&mut stop).await;
                settle_next(context, &mut settling).await
            }, if !swept => swept = !more,
        }
    };

    // Admission has ended, so a VM still recorded failed to delete or was abandoned.
    let began = Instant::now();
    let show_progress = || {
        let left = context.records.registration_count();
        publish(
            context,
            Stage::CleaningUpRegistrations { left },
            recorded_vms(context, Phase::NotDeleted, began),
        );
    };
    show_progress();
    let mut pending = Vec::new();
    let registrations = async {
        loop {
            let more = settle_next(context, &mut settling).await;
            show_progress();
            if !more {
                return;
            }
        }
    };
    let cleanup = async {
        tokio::join!(
            delete_vms(context, &mut pending, &show_progress),
            registrations
        )
    };
    // The caller reports what is left once the budget is spent.
    tokio::time::timeout(FINAL_CLEANUP_BUDGET, cleanup)
        .await
        .ok();
    Stopped { reason, pending }
}

/// Publishes the status of `stage`, a stage without admission, with `vms` as its VMs.
fn publish(context: &Context, stage: Stage, vms: Vec<VmStatus>) {
    context.reporter.publish(Status {
        stage,
        host: context.host.clone(),
        vms,
        reserved_cpus: 0,
        cpu_budget: u64::from(context.selection.config().cpu_budget.get()),
        reserved_memory: Size::default(),
        memory_budget: context.selection.config().memory_budget,
        queue: Vec::new(),
        rate_limit: context.github.rate_limit_status(),
        skipped: context.selection.skipped().to_vec(),
    });
}

/// Returns this machine's name, empty when it has none.
fn host_name() -> String {
    sysinfo::System::host_name().unwrap_or_default()
}

/// Returns the VMs the records name, outside admission, in `phase` since `since`, the start of
/// their cleanup, for the status.
fn recorded_vms(context: &Context, phase: Phase, since: Instant) -> Vec<VmStatus> {
    context
        .records
        .vms()
        .into_iter()
        .map(|vm| VmStatus {
            name: vm.name,
            repository: None,
            label: None,
            phase,
            phases: vec![PhaseChange { phase, at: since }],
            job: None,
            job_end: None,
        })
        .collect()
}

/// Polls the registration loops in `settling`, by the names of their runners, until one of
/// them ends, and returns whether any is left.
///
/// Each poll first gives every registration recorded since a loop of its own, so one recorded
/// during the drain is deleted too.
async fn settle_next<'a>(
    context: &'a Context,
    settling: &mut HashMap<String, BoxFuture<'a, ()>>,
) -> bool {
    std::future::poll_fn(|cx| {
        for registration in context.records.registrations() {
            settling
                .entry(registration.name)
                .or_insert_with_key(|name| {
                    let name = name.clone();
                    Box::pin(async move {
                        runner::resolve_until_gone(context, &name, REGISTRATION_RETRY_INTERVAL)
                            .await;
                    })
                });
        }
        let looping = settling.len();
        settling.retain(|_, settled| settled.as_mut().poll(cx).is_pending());
        if settling.len() < looping || settling.is_empty() {
            Poll::Ready(!settling.is_empty())
        } else {
            Poll::Pending
        }
    })
    .await
}

/// A finished demand read: the active jobs of a served repository, and the `ETag`s the read
/// leaves.
struct JobsRead {
    repository: RepositoryId,
    /// When the read started; it answers the questions asked until then.
    started: Instant,
    jobs: Result<Vec<Job>, GitHubError>,
    /// The repository as GitHub described it right after its jobs were read, fetched only when
    /// a runner of it waited to register as the read started and the jobs were read.
    row: Option<Result<ListedRepository, GitHubError>>,
    /// The repository's runners, read before its row when a runner of it waited to register
    /// and the config lets it wait for other machines' idle runners, unless the rate limit
    /// could not spare the request or the read did not finish in time.
    runners: Option<Result<Vec<ListedRunner>, GitHubError>>,
    cache: PageCache,
}

/// A demand read in flight and the repository it reads, by id and by the name it reads under.
struct Reading<'a> {
    repository: Repository,
    read: BoxFuture<'a, JobsRead>,
}

/// Returns whether a demand read met a rate-limit backoff in its `jobs`, its `row` or its
/// `runners`, the latter also when GitHub throttled that read itself.
fn met_backoff(
    jobs: &Result<Vec<Job>, GitHubError>,
    row: Option<&Result<ListedRepository, GitHubError>>,
    runners: Option<&Result<Vec<ListedRunner>, GitHubError>>,
) -> bool {
    matches!(jobs, Err(GitHubError::DemandBackoff))
        || matches!(row, Some(Err(GitHubError::DemandBackoff)))
        || matches!(
            runners,
            Some(Err(
                GitHubError::DemandBackoff | GitHubError::RateLimited { .. }
            ))
        )
}

/// Returns the labels of other machines' idle runners in `runners`, a repository's runner
/// list, if it was read.
///
/// A list that could not be read shows no other machine's runner, so the runners that wait to
/// register do so as without the setting.
fn idle_peers(
    context: &Context,
    runners: Option<Result<Vec<ListedRunner>, GitHubError>>,
) -> Vec<String> {
    let Some(Ok(runners)) = runners else {
        return Vec::new();
    };
    let own = context
        .records
        .registrations()
        .into_iter()
        .map(|registration| registration.name)
        .collect();
    demand::idle_peer_labels(&runners, &own)
}

/// Awaits the demand read in `reading`, or forever while there is none.
async fn finish(reading: &mut Option<Reading<'_>>) -> JobsRead {
    match reading {
        Some(reading) => (&mut reading.read).await,
        None => std::future::pending().await,
    }
}

/// Lists the repositories every [`LISTING_INTERVAL`] and sends each listing to the admission
/// loop, until a shutdown.
async fn discover(
    context: Arc<Context>,
    events: mpsc::UnboundedSender<Event>,
    mut shutdown: watch::Receiver<Stop>,
) {
    let mut failing = false;
    loop {
        let listing = runner::until_shutdown(&mut shutdown, async {
            tokio::time::sleep(LISTING_INTERVAL).await;
            // The public rows of each page are checked as it arrives, so a stalled later page
            // never delays the stop for a repository that turned public.
            context
                .github
                .list_repositories(|rows| {
                    let public: Vec<_> =
                        rows.iter().filter(|row| row.is_public()).cloned().collect();
                    if !public.is_empty() {
                        runner::notify(&context.reporter, &events, Event::Checked { rows: public });
                    }
                })
                .await
        })
        .await;
        let Some(listing) = listing else {
            return;
        };
        match &listing.error {
            Some(err) if !failing => context.reporter.eprint(format!(
                "listing the repositories failed, trying again every {} seconds: {}",
                LISTING_INTERVAL.as_secs(),
                error_chain(err)
            )),
            _ => {}
        }
        failing = listing.error.is_some();
        runner::notify(&context.reporter, &events, Event::Listed(listing));
    }
}

/// Tries the registrations the startup cleanup left again until they are gone or a shutdown
/// begins.
///
/// GitHub refuses to delete a runner it still counts busy, as it does for about 10 minutes after
/// its VM died.
fn retry_leftover_registrations(context: &Arc<Context>, shutdown: &watch::Sender<Stop>) {
    for RegistrationRecord { name, .. } in context.records.registrations() {
        let context = Arc::clone(context);
        let mut shutdown = shutdown.subscribe();
        tokio::spawn(async move {
            let retries = async {
                // The cleanup tried it just now.
                tokio::time::sleep(LEFT_REGISTRATION_INTERVAL).await;
                runner::resolve_until_gone(&context, &name, LEFT_REGISTRATION_INTERVAL).await;
            };
            runner::until_shutdown(&mut shutdown, retries).await;
        });
    }
}

/// Lists the repositories in the background and runs the admission loop of [`admit`] until a
/// shutdown has stopped it.
async fn admit_until_shutdown(
    context: &Arc<Context>,
    shutdown: &watch::Sender<Stop>,
    scope: Scope<'_>,
) -> Result<(), UpError> {
    let (events_sender, events) = mpsc::unbounded_channel();
    tokio::spawn(discover(
        Arc::clone(context),
        events_sender.clone(),
        shutdown.subscribe(),
    ));
    retry_leftover_registrations(context, shutdown);
    admit(
        Admitter::new(context, shutdown, events_sender, scope),
        events,
    )
    .await
}

/// The admission loop: takes each listing, reads the demand of one served repository at a
/// time, starts runners and answers their questions, until a shutdown or the safety rule
/// stops it, then drains until every task ended or [`DRAIN_BUDGET`] is spent.
///
/// A reservation is freed only when its VM is known to be gone.
/// When the safety rule fails, the loop sets `shutdown` and returns its error once it drained.
/// The tasks still running at the drain deadline are cancelled, and their VM and registration
/// records stay for the cleanup after the drain.
async fn admit(
    mut state: Admitter<'_>,
    mut events: mpsc::UnboundedReceiver<Event>,
) -> Result<(), UpError> {
    let reason = state.serve(&mut events).await;
    // The bound starts with the stop, before any output that could block.
    let deadline = Instant::now() + DRAIN_BUDGET;
    // No demand is read any more, so the status keeps the queue of the last reads.
    let queue = state.scope.queue();
    let mut runners = state.drain(&reason);
    while !runners.tasks.is_empty() {
        runners.publish(Stage::Stopping, queue.clone());
        tokio::select! {
            // The deadline wins over the events still queued.
            biased;
            () = tokio::time::sleep_until(deadline) => break,
            Some(event) = events.recv() => runners.follow(event),
            Some(joined) = runners.tasks.join_next_with_id() => runners.task_ended(joined),
        }
    }
    runners.abandon().await;
    reason
}

/// The runners admission started, which the admission loop follows while it serves and while
/// it drains.
struct Runners<'a> {
    context: &'a Arc<Context>,
    admission: Admission,
    tasks: JoinSet<()>,
    /// The reservation of each task still running.
    tracked: HashMap<tokio::task::Id, RunnerId>,
}

impl Runners<'_> {
    /// Publishes the status of `stage`: the reservations, `queue` as the served repositories'
    /// demand, and the rate limit.
    fn publish(&self, stage: Stage, queue: Vec<LabelQueue>) {
        let context = self.context;
        context.reporter.publish(Status {
            stage,
            host: context.host.clone(),
            vms: self.admission.vms(),
            reserved_cpus: self.admission.reserved_cpus(),
            cpu_budget: u64::from(context.selection.config().cpu_budget.get()),
            reserved_memory: self.admission.reserved_memory(),
            memory_budget: context.selection.config().memory_budget,
            queue,
            rate_limit: context.github.rate_limit_status(),
            skipped: context.selection.skipped().to_vec(),
        });
    }

    /// Applies a runner's report to its reservation, and drops any other event, as a runner
    /// reads a dropped reply as no.
    fn follow(&mut self, event: Event) {
        match event {
            Event::Phase { id, phase } => self.admission.set_phase(id, phase),
            Event::JobStarted { id, job, at } => self.admission.start_job(id, job, at),
            Event::JobEnded { id, text, at } => self.admission.end_job(id, text, at),
            Event::VmGone { id } => self.admission.release(id),
            Event::Ask(_) | Event::Checked { .. } | Event::Listed(_) => {}
        }
    }

    /// Forgets a runner task that ended.
    ///
    /// A task that failed reports nothing more, so its runner keeps its reservation and its
    /// repository held until `up` ends, and the cleanup after the drain deletes its VM.
    /// The reservation counts as not deleted, so it no longer covers a queued job.
    /// On a runtime with several threads, a phase the task reported just before it failed can
    /// arrive after this and make it count as pending again, which the CLI's single-threaded
    /// runtime rules out.
    fn task_ended(&mut self, joined: Result<(tokio::task::Id, ()), JoinError>) {
        match joined {
            Ok((task, ())) => {
                self.tracked.remove(&task);
            }
            Err(err) => {
                self.context
                    .reporter
                    .eprint(format!("a runner task failed: {err}"));
                if let Some(failed) = self.tracked.remove(&err.id()) {
                    self.admission.set_phase(failed, Phase::NotDeleted);
                }
            }
        }
    }

    /// Cancels the runner tasks still running once the drain ended, which only its deadline
    /// leaves.
    ///
    /// A task that ended by then counts as ended, although the loop did not take its result.
    async fn abandon(&mut self) {
        while let Some(joined) = self.tasks.try_join_next_with_id() {
            self.task_ended(joined);
        }
        if self.tasks.is_empty() {
            return;
        }
        let context = self.context;
        context.reporter.eprint(format!(
            "{} runner tasks did not finish within {}; cancelling them",
            self.tasks.len(),
            age(DRAIN_BUDGET.as_secs())
        ));
        self.tasks.shutdown().await;
        publish(
            context,
            Stage::Stopping,
            recorded_vms(context, Phase::NotDeleted, Instant::now()),
        );
    }
}

/// What the admission loop keeps while it serves, besides the channels it waits on.
struct Admitter<'a> {
    runners: Runners<'a>,
    shutdown: &'a watch::Sender<Stop>,
    events: mpsc::UnboundedSender<Event>,
    scope: Scope<'a>,
    /// The runners' questions, each answered by the first read of its repository that starts
    /// after it was asked.
    questions: Vec<Question>,
    /// The demand read in flight.
    reading: Option<Reading<'a>>,
    /// Whether demand reads pause for the rate limit.
    paused: bool,
}

impl<'a> Admitter<'a> {
    fn new(
        context: &'a Arc<Context>,
        shutdown: &'a watch::Sender<Stop>,
        events: mpsc::UnboundedSender<Event>,
        scope: Scope<'a>,
    ) -> Self {
        Self {
            runners: Runners {
                context,
                admission: Admission::new(context.selection.config()),
                tasks: JoinSet::new(),
                tracked: HashMap::new(),
            },
            shutdown,
            events,
            scope,
            questions: Vec::new(),
            reading: None,
            paused: false,
        }
    }

    /// Serves until a shutdown, or until the safety rule stops `up` with its error.
    async fn serve(&mut self, events: &mut mpsc::UnboundedReceiver<Event>) -> Result<(), UpError> {
        let mut shutdown_flag = self.shutdown.subscribe();
        loop {
            // Every change to what the status shows ends an iteration.
            self.runners.publish(Stage::Serving, self.scope.queue());
            let wake = self.start_read();
            let holding = self.holding();
            tokio::select! {
                // A shutdown wins over anything that is ready at the same time.
                biased;
                () = runner::stopping(&mut shutdown_flag) => return Ok(()),
                Some(event) = events.recv() => self.handle_event(event)?,
                Some(joined) = self.runners.tasks.join_next_with_id() => {
                    self.runners.task_ended(joined);
                }
                () = tokio::time::sleep_until(self.scope.stale_at()), if holding => {
                    // A runner's task may have dropped the last registration since.
                    self.scope.check_fresh(Instant::now(), self.holding())?;
                }
                () = tokio::time::sleep_until(wake.unwrap_or_else(Instant::now)),
                    if wake.is_some() => {}
                read = finish(&mut self.reading) => {
                    self.reading = None;
                    self.demand_read(read)?;
                }
            }
        }
    }

    /// Returns whether a runner is reserved or a registration is recorded.
    fn holding(&self) -> bool {
        !self.runners.admission.is_empty() || self.runners.context.records.registration_count() > 0
    }

    /// Starts the demand read [`Scope::next_read`] decides on while none is in flight, and
    /// returns when to decide again, if a read is to come.
    fn start_read(&mut self) -> Option<Instant> {
        if self.reading.is_some() {
            return None;
        }
        let context: &'a Context = self.runners.context;
        let resumes = context.github.demand_resumes_at();
        if resumes.is_some() != self.paused {
            self.paused = resumes.is_some();
            if self.paused {
                context.reporter.print(
                    "the GitHub rate limit is down to its reserve; reading no jobs until it resets",
                );
            } else {
                context
                    .reporter
                    .print("the GitHub rate limit has reset; reading jobs again");
            }
        }
        let now = Instant::now();
        let questions = &self.questions;
        let confirming = |repository| {
            questions.iter().any(|question| {
                question.repository == repository && matches!(question.kind, QuestionKind::Confirm)
            })
        };
        match self.scope.next_read(now, confirming, resumes) {
            Next::Read {
                repository,
                mut cache,
            } => {
                let confirming = confirming(repository.id);
                let peers = confirming && context.selection.config().other_runners_grace.is_some();
                let read = Box::pin({
                    let repository = repository.clone();
                    async move {
                        let jobs = context
                            .github
                            .active_jobs(&repository.name, &mut cache)
                            .await;
                        // The runner list is optional: it never takes the request the row
                        // needs above the reserve, and never holds the row back longer than
                        // a confirmation read's interval.
                        let runners =
                            if peers && jobs.is_ok() && context.github.spares_a_demand_request() {
                                tokio::time::timeout(
                                    CONFIRM_INTERVAL,
                                    context.github.demand_runners(repository.id),
                                )
                                .await
                                .ok()
                            } else {
                                None
                            };
                        // The row comes last, so a runner is confirmed with the freshest
                        // description of its repository.
                        let row = if confirming && jobs.is_ok() {
                            Some(context.github.repository(&repository.name).await)
                        } else {
                            None
                        };
                        JobsRead {
                            repository: repository.id,
                            started: now,
                            jobs,
                            row,
                            runners,
                            cache,
                        }
                    }
                });
                self.reading = Some(Reading { repository, read });
                None
            }
            Next::Wait(wake) => wake,
        }
    }

    /// Ends admission: raises `shutdown`, reports `reason` when the safety rule stopped `up`,
    /// and returns the runners alone for the drain, which can then admit or confirm none.
    ///
    /// A stop for the safety rule is raised before anything is printed, so no runner starts
    /// letting its job end in the meantime.
    fn drain(self, reason: &Result<(), UpError>) -> Runners<'a> {
        let context = self.runners.context;
        let stop = if reason.is_err() {
            Stop::Safety
        } else {
            Stop::Interrupt
        };
        runner::raise(self.shutdown, stop);
        if let Err(err) = reason {
            context.reporter.eprint(err.to_string());
        }
        context.reporter.print(
            "stopping: deleting every VM and runner registration; a second Ctrl-C exits at once",
        );
        // The read and the questions drop with the admitter: dropping the read cancels its
        // requests, which only read, and a runner reads a dropped reply as no.
        self.runners
    }

    /// Handles `event`, and returns the safety rule's error when it stops `up`.
    fn handle_event(&mut self, event: Event) -> Result<(), UpError> {
        match event {
            Event::Ask(question) if !self.scope.is_served(question.repository) => {
                answer(question.reply, false);
            }
            Event::Ask(question) => {
                // A runner that asks to register is ready and waits for its confirmation.
                if matches!(question.kind, QuestionKind::Confirm) {
                    self.runners
                        .admission
                        .set_phase(question.id, Phase::Confirming);
                }
                self.questions.push(question);
            }
            Event::Checked { rows } => return self.scope.check(&rows, false, &self.held()),
            Event::Listed(listing) => return self.listed(&listing),
            report => self.runners.follow(report),
        }
        Ok(())
    }

    /// Takes a listing: the safety rule checks it, and a complete one updates the served set.
    ///
    /// A change of the set drops the demand read in flight when its repository left or has
    /// another name now, and denies the questions of repositories that left.
    fn listed(&mut self, listing: &Listing) -> Result<(), UpError> {
        if self.scope.apply(listing, &self.held(), Instant::now())? {
            if let Some(reading) = &self.reading
                && !self.scope.serves(&reading.repository)
            {
                self.reading = None;
            }
            for question in self
                .questions
                .extract_if(.., |question| !self.scope.is_served(question.repository))
            {
                answer(question.reply, false);
            }
        }
        Ok(())
    }

    /// Takes a finished demand read, which answers the questions about its repository asked
    /// before it started, and returns the safety rule's error when the repository's row stops
    /// `up`.
    ///
    /// A complete read answers them and admits runners from the demand it read alone; a
    /// failed read denies them and admits nothing.
    /// A runner that waits to register is answered only by a read that also fetched the
    /// repository's row, or refused by one whose jobs could not be read.
    /// A read that met a rate-limit backoff, or during which one began, answers nothing and
    /// admits nothing, as its counts aged or would age before a runner acted on them; its
    /// questions wait for the next read, which the scheduler starts as usual.
    /// The runners that wait to register are answered first, so one that is refused no longer
    /// covers a job when an idle runner of the same read asks to retire.
    fn demand_read(&mut self, read: JobsRead) -> Result<(), UpError> {
        let JobsRead {
            repository,
            started,
            jobs,
            row,
            runners,
            cache,
        } = read;
        if let Some(Ok(row)) = &row {
            self.scope
                .check(std::slice::from_ref(row), false, &self.held())?;
        }
        if met_backoff(&jobs, row.as_ref(), runners.as_ref())
            || self.runners.context.github.backing_off()
        {
            self.scope.finish_read(repository, cache);
            return Ok(());
        }
        let mut answered: Vec<Question> = self
            .questions
            .extract_if(.., |question| {
                question.repository == repository
                    && question.asked <= started
                    && (row.is_some()
                        || jobs.is_err()
                        || matches!(question.kind, QuestionKind::MayRetire))
            })
            .collect();
        answered.sort_by_key(|question| matches!(question.kind, QuestionKind::MayRetire));
        let demand = match self.scope.finish_read(repository, cache) {
            // The repository left the served set while it was read.
            None => None,
            Some(served) => match jobs {
                Ok(jobs) => {
                    served.failing = false;
                    let demand = RepositoryDemand::new(
                        served.repository.clone(),
                        &jobs,
                        &served.labels,
                        &mut served.queued_since,
                    );
                    served.counted = Some(Counted::new(started, &demand));
                    Some(demand)
                }
                Err(err) => {
                    if !std::mem::replace(&mut served.failing, true) {
                        self.runners.context.reporter.eprint(format!(
                            "reading the jobs of {} failed, starting nothing for it until it reads cleanly: {}",
                            served.repository.name,
                            error_chain(&err)
                        ));
                    }
                    None
                }
            },
        };
        let Some(demand) = demand else {
            for question in answered {
                answer(question.reply, false);
            }
            return Ok(());
        };
        let row = match row {
            Some(Ok(row)) => Some(row),
            Some(Err(err)) => {
                self.runners.context.reporter.eprint(format!(
                    "reading {} to register its runners failed: {}",
                    demand.repository.name,
                    error_chain(&err)
                ));
                None
            }
            None => None,
        };
        let context = self.runners.context;
        let config = context.selection.config();
        let idle_peers = idle_peers(context, runners);
        for question in answered {
            let value = match question.kind {
                QuestionKind::Confirm => {
                    match self.runners.admission.confirm(
                        question.id,
                        &demand,
                        row.as_ref(),
                        &idle_peers,
                        config,
                    ) {
                        Confirmation::Register => true,
                        Confirmation::Leave => false,
                        // Asked again, so the next read answers it.
                        Confirmation::Wait => {
                            self.questions.push(question);
                            continue;
                        }
                    }
                }
                QuestionKind::MayRetire => self.runners.admission.may_retire(question.id, &demand),
            };
            answer(question.reply, value);
        }
        self.spawn_admitted(&demand);
        Ok(())
    }

    /// Starts a runner task for every runner the admission admits for `demand`.
    fn spawn_admitted(&mut self, demand: &RepositoryDemand) {
        let context = self.runners.context;
        for admitted in self
            .runners
            .admission
            .admit(demand, self.scope.kinds(), &context.host)
        {
            let id = admitted.id;
            let task = self.runners.tasks.spawn({
                let context = Arc::clone(context);
                let events = self.events.clone();
                let shutdown = self.shutdown.subscribe();
                async move { runner::run(&context, admitted, events, shutdown).await }
            });
            self.runners.tracked.insert(task.id(), id);
        }
    }

    /// Returns the repositories that hold a runner whose VM may be there or a registration
    /// record, with the consent the whole config gives them.
    fn held(&self) -> Vec<Held> {
        let context = self.runners.context;
        let config = context.selection.config();
        self.runners
            .admission
            .held(config)
            .chain(
                context
                    .records
                    .registrations()
                    .iter()
                    .map(|registration| Held::record(config, registration)),
            )
            .collect()
    }
}

/// Answers a runner's question; a runner cancelled while it asked no longer needs the answer.
fn answer(reply: oneshot::Sender<bool>, value: bool) {
    reply.send(value).ok();
}

/// Raises `shutdown` to an interrupt on the first SIGINT or SIGTERM, and exits the process on
/// the second.
///
/// Interrupts count by their order alone, not by the flag, which a stop for the safety rule
/// sets too, so the operator's first interrupt after such a stop does not exit.
/// The exit writes nothing first, as an output that takes nothing must not keep the process
/// from exiting; the message of the first stop says what a second interrupt does.
fn watch_signals(shutdown: watch::Sender<Stop>) -> Result<(), UpError> {
    let mut signals = Signals::new().map_err(UpError::Signals)?;
    tokio::spawn(async move {
        signals.next().await;
        runner::raise(&shutdown, Stop::Interrupt);
        signals.next().await;
        std::process::exit(130);
    });
    Ok(())
}

#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn next(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

#[cfg(windows)]
struct Signals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn next(&mut self) {
        self.ctrl_c.recv().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Admitter, DRAIN_BUDGET, FINAL_CLEANUP_BUDGET, JobsRead, REGISTRATION_RETRY_INTERVAL,
        Reading, STARTUP_CLEANUP_BUDGET, UpError, admit, clean_up_at_start, clean_up_from_stop,
        report_leftovers,
    };
    use crate::admission::RunnerId;
    use crate::config::{Config, HostResources, Label, ProviderKind};
    use crate::demand::Job;
    use crate::github::test_server::{self, Reply};
    use crate::github::{
        GitHub, GitHubError, ListedRepository, Listing, PageCache, Permissions, Repository,
        RepositoryId,
    };
    use crate::records::{Records, RegistrationRecord, VmRecord};
    use crate::report::{Level, Message};
    use crate::runner::Stop;
    use crate::runner::tests::{FakeProvider, context, unused_github};
    use crate::runner::{
        Event, Question, QuestionKind, VmDeletion, resolve_registration, unix_now,
    };
    use crate::scope::{Held, Next, Scope};
    use crate::status::{LabelQueue, Phase, Stage, VmStatus};
    use googletest::prelude::*;
    use indoc::indoc;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::num::NonZeroU32;
    use std::ops::ControlFlow;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot::error::TryRecvError;
    use tokio::sync::{Notify, mpsc, oneshot, watch};
    use tokio::time::Instant;

    fn listing(rows: &[(u64, &str)]) -> Listing {
        Listing {
            rows: rows
                .iter()
                .map(|&(id, name)| ListedRepository {
                    id: RepositoryId(id),
                    full_name: name.parse().unwrap(),
                    visibility: "private".to_owned(),
                    permissions: Permissions { admin: true },
                })
                .collect(),
            error: None,
        }
    }

    /// A change of the served set drops the demand read in flight only when its repository
    /// left or was renamed, and denies the questions of repositories that left.
    #[tokio::test]
    async fn a_scope_change_drops_only_a_read_of_a_changed_repository() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        // One runner kind serving every repository of `o`
        let config = Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["o/*"]
                provider = "incus"
                image = "i"
                cpus = 2
                memory = "2GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(4).unwrap(),
                memory: "8GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            config.runners.iter().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(
            scope
                .apply(&listing(&[(1, "o/r"), (2, "o/other")]), &[], now)
                .unwrap()
        );
        let mut state = Admitter::new(&context, &shutdown, events, scope);
        state.reading = Some(Reading {
            repository: Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            read: Box::pin(std::future::pending::<JobsRead>()),
        });
        let (reply, answer) = oneshot::channel();
        state.questions.push(Question {
            id: RunnerId::default(),
            repository: RepositoryId(2),
            kind: QuestionKind::Confirm,
            asked: now,
            reply,
        });

        // `o/other` left and `o/third` joined; the read of `o/r` goes on.
        state
            .listed(&listing(&[(1, "o/r"), (3, "o/third")]))
            .unwrap();
        assert!(state.reading.is_some());
        assert!(state.questions.is_empty());
        assert_eq!(answer.await, Ok(false));

        // `o/r` was renamed, so its read is under an old name.
        state
            .listed(&listing(&[(1, "o/renamed"), (3, "o/third")]))
            .unwrap();
        assert!(state.reading.is_none());
    }

    /// A queued job for `label`.
    fn queued_job(label: &Label) -> Job {
        Job {
            id: 1,
            status: "queued".to_owned(),
            labels: vec![label.to_string()],
            created_at: "2026-11-28T03:00:00Z".to_owned(),
            runner_name: None,
        }
    }

    /// The status follows the admission: a read's demand shows as the queue, its runner's row
    /// moves through the phases its events report, and leaves with the reservation when the
    /// VM is gone, before the runner task ends.
    #[tokio::test]
    async fn the_status_follows_reservations_and_runner_events() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope);

        // A complete read with one queued job admits a runner, which launches.
        let started = now - Duration::from_secs(3);
        state
            .demand_read(JobsRead {
                started,
                ..one_job(&context)
            })
            .unwrap();
        state.runners.publish(Stage::Serving, state.scope.queue());
        let published = context.reporter.status();
        assert_eq!(published.stage, Stage::Serving);
        assert_eq!(
            published.queue,
            [LabelQueue {
                label: label.clone(),
                queued: 1,
                partial: false,
                read_at: Some(started),
            }]
        );
        assert_that!(
            published.vms,
            elements_are![matches_pattern!(VmStatus {
                repository: some(displays_as(eq("o/r"))),
                label: some(eq(&label)),
                phase: eq(&Phase::Launching),
                job: none(),
                ..
            })]
        );
        assert_eq!(published.reserved_cpus, 2);

        // The runner's events and the confirmation move its row through the phases.
        let id = RunnerId::default();
        let phase = |state: &mut Admitter| {
            state.runners.publish(Stage::Serving, state.scope.queue());
            context.reporter.status().vms[0].phase
        };
        // Asking to register shows the runner as registering.
        let (reply, _answer) = oneshot::channel();
        let ask = Event::Ask(Question {
            id,
            repository: RepositoryId(1),
            kind: QuestionKind::Confirm,
            asked: started,
            reply,
        });
        state.handle_event(ask).unwrap();
        assert_eq!(phase(&mut state), Phase::Confirming);
        assert_eq!(phase(&mut state).to_string(), "registering");
        // A read that also read the repository confirms the runner.
        state
            .demand_read(JobsRead {
                started,
                row: Some(Ok(listing(&[(1, "o/r")]).rows.remove(0))),
                ..one_job(&context)
            })
            .unwrap();
        assert_eq!(phase(&mut state), Phase::Registering);
        let after_registering = [Phase::Waiting, Phase::Running, Phase::Removing];
        for next in after_registering {
            state.runners.follow(Event::Phase { id, phase: next });
            assert_eq!(phase(&mut state), next);
        }

        // The VM is gone: its row and its reservation leave, while its task still runs.
        state.runners.follow(Event::VmGone { id });
        state.runners.publish(Stage::Serving, state.scope.queue());
        let published = context.reporter.status();
        assert_that!(published.vms, is_empty());
        assert_eq!(published.reserved_cpus, 0);
        assert_eq!(state.runners.tasks.len(), 1);

        // A failed read keeps the earlier count and marks the total partial.
        state
            .demand_read(JobsRead {
                started: now,
                jobs: Err(crate::github::GitHubError::NoToken),
                ..one_job(&context)
            })
            .unwrap();
        state.runners.publish(Stage::Serving, state.scope.queue());
        assert_that!(
            context.reporter.status().queue,
            elements_are![matches_pattern!(LabelQueue {
                queued: eq(&1),
                partial: eq(&true),
                read_at: eq(&Some(started)),
                ..
            })]
        );
    }

    /// A runner that a read shows with a job covers none of the jobs that read still lists as
    /// queued, although the runner itself has not reported its job yet.
    #[tokio::test]
    async fn a_runner_that_a_read_shows_with_a_job_covers_no_other() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events, scope_of_o_r(&context));
        let [id] = reserve(&mut state, 1).try_into().unwrap();
        state.runners.follow(Event::Phase {
            id,
            phase: Phase::Waiting,
        });
        let name = state.runners.admission.vms()[0].name.clone();

        state
            .demand_read(JobsRead {
                jobs: Ok(vec![
                    Job {
                        status: "in_progress".to_owned(),
                        runner_name: Some(name),
                        ..queued_job(&label)
                    },
                    Job {
                        id: 2,
                        ..queued_job(&label)
                    },
                ]),
                ..one_job(&context)
            })
            .unwrap();

        let vms = state.runners.admission.vms();
        let phases: Vec<Phase> = vms.iter().map(|vm| vm.phase).collect();
        assert_eq!(phases, [Phase::Waiting, Phase::Launching]);
    }

    /// The cleanup after the drain shows the VMs whose deletion failed, which are still
    /// recorded although admission has ended.
    #[tokio::test]
    async fn the_final_cleanup_shows_vms_that_were_not_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let provider = FakeProvider {
            fail_destroy: Arc::new(AtomicBool::new(true)),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(provider, unused_github(), directory.path()));
        context
            .records
            .add_vm(VmRecord {
                name: "gh-runner-stuck".to_owned(),
                provider: ProviderKind::Incus,
                location: None,
                launching_since: None,
            })
            .unwrap();
        // A registration request older than a day is forgotten without asking GitHub.
        context
            .records
            .add_registration(RegistrationRecord {
                repository: Repository {
                    id: RepositoryId(1),
                    name: "o/r".parse().unwrap(),
                },
                name: "gh-runner-old".to_owned(),
                runner_id: None,
                requested_at: 0,
                label: None,
                public_consent: false,
            })
            .unwrap();

        // The admission ended at once after a stop.
        let stopped = watch::Sender::new(Stop::Interrupt);
        clean_up_from_stop(&context, &stopped, std::future::ready(Ok(()))).await;

        // The last status shows no registration left, and the VM that is.
        let published = context.reporter.status();
        assert_eq!(published.stage, Stage::CleaningUpRegistrations { left: 0 });
        assert_that!(
            published.vms,
            elements_are![matches_pattern!(VmStatus {
                name: eq("gh-runner-stuck"),
                phase: eq(&Phase::NotDeleted),
                ..
            })]
        );
        assert_that!(context.records.registrations(), is_empty());
    }

    /// The registration of the runner `name` in `o/r`, as GitHub's runner `runner_id`.
    fn registration(name: &str, runner_id: u64) -> RegistrationRecord {
        RegistrationRecord {
            repository: Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            name: name.to_owned(),
            runner_id: Some(runner_id),
            requested_at: 0,
            label: None,
            public_consent: false,
        }
    }

    /// A runner task whose VM deletion never returns is cancelled at the drain deadline, and
    /// its VM and registration records stay for the cleanup after the drain.
    #[tokio::test(start_paused = true)]
    async fn a_hung_runner_task_is_abandoned_at_the_drain_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let provider = FakeProvider {
            hang_destroy: Some(Arc::clone(&entered)),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(provider, unused_github(), directory.path()));
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, received) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope);

        // A read with one queued job starts a runner task, whose launch finds no capacity and
        // whose VM deletion then hangs.
        state
            .demand_read(JobsRead {
                repository: RepositoryId(1),
                started: now,
                jobs: Ok(vec![queued_job(&label)]),
                row: None,
                runners: None,
                cache: PageCache::default(),
            })
            .unwrap();
        let name = state.runners.admission.vms()[0].name.clone();
        // The runner holds a registration, as a runner that ran a job does while its VM is
        // deleted.
        context
            .records
            .add_registration(registration(&name, 8))
            .unwrap();

        // Stop once the deletion hangs.
        let stop = async {
            entered.notified().await;
            shutdown.send_replace(Stop::Interrupt);
            Instant::now()
        };
        let (reason, stopped_at) = tokio::join!(admit(state, received), stop);

        // The loop ends at the deadline and cancels the task, which drops the hung call, so
        // only the provider and the test still hold `entered`.
        assert_eq!(stopped_at.elapsed(), DRAIN_BUDGET);
        assert_that!(reason, ok(()));
        assert_eq!(Arc::strong_count(&entered), 2);
        let messages = context.reporter.snapshot(Instant::now()).messages;
        assert_that!(
            messages,
            contains(field!(
                Message.text,
                eq("1 runner tasks did not finish within 2m; cancelling them")
            ))
        );
        // The status shows the abandoned VM as not deleted.
        let published = context.reporter.status();
        assert_eq!(published.stage, Stage::Stopping);
        assert_that!(
            published.vms,
            elements_are![matches_pattern!(VmStatus {
                name: eq(name.as_str()),
                phase: eq(&Phase::NotDeleted),
                ..
            })]
        );
        // Both of its records are on disk for the cleanup after the drain.
        let reloaded = Records::load(directory.path()).unwrap();
        assert_that!(
            reloaded.vms(),
            elements_are![matches_pattern!(VmRecord {
                name: eq(name.as_str()),
                ..
            })]
        );
        assert_that!(reloaded.registration(&name), some(anything()));
    }

    /// At the drain deadline, a task that ended before the loop took its result counts as
    /// ended, so only the task still running is cancelled and counted.
    #[tokio::test]
    async fn a_task_that_ended_by_the_deadline_is_not_abandoned() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            Instant::now(),
        );
        let mut state = Admitter::new(&context, &shutdown, events, scope);
        let ended = state.runners.tasks.spawn(async {});
        state
            .runners
            .tracked
            .insert(ended.id(), RunnerId::default());
        let running = state.runners.tasks.spawn(std::future::pending::<()>());
        state
            .runners
            .tracked
            .insert(running.id(), RunnerId::default());
        // The first task ends, and its result waits in the join set.
        while !ended.is_finished() {
            tokio::task::yield_now().await;
        }

        state.runners.abandon().await;

        // Only the running task was cancelled, and the message counts it alone.
        assert!(running.is_finished());
        let messages = context.reporter.snapshot(Instant::now()).messages;
        assert_that!(
            messages,
            contains(field!(
                Message.text,
                starts_with("1 runner tasks did not finish")
            ))
        );
    }

    /// A 404 for the registration of a VM that is still recorded, as after a failed deletion,
    /// may come from a repository the `gh` login no longer sees, so the record stays and its
    /// repository stays held: a listing without it stops `up`.
    #[tokio::test]
    async fn a_404_while_the_vm_is_recorded_keeps_the_repository_held() {
        let directory = tempfile::tempdir().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let respond: test_server::Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |request| {
                requests
                    .lock()
                    .push(format!("{} {}", request.method, request.path));
                Some(Reply::json(404, r#"{"message": "Not Found"}"#))
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = Arc::new(context(FakeProvider::default(), github, directory.path()));
        let name = "gh-runner-stuck";
        context
            .records
            .add_vm(VmRecord {
                name: name.to_owned(),
                provider: ProviderKind::Incus,
                location: None,
                launching_since: None,
            })
            .unwrap();
        let record = registration(name, 7);
        context.records.add_registration(record.clone()).unwrap();

        resolve_registration(&context, &record, unix_now())
            .await
            .unwrap_err();

        // The deletion is still asked for, and its 404 keeps the record, on disk too.
        assert_that!(
            *requests.lock(),
            elements_are![eq("DELETE /repositories/1/actions/runners/7")]
        );
        assert_that!(
            Records::load(directory.path()).unwrap().registrations(),
            elements_are![eq(&record)]
        );

        // The loop holds the repository, so a complete listing that no longer shows it stops
        // `up`.
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope);
        assert_that!(
            state.held(),
            elements_are![field!(Held.repository, eq(&record.repository))]
        );
        assert_that!(
            state.listed(&listing(&[])),
            err(matches_pattern!(UpError::IneligibleRepository { .. }))
        );
    }

    /// A stop for the safety rule and a VM whose deletion failed: the reason is reported
    /// first, then the VM that is left, and `up` fails.
    #[tokio::test]
    async fn the_stop_reason_comes_before_what_is_left() {
        let directory = tempfile::tempdir().unwrap();
        let provider = FakeProvider {
            fail_destroy: Arc::new(AtomicBool::new(true)),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(provider, unused_github(), directory.path()));
        let vm = VmRecord {
            name: "gh-runner-stuck".to_owned(),
            provider: ProviderKind::Incus,
            location: None,
            launching_since: None,
        };
        context.records.add_vm(vm.clone()).unwrap();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            Instant::now(),
        );
        let state = Admitter::new(&context, &shutdown, events, scope);

        let reason = Err(UpError::StaleListing);
        state.drain(&reason);
        assert!(matches!(
            crate::runner::delete_vm(&context, &vm).await,
            VmDeletion::Failed(_)
        ));
        let result = report_leftovers(&context, &[], reason);

        let messages = context.reporter.snapshot(Instant::now()).messages;
        let reason = messages.iter().position(|message| {
            message
                .text
                .starts_with("listing the repositories of the `gh` login failed")
        });
        let left = messages.iter().position(|message| {
            message.text == "not cleaned up: incus VM gh-runner-stuck; the next start retries"
        });
        assert!(reason.is_some() && reason < left, "{messages:#?}");
        // Both are problems, which go to standard error.
        for index in [reason, left].into_iter().flatten() {
            assert_eq!(messages[index].level, Level::Error, "{messages:#?}");
        }
        assert_that!(
            result,
            err(matches_pattern!(UpError::Leftovers { count: eq(&1) }))
        );
    }

    /// A socket that cannot be bound stops `up` only after it deleted the VM a crashed run
    /// left, and before it lists the repositories to admit runners for.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unbindable_socket_still_cleans_up_what_a_crash_left() {
        let data = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        // A directory in the socket's place, which `up` cannot replace
        std::fs::create_dir(crate::ps::socket(runtime.path())).unwrap();
        crate::records::Records::load(data.path())
            .unwrap()
            .add_vm(VmRecord {
                name: "gh-runner-left".to_owned(),
                provider: ProviderKind::Incus,
                location: None,
                launching_since: None,
            })
            .unwrap();
        let provider = FakeProvider::default();
        let destroyed = Arc::clone(&provider.destroyed);
        let providers = crate::runner::Providers {
            incus: Box::new(provider),
            tart: Box::new(FakeProvider::default()),
        };
        let reporter = Arc::new(crate::Reporter::new());

        let result = super::run(
            crate::Selection::new(
                crate::runner::tests::config("small", 2, "2GiB"),
                &[],
                None,
                |_| true,
            )
            .unwrap(),
            providers,
            "unused".to_owned(),
            Arc::clone(&reporter),
            &watch::Sender::new(Stop::None),
            data.path(),
            runtime.path(),
        )
        .await;

        assert_that!(result, err(matches_pattern!(UpError::Endpoint { .. })));
        assert_that!(*destroyed.lock(), elements_are![eq("gh-runner-left")]);
        let records = crate::records::Records::load(data.path()).unwrap();
        assert_that!(records.vms(), is_empty());
        let messages = reporter.snapshot(Instant::now()).messages;
        assert!(
            !messages
                .iter()
                .any(|message| message.text.starts_with("waiting for queued jobs")),
            "{messages:#?}"
        );
    }

    /// A runner task cancelled at the drain deadline while its launch hangs leaves a record
    /// that says the launch had not returned, and the cleanup after the drain deletes the VM
    /// the launch created, within the final minute.
    #[tokio::test(start_paused = true)]
    async fn the_final_cleanup_deletes_a_cancelled_runners_vm() {
        let directory = tempfile::tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let provider = FakeProvider {
            hang_launch: Some(Arc::clone(&entered)),
            ..FakeProvider::default()
        };
        let existing = Arc::clone(&provider.existing);
        let context = Arc::new(context(provider, unused_github(), directory.path()));
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, received) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope);
        state
            .demand_read(JobsRead {
                repository: RepositoryId(1),
                started: now,
                jobs: Ok(vec![queued_job(&label)]),
                row: None,
                runners: None,
                cache: PageCache::default(),
            })
            .unwrap();

        // Stop once the launch has created the VM and hangs.
        let stop = async {
            entered.notified().await;
            shutdown.send_replace(Stop::Interrupt);
            Instant::now()
        };
        let admission = async {
            let reason = admit(state, received).await;
            // The cancelled launch left a record that says it had not returned.
            assert_that!(
                Records::load(directory.path()).unwrap().vms(),
                elements_are![field!(VmRecord.launching_since, some(anything()))]
            );
            reason
        };
        let (stopped, stopped_at) =
            tokio::join!(clean_up_from_stop(&context, &shutdown, admission), stop);

        // The VM and its record are gone, without waiting for the final cleanup's budget.
        assert!(stopped_at.elapsed() < DRAIN_BUDGET + FINAL_CLEANUP_BUDGET);
        assert_that!(stopped.pending, is_empty());
        assert_that!(*existing.lock(), is_empty());
        assert_that!(context.records.vms(), is_empty());
    }

    /// A runner whose VM's deletion failed keeps its reservation while its task tries again,
    /// so its repository stays held: a complete listing without the repository stops `up`.
    #[tokio::test(start_paused = true)]
    async fn a_vm_whose_deletion_failed_keeps_its_repository_held() {
        let directory = tempfile::tempdir().unwrap();
        let provider = FakeProvider {
            fail_destroy: Arc::new(AtomicBool::new(true)),
            ..FakeProvider::default()
        };
        let destroyed = Arc::clone(&provider.destroyed);
        let context = Arc::new(context(provider, unused_github(), directory.path()));
        let shutdown = watch::Sender::new(Stop::None);
        let (events, received) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events.clone(), scope_of_o_r(&context));
        // A runner starts, finds no capacity, and its VM deletion then fails.
        state.demand_read(one_job(&context)).unwrap();

        // A complete listing without `o/r` comes once the deletion failed.
        let list = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_that!(*destroyed.lock(), len(eq(1)));
            events.send(Event::Listed(listing(&[]))).unwrap();
        };
        let (reason, ()) = tokio::join!(admit(state, received), list);

        // The runner still held `o/r`, so `up` stopped for it.
        assert_that!(
            reason,
            err(matches_pattern!(UpError::IneligibleRepository { .. }))
        );
    }

    /// A runner task that panics stops covering its queued job: its reservation stays, as
    /// not deleted, since its VM may be there, and the same demand starts another runner.
    #[tokio::test]
    async fn a_panicked_runner_task_stops_covering_its_job() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope);
        // A runner is admitted for the queued job, and its task panics.
        let demand = crate::demand::RepositoryDemand::new(
            Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            &[queued_job(&label)],
            std::slice::from_ref(&label),
            &mut HashMap::new(),
        );
        let [admitted] = state
            .runners
            .admission
            .admit(&demand, state.scope.kinds(), &context.host)
            .try_into()
            .unwrap();
        let task = state
            .runners
            .tasks
            .spawn(async { panic!("the runner task failed") });
        state.runners.tracked.insert(task.id(), admitted.id);
        let joined = state.runners.tasks.join_next_with_id().await.unwrap();
        state.runners.task_ended(joined);

        // Its VM may still be there, so it keeps its CPUs, and shows as not deleted.
        state.runners.publish(Stage::Serving, state.scope.queue());
        assert_that!(
            context.reporter.status().vms,
            elements_are![matches_pattern!(VmStatus {
                phase: eq(&Phase::NotDeleted),
                ..
            })]
        );
        assert_eq!(state.runners.admission.reserved_cpus(), 2);
        // It covers no job, so the same demand starts another runner.
        state
            .demand_read(JobsRead {
                repository: RepositoryId(1),
                started: Instant::now(),
                jobs: Ok(vec![queued_job(&label)]),
                row: None,
                runners: None,
                cache: PageCache::default(),
            })
            .unwrap();
        assert_eq!(state.runners.admission.reserved_cpus(), 4);
    }

    /// Returns a scope serving `o/r`, which counts as read just now, so no demand read is due
    /// during a test.
    fn scope_of_o_r(context: &crate::runner::Context) -> Scope<'_> {
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        assert!(matches!(
            scope.next_read(now, |_| false, None),
            Next::Read { .. }
        ));
        scope
    }

    /// A read of `o/r` with one queued job of the context's kind, which starts a runner.
    fn one_job(context: &crate::runner::Context) -> JobsRead {
        JobsRead {
            repository: RepositoryId(1),
            started: Instant::now(),
            jobs: Ok(vec![queued_job(
                &context.selection.config().runners[0].label,
            )]),
            row: None,
            runners: None,
            cache: PageCache::default(),
        }
    }

    /// A runner whose registration's deletion still waits for GitHub when a stop comes leaves
    /// it to `up`, which deletes it at once, instead of waiting for the runner.
    #[tokio::test]
    async fn a_stop_deletes_the_registration_a_runner_waits_for() {
        let directory = tempfile::tempdir().unwrap();
        // GitHub never answers the runner's own request, and answers the next one.
        let asked = Arc::new(Notify::new());
        let first = Arc::new(AtomicBool::new(true));
        let respond: test_server::Respond = Arc::new({
            let asked = Arc::clone(&asked);
            move |request| {
                assert_eq!(request.path, "/repositories/1/actions/runners/8");
                asked.notify_one();
                if first.swap(false, Ordering::Relaxed) {
                    Some(Reply::stalled())
                } else {
                    Some(Reply::json(204, ""))
                }
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = Arc::new(context(FakeProvider::default(), github, directory.path()));
        let shutdown = watch::Sender::new(Stop::None);
        let (events, received) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events, scope_of_o_r(&context));
        // A runner starts, finds no capacity, and deletes its VM, then its registration.
        state.demand_read(one_job(&context)).unwrap();
        let name = state.runners.admission.vms()[0].name.clone();
        context
            .records
            .add_registration(registration(&name, 8))
            .unwrap();

        // Stop once the runner's own deletion of its registration waits for GitHub.
        let stop = async {
            asked.notified().await;
            shutdown.send_replace(Stop::Interrupt);
        };
        let cleanup = clean_up_from_stop(&context, &shutdown, admit(state, received));
        let cleaned = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(cleanup, stop)
        })
        .await;

        // The stop and its cleanup did not wait for the runner, and left no registration.
        assert!(
            cleaned.is_ok(),
            "the stop waited for the runner's registration"
        );
        assert_that!(context.records.registrations(), is_empty());
    }

    /// A stop for the safety rule deletes the registration in the repository that turned
    /// public at once, while the drain still waits for an unrelated runner whose VM deletion
    /// hangs.
    #[tokio::test]
    async fn a_safety_stop_deletes_a_registration_without_waiting_for_the_drain() {
        let directory = tempfile::tempdir().unwrap();
        let respond: test_server::Respond = Arc::new(|request| {
            assert_eq!(request.path, "/repositories/2/actions/runners/9");
            Some(Reply::json(204, ""))
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let entered = Arc::new(Notify::new());
        let provider = FakeProvider {
            hang_destroy: Some(Arc::clone(&entered)),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(provider, github, directory.path()));
        // A registration in `o/public`, without consent, as an earlier run left it
        context
            .records
            .add_registration(RegistrationRecord {
                repository: Repository {
                    id: RepositoryId(2),
                    name: "o/public".parse().unwrap(),
                },
                name: "gh-runner-public".to_owned(),
                runner_id: Some(9),
                requested_at: 0,
                label: None,
                public_consent: false,
            })
            .unwrap();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, received) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events.clone(), scope_of_o_r(&context));
        // A runner of `o/r` starts, finds no capacity, and its VM deletion hangs.
        state.demand_read(one_job(&context)).unwrap();

        let safety = async {
            entered.notified().await;
            // `o/public` turned public.
            let mut public = listing(&[(2, "o/public")]).rows;
            public[0].visibility = "public".to_owned();
            events.send(Event::Checked { rows: public }).unwrap();
            // Its registration goes at once, while the drain waits for the hung VM.
            let deleted = tokio::time::timeout(Duration::from_secs(5), async {
                while context.records.registration_count() > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(deleted.is_ok(), "the registration waited for the drain");
            // The rest needs no request, so the clock may jump to the drain deadline.
            tokio::time::pause();
        };
        let cleanup = clean_up_from_stop(&context, &shutdown, admit(state, received));
        let (stopped, ()) = tokio::join!(cleanup, safety);

        assert_that!(
            stopped.reason,
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
        assert_that!(context.records.registrations(), is_empty());
    }

    /// A registration whose deletion GitHub never answers does not hold up another one, which
    /// GitHub refuses as busy at first and deletes on the next try.
    #[tokio::test]
    async fn a_stalled_registration_does_not_hold_up_another() {
        let directory = tempfile::tempdir().unwrap();
        let busy_tries = Arc::new(AtomicUsize::new(0));
        let respond: test_server::Respond = Arc::new({
            let busy_tries = Arc::clone(&busy_tries);
            move |request| match request.path.as_str() {
                "/repositories/1/actions/runners/7" => Some(Reply::stalled()),
                path => {
                    assert_eq!(path, "/repositories/1/actions/runners/8");
                    if busy_tries.fetch_add(1, Ordering::Relaxed) == 0 {
                        Some(Reply::json(
                            422,
                            r#"{"message": "Bad request - Runner gh-runner-busy is currently running a job and cannot be deleted."}"#,
                        ))
                    } else {
                        Some(Reply::json(204, ""))
                    }
                }
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = Arc::new(context(FakeProvider::default(), github, directory.path()));
        for record in [
            registration("gh-runner-stalled", 7),
            registration("gh-runner-busy", 8),
        ] {
            context.records.add_registration(record).unwrap();
        }

        // The cleanup after a stop whose admission ended at once
        let stopped = watch::Sender::new(Stop::Interrupt);
        let busy_deleted = async {
            let waited = REGISTRATION_RETRY_INTERVAL + Duration::from_secs(5);
            tokio::time::timeout(waited, async {
                while context.records.registration("gh-runner-busy").is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok()
        };
        let deleted = tokio::select! {
            _ = clean_up_from_stop(&context, &stopped, std::future::ready(Ok(()))) => {
                context.records.registration("gh-runner-busy").is_none()
            }
            deleted = busy_deleted => deleted,
        };

        // The busy registration's next try came while the stalled request still waited.
        assert!(
            deleted,
            "the stalled request held up the busy registration's next try"
        );
        assert_eq!(busy_tries.load(Ordering::Relaxed), 2);
        assert_that!(
            context.records.registrations(),
            elements_are![field!(RegistrationRecord.name, eq("gh-runner-stalled"))]
        );
    }

    /// The record of a VM whose launch was requested just now.
    fn launching_vm(name: &str) -> VmRecord {
        VmRecord {
            name: name.to_owned(),
            provider: ProviderKind::Incus,
            location: None,
            launching_since: Some(crate::runner::unix_now()),
        }
    }

    /// A VM that the cleanup at startup does not find, while its launch may still create it,
    /// keeps its record, but neither fails the start nor counts as left.
    #[tokio::test]
    async fn an_absent_vm_whose_launch_may_create_it_does_not_fail_the_start() {
        let directory = tempfile::tempdir().unwrap();
        let context = context(FakeProvider::default(), unused_github(), directory.path());
        let record = launching_vm("gh-runner-cut");
        context.records.add_vm(record.clone()).unwrap();

        let cleaned = clean_up_at_start(&context, &watch::Sender::new(Stop::None)).await;

        assert_that!(
            cleaned,
            matches_pattern!(ControlFlow::Continue(elements_are![eq("gh-runner-cut")]))
        );
        assert_that!(context.records.vms(), elements_are![eq(&record)]);
        assert_that!(
            report_leftovers(&context, &["gh-runner-cut".to_owned()], Ok(())),
            ok(())
        );
    }

    /// Builds a context whose VM deletions hang, with one VM an earlier run left, and returns
    /// it with the signal that a deletion has begun.
    fn hung_deletion(directory: &std::path::Path) -> (crate::runner::Context, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let provider = FakeProvider {
            hang_destroy: Some(Arc::clone(&entered)),
            ..FakeProvider::default()
        };
        let context = context(provider, unused_github(), directory);
        context
            .records
            .add_vm(launching_vm("gh-runner-left"))
            .unwrap();
        (context, entered)
    }

    /// An interrupt ends the cleanup at startup while a deletion hangs, and `up` stops with
    /// the record intact.
    #[tokio::test(start_paused = true)]
    async fn an_interrupt_ends_the_startup_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let (context, entered) = hung_deletion(directory.path());
        let shutdown = watch::Sender::new(Stop::None);
        let interrupt = async {
            entered.notified().await;
            shutdown.send_replace(Stop::Interrupt);
        };

        let started = Instant::now();
        let (cleaned, ()) = tokio::join!(clean_up_at_start(&context, &shutdown), interrupt);

        assert!(started.elapsed() < STARTUP_CLEANUP_BUDGET);
        assert_that!(
            cleaned,
            matches_pattern!(ControlFlow::Break(err(matches_pattern!(
                UpError::Leftovers { count: eq(&1) }
            ))))
        );
        assert_that!(
            Records::load(directory.path()).unwrap().vms(),
            elements_are![field!(VmRecord.name, eq("gh-runner-left"))]
        );
    }

    /// A deletion that hangs at startup ends with the cleanup's budget, which `up` reports
    /// before it stops with the record intact.
    #[tokio::test(start_paused = true)]
    async fn the_startup_cleanup_ends_at_its_budget() {
        let directory = tempfile::tempdir().unwrap();
        let (context, _entered) = hung_deletion(directory.path());

        let started = Instant::now();
        let cleaned = clean_up_at_start(&context, &watch::Sender::new(Stop::None)).await;

        assert_eq!(started.elapsed(), STARTUP_CLEANUP_BUDGET);
        assert_that!(
            cleaned,
            matches_pattern!(ControlFlow::Break(err(matches_pattern!(
                UpError::Leftovers { count: eq(&1) }
            ))))
        );
        assert_that!(
            context.reporter.snapshot(Instant::now()).messages,
            contains(field!(
                Message.text,
                eq(
                    "the cleanup of what an earlier run left did not finish within 2m, so \
                    nothing was admitted"
                )
            ))
        );
        assert_that!(
            Records::load(directory.path()).unwrap().vms(),
            elements_are![field!(VmRecord.name, eq("gh-runner-left"))]
        );
    }

    /// Registrations whose cleanup stalls at startup fail the start once the budget is spent.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_registration_cleanup_fails_the_start() {
        let directory = tempfile::tempdir().unwrap();
        // A server that takes every connection and never answers
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                connections.push(connection);
            }
        });
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        // Each request ends at the client's own timeouts at the latest, so enough of them
        // outlast the budget.
        for index in 0..10 {
            context
                .records
                .add_registration(registration(&format!("gh-runner-{index}"), index))
                .unwrap();
        }

        let started = Instant::now();
        let cleaned = clean_up_at_start(&context, &watch::Sender::new(Stop::None)).await;

        assert_eq!(started.elapsed(), STARTUP_CLEANUP_BUDGET);
        assert_that!(
            cleaned,
            matches_pattern!(ControlFlow::Break(err(matches_pattern!(
                UpError::Leftovers { .. }
            ))))
        );
    }

    /// The signal watcher, run in a child process so that its exit can be seen.
    #[cfg(unix)]
    mod signals {
        use rustix::process::{Pid, Signal, kill_process};
        use std::path::{Path, PathBuf};
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};
        use tokio::sync::watch;

        /// Runs only the signal watcher, for the tests below, with a stop under way that never
        /// ends on its own.
        ///
        /// It writes `ready` in `GH_RUNNER_SIGNAL_DIRECTORY` once the watcher listens, and
        /// `stopping` once the watcher took the first signal.
        /// With `GH_RUNNER_SIGNAL_STOPPED` set, the shutdown flag is set before any signal, as a
        /// stop for the safety rule sets it.
        #[test]
        #[ignore = "the signal tests run it in a child process"]
        fn signal_child() {
            let Some(directory) = std::env::var_os("GH_RUNNER_SIGNAL_DIRECTORY") else {
                return;
            };
            let directory = PathBuf::from(directory);
            let stopped = std::env::var_os("GH_RUNNER_SIGNAL_STOPPED").is_some();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let shutdown = watch::Sender::new(if stopped {
                        crate::runner::Stop::Safety
                    } else {
                        crate::runner::Stop::None
                    });
                    let mut stopping = shutdown.subscribe();
                    crate::up::watch_signals(shutdown).unwrap();
                    std::fs::write(directory.join("ready"), "").unwrap();
                    // Every send counts as a change, also one to a flag already set.
                    // On this single thread a watcher that exits on the first signal does so
                    // before this task runs again, so it never writes `stopping`.
                    stopping.changed().await.unwrap();
                    std::fs::write(directory.join("stopping"), "").unwrap();
                    std::future::pending::<()>().await;
                });
        }

        /// Starts [`signal_child`] with its standard error at `stderr`, and returns once its
        /// watcher listens.
        fn start_signal_child(directory: &Path, stopped: bool, stderr: impl Into<Stdio>) -> Child {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "up::tests::signals::signal_child",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                ])
                .env("GH_RUNNER_SIGNAL_DIRECTORY", directory)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr);
            if stopped {
                command.env("GH_RUNNER_SIGNAL_STOPPED", "1");
            }
            let mut child = command.spawn().unwrap();
            wait_for(&mut child, &directory.join("ready"));
            child
        }

        /// Waits until `child` wrote `file`, and fails if it exits first or takes longer than
        /// 10 seconds.
        fn wait_for(child: &mut Child, file: &Path) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !file.exists() {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!(
                        "the child exited with {status} before it wrote {}",
                        file.display()
                    );
                }
                if Instant::now() >= deadline {
                    child.kill().ok();
                    child.wait().ok();
                    panic!(
                        "the child did not write {} within 10 seconds",
                        file.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Sends `child` a SIGTERM, waits until its watcher took it, then sends a second one,
        /// and returns the exit code that follows.
        ///
        /// It fails if the first SIGTERM exits the child.
        /// The exit code is `None` when the child still runs 3 seconds after the second
        /// SIGTERM, and is then killed.
        fn sigterm_twice(mut child: Child, directory: &Path) -> Option<i32> {
            let pid = Pid::from_child(&child);
            kill_process(pid, Signal::TERM).unwrap();
            wait_for(&mut child, &directory.join("stopping"));
            kill_process(pid, Signal::TERM).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status.code();
                }
                if Instant::now() >= deadline {
                    child.kill().ok();
                    child.wait().ok();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// A second SIGTERM exits the process at once with status 130, even with its standard
        /// error full, as the watcher writes nothing first.
        #[test]
        fn a_second_sigterm_exits_at_once_with_stderr_full() {
            let directory = tempfile::tempdir().unwrap();
            // Large writes first, then single bytes, so not even a short line fits
            // The reader stays open to the end, so the pipe stays full rather than broken.
            let (_reader, writer) = std::io::pipe().unwrap();
            let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
            rustix::fs::fcntl_setfl(&writer, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
            while rustix::io::write(&writer, &[0; 4096]).is_ok() {}
            while rustix::io::write(&writer, &[0]).is_ok() {}
            rustix::fs::fcntl_setfl(&writer, flags).unwrap();
            let child = start_signal_child(directory.path(), false, writer);

            let code = sigterm_twice(child, directory.path());
            assert_eq!(code, Some(130));
        }

        /// After a stop for the safety rule, the first SIGTERM is still the operator's first:
        /// the process keeps running to clean up, and only a second SIGTERM exits it.
        #[test]
        fn the_first_sigterm_after_a_safety_stop_does_not_exit() {
            let directory = tempfile::tempdir().unwrap();
            let child = start_signal_child(directory.path(), true, Stdio::null());

            // `sigterm_twice` fails if the first SIGTERM exits the process.
            assert_eq!(sigterm_twice(child, directory.path()), Some(130));
        }
    }

    /// Reserves runners of `o/r` for `jobs` queued jobs, as a read of its demand would,
    /// without starting their tasks, and returns their ids.
    fn reserve(state: &mut Admitter<'_>, jobs: u64) -> Vec<RunnerId> {
        let label = state.runners.context.selection.config().runners[0]
            .label
            .clone();
        let demand = crate::demand::RepositoryDemand::new(
            Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            &(1..=jobs)
                .map(|id| Job {
                    id,
                    ..queued_job(&label)
                })
                .collect::<Vec<_>>(),
            std::slice::from_ref(&label),
            &mut HashMap::new(),
        );
        let kinds = state.scope.kinds().to_vec();
        let admitted = state.runners.admission.admit(&demand, &kinds, "host");
        admitted.iter().map(|admitted| admitted.id).collect()
    }

    /// GitHub's description of `o/r`: private and administered by the `gh` login.
    const PRIVATE_O_R: &str =
        r#"{"id": 1, "full_name": "o/r", "visibility": "private", "permissions": {"admin": true}}"#;

    /// Answers a request of a demand read of `o/r` with `jobs` queued jobs of the context's
    /// kind, and returns `None` for any other request.
    fn demand_reply(request: &test_server::Request, jobs: u64) -> Option<Reply> {
        let label = crate::runner::tests::config("small", 2, "2GiB").runners[0]
            .label
            .clone();
        let body = match request.path.split('&').next().unwrap_or_default() {
            "/repos/o/r/actions/runs?status=queued" if jobs > 0 => {
                r#"{"workflow_runs": [{"id": 5}]}"#.to_owned()
            }
            path if path.starts_with("/repos/o/r/actions/runs?status=") => {
                r#"{"workflow_runs": []}"#.to_owned()
            }
            "/repos/o/r/actions/runs/5/jobs?filter=latest" => {
                let jobs: Vec<String> = (1..=jobs)
                    .map(|id| {
                        format!(
                            r#"{{"id": {id}, "status": "queued", "labels": ["{label}"], "created_at": "2026-11-28T03:00:00Z"}}"#
                        )
                    })
                    .collect();
                format!(r#"{{"jobs": [{}]}}"#, jobs.join(", "))
            }
            _ => return None,
        };
        Some(Reply::json(200, &body))
    }

    /// GitHub's answer to a registration request: the runner `gh-runner-a` with the id 7.
    fn registered_reply() -> Reply {
        Reply::json(
            201,
            r#"{"runner": {"id": 7, "name": "gh-runner-a"}, "encoded_jit_config": "abc"}"#,
        )
    }

    /// Serves `o/r`, never read yet, through `context` for `jobs` reserved runners, which
    /// `runners` stands for: given their ids and the loop's channel, it asks the loop `asks`
    /// questions first and ends once it has its answers; returns what it returned.
    async fn serve_runners<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        context: &Arc<crate::runner::Context>,
        jobs: u64,
        asks: usize,
        runners: impl FnOnce(Vec<RunnerId>, mpsc::UnboundedSender<Event>) -> F,
    ) -> T {
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let shutdown = watch::Sender::new(Stop::None);
        let (events, mut received) = mpsc::unbounded_channel();
        let mut state = Admitter::new(context, &shutdown, events.clone(), scope);
        let ids = reserve(&mut state, jobs);
        let runners = tokio::spawn(runners(ids, events));

        // Runners that never ask fail the test instead of hanging it.
        tokio::time::timeout(Duration::from_secs(15), async {
            // The runners ask before the loop serves, so the first read answers them.
            let mut asked = 0;
            while asked < asks {
                let event = received.recv().await.unwrap();
                asked += usize::from(matches!(event, Event::Ask(_)));
                state.handle_event(event).unwrap();
            }
            tokio::select! {
                stopped = state.serve(&mut received) => panic!("serving stopped: {stopped:?}"),
                ended = runners => ended.unwrap(),
            }
        })
        .await
        .expect("the runners did not get their answers")
    }

    /// A read of a repository whose runner waits to register reads its runners, when other
    /// machines' runners may hold it back, and the repository last, and the runner it confirms
    /// sends its registration request right after the read, without any request of its own
    /// before it.
    #[tokio::test]
    async fn a_confirmed_runner_sends_its_registration_next() {
        let directory = tempfile::tempdir().unwrap();
        let sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let respond: test_server::Respond = Arc::new({
            let sent = Arc::clone(&sent);
            move |request| {
                sent.lock()
                    .push(format!("{} {}", request.method, request.path));
                match request.path.as_str() {
                    "/repos/o/r" => Some(Reply::json(200, PRIVATE_O_R)),
                    "/repos/o/r/actions/runners/generate-jitconfig" => Some(registered_reply()),
                    path if path.starts_with("/repositories/1/actions/runners") => {
                        Some(Reply::json(200, r#"{"runners": []}"#))
                    }
                    _ => demand_reply(request, 1),
                }
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let config = Config {
            other_runners_grace: Some(Duration::from_secs(15)),
            ..crate::runner::tests::config("small", 2, "2GiB")
        };
        let context = Arc::new(crate::runner::Context {
            selection: crate::selection::Selection::new(config, &[], None, |_| true).unwrap(),
            ..context(FakeProvider::default(), github, directory.path())
        });

        let registered = serve_runners(&context, 1, 1, |ids, events| {
            let context = Arc::clone(&context);
            async move { crate::runner::tests::register_runner(&context, ids[0], &events).await }
        })
        .await;

        // The read began with the job lists and ended with the repository, and the next
        // request registered the runner.
        assert_eq!(registered, Some(7));
        let sent = sent.lock();
        assert_that!(
            *sent,
            elements_are![
                starts_with("GET /repos/o/r/actions/runs?status="),
                starts_with("GET /repos/o/r/actions/runs?status="),
                starts_with("GET /repos/o/r/actions/runs?status="),
                starts_with("GET /repos/o/r/actions/runs?status="),
                starts_with("GET /repos/o/r/actions/runs?status="),
                starts_with("GET /repos/o/r/actions/runs/5/jobs"),
                starts_with("GET /repositories/1/actions/runners"),
                eq("GET /repos/o/r"),
                eq("POST /repos/o/r/actions/runners/generate-jitconfig"),
            ]
        );
    }

    /// A runner that waits to register while another machine's idle runner could take its job
    /// is asked again by each later read, keeps covering the job so that no other runner is
    /// admitted for it, and registers once its grace has passed although that runner never
    /// took the job.
    #[tokio::test(start_paused = true)]
    async fn a_runner_waits_for_another_machines_runner_until_its_grace_passes() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config {
            other_runners_grace: Some(Duration::from_secs(15)),
            ..crate::runner::tests::config("small", 2, "2GiB")
        };
        let context = Arc::new(crate::runner::Context {
            selection: crate::selection::Selection::new(config, &[], None, |_| true).unwrap(),
            ..context(FakeProvider::default(), unused_github(), directory.path())
        });
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _received) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events, scope_of_o_r(&context));
        let [id] = reserve(&mut state, 1).try_into().unwrap();
        let (reply, mut answer) = oneshot::channel();
        state
            .handle_event(Event::Ask(Question {
                id,
                repository: RepositoryId(1),
                kind: QuestionKind::Confirm,
                asked: Instant::now(),
                reply,
            }))
            .unwrap();
        let peer: Vec<super::ListedRunner> = serde_json::from_str(
            r#"[{"id": 9, "name": "gh-runner-b-small-2c-2g-x", "status": "online", "busy": false, "labels": [{"name": "small-2c-2g"}]}]"#,
        )
        .unwrap();
        let row: ListedRepository = serde_json::from_str(PRIVATE_O_R).unwrap();
        let read = || JobsRead {
            repository: RepositoryId(1),
            started: Instant::now(),
            jobs: Ok(vec![queued_job(&label)]),
            row: Some(Ok(row.clone())),
            runners: Some(Ok(peer.clone())),
            cache: PageCache::default(),
        };

        for wait in [10, 4] {
            state.demand_read(read()).unwrap();
            assert_eq!(answer.try_recv(), Err(TryRecvError::Empty));
            assert_that!(state.runners.admission.vms(), len(eq(1)));
            tokio::time::advance(Duration::from_secs(wait)).await;
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        state.demand_read(read()).unwrap();

        assert_eq!(answer.try_recv(), Ok(true));
    }

    /// A read whose last request, for the repository, starts a rate-limit backoff answers
    /// neither a runner that waits to register nor an idle runner that asks to retire, and the
    /// next read answers both from a count made after the backoff.
    #[tokio::test]
    async fn a_read_during_which_a_backoff_began_answers_nothing() {
        let directory = tempfile::tempdir().unwrap();
        // The first read counts no queued job and meets a rate limit when it reads the
        // repository, and two jobs are queued once it has.
        let limited = Arc::new(AtomicBool::new(false));
        let respond: test_server::Respond = Arc::new({
            let limited = Arc::clone(&limited);
            move |request| {
                if request.path == "/repos/o/r" && !limited.swap(true, Ordering::Relaxed) {
                    return Some(Reply {
                        headers: vec!["retry-after: 1".to_owned()],
                        ..Reply::json(429, r#"{"message": "slow down"}"#)
                    });
                }
                if request.path == "/repos/o/r" {
                    return Some(Reply::json(200, PRIVATE_O_R));
                }
                let jobs = if limited.load(Ordering::Relaxed) {
                    2
                } else {
                    0
                };
                demand_reply(request, jobs)
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = Arc::new(context(FakeProvider::default(), github, directory.path()));
        // Runner `idle` waits for a job and asks to retire, and `booted` asks to register.
        let answers = serve_runners(&context, 2, 2, |ids, events| async move {
            let [idle, booted] = ids.try_into().unwrap();
            let ask = |id, kind| {
                let (reply, answer) = oneshot::channel();
                events
                    .send(Event::Ask(Question {
                        id,
                        repository: RepositoryId(1),
                        kind,
                        asked: Instant::now(),
                        reply,
                    }))
                    .unwrap();
                answer
            };
            events
                .send(Event::Phase {
                    id: idle,
                    phase: Phase::Waiting,
                })
                .unwrap();
            let retire = ask(idle, QuestionKind::MayRetire);
            let confirm = ask(booted, QuestionKind::Confirm);
            (retire.await, confirm.await)
        });

        let (retired, confirmed) = answers.await;

        // From the count of no job, `idle` would have retired and `booted` been refused; the
        // two jobs counted after the backoff keep `idle` and confirm `booted`.
        assert_eq!(retired, Ok(false));
        assert_eq!(confirmed, Ok(true));
    }

    /// A read whose row shows the repository turned public under a kind without consent stops
    /// serving with the safety rule's error, and the runner that waits to register is not
    /// confirmed.
    #[tokio::test]
    async fn a_repository_turned_public_is_refused_at_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events, scope_of_o_r(&context));
        let [id] = reserve(&mut state, 1).try_into().unwrap();
        let (reply, answer) = oneshot::channel();
        state
            .handle_event(Event::Ask(Question {
                id,
                repository: RepositoryId(1),
                kind: QuestionKind::Confirm,
                asked: Instant::now(),
                reply,
            }))
            .unwrap();

        // The read still finds the job queued, but `o/r` turned public.
        let mut row = listing(&[(1, "o/r")]).rows.remove(0);
        row.visibility = "public".to_owned();
        let stopped = state.demand_read(JobsRead {
            row: Some(Ok(row)),
            ..one_job(&context)
        });

        assert_that!(
            stopped,
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
        assert_eq!(state.runners.admission.vms()[0].phase, Phase::Confirming);
        // The stop drops the question, which the runner reads as no.
        drop(state.drain(&stopped));
        assert!(!answer.await.unwrap_or(false));
    }

    /// A runner that a read refuses, here as its repository could not be read, no longer
    /// covers the job when an idle runner that asked first asks the same read to retire, so
    /// the idle runner stays for the job.
    #[tokio::test]
    async fn a_runner_refused_by_a_read_does_not_let_another_retire() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events, scope_of_o_r(&context));
        // Runner `idle` waits for a job, and `booted` asks to register after it asked to
        // retire.
        let [idle, booted] = reserve(&mut state, 2).try_into().unwrap();
        state.runners.follow(Event::Phase {
            id: idle,
            phase: Phase::Waiting,
        });
        let mut ask = |id, kind| {
            let (reply, answer) = oneshot::channel();
            state
                .handle_event(Event::Ask(Question {
                    id,
                    repository: RepositoryId(1),
                    kind,
                    asked: Instant::now(),
                    reply,
                }))
                .unwrap();
            answer
        };
        let retire = ask(idle, QuestionKind::MayRetire);
        let confirm = ask(booted, QuestionKind::Confirm);

        // One job is left, and the repository could not be read.
        state
            .demand_read(JobsRead {
                row: Some(Err(GitHubError::NoToken)),
                ..one_job(&context)
            })
            .unwrap();

        assert_eq!(confirm.await, Ok(false));
        assert_eq!(retire.await, Ok(false));
    }

    /// A read whose jobs could not be read refuses the runner that waits to register, so its
    /// VM is deleted instead of holding its budget while the reads keep failing.
    #[tokio::test]
    async fn a_failed_read_refuses_a_waiting_runner() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let shutdown = watch::Sender::new(Stop::None);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = Admitter::new(&context, &shutdown, events, scope_of_o_r(&context));
        let [id] = reserve(&mut state, 1).try_into().unwrap();
        let (reply, mut answer) = oneshot::channel();
        state
            .handle_event(Event::Ask(Question {
                id,
                repository: RepositoryId(1),
                kind: QuestionKind::Confirm,
                asked: Instant::now(),
                reply,
            }))
            .unwrap();

        state
            .demand_read(JobsRead {
                jobs: Err(GitHubError::NoToken),
                ..one_job(&context)
            })
            .unwrap();

        assert_eq!(answer.try_recv(), Ok(false));
    }
}
