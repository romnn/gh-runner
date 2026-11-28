//! `gh-runner up`: clean up leftovers, list the repositories to serve, then admit runners for
//! their queued jobs until stopped.

use crate::admission::{Admission, RunnerId};
use crate::config::{Config, RepositoryName};
use crate::demand::{Job, RepositoryDemand};
use crate::error_chain;
use crate::github::{GitHub, GitHubError, Listing, PageCache, Repository, RepositoryId};
use crate::package::Packages;
use crate::provider::BoxFuture;
use crate::records::{self, Records, RecordsError};
use crate::runner::{self, Context, Event, Providers, Question, QuestionKind};
use crate::scope::{Next, STALE_LISTING, Scope};
use crate::ssh::{Ssh, SshError};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

/// A reason `gh-runner up` stopped with an error.
#[derive(Debug, thiserror::Error)]
pub enum UpError {
    /// A repository that is served, has runners, or is named exactly is public, at startup or
    /// since.
    #[error(
        "{repository} is public; gh-runner refuses public repositories, because pull requests \
         from forks could run code on this machine"
    )]
    PublicRepository {
        /// The public repository.
        repository: RepositoryName,
    },
    /// A repository named exactly, or one with runners, is missing from the repositories the
    /// `gh` login can see, or is not private, or the login does not administer it.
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
        "VMs an earlier run left behind could not be deleted; delete them, then start again:\n{vms}"
    )]
    UndeletedVms {
        /// One line per VM, naming its provider, name and location.
        vms: String,
    },
    /// Some VMs or registrations could not be deleted; the next start tries again.
    #[error("{count} VMs or runner registrations could not be cleaned up; the next start retries")]
    Leftovers {
        /// The number of records left.
        count: usize,
    },
}

/// How long a shutdown keeps trying to delete runner registrations once every runner task
/// has ended.
const REGISTRATION_CLEANUP_BUDGET: Duration = Duration::from_mins(1);

/// The time between two listings of the repositories.
const LISTING_INTERVAL: Duration = Duration::from_secs(30);

/// How long to wait between two tries to delete the remaining registrations.
const REGISTRATION_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Runs `gh-runner up` until SIGINT or SIGTERM, then deletes every VM and registration.
///
/// It takes the lock that keeps a second `up` away, deletes whatever an earlier run left
/// behind, and lists the repositories the `gh` login can see before admitting runners: every
/// exactly named repository must be private and administered by the login.
/// The safety rule of [`Scope::check`] stops it as an interrupt does, for example when a
/// repository it serves turns public.
/// An interrupt while it stops exits the process at once and leaves the cleanup to the next
/// start.
///
/// # Errors
///
/// Returns [`UpError::UndeletedVms`] when VMs an earlier run left behind cannot be deleted,
/// [`UpError::PublicRepository`], [`UpError::IneligibleRepository`] or
/// [`UpError::StaleListing`] when the safety rule stops it, [`UpError::Leftovers`] when some
/// VMs or registrations could not be deleted at the end, and the other variants when startup
/// fails.
pub async fn up(config: Config, providers: Providers, token: String) -> Result<(), UpError> {
    let shutdown = watch::Sender::new(false);
    watch_signals(shutdown.clone())?;

    // Startup
    let data_directory = records::data_directory()?;
    let _lock = records::lock(&data_directory)?;
    let logs = data_directory.join("logs");
    std::fs::create_dir_all(&logs).map_err(|source| UpError::Logs {
        path: logs.clone(),
        source,
    })?;
    let context = Arc::new(Context {
        providers,
        github: GitHub::new(token)?,
        records: Records::load(&data_directory)?,
        ssh: Ssh::prepare(&data_directory)?,
        packages: Packages::new(&data_directory),
        host: sysinfo::System::host_name().unwrap_or_default(),
        logs,
        config,
    });
    println!(
        "guest images authorize the SSH key {}",
        context.ssh.public_key_path().display()
    );

    // Leftovers of an earlier run, deleted whatever the repositories' visibility. A VM that
    // survives would hold CPUs and memory the budgets do not know about, so nothing starts.
    let mut undeleted = Vec::new();
    for vm in context.records.vms() {
        if !runner::delete_vm(&context, &vm).await {
            let location = vm
                .location
                .as_deref()
                .map(|location| format!(" in {location}"))
                .unwrap_or_default();
            undeleted.push(format!("  {} VM {}{location}", vm.provider, vm.name));
        }
    }
    for registration in context.records.registrations() {
        runner::resolve_registration(
            &context.github,
            &context.records,
            &registration,
            runner::unix_now(),
        )
        .await;
    }
    if !undeleted.is_empty() {
        return Err(UpError::UndeletedVms {
            vms: undeleted.join("\n"),
        });
    }

    for kind in &context.config.runners {
        println!(
            "runs-on: {}  ({} image {}, {} CPUs, {} memory)",
            kind.label, kind.provider, kind.image, kind.cpus, kind.memory
        );
    }
    // The repositories to serve, listed after the cleanup, so the records it left count as
    // runners for the safety rule.
    let mut scope = Scope::new(&context.config.runners, Instant::now());
    let held: Vec<Repository> = context
        .records
        .registrations()
        .into_iter()
        .map(|registration| registration.repository)
        .collect();
    // Startup holds no runners yet, so the whole listing is checked at its end.
    let listing = context.github.list_repositories(|_| {}).await;
    scope.apply(&listing, &held, Instant::now())?;
    if let Some(err) = listing.error {
        return Err(err.into());
    }
    scope.check_exact()?;

    let stopped = if *shutdown.borrow() {
        Ok(())
    } else {
        println!("waiting for queued jobs; press Ctrl-C to stop");
        let stopped = admit_until_shutdown(&context, &shutdown, scope).await;
        resolve_registrations(&context).await;
        stopped
    };

    let vms = context.records.vms();
    let registrations = context.records.registrations();
    for vm in &vms {
        eprintln!(
            "not cleaned up: {} VM {}; the next start retries",
            vm.provider, vm.name
        );
    }
    for registration in &registrations {
        eprintln!(
            "not cleaned up: runner registration {} in {}; the next start retries",
            registration.name, registration.repository.name
        );
    }
    let count = vms.len() + registrations.len();
    if count == 0 {
        stopped
    } else {
        Err(UpError::Leftovers { count })
    }
}

/// Tries to delete every remaining runner registration until all are resolved or
/// [`REGISTRATION_CLEANUP_BUDGET`] is spent.
///
/// The budget bounds every request, including one that waits for a rate limit to pass.
/// A record whose request is cut short stays for the next start.
async fn resolve_registrations(context: &Context) {
    let sweeps = async {
        loop {
            for registration in context.records.registrations() {
                runner::resolve_registration(
                    &context.github,
                    &context.records,
                    &registration,
                    runner::unix_now(),
                )
                .await;
            }
            if context.records.registrations().is_empty() {
                return;
            }
            tokio::time::sleep(REGISTRATION_RETRY_INTERVAL).await;
        }
    };
    // The caller reports the registrations left once the budget is spent.
    tokio::time::timeout(REGISTRATION_CLEANUP_BUDGET, sweeps)
        .await
        .ok();
}

/// A runner task, or a VM whose deletion is retried, and the reservation it holds.
struct Tracked {
    id: RunnerId,
    /// The name of its VM and VM record.
    name: String,
    /// The repository its runner is for.
    repository: Repository,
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
                        runner::notify(&events, Event::Checked(public));
                    }
                })
                .await
        })
        .await;
        let Some(listing) = listing else {
            return;
        };
        match &listing.error {
            Some(err) if !failing => eprintln!(
                "listing the repositories failed, trying again every {} seconds: {}",
                LISTING_INTERVAL.as_secs(),
                error_chain(err)
            ),
            _ => {}
        }
        failing = listing.error.is_some();
        runner::notify(&events, Event::Listed(listing));
    }
}

/// The admission loop: takes each listing, reads the demand of one served repository at a
/// time, starts runners, answers their questions, and retries deleting VMs, until a shutdown
/// has stopped admission and every task ended.
///
/// A reservation is freed only when its VM is known to be gone.
/// When the safety rule fails, the loop sets `shutdown` and returns its error once every task
/// ended.
async fn admit_until_shutdown(
    context: &Arc<Context>,
    shutdown: &watch::Sender<bool>,
    scope: Scope<'_>,
) -> Result<(), UpError> {
    let (events_sender, mut events) = mpsc::unbounded_channel();
    let mut shutdown_flag = shutdown.subscribe();
    tokio::spawn(discover(
        Arc::clone(context),
        events_sender.clone(),
        shutdown.subscribe(),
    ));
    let mut state = Admitter::new(context, shutdown, events_sender, scope);

    while !(state.stopping && state.tasks.is_empty()) {
        let wake = if state.stopping {
            None
        } else {
            state.start_read()
        };
        let holding = !state.tracked.is_empty() || !context.records.registrations().is_empty();
        tokio::select! {
            // A shutdown wins over anything that is ready at the same time.
            biased;
            () = runner::stopping(&mut shutdown_flag), if !state.stopping => state.begin_stopping(),
            Some(event) = events.recv() => state.handle_event(event),
            Some(joined) = state.tasks.join_next_with_id() => {
                let (task, reported_gone) = match joined {
                    Ok((task, reported_gone)) => (task, reported_gone),
                    Err(err) => {
                        eprintln!("a runner task failed: {err}");
                        (err.id(), false)
                    }
                };
                state.task_ended(task, reported_gone);
            }
            () = tokio::time::sleep_until(state.scope.stale_at()), if !state.stopping && holding => {
                if let Err(err) = state.scope.check_fresh(Instant::now(), holding) {
                    state.stop(err);
                }
            }
            () = tokio::time::sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() => {}
            read = finish(&mut state.reading) => {
                state.reading = None;
                state.demand_read(read);
            }
        }
    }
    state.stopped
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
    tracked: HashMap<tokio::task::Id, Tracked>,
    undeleted: Vec<Tracked>,
    /// The runners' questions, each answered by the first read of its repository that starts
    /// after it was asked.
    questions: Vec<Question>,
    /// The demand read in flight.
    reading: Option<Reading<'a>>,
    /// Whether demand reads pause for the rate limit.
    paused: bool,
    stopping: bool,
    stopped: Result<(), UpError>,
}

impl<'a> Admitter<'a> {
    fn new(
        context: &'a Arc<Context>,
        shutdown: &'a watch::Sender<bool>,
        events: mpsc::UnboundedSender<Event>,
        scope: Scope<'a>,
    ) -> Self {
        Self {
            context,
            shutdown,
            events,
            admission: Admission::new(&context.config),
            scope,
            tasks: JoinSet::new(),
            tracked: HashMap::new(),
            undeleted: Vec::new(),
            questions: Vec::new(),
            reading: None,
            paused: false,
            stopping: false,
            stopped: Ok(()),
        }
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
                println!(
                    "the GitHub rate limit is down to its reserve; reading no jobs until it resets"
                );
            } else {
                println!("the GitHub rate limit has reset; reading jobs again");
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
        self.stopping = true;
        println!(
            "stopping: deleting every VM and runner registration; press Ctrl-C again to exit at once"
        );
        // Dropping the read cancels its requests, which only read.
        self.reading = None;
        for question in self.questions.drain(..) {
            answer(question.reply, false);
        }
        // One last try for VMs that were not deleted yet.
        self.retry_deletions();
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Ask(question) if self.stopping || !self.scope.is_served(question.repository) => {
                answer(question.reply, false);
            }
            Event::Ask(question) => self.questions.push(question),
            Event::Phase { id, phase } => self.admission.set_phase(id, phase),
            Event::VmGone { id } => self.admission.release(id),
            Event::Checked(rows) => {
                if let Err(err) = self.scope.check(&rows, false, &self.held()) {
                    self.stop(err);
                }
            }
            Event::Listed(listing) => self.listed(&listing),
        }
    }

    fn task_ended(&mut self, task: tokio::task::Id, reported_gone: bool) {
        if let Some(ended) = self.tracked.remove(&task)
            && !reported_gone
        {
            // A VM without a record was never created, or a retry deleted it.
            if !self.context.records.has_vm(&ended.name) {
                self.admission.release(ended.id);
            } else if !self.stopping {
                self.undeleted.push(ended);
            }
        }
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
        self.retry_deletions();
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
                    Some(RepositoryDemand::new(
                        served.repository.clone(),
                        &jobs,
                        &served.labels,
                    ))
                }
                Err(err) => {
                    if !std::mem::replace(&mut served.failing, true) {
                        eprintln!(
                            "reading the jobs of {} failed, starting nothing for it until it reads cleanly: {}",
                            served.repository.name,
                            error_chain(&err)
                        );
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
        for admitted in self.admission.admit(demand, &self.context.config.runners) {
            let id = admitted.id;
            let repository = admitted.repository.clone();
            let name = runner::new_name(&self.context.host, &admitted.kind.label);
            let task = self.tasks.spawn({
                let context = Arc::clone(self.context);
                let name = name.clone();
                let events = self.events.clone();
                let shutdown = self.shutdown.subscribe();
                async move { runner::run(&context, admitted, name, events, shutdown).await }
            });
            self.tracked.insert(
                task.id(),
                Tracked {
                    id,
                    name,
                    repository,
                },
            );
        }
    }

    /// Starts another attempt to delete each VM that is left.
    ///
    /// An attempt reports nothing itself: the loop finds the VM gone once its record is.
    fn retry_deletions(&mut self) {
        for leftover in self.undeleted.drain(..) {
            let task = self.tasks.spawn({
                let context = Arc::clone(self.context);
                let name = leftover.name.clone();
                async move {
                    if let Some(vm) = context.records.vms().into_iter().find(|vm| vm.name == name) {
                        runner::delete_vm(&context, &vm).await;
                    }
                    false
                }
            });
            self.tracked.insert(task.id(), leftover);
        }
    }

    /// Returns the repositories that hold a runner task or a registration record.
    fn held(&self) -> Vec<Repository> {
        self.tracked
            .values()
            .map(|task| task.repository.clone())
            .chain(
                self.context
                    .records
                    .registrations()
                    .into_iter()
                    .map(|registration| registration.repository),
            )
            .collect()
    }

    /// Reports why `up` stops and sets `shutdown`; `up` returns the first such error once it
    /// has cleaned up.
    fn stop(&mut self, err: UpError) {
        eprintln!("{err}");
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
fn watch_signals(shutdown: watch::Sender<bool>) -> Result<(), UpError> {
    let mut signals = Signals::new().map_err(UpError::Signals)?;
    tokio::spawn(async move {
        loop {
            signals.next().await;
            if shutdown.send_replace(true) {
                eprintln!(
                    "interrupted while stopping: exiting without cleaning up; the next start deletes what is left"
                );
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
    use super::{Admitter, JobsRead, Reading};
    use crate::admission::RunnerId;
    use crate::config::{Config, HostResources};
    use crate::github::{ListedRepository, Listing, Permissions, Repository, RepositoryId};
    use crate::runner::tests::{FakeProvider, context, unused_github};
    use crate::runner::{Question, QuestionKind};
    use crate::scope::Scope;
    use std::num::NonZeroU32;
    use std::sync::Arc;
    use tokio::sync::{mpsc, oneshot, watch};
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
            HostResources {
                cpus: NonZeroU32::new(4).unwrap(),
                memory: "8GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        let shutdown = watch::Sender::new(false);
        let (events, _events) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut scope = Scope::new(&config.runners, now);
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
        state.listed(&listing(&[(1, "o/r"), (3, "o/third")]));
        assert!(state.reading.is_some());
        assert!(state.questions.is_empty());
        assert_eq!(answer.await, Ok(false));

        // `o/r` was renamed, so its read is under an old name.
        state.listed(&listing(&[(1, "o/renamed"), (3, "o/third")]));
        assert!(state.reading.is_none());
    }
}
