//! `gh-runner up`: clean up leftovers, list the repositories to serve, then admit runners for
//! their queued jobs until stopped.

use crate::admission::{Admission, RunnerId};
use crate::config::ProviderKind;
use crate::config::{Label, RepositoryName, Size};
use crate::demand::{Job, RepositoryDemand};
use crate::error_chain;
use crate::github::{GitHub, GitHubError, Listing, PageCache, Repository, RepositoryId};
use crate::package::Packages;
use crate::provider::{BoxFuture, ProviderError};
#[cfg(unix)]
use crate::ps;
use crate::records::{self, LocationRecord, Records, RecordsError};
use crate::report::Reporter;
use crate::runner::{self, Context, Event, Providers, Question, QuestionKind};
use crate::scope::{Counted, Held, Next, STALE_LISTING, Scope};
use crate::selection::{Selection, SelectionError, Serving};
use crate::ssh::{Ssh, SshError};
use crate::status::{Phase, PhaseChange, Stage, Status, VmStatus, age};
use crate::sweep::{self, Swept};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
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
    /// The place a provider creates this run's VMs in could not be found, so nothing is
    /// admitted.
    #[error("failed to find where {provider} creates VMs")]
    Locate {
        /// The provider.
        provider: ProviderKind,
        /// The provider's error.
        #[source]
        source: ProviderError,
    },
    /// VMs earlier runs left were listed but could not be deleted, so nothing is admitted.
    #[error(
        "VMs earlier runs left could not be deleted, so nothing was admitted; delete them, then \
         start again:\n{vms}"
    )]
    UndeletedVms {
        /// One line per VM, naming its provider, name and location.
        vms: String,
    },
    /// The cleanup of what earlier runs left took longer than [`STARTUP_CLEANUP_BUDGET`], so
    /// nothing is admitted.
    #[error(
        "the cleanup of what earlier runs left did not finish within {}, so nothing was \
         admitted; the next start retries",
        age(STARTUP_CLEANUP_BUDGET.as_secs())
    )]
    CleanupTimedOut,
    /// An interrupt stopped the cleanup of what earlier runs left, so nothing is admitted.
    #[error(
        "stopped before the cleanup of what earlier runs left finished; the next start retries"
    )]
    CleanupInterrupted,
    /// Some VMs or registrations could not be deleted; the next start tries again.
    #[error("{count} VMs or runner registrations could not be cleaned up; the next start retries")]
    Leftovers {
        /// The number of records left.
        count: usize,
    },
}

/// How long the cleanup at startup may list and delete the VMs and registrations earlier runs
/// left.
const STARTUP_CLEANUP_BUDGET: Duration = Duration::from_mins(2);

/// How long a shutdown waits for the runner tasks, including their deletion of their VMs,
/// before it cancels the tasks still running.
const DRAIN_BUDGET: Duration = Duration::from_mins(2);

/// How long a shutdown keeps trying to delete VMs and runner registrations once every runner
/// task has ended or was cancelled.
const FINAL_CLEANUP_BUDGET: Duration = Duration::from_mins(1);

/// The time from the end of one reconciliation pass to the start of the next while `up`
/// serves, which is also the longest one pass may take.
const RECONCILE_INTERVAL: Duration = Duration::from_mins(5);

/// The time between two listings of the repositories.
const LISTING_INTERVAL: Duration = Duration::from_secs(30);

/// How long to wait between two tries to delete the remaining registrations.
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
/// Its VMs carry this installation's owner id, kept in the data directory, and it finds and
/// records the one location per provider it creates VMs in when it starts.
///
/// It listens for interrupts first, then takes the GitHub token from `gh auth token`, or else
/// `env_token`, the value of `GH_TOKEN`.
/// It takes the locks that keep a second `up` on its data directory or of this user away,
/// deletes whatever earlier runs left behind in every recorded location it can list, within
/// [`STARTUP_CLEANUP_BUDGET`] and unless interrupted, and lists the repositories the `gh` login
/// can see before admitting runners: every exactly named repository must be private and
/// administered by the login, and so must the one `--repo` names, whose id it then serves
/// alone.
/// The safety rule checks the registrations an earlier run left against the whole config,
/// whatever kinds `selection` starts.
/// While it serves, it deletes every [`RECONCILE_INTERVAL`] the VMs of this installation that
/// no runner task tracks.
/// From the start until it returns, it prints its messages through `reporter`, publishes its
/// status there, and on Unix serves both to `gh-runner ps`.
/// The safety rule of [`Scope::check`] stops it as an interrupt does, for example when a
/// repository it serves turns public.
/// A stop during the token lookup or the startup listing admits nothing.
/// Runner tasks still running [`DRAIN_BUDGET`] after the stop began are cancelled, and their
/// VMs are deleted by the final cleanup if they exist by then, and their registrations are
/// left to the next start.
/// An interrupt while it stops exits the process at once and leaves the cleanup to the next
/// start.
///
/// # Errors
///
/// Returns [`UpError::Locate`] when a provider cannot say where it creates VMs,
/// [`UpError::UndeletedVms`] when VMs earlier runs left behind cannot be deleted,
/// [`UpError::CleanupTimedOut`] or [`UpError::CleanupInterrupted`] when that cleanup does not
/// finish, [`UpError::PublicRepository`], [`UpError::IneligibleRepository`] or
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
    let shutdown = watch::Sender::new(false);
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
    shutdown: &watch::Sender<bool>,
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
        owner: records::owner(data_directory)?,
        ssh,
        packages: Packages::new(data_directory),
        host: host_name(),
        logs,
        selection,
        reporter,
    });
    context.reporter.detail(format!(
        "guest images authorize the SSH key {}",
        context.ssh.public_key_path().display()
    ));

    // A socket that cannot be bound keeps `up` from admitting anything, but not from the
    // cleanup a crash left, which would otherwise never run while the socket's path stays
    // unusable.
    let targets = clean_up_at_start(&context, shutdown).await?;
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
        && !*shutdown.borrow()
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
        let stopped = admit_until_shutdown(&context, shutdown, scope, targets).await;
        let vms_left = clean_up_at_stop(&context, &stopped.abandoned).await;
        (stopped.reason, vms_left)
    } else {
        (Ok(()), Vec::new())
    };

    let (reason, vms_left) = stopped;
    report_leftovers(&context, reason, &vms_left)
}

/// Reports each VM and registration left, `vms_left` describing the VMs, and returns `stopped`,
/// the reason `up` stopped, unless something is left.
///
/// A reason other than an interrupt was reported when `up` stopped, so it comes before the
/// reports of what is left.
fn report_leftovers(
    context: &Context,
    stopped: Result<(), UpError>,
    vms_left: &[String],
) -> Result<(), UpError> {
    let registrations = context.records.registrations();
    for vm in vms_left {
        context
            .reporter
            .eprint(format!("not cleaned up: {vm}; the next start retries"));
    }
    for registration in &registrations {
        context.reporter.eprint(format!(
            "not cleaned up: runner registration {} in {}; the next start retries",
            registration.name, registration.repository.name
        ));
    }
    let count = vms_left.len() + registrations.len();
    if count == 0 {
        stopped
    } else {
        Err(UpError::Leftovers { count })
    }
}

/// Finds where each provider of the runner kinds this run starts creates VMs, before `deadline`,
/// and records each location before any VM is created there.
async fn locate(context: &Context, deadline: Instant) -> Result<Vec<LocationRecord>, UpError> {
    let mut targets: Vec<LocationRecord> = Vec::new();
    for kind in context.selection.kinds() {
        if targets
            .iter()
            .any(|target| target.provider == kind.provider)
        {
            continue;
        }
        let provider = context.providers.get(kind.provider);
        let configured = context.selection.config().location(kind.provider);
        let location = tokio::time::timeout_at(deadline, provider.locate(configured))
            .await
            .map_err(|_| UpError::CleanupTimedOut)?
            .map_err(|source| UpError::Locate {
                provider: kind.provider,
                source,
            })?;
        let target = LocationRecord {
            provider: kind.provider,
            location,
        };
        context.records.add_location(&target)?;
        targets.push(target);
    }
    Ok(targets)
}

/// Finds where this run creates its VMs, then deletes the VMs and registrations earlier runs
/// left behind, whatever the repositories' visibility, within [`STARTUP_CLEANUP_BUDGET`] and
/// until a shutdown, and returns those locations.
///
/// It deletes the VMs the records of gh-runner 0.1 name, then lists every recorded location
/// and deletes the VMs found, while it deletes every registration, also one whose VM could not
/// be deleted.
/// A location that cannot be listed is reported and left to the passes that follow.
/// The records keep whatever is not known to be deleted.
///
/// # Errors
///
/// Returns [`UpError::Locate`] when a provider cannot say where it creates VMs, and
/// [`UpError::UndeletedVms`] when a VM survives: it would hold CPUs and memory the budgets do
/// not know about, so nothing may start.
/// Returns [`UpError::CleanupTimedOut`] when the registrations are not dealt with within the
/// budget, and [`UpError::CleanupInterrupted`] after a shutdown.
async fn clean_up_at_start(
    context: &Context,
    shutdown: &watch::Sender<bool>,
) -> Result<Vec<LocationRecord>, UpError> {
    let deadline = Instant::now() + STARTUP_CLEANUP_BUDGET;
    let cleanup = async {
        let targets = locate(context, deadline).await?;
        let started = Instant::now();
        let show = |names: Vec<String>, phase| {
            publish(
                context,
                Stage::CleaningUpLeftovers,
                vm_rows(names, phase, started),
            );
        };

        // The VMs gh-runner 0.1 recorded
        let recorded = context.records.vms();
        show(
            recorded.iter().map(|vm| vm.name.clone()).collect(),
            Phase::Removing,
        );
        let mut undeleted = Vec::new();
        for vm in recorded {
            let deletion = sweep::delete_recorded(context, &vm);
            if !tokio::time::timeout_at(deadline, deletion)
                .await
                .unwrap_or(false)
            {
                undeleted.push(vm);
            }
        }

        // This installation's VMs in every location, and the registrations
        let registrations = async {
            for registration in context.records.registrations() {
                runner::resolve_registration(context, &registration, runner::unix_now()).await;
            }
        };
        let (swept, registrations) = tokio::join!(
            sweep::sweep(context, deadline, &|_| false),
            tokio::time::timeout_at(deadline, registrations),
        );

        let mut names = sweep::left_names(&swept);
        names.extend(undeleted.iter().map(|vm| vm.name.clone()));
        show(names, Phase::NotDeleted);
        let mut lines: Vec<String> = undeleted
            .iter()
            .map(|vm| format!("{} VM {}", vm.provider, vm.name))
            .collect();
        lines.extend(sweep::describe(&swept));
        if !lines.is_empty() {
            let lines: Vec<String> = lines.iter().map(|line| format!("  {line}")).collect();
            return Err(UpError::UndeletedVms {
                vms: lines.join("\n"),
            });
        }
        registrations.map_err(|_| UpError::CleanupTimedOut)?;
        Ok(targets)
    };
    runner::until_shutdown(&mut shutdown.subscribe(), cleanup)
        .await
        .unwrap_or(Err(UpError::CleanupInterrupted))
}

/// Deletes the VMs and registrations left once admission has ended, both at once within
/// [`FINAL_CLEANUP_BUDGET`], and returns a line for each VM the final pass listed and could not
/// delete.
///
/// Every runner task has ended or was cancelled, so no VM is protected.
/// The registrations of the `abandoned` runners stay, as their VMs may still run or appear.
async fn clean_up_at_stop(context: &Context, abandoned: &[String]) -> Vec<String> {
    let deadline = Instant::now() + FINAL_CLEANUP_BUDGET;
    let started = Instant::now();
    // The VMs the final pass listed and could not delete, once it is done.
    let left = Mutex::new(Vec::new());
    let show_progress = || {
        let registrations = context.records.registration_count();
        let vms = vm_rows(left.lock().clone(), Phase::NotDeleted, started);
        publish(
            context,
            Stage::CleaningUpRegistrations {
                left: registrations,
            },
            vms,
        );
    };
    let delete_vms = async {
        let swept = sweep::sweep(context, deadline, &|_| false).await;
        *left.lock() = sweep::left_names(&swept);
        show_progress();
        sweep::describe(&swept)
    };
    let registrations = tokio::time::timeout_at(
        deadline,
        resolve_registrations(context, abandoned, &show_progress),
    );
    let (vms_left, _) = tokio::join!(delete_vms, registrations);
    vms_left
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

/// Returns the VMs `names`, outside admission, in `phase` since `since`, the start of their
/// cleanup, for the status.
fn vm_rows(names: Vec<String>, phase: Phase, since: Instant) -> Vec<VmStatus> {
    names
        .into_iter()
        .map(|name| VmStatus {
            name,
            repository: None,
            label: None,
            phase,
            phases: vec![PhaseChange { phase, at: since }],
            job: None,
            job_end: None,
        })
        .collect()
}

/// Tries to delete every remaining runner registration, except those of the `abandoned`
/// runners, until all are resolved, calling `show_progress` after each attempt.
///
/// The VM of an abandoned runner may still run, so its registration stays for the next start,
/// which deletes the VM first.
/// The caller bounds the attempts, including a request that waits for a rate limit to pass.
/// A record whose request is cut short stays for the next start.
async fn resolve_registrations(context: &Context, abandoned: &[String], show_progress: &impl Fn()) {
    let eligible = || {
        let mut registrations = context.records.registrations();
        registrations.retain(|registration| !abandoned.contains(&registration.name));
        registrations
    };
    loop {
        let registrations = eligible();
        if registrations.is_empty() {
            return;
        }
        show_progress();
        for registration in registrations {
            runner::resolve_registration(context, &registration, runner::unix_now()).await;
            show_progress();
        }
        if eligible().is_empty() {
            return;
        }
        tokio::time::sleep(REGISTRATION_RETRY_INTERVAL).await;
    }
}

/// A runner task and the reservation it holds.
struct Tracked {
    id: RunnerId,
    /// The name of its VM.
    name: String,
    /// Where it creates its VM.
    location: LocationRecord,
    /// The repository its runner is for.
    repository: Repository,
    /// The label of its runner's kind.
    label: Label,
}

/// A finished demand read: the active jobs of a served repository, and the `ETag`s the read
/// leaves.
struct JobsRead {
    repository: RepositoryId,
    /// When the read started; it answers the questions asked until then.
    started: Instant,
    jobs: Result<Vec<Job>, GitHubError>,
    cache: PageCache,
}

/// A demand read in flight and the repository it reads, by id and by the name it reads under.
struct Reading<'a> {
    repository: Repository,
    read: BoxFuture<'a, JobsRead>,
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
    mut shutdown: watch::Receiver<bool>,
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
                        runner::notify(
                            &context.reporter,
                            &events,
                            Event::Checked {
                                rows: public,
                                reply: None,
                            },
                        );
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

/// A VM whose runner task ended without deleting it, which keeps its reservation until a
/// reconciliation pass shows it gone.
struct Leftover {
    id: RunnerId,
    name: String,
    location: LocationRecord,
}

/// How the admission loop ended.
struct Stopped {
    /// Why `up` stopped: the safety rule's error, or `Ok` after an interrupt.
    reason: Result<(), UpError>,
    /// The names of the runners whose tasks were cancelled at the drain deadline.
    abandoned: Vec<String>,
}

/// Lists the repositories in the background and runs the admission loop of [`admit`], which
/// creates VMs in `targets`, until a shutdown has stopped it.
async fn admit_until_shutdown(
    context: &Arc<Context>,
    shutdown: &watch::Sender<bool>,
    scope: Scope<'_>,
    targets: Vec<LocationRecord>,
) -> Stopped {
    let (events_sender, events) = mpsc::unbounded_channel();
    tokio::spawn(discover(
        Arc::clone(context),
        events_sender.clone(),
        shutdown.subscribe(),
    ));
    admit(
        Admitter::new(context, shutdown, events_sender, scope, targets),
        events,
    )
    .await
}

/// The admission loop: takes each listing, reads the demand of one served repository at a
/// time, starts runners, answers their questions, and runs a reconciliation pass every
/// [`RECONCILE_INTERVAL`], until a shutdown has stopped admission and every task ended or
/// [`DRAIN_BUDGET`] is spent.
///
/// A reservation is freed only when its VM is known to be gone.
/// The pass has a timer of its own, so neither the GitHub listing nor the rate limit delays
/// it, and the loop polls it beside everything else, so a hung provider call delays nothing.
/// A pass protects the VMs of the runner tasks running when each listing returns, so a VM is
/// protected from before its launch until its task ended, the task's own deletion included.
/// When the safety rule fails, the loop sets `shutdown` and returns its error once it stopped.
/// The tasks still running at the drain deadline are cancelled, and their registration records
/// stay for the next start.
async fn admit(mut state: Admitter<'_>, mut events: mpsc::UnboundedReceiver<Event>) -> Stopped {
    let context = state.context;
    let mut shutdown_flag = state.shutdown.subscribe();
    while !(state.drain_deadline.is_some() && state.tasks.is_empty()) {
        // Every change to what the status shows ends an iteration.
        state.publish();
        let wake = if state.drain_deadline.is_some() {
            None
        } else {
            state.start_read()
        };
        let holding = !state.tracked.lock().is_empty() || context.records.registration_count() > 0;
        tokio::select! {
            // A shutdown wins over anything that is ready at the same time, and the drain
            // deadline over the events still queued.
            biased;
            () = runner::stopping(&mut shutdown_flag), if state.drain_deadline.is_none() => {
                state.begin_stopping();
            }
            () = tokio::time::sleep_until(state.drain_deadline.unwrap_or_else(Instant::now)),
                if state.drain_deadline.is_some() => break,
            Some(event) = events.recv() => state.handle_event(event),
            Some(joined) = state.tasks.join_next_with_id() => state.task_ended(joined),
            () = tokio::time::sleep_until(state.scope.stale_at()),
                if state.drain_deadline.is_none() && holding => {
                if let Err(err) = state.scope.check_fresh(Instant::now(), holding) {
                    state.stop(err);
                }
            }
            () = tokio::time::sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() => {}
            read = finish(&mut state.reading) => {
                state.reading = None;
                state.demand_read(read);
            }
            () = tokio::time::sleep_until(state.next_pass),
                if state.drain_deadline.is_none() && state.pass.is_none() => state.start_pass(),
            swept = runner::poll_some(&mut state.pass) => state.pass_ended(&swept),
        }
    }

    let abandoned = state.abandon().await;
    Stopped {
        reason: state.stopped,
        abandoned,
    }
}

/// What the admission loop keeps besides the channels it waits on.
struct Admitter<'a> {
    context: &'a Arc<Context>,
    shutdown: &'a watch::Sender<bool>,
    events: mpsc::UnboundedSender<Event>,
    admission: Admission,
    scope: Scope<'a>,
    /// Each task returns whether it reported its VM gone with [`Event::VmGone`], which released
    /// its reservation already.
    tasks: JoinSet<bool>,
    /// The running tasks, whose VMs no reconciliation pass deletes; the pass in flight reads
    /// it.
    tracked: Arc<Mutex<HashMap<tokio::task::Id, Tracked>>>,
    leftovers: Vec<Leftover>,
    /// Where the runner tasks create their VMs, one location per provider.
    targets: Vec<LocationRecord>,
    /// The reconciliation pass in flight.
    pass: Option<BoxFuture<'a, Vec<Swept>>>,
    /// When the next reconciliation pass starts, once none is in flight.
    next_pass: Instant,
    /// The runners' questions, each answered by the first read of its repository that starts
    /// after it was asked.
    questions: Vec<Question>,
    /// The demand read in flight.
    reading: Option<Reading<'a>>,
    /// Whether demand reads pause for the rate limit.
    paused: bool,
    /// Once stopping began, when the runner tasks still running are cancelled.
    drain_deadline: Option<Instant>,
    stopped: Result<(), UpError>,
}

impl<'a> Admitter<'a> {
    fn new(
        context: &'a Arc<Context>,
        shutdown: &'a watch::Sender<bool>,
        events: mpsc::UnboundedSender<Event>,
        scope: Scope<'a>,
        targets: Vec<LocationRecord>,
    ) -> Self {
        Self {
            context,
            shutdown,
            events,
            admission: Admission::new(context.selection.config()),
            scope,
            tasks: JoinSet::new(),
            tracked: Arc::default(),
            leftovers: Vec::new(),
            targets,
            pass: None,
            // The cleanup at startup just ran.
            next_pass: Instant::now() + RECONCILE_INTERVAL,
            questions: Vec::new(),
            reading: None,
            paused: false,
            drain_deadline: None,
            stopped: Ok(()),
        }
    }

    /// Publishes the status of admission: its reservations, the served repositories' demand
    /// and the rate limit.
    fn publish(&self) {
        let context = self.context;
        context.reporter.publish(Status {
            stage: if self.drain_deadline.is_some() {
                Stage::Stopping
            } else {
                Stage::Serving
            },
            host: context.host.clone(),
            vms: self.admission.vms(),
            reserved_cpus: self.admission.reserved_cpus(),
            cpu_budget: u64::from(context.selection.config().cpu_budget.get()),
            reserved_memory: self.admission.reserved_memory(),
            memory_budget: context.selection.config().memory_budget,
            queue: self.scope.queue(),
            rate_limit: context.github.rate_limit_status(),
            skipped: context.selection.skipped().to_vec(),
        });
    }

    /// Starts the demand read [`Scope::next_read`] decides on while none is in flight, and
    /// returns when to decide again, if a read is to come.
    fn start_read(&mut self) -> Option<Instant> {
        if self.reading.is_some() {
            return None;
        }
        let context: &'a Context = self.context;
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
                let read = Box::pin({
                    let repository = repository.clone();
                    async move {
                        let jobs = context
                            .github
                            .active_jobs(&repository.name, &mut cache)
                            .await;
                        JobsRead {
                            repository: repository.id,
                            started: now,
                            jobs,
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

    fn begin_stopping(&mut self) {
        self.drain_deadline = Some(Instant::now() + DRAIN_BUDGET);
        self.context.reporter.print(
            "stopping: deleting every VM and runner registration; press Ctrl-C again to exit at once",
        );
        // Dropping the read cancels its requests, which only read.
        self.reading = None;
        for question in self.questions.drain(..) {
            answer(question.reply, false);
        }
        // The final cleanup lists and deletes again once the runner tasks are done.
        self.pass = None;
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Ask(question)
                if self.drain_deadline.is_some() || !self.scope.is_served(question.repository) =>
            {
                answer(question.reply, false);
            }
            Event::Ask(question) => {
                // A runner that asks to register is ready and waits for its confirmation.
                if matches!(question.kind, QuestionKind::Confirm) {
                    self.admission.set_phase(question.id, Phase::Confirming);
                }
                self.questions.push(question);
            }
            Event::Phase { id, phase } => self.admission.set_phase(id, phase),
            Event::JobStarted { id, job, at } => self.admission.start_job(id, job, at),
            Event::JobEnded { id, text, at } => self.admission.end_job(id, text, at),
            Event::VmGone { id } => self.admission.release(id),
            Event::Checked { rows, reply } => {
                if let Err(err) = self.scope.check(&rows, false, &self.held()) {
                    self.stop(err);
                }
                // `stop` sets the shutdown flag at once, while stopping begins on the next turn of
                // the loop.
                if let Some(reply) = reply {
                    answer(reply, !*self.shutdown.borrow());
                }
            }
            Event::Listed(listing) => self.listed(&listing),
        }
    }

    /// Takes the result of a runner task that ended; a task that failed reported nothing.
    fn task_ended(&mut self, joined: Result<(tokio::task::Id, bool), JoinError>) {
        let (task, reported_gone) = match joined {
            Ok((task, reported_gone)) => (task, reported_gone),
            Err(err) => {
                self.context
                    .reporter
                    .eprint(format!("a runner task failed: {err}"));
                (err.id(), false)
            }
        };
        let ended = self.tracked.lock().remove(&task);
        if let Some(Tracked {
            id, name, location, ..
        }) = ended
            && !reported_gone
        {
            // From now on a reconciliation pass may delete the VM.
            self.admission.set_phase(id, Phase::NotDeleted);
            self.leftovers.push(Leftover { id, name, location });
        }
    }

    /// Cancels the runner tasks still running once the loop ended, which only the drain
    /// deadline leaves, shows their VMs as not deleted, and returns the names of their
    /// runners.
    ///
    /// A task that ended by then counts as ended, although the loop did not take its result.
    async fn abandon(&mut self) -> Vec<String> {
        while let Some(joined) = self.tasks.try_join_next_with_id() {
            self.task_ended(joined);
        }
        let abandoned: Vec<String> = self
            .tracked
            .lock()
            .values()
            .map(|tracked| tracked.name.clone())
            .collect();
        if !abandoned.is_empty() {
            let context = self.context;
            context.reporter.eprint(format!(
                "{} runner tasks did not finish within {}; their registrations stay for the next \
                 start",
                abandoned.len(),
                age(DRAIN_BUDGET.as_secs())
            ));
            self.tasks.shutdown().await;
            for tracked in self.tracked.lock().values() {
                self.admission.set_phase(tracked.id, Phase::NotDeleted);
            }
            self.publish();
        }
        abandoned
    }

    /// Takes a listing: the safety rule checks it, and a complete one updates the served set.
    ///
    /// A change of the set drops the demand read in flight when its repository left or has
    /// another name now, and denies the questions of repositories that left.
    fn listed(&mut self, listing: &Listing) {
        match self.scope.apply(listing, &self.held(), Instant::now()) {
            Err(err) => self.stop(err),
            Ok(false) => {}
            Ok(true) => {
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
        }
    }

    /// Takes a finished demand read, which answers the questions about its repository asked
    /// before it started.
    ///
    /// A complete read answers them and admits runners from the demand it read alone; a
    /// failed read denies them and admits nothing.
    fn demand_read(&mut self, read: JobsRead) {
        let JobsRead {
            repository,
            started,
            jobs,
            cache,
        } = read;
        let answered: Vec<Question> = self
            .questions
            .extract_if(.., |question| {
                question.repository == repository && question.asked <= started
            })
            .collect();
        let demand = match self.scope.finish_read(repository, cache) {
            // The repository left the served set while it was read.
            None => None,
            Some(served) => match jobs {
                Ok(jobs) => {
                    served.failing = false;
                    let demand =
                        RepositoryDemand::new(served.repository.clone(), &jobs, &served.labels);
                    served.counted = Some(Counted::new(started, &demand));
                    Some(demand)
                }
                Err(err) => {
                    if !std::mem::replace(&mut served.failing, true) {
                        self.context.reporter.eprint(format!(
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
            return;
        };
        for question in answered {
            let value = match question.kind {
                QuestionKind::Confirm => self.admission.confirm(question.id, &demand),
                QuestionKind::MayRetire => self.admission.may_retire(question.id, &demand),
            };
            answer(question.reply, value);
        }
        self.spawn_admitted(&demand);
    }

    /// Starts a runner task for every runner the admission admits for `demand`.
    fn spawn_admitted(&mut self, demand: &RepositoryDemand) {
        let context = self.context;
        for admitted in
            self.admission
                .admit(demand, self.scope.kinds(), &context.owner, &context.host)
        {
            let provider = admitted.kind.provider;
            let Some(location) = self
                .targets
                .iter()
                .find(|target| target.provider == provider)
                .cloned()
            else {
                // The startup located the provider of every kind this run starts.
                context.reporter.vm_eprint(
                    &admitted.name,
                    format!("not launched: {provider} has no location"),
                );
                self.admission.release(admitted.id);
                continue;
            };
            let tracked = Tracked {
                id: admitted.id,
                name: admitted.name.clone(),
                location: location.clone(),
                repository: admitted.repository.clone(),
                label: admitted.kind.label.clone(),
            };
            let task = self.tasks.spawn({
                let context = Arc::clone(context);
                let events = self.events.clone();
                let shutdown = self.shutdown.subscribe();
                async move { runner::run(&context, admitted, location, events, shutdown).await }
            });
            self.tracked.lock().insert(task.id(), tracked);
        }
    }

    /// Starts a reconciliation pass, which ends by [`RECONCILE_INTERVAL`].
    fn start_pass(&mut self) {
        let context: &'a Context = self.context;
        let tracked = Arc::clone(&self.tracked);
        let ends_at = Instant::now() + RECONCILE_INTERVAL;
        self.pass = Some(Box::pin(async move {
            let protected = |name: &str| tracked.lock().values().any(|task| task.name == name);
            sweep::sweep(context, ends_at, &protected).await
        }));
    }

    /// Takes a finished reconciliation pass: each leftover it shows gone gives back its
    /// reservation.
    ///
    /// Only the full listing of the leftover's location counts, as the pass may have listed the
    /// VM while its task still ran and left it alone.
    fn pass_ended(&mut self, swept: &[Swept]) {
        self.pass = None;
        let gone = |leftover: &mut Leftover| {
            swept
                .iter()
                .any(|swept| swept.shows_gone(&leftover.location, &leftover.name))
        };
        for leftover in self.leftovers.extract_if(.., gone) {
            self.admission.release(leftover.id);
        }
        self.next_pass = Instant::now() + RECONCILE_INTERVAL;
    }

    /// Returns the repositories that hold a runner task or a registration record, with the
    /// consent the whole config gives them.
    fn held(&self) -> Vec<Held> {
        let config = self.context.selection.config();
        self.tracked
            .lock()
            .values()
            .map(|task| Held::task(config, &task.repository, &task.label))
            .chain(
                self.context
                    .records
                    .registrations()
                    .iter()
                    .map(|registration| Held::record(config, registration)),
            )
            .collect()
    }

    /// Reports why `up` stops and sets `shutdown`; `up` returns the first such error once it
    /// has cleaned up.
    fn stop(&mut self, err: UpError) {
        self.context.reporter.eprint(err.to_string());
        if self.stopped.is_ok() {
            self.stopped = Err(err);
        }
        self.shutdown.send_replace(true);
    }
}

/// Answers a runner's question; a runner cancelled while it asked no longer needs the answer.
fn answer(reply: oneshot::Sender<bool>, value: bool) {
    reply.send(value).ok();
}

/// Sets `shutdown` on every SIGINT or SIGTERM, and exits the process on one that comes while
/// `shutdown` is already set, whatever set it.
///
/// The exit writes nothing first, as an output that takes nothing must not keep the process
/// from exiting; the message of the first stop says what a second interrupt does.
fn watch_signals(shutdown: watch::Sender<bool>) -> Result<(), UpError> {
    let mut signals = Signals::new().map_err(UpError::Signals)?;
    tokio::spawn(async move {
        loop {
            signals.next().await;
            if shutdown.send_replace(true) {
                std::process::exit(130);
            }
        }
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
        Admitter, DRAIN_BUDGET, FINAL_CLEANUP_BUDGET, JobsRead, RECONCILE_INTERVAL,
        REGISTRATION_RETRY_INTERVAL, Reading, STARTUP_CLEANUP_BUDGET, Tracked, UpError, admit,
        clean_up_at_start, clean_up_at_stop, report_leftovers, resolve_registrations,
    };
    use crate::admission::RunnerId;
    use crate::config::{Config, HostResources, Label, ProviderKind};
    use crate::demand::Job;
    use crate::github::test_server::{self, Reply};
    use crate::github::{
        GitHub, ListedRepository, Listing, PageCache, Permissions, Repository, RepositoryId,
    };
    use crate::provider::Location;
    use crate::records::{LocationRecord, Records, RegistrationRecord, VmRecord};
    use crate::report::{Level, Message};
    use crate::runner::tests::{FakeProvider, context, unused_github};
    use crate::runner::{self, Event, Question, QuestionKind};
    use crate::scope::Scope;
    use crate::status::{LabelQueue, Phase, Stage, VmStatus};
    use crate::sweep;
    use googletest::prelude::*;
    use parking_lot::Mutex;
    use std::num::NonZeroU32;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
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
            "[[runners]]\nrepositories = [\"o/*\"]\nprovider = \"incus\"\nimage = \"i\"\n\
             cpus = 2\nmemory = \"2GiB\"\n",
            &HostResources {
                cpus: NonZeroU32::new(4).unwrap(),
                memory: "8GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        let shutdown = watch::Sender::new(false);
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
        let mut state = Admitter::new(&context, &shutdown, events, scope, vec![location()]);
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
        state.listed(&listing(&[(1, "o/r"), (3, "o/third")]));
        assert!(state.reading.is_some());
        assert!(state.questions.is_empty());
        assert_eq!(answer.await, Ok(false));

        // `o/r` was renamed, so its read is under an old name.
        state.listed(&listing(&[(1, "o/renamed"), (3, "o/third")]));
        assert!(state.reading.is_none());
    }

    /// A queued job for `label`.
    fn queued_job(label: &Label) -> Job {
        Job {
            id: 1,
            status: "queued".to_owned(),
            labels: vec![label.to_string()],
            created_at: "2026-11-28T03:00:00Z".to_owned(),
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
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope, vec![location()]);

        // A complete read with one queued job admits a runner, which launches.
        let started = now - Duration::from_secs(3);
        state.demand_read(JobsRead {
            repository: RepositoryId(1),
            started,
            jobs: Ok(vec![queued_job(&label)]),
            cache: PageCache::default(),
        });
        state.publish();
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
            state.publish();
            context.reporter.status().vms[0].phase
        };
        // Asking to register shows the runner as registering.
        let (reply, _answer) = oneshot::channel();
        state.handle_event(Event::Ask(Question {
            id,
            repository: RepositoryId(1),
            kind: QuestionKind::Confirm,
            asked: Instant::now(),
            reply,
        }));
        assert_eq!(phase(&mut state), Phase::Confirming);
        assert_eq!(phase(&mut state).to_string(), "registering");
        let demand = crate::demand::RepositoryDemand::new(
            Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            &[queued_job(&label)],
            std::slice::from_ref(&label),
        );
        assert!(state.admission.confirm(id, &demand));
        assert_eq!(phase(&mut state), Phase::Registering);
        for next in [Phase::Waiting, Phase::Running, Phase::Removing] {
            state.handle_event(Event::Phase { id, phase: next });
            assert_eq!(phase(&mut state), next);
        }

        // The VM is gone: its row and its reservation leave, while its task still runs.
        state.handle_event(Event::VmGone { id });
        state.publish();
        let published = context.reporter.status();
        assert_that!(published.vms, is_empty());
        assert_eq!(published.reserved_cpus, 0);
        assert_eq!(state.tasks.len(), 1);

        // A failed read keeps the earlier count and marks the total partial.
        state.demand_read(JobsRead {
            repository: RepositoryId(1),
            started: now,
            jobs: Err(crate::github::GitHubError::NoToken),
            cache: PageCache::default(),
        });
        state.publish();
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

    /// The final cleanup deletes the VMs left and the registrations at once, and ends once
    /// nothing is left.
    #[tokio::test(start_paused = true)]
    async fn the_final_cleanup_deletes_what_is_left() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeProvider::default();
        let context = context(fake.clone(), unused_github(), directory.path());
        let name = left_vm(&context, &fake);
        // A registration request older than a day is forgotten without asking GitHub.
        context
            .records
            .add_registration(RegistrationRecord {
                requested_at: 0,
                runner_id: None,
                ..registration("gh-runner-old", 0)
            })
            .unwrap();

        let started = Instant::now();
        let left = clean_up_at_stop(&context, &[]).await;

        // Nothing is left, without waiting for the budget.
        assert!(started.elapsed() < FINAL_CLEANUP_BUDGET);
        assert_that!(left, is_empty());
        assert!(!fake.has(&name));
        assert_that!(context.records.registrations(), is_empty());
        let published = context.reporter.status();
        assert_eq!(published.stage, Stage::CleaningUpRegistrations { left: 0 });
        assert_that!(published.vms, is_empty());
    }

    /// A final cleanup whose deletion of one VM hangs ends with the final minute, and reports
    /// and shows what it actually did: the other VM is deleted, and the hung one is left.
    #[tokio::test(start_paused = true)]
    async fn the_final_cleanup_ends_within_the_final_minute() {
        let directory = tempfile::tempdir().unwrap();
        let hung = vm_name();
        let fake = FakeProvider {
            hang_destroy_of: Some(hung.clone()),
            ..FakeProvider::default()
        };
        let context = context(fake.clone(), unused_github(), directory.path());
        let deleted = left_vm(&context, &fake);
        leave_vm(&context, &fake, &hung);

        let started = Instant::now();
        let left = clean_up_at_stop(&context, &[]).await;

        assert_eq!(started.elapsed(), FINAL_CLEANUP_BUDGET);
        assert!(!fake.has(&deleted));
        assert_that!(
            left,
            elements_are![eq(&format!("incus VM {hung} in default"))]
        );
        assert_that!(
            context.reporter.status().vms,
            elements_are![matches_pattern!(VmStatus {
                name: eq(hung.as_str()),
                phase: eq(&Phase::NotDeleted),
                ..
            })]
        );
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

    /// A runner task whose VM deletion never returns is cancelled at the drain deadline, its VM
    /// shows as not deleted, and its registration stays recorded for the next start.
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
        let shutdown = watch::Sender::new(false);
        let (events, received) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope, vec![location()]);

        // A read with one queued job starts a runner task, whose launch finds no capacity and
        // whose VM deletion then hangs.
        state.demand_read(JobsRead {
            repository: RepositoryId(1),
            started: now,
            jobs: Ok(vec![queued_job(&label)]),
            cache: PageCache::default(),
        });
        let name = state.tracked.lock().values().next().unwrap().name.clone();
        // The runner holds a registration, as a runner that ran a job does while its VM is
        // deleted.
        context
            .records
            .add_registration(registration(&name, 8))
            .unwrap();

        // Stop once the deletion hangs.
        let stop = async {
            entered.notified().await;
            shutdown.send_replace(true);
            Instant::now()
        };
        let (stopped, stopped_at) = tokio::join!(admit(state, received), stop);

        // The loop ends at the deadline and cancels the task, which drops the hung call, so
        // only the provider and the test still hold `entered`.
        assert_eq!(stopped_at.elapsed(), DRAIN_BUDGET);
        assert_that!(stopped.reason, ok(()));
        assert_that!(stopped.abandoned, elements_are![eq(name.as_str())]);
        assert_eq!(Arc::strong_count(&entered), 2);
        let messages = context.reporter.snapshot(Instant::now()).messages;
        assert_that!(
            messages,
            contains(field!(
                Message.text,
                eq(
                    "1 runner tasks did not finish within 2m; their registrations stay for the \
                     next start"
                )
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
        // Its registration is on disk for the next start.
        let reloaded = Records::load(directory.path()).unwrap();
        assert_that!(reloaded.registration(&name), some(anything()));
    }

    /// At the drain deadline, a task that ended before the loop took its result counts as
    /// ended, so only the task still running is cancelled and named.
    #[tokio::test]
    async fn a_task_that_ended_by_the_deadline_is_not_abandoned() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = idle_admitter(&context, &shutdown, events);
        let runner = |name: &str| tracked(&context, RunnerId::default(), name);
        let ended = state.tasks.spawn(async { false });
        state
            .tracked
            .lock()
            .insert(ended.id(), runner("gh-runner-ended"));
        let running = state.tasks.spawn(std::future::pending::<bool>());
        state
            .tracked
            .lock()
            .insert(running.id(), runner("gh-runner-running"));
        // The first task ends, and its result waits in the join set.
        while !ended.is_finished() {
            tokio::task::yield_now().await;
        }

        let abandoned = state.abandon().await;

        // Only the running task was cancelled, and the message counts it alone.
        assert_that!(abandoned, elements_are![eq("gh-runner-running")]);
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

    /// The final sweep leaves the registration of an abandoned runner, whose VM may still run,
    /// deletes the others, and ends once they are deleted.
    #[tokio::test]
    async fn the_registration_sweep_leaves_abandoned_runners() {
        let directory = tempfile::tempdir().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let respond: test_server::Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |request| {
                requests
                    .lock()
                    .push(format!("{} {}", request.method, request.path));
                Some(Reply::json(204, ""))
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        for record in [
            registration("gh-runner-abandoned", 8),
            registration("gh-runner-earlier", 7),
        ] {
            context.records.add_registration(record).unwrap();
        }

        let started = Instant::now();
        resolve_registrations(&context, &["gh-runner-abandoned".to_owned()], &|| {}).await;

        // Only the earlier runner's registration is deleted, without a wait to retry the
        // abandoned one.
        assert!(started.elapsed() < REGISTRATION_RETRY_INTERVAL);
        assert_that!(
            *requests.lock(),
            elements_are![eq("DELETE /repositories/1/actions/runners/7")]
        );
        assert_that!(
            Records::load(directory.path()).unwrap().registrations(),
            elements_are![matches_pattern!(RegistrationRecord {
                name: eq("gh-runner-abandoned"),
                ..
            })]
        );
    }

    /// A stop for the safety rule and a VM whose deletion failed: the reason is reported
    /// first, then the VM that is left, and `up` fails.
    #[tokio::test]
    async fn the_stop_reason_comes_before_what_is_left() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            Instant::now(),
        );
        let mut state = Admitter::new(&context, &shutdown, events, scope, vec![location()]);

        state.stop(UpError::StaleListing);
        let result = report_leftovers(
            &context,
            std::mem::replace(&mut state.stopped, Ok(())),
            &["incus VM gh-runner-stuck in default".to_owned()],
        );

        let messages = context.reporter.snapshot(Instant::now()).messages;
        let reason = messages.iter().position(|message| {
            message
                .text
                .starts_with("listing the repositories of the `gh` login failed")
        });
        let left = messages.iter().position(|message| {
            message.text
                == "not cleaned up: incus VM gh-runner-stuck in default; the next start retries"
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

    /// A socket that cannot be bound stops `up` only after it deleted the VM a crashed run of
    /// gh-runner 0.1 recorded, and before it lists the repositories to admit runners for.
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
            &watch::Sender::new(false),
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

    /// Runs only the signal watcher, for [`a_second_sigterm_exits_at_once_with_stderr_full`],
    /// with a stop under way that never ends on its own.
    #[test]
    #[ignore = "the signal test runs it in a child process"]
    fn signal_child() {
        let Ok(ready) = std::env::var("GH_RUNNER_SIGNAL_READY") else {
            return;
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                super::watch_signals(watch::Sender::new(false)).unwrap();
                std::fs::write(ready, "").unwrap();
                std::future::pending::<()>().await;
            });
    }

    /// A second SIGTERM exits the process at once with status 130, even with its standard
    /// error full, as the watcher writes nothing first.
    #[cfg(unix)]
    #[test]
    fn a_second_sigterm_exits_at_once_with_stderr_full() {
        use rustix::process::{Pid, Signal, kill_process};

        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("ready");
        // Large writes first, then single bytes, so not even a short line fits
        let (reader, writer) = std::io::pipe().unwrap();
        let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
        rustix::fs::fcntl_setfl(&writer, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
        while rustix::io::write(&writer, &[0; 4096]).is_ok() {}
        while rustix::io::write(&writer, &[0]).is_ok() {}
        rustix::fs::fcntl_setfl(&writer, flags).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "up::tests::signal_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("GH_RUNNER_SIGNAL_READY", &ready)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(writer)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the watcher did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let pid = Pid::from_child(&child);
        kill_process(pid, Signal::TERM).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        kill_process(pid, Signal::TERM).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                child.kill().ok();
                child.wait().ok();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(reader);
        assert_eq!(status.and_then(|status| status.code()), Some(130));
    }

    /// A runner's check that shows a repository turned public under a kind without consent
    /// stops `up`, and the runner is refused at once.
    #[tokio::test]
    async fn a_check_that_stops_up_refuses_the_runner() {
        let directory = tempfile::tempdir().unwrap();
        let context = Arc::new(context(
            FakeProvider::default(),
            unused_github(),
            directory.path(),
        ));
        let config = Config::parse(
            "[[runners]]\nrepositories = [\"o/*\"]\nprovider = \"incus\"\nimage = \"i\"\n\
             cpus = 2\nmemory = \"2GiB\"\n",
            &HostResources {
                cpus: NonZeroU32::new(4).unwrap(),
                memory: "8GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            config.runners.iter().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope, vec![location()]);
        let mut public = listing(&[(1, "o/r")]).rows;
        public[0].visibility = "public".to_owned();
        let (reply, decision) = oneshot::channel();

        state.handle_event(Event::Checked {
            rows: public,
            reply: Some(reply),
        });

        assert_eq!(decision.await, Ok(false));
        assert!(*shutdown.borrow());
    }

    /// The location of the test context's incus VMs.
    fn location() -> LocationRecord {
        LocationRecord {
            provider: ProviderKind::Incus,
            location: Location::new("default".to_owned()),
        }
    }

    /// Records the default location and creates a VM of the context's owner there in `fake`,
    /// as a run leaves one, and returns its name.
    fn left_vm(context: &crate::runner::Context, fake: &FakeProvider) -> String {
        let name = vm_name();
        leave_vm(context, fake, &name);
        name
    }

    /// Records the default location and creates the VM `name` there in `fake`.
    fn leave_vm(context: &crate::runner::Context, fake: &FakeProvider, name: &str) {
        context.records.add_location(&location()).unwrap();
        fake.vms.lock().insert(name.to_owned(), location().location);
    }

    /// Returns a new VM name of the test contexts' owner and runner kind.
    fn vm_name() -> String {
        let label = crate::runner::tests::config("small", 2, "2GiB").runners[0]
            .label
            .clone();
        crate::runner::tests::owner().new_name("host", &label)
    }

    /// Runs one whole reconciliation pass of `state`.
    async fn run_pass(state: &mut Admitter<'_>) {
        state.start_pass();
        let swept = runner::poll_some(&mut state.pass).await;
        state.pass_ended(&swept);
    }

    /// An admission loop for the test context's runner kind, serving nothing.
    fn idle_admitter<'a>(
        context: &'a Arc<crate::runner::Context>,
        shutdown: &'a watch::Sender<bool>,
        events: mpsc::UnboundedSender<Event>,
    ) -> Admitter<'a> {
        let scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            Instant::now(),
        );
        Admitter::new(context, shutdown, events, scope, vec![location()])
    }

    /// A VM of this installation that appears after `up` started, as one whose creation a
    /// stopped run left under way, is deleted by the next pass while `up` serves, and a user's
    /// VM with a similar name and a base image's build VM are left alone.
    #[tokio::test(start_paused = true)]
    async fn a_late_vm_is_deleted_by_the_next_pass() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeProvider::default();
        let context = Arc::new(context(fake.clone(), unused_github(), directory.path()));
        context.records.add_location(&location()).unwrap();
        let shutdown = watch::Sender::new(false);
        let (events, received) = mpsc::unbounded_channel();
        let state = idle_admitter(&context, &shutdown, events);
        let late = vm_name();
        let others = [
            "gh-runner-host-small-2c-2g-mine",
            "gh-runner-build-ubuntu22",
        ];

        let driver = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for name in others.iter().copied().chain([late.as_str()]) {
                fake.vms.lock().insert(name.to_owned(), location().location);
            }
            // The pass is due a reconciliation interval after admission began.
            tokio::time::sleep(RECONCILE_INTERVAL).await;
            shutdown.send_replace(true);
        };
        let (stopped, ()) = tokio::join!(admit(state, received), driver);

        assert_that!(stopped.reason, ok(()));
        assert!(!fake.has(&late));
        assert_that!(*fake.destroyed.lock(), elements_are![eq(&late)]);
        for other in others {
            assert!(fake.has(other), "{other}");
        }
    }

    /// The tracked name of a runner of the context's kind in `o/r`, at the default location.
    fn tracked(context: &crate::runner::Context, id: RunnerId, name: &str) -> Tracked {
        Tracked {
            id,
            name: name.to_owned(),
            location: location(),
            repository: Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            label: context.selection.config().runners[0].label.clone(),
        }
    }

    /// A pass decides what to delete once a listing returned, so the VM of a runner that
    /// started while the listing was under way, and appears in it, is never deleted, while an
    /// orphan is.
    #[tokio::test]
    async fn a_running_tasks_vm_is_never_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let gate = Arc::new(Notify::new());
        let fake = FakeProvider {
            inventory_gate: Some(Arc::clone(&gate)),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(fake.clone(), unused_github(), directory.path()));
        let orphan = left_vm(&context, &fake);
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = idle_admitter(&context, &shutdown, events);
        let live = vm_name();

        state.start_pass();
        let pass = runner::poll_some(&mut state.pass);
        let starting = async {
            // Admission starts a runner, whose VM appears before the listing reads.
            let task = state.tasks.spawn(std::future::pending::<bool>());
            let runner = tracked(&context, RunnerId::default(), &live);
            state.tracked.lock().insert(task.id(), runner);
            fake.vms.lock().insert(live.clone(), location().location);
            gate.notify_one();
        };
        tokio::join!(pass, starting);

        // Only the orphan was deleted.
        assert_that!(*fake.destroyed.lock(), elements_are![eq(&orphan)]);
        assert!(fake.has(&live));
    }

    /// A pass that listed a runner's VM while its task ran, and so left the VM alone, does not
    /// count as showing the VM gone once that task ends without deleting it: the reservation
    /// stays until a later pass deletes the VM.
    #[tokio::test(start_paused = true)]
    async fn a_pass_that_skipped_a_vm_does_not_release_it() {
        let directory = tempfile::tempdir().unwrap();
        let orphan = vm_name();
        let fake = FakeProvider {
            hang_destroy_of: Some(orphan.clone()),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(fake.clone(), unused_github(), directory.path()));
        leave_vm(&context, &fake, &orphan);
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let mut state = idle_admitter(&context, &shutdown, events);

        // A running runner, whose VM exists and holds a reservation
        let demand = crate::demand::RepositoryDemand::new(
            Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            &[queued_job(&label)],
            std::slice::from_ref(&label),
        );
        let kinds: Vec<_> = context.selection.kinds().collect();
        let [admitted] = state
            .admission
            .admit(&demand, &kinds, &context.owner, &context.host)
            .try_into()
            .unwrap();
        let live = admitted.name.clone();
        fake.vms.lock().insert(live.clone(), location().location);
        let task = state.tasks.spawn(std::future::pending::<bool>());
        let runner = tracked(&context, admitted.id, &live);
        state.tracked.lock().insert(task.id(), runner);

        // The pass lists both VMs, leaves the runner's alone and hangs deleting the orphan,
        // while the runner's task ends without deleting its VM.
        state.start_pass();
        let mut pass = state.pass.take().unwrap();
        let ending = async {
            while !fake.destroyed.lock().contains(&orphan) {
                tokio::task::yield_now().await;
            }
            task.abort();
            let joined = state.tasks.join_next_with_id().await.unwrap();
            state.task_ended(joined);
        };
        let (swept, ()) = tokio::join!(&mut pass, ending);
        state.pass_ended(&swept);
        assert!(fake.has(&live));
        assert_eq!(state.admission.reserved_cpus(), 2);

        // The next pass deletes the VM and gives the reservation back.
        run_pass(&mut state).await;
        assert!(!fake.has(&live));
        assert_eq!(state.admission.reserved_cpus(), 0);
    }

    /// A runner task that could not delete its VM leaves its reservation held: a pass that
    /// cannot list, or cannot delete the VM, keeps it, and the pass that deletes the VM gives
    /// it back.
    #[tokio::test]
    async fn a_reservation_is_released_only_once_its_vm_is_gone() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeProvider {
            fail_destroy: Arc::new(AtomicBool::new(true)),
            ..FakeProvider::default()
        };
        let context = Arc::new(context(fake.clone(), unused_github(), directory.path()));
        context.records.add_location(&location()).unwrap();
        let label = context.selection.config().runners[0].label.clone();
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(
            context.selection.kinds().collect(),
            None,
            &context.reporter,
            now,
        );
        assert!(scope.apply(&listing(&[(1, "o/r")]), &[], now).unwrap());
        let mut state = Admitter::new(&context, &shutdown, events, scope, vec![location()]);

        // A queued job starts a runner, whose launch leaves a VM it then fails to delete.
        state.demand_read(JobsRead {
            repository: RepositoryId(1),
            started: now,
            jobs: Ok(vec![queued_job(&label)]),
            cache: PageCache::default(),
        });
        let joined = state.tasks.join_next_with_id().await.unwrap();
        state.task_ended(joined);
        assert_eq!(state.admission.reserved_cpus(), 2);
        assert_that!(
            state.admission.vms(),
            elements_are![field!(VmStatus.phase, eq(&Phase::NotDeleted))]
        );

        // The location cannot be listed.
        fake.fail_inventory.store(true, Ordering::Relaxed);
        run_pass(&mut state).await;
        assert_eq!(state.admission.reserved_cpus(), 2);

        // The VM is listed, and its deletion fails.
        fake.fail_inventory.store(false, Ordering::Relaxed);
        run_pass(&mut state).await;
        assert_eq!(state.admission.reserved_cpus(), 2);

        // The VM is deleted.
        fake.fail_destroy.store(false, Ordering::Relaxed);
        run_pass(&mut state).await;
        assert_eq!(state.admission.reserved_cpus(), 0);
        assert_that!(state.admission.vms(), is_empty());
    }

    /// The startup records where this run creates VMs, lists every location an earlier run
    /// recorded, also once the config names another, deletes the VM it finds there, and keeps
    /// the location although it is empty now.
    #[tokio::test]
    async fn a_location_from_an_earlier_run_is_revisited() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeProvider::default();
        let context = context(fake.clone(), unused_github(), directory.path());
        // The earlier run's config named the place `old`; this one names none.
        let old = LocationRecord {
            provider: ProviderKind::Incus,
            location: Location::new("old".to_owned()),
        };
        context.records.add_location(&old).unwrap();
        let name = vm_name();
        fake.vms.lock().insert(name.clone(), old.location.clone());

        let result = clean_up_at_start(&context, &watch::Sender::new(false)).await;

        assert_that!(result, ok(elements_are![eq(&location())]));
        assert_that!(*fake.destroyed.lock(), elements_are![eq(&name)]);
        assert_that!(
            Records::load(directory.path()).unwrap().locations(),
            elements_are![eq(&old), eq(&location())]
        );
    }

    /// A location that cannot be listed in time is reported and does not keep the startup from
    /// admitting runners, while a VM in a location that lists is still deleted.
    #[tokio::test(start_paused = true)]
    async fn an_unlisted_location_does_not_fail_the_startup() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeProvider {
            hang_inventory_in: Some(Location::new("unmounted".to_owned())),
            ..FakeProvider::default()
        };
        let context = context(fake.clone(), unused_github(), directory.path());
        let unmounted = LocationRecord {
            provider: ProviderKind::Incus,
            location: Location::new("unmounted".to_owned()),
        };
        context.records.add_location(&unmounted).unwrap();
        let name = left_vm(&context, &fake);

        let started = Instant::now();
        let result = clean_up_at_start(&context, &watch::Sender::new(false)).await;

        assert_that!(result, ok(anything()));
        assert_eq!(started.elapsed(), STARTUP_CLEANUP_BUDGET);
        assert!(!fake.has(&name));
        let messages = context.reporter.snapshot(Instant::now()).messages;
        assert_that!(
            messages,
            contains(field!(
                Message.text,
                eq("listing the incus VMs in unmounted did not finish in time")
            ))
        );
    }

    /// A startup listing that hangs ends with the first interrupt as an error that admits
    /// nothing, and leaves the records as they were.
    #[tokio::test(start_paused = true)]
    async fn a_hung_listing_does_not_hold_up_a_stop_at_startup() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeProvider {
            hang_inventory_in: Some(location().location),
            ..FakeProvider::default()
        };
        let context = context(fake, unused_github(), directory.path());
        let recorded = VmRecord {
            name: "gh-runner-host-small-2c-2g-a1b2c3d4e5f6".to_owned(),
            provider: ProviderKind::Incus,
            location: None,
        };
        context.records.add_vm(recorded.clone()).unwrap();

        let shutdown = watch::Sender::new(false);
        let started = Instant::now();
        let interrupt = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            shutdown.send_replace(true);
        };
        let (result, ()) = tokio::join!(clean_up_at_start(&context, &shutdown), interrupt);

        assert_that!(result, err(matches_pattern!(UpError::CleanupInterrupted)));
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        // The recorded VM was deleted, and only its record is gone.
        let reloaded = Records::load(directory.path()).unwrap();
        assert_that!(reloaded.vms(), is_empty());
        assert_that!(reloaded.locations(), elements_are![eq(&location())]);
    }

    /// Registrations whose deletion stalls keep the startup from admitting anything once the
    /// startup budget is spent, although every VM was dealt with.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_registration_cleanup_fails_the_startup() {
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
        let result = clean_up_at_start(&context, &watch::Sender::new(false)).await;

        assert_that!(result, err(matches_pattern!(UpError::CleanupTimedOut)));
        assert_eq!(started.elapsed(), STARTUP_CLEANUP_BUDGET);
    }

    /// One location whose listing hangs holds up no other: the VM of a location that lists is
    /// deleted at once, and the pass ends with its budget.
    #[tokio::test(start_paused = true)]
    async fn a_hung_location_holds_up_no_other() {
        let directory = tempfile::tempdir().unwrap();
        let hung = LocationRecord {
            provider: ProviderKind::Incus,
            location: Location::new("hung".to_owned()),
        };
        let fake = FakeProvider {
            hang_inventory_in: Some(hung.location.clone()),
            ..FakeProvider::default()
        };
        let context = context(fake.clone(), unused_github(), directory.path());
        // The hung location comes first.
        context.records.add_location(&hung).unwrap();
        let name = left_vm(&context, &fake);

        let started = Instant::now();
        let deadline = started + RECONCILE_INTERVAL;
        let sweeping = sweep::sweep(&context, deadline, &|_: &str| false);
        let watching = async {
            while fake.has(&name) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            started.elapsed()
        };
        let (swept, deleted_after) = tokio::join!(sweeping, watching);

        assert!(deleted_after < Duration::from_secs(1), "{deleted_after:?}");
        assert_eq!(started.elapsed(), RECONCILE_INTERVAL);
        assert!(swept[1].shows_gone(&location(), &name));
        assert!(!swept[0].shows_gone(&hung, &name));
    }
}
