//! One runner's life: launch its VM, register it, run its job, and delete everything again.

use crate::admission::{Admitted, RunnerId};
use crate::config::{Label, ProviderKind, RunnerKind};
use crate::error_chain;
use crate::github::{
    Deletion, GitHub, GitHubError, JitConfig, ListedRepository, Listing, Repository, RepositoryId,
};
use crate::guest::{self, GuestError};
use crate::package::{PackageError, Packages};
use crate::provider::{BoxFuture, Destroyed, LaunchError, Provider, Vm, VmSpec};
use crate::records::{Records, RecordsError, RegistrationRecord, VmRecord};
use crate::report::Reporter;
use crate::selection::Selection;
use crate::ssh::{EndRequest, RunnerSession};
use crate::ssh::{Ssh, SshError};
use crate::status::{Phase, age};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

/// How long a VM may take to accept an SSH login after it launched.
const SSH_TIMEOUT: Duration = Duration::from_mins(10);

/// How often to try an SSH login while a VM boots.
const SSH_PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// How often to check whether a waiting runner has started its job.
const JOB_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// How long a runner may wait for a job before it may retire.
pub(crate) const IDLE_LIMIT: Duration = Duration::from_mins(10);

/// How long a stop waits for a runner to end its job before it deletes the VM.
///
/// A runner asked to stop ends its job within seconds; the rest of the drain's two minutes
/// leaves time to delete the VM.
const JOB_END_LIMIT: Duration = Duration::from_mins(1);

/// The longest VM name: incus instance names are hostnames.
const MAX_NAME_LEN: usize = 63;

/// How long after a failed try at deleting its VM a runner task tries again.
const DELETION_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// How long to wait between two tries to delete the registration of a runner that ended, while
/// `up` serves.
///
/// Long enough for many of them to stay within GitHub's rate limit, as a registration request
/// that GitHub left unanswered stays recorded for a day.
pub(crate) const LEFT_REGISTRATION_INTERVAL: Duration = Duration::from_mins(5);

/// How long after a launch was requested it may still create its VM when nobody saw it
/// return, as when `up` was killed or its drain deadline cancelled the launch.
///
/// It is long, as wall time also passes while the machine sleeps and the provider creates
/// nothing.
pub(crate) const LAUNCH_SETTLE_TIME: Duration = Duration::from_hours(24);

/// The providers, one per [`ProviderKind`].
pub struct Providers {
    /// The incus provider.
    pub incus: Box<dyn Provider>,
    /// The tart provider.
    pub tart: Box<dyn Provider>,
}

impl Providers {
    pub(crate) fn get(&self, kind: ProviderKind) -> &dyn Provider {
        match kind {
            ProviderKind::Incus => self.incus.as_ref(),
            ProviderKind::Tart => self.tart.as_ref(),
        }
    }
}

/// What every runner task shares.
pub(crate) struct Context {
    /// The whole config and the runner kinds this run starts runners for.
    pub(crate) selection: Selection,
    pub(crate) providers: Providers,
    pub(crate) github: GitHub,
    pub(crate) records: Records,
    pub(crate) ssh: Ssh,
    pub(crate) packages: Packages,
    /// This machine's name, as it may appear in a VM name.
    pub(crate) host: String,
    /// Where a runner's output goes while it runs.
    pub(crate) logs: PathBuf,
    /// Where the session's status and messages go.
    pub(crate) reporter: Arc<Reporter>,
    /// The reasons each provider gave for refusing launches since a launch on it got through,
    /// so that launches retried for a reason already given do not repeat it.
    pub(crate) refusals: parking_lot::Mutex<HashMap<ProviderKind, HashSet<String>>>,
}

/// A runner task's or the listing task's message to the admission loop.
#[derive(Debug)]
pub(crate) enum Event {
    /// A question the loop answers from the next complete read of the runner's repository.
    Ask(Question),
    /// The runner moved to another phase.
    Phase { id: RunnerId, phase: Phase },
    /// The runner started its job at `at`, the job's id in its workflow when known.
    JobStarted {
        id: RunnerId,
        job: Option<String>,
        at: Instant,
    },
    /// The runner's job ended at `at`, as `text` describes.
    JobEnded {
        id: RunnerId,
        text: String,
        at: Instant,
    },
    /// The runner's VM is gone, or was never launched, which frees its reservation.
    VmGone { id: RunnerId },
    /// Repositories as GitHub described them just now on a page of a listing, for the safety
    /// rule.
    Checked { rows: Vec<ListedRepository> },
    /// A listing of the repositories the `gh` login can see.
    Listed(Listing),
}

/// A runner's question to the admission loop.
#[derive(Debug)]
pub(crate) struct Question {
    pub(crate) id: RunnerId,
    pub(crate) repository: RepositoryId,
    pub(crate) kind: QuestionKind,
    /// When the runner asked; only a read that started later answers it.
    pub(crate) asked: Instant,
    pub(crate) reply: oneshot::Sender<bool>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum QuestionKind {
    /// May the runner register? See [`crate::admission::Admission::confirm`].
    Confirm,
    /// May the idle runner retire? See [`crate::admission::Admission::may_retire`].
    MayRetire,
}

/// A runner's failure after its VM launched.
#[derive(Debug, thiserror::Error)]
enum ServeError {
    #[error("the VM did not accept an SSH login within {} minutes", SSH_TIMEOUT.as_secs() / 60)]
    SshTimeout,
    #[error(transparent)]
    Ssh(#[from] SshError),
    #[error(transparent)]
    Package(#[from] PackageError),
    #[error(transparent)]
    GitHub(#[from] GitHubError),
    #[error(transparent)]
    Records(#[from] RecordsError),
    #[error(transparent)]
    Guest(#[from] GuestError),
    #[error("failed to write the runner log {path}")]
    Log {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Whether a runner has started its job, as far as a probe could tell.
#[derive(Clone, Debug, PartialEq, Eq)]
enum JobState {
    /// It started the job with this id in its workflow, if the guest named it.
    Started(Option<String>),
    NotStarted,
    Unknown,
}

/// Reads the output of [`guest::job_id_script`]: the job's id, if the guest named one.
///
/// The id comes from the guest, where the job may have changed it, so only an id as GitHub
/// allows it in a workflow counts: a letter or `_`, then letters, digits, `-` and `_`, at most
/// [`guest::MAX_JOB_LEN`] long.
/// Anything else, which could hold what a terminal takes as commands, names no job.
fn job_id(output: &str) -> Option<String> {
    let id = output.lines().next()?.trim();
    let mut characters = id.chars();
    let valid = id.len() <= guest::MAX_JOB_LEN
        && characters
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    valid.then(|| id.to_owned())
}

/// Describes how the runner wrapper ended with `status` after running `job`, its id if
/// known, `seconds` after a probe saw the job start, or `None` when only the probe after the
/// end saw it, its output kept in `log` when it failed.
fn job_end_text(
    job: Option<&str>,
    seconds: Option<u64>,
    status: ExitStatus,
    log: &std::path::Path,
) -> String {
    let job = job.map(|job| format!(" {job}")).unwrap_or_default();
    let after = seconds
        .map(|seconds| format!(" after {}", age(seconds)))
        .unwrap_or_default();
    if status.success() {
        format!("job{job} finished{after}")
    } else {
        format!(
            "job{job} finished{after}, and the runner exited with {status}; its output is in {}",
            log.display()
        )
    }
}

/// The job a runner started.
struct StartedJob {
    /// Its id in its workflow, if the guest named it.
    job: Option<String>,
    /// When a probe saw it start, `None` when it was seen only after the runner ended.
    seen_at: Option<Instant>,
}

/// Runs one admitted runner from launch to cleanup, and keeps its VM until the VM is gone.
///
/// It sends [`Event::VmGone`] once its VM is gone, or at once when it launched none, as when a
/// shutdown came first or the VM's record could not be written.
/// That event is the only release of the runner's reservation, so a VM whose deletion keeps
/// failing keeps its reservation and its repository held.
/// A shutdown never interrupts a launch, a registration request or a try at deleting the VM,
/// whose results could appear after the cleanup looked for them; it ends every other step at
/// once.
/// A runner whose shutdown began before its launch launches nothing.
/// A task that `up` cancels at its drain deadline leaves its records to the cleanup after the
/// drain and the next start.
pub(crate) async fn run(
    context: &Context,
    admitted: Admitted,
    events: mpsc::UnboundedSender<Event>,
    mut shutdown: watch::Receiver<Stop>,
) {
    let Admitted {
        id,
        name,
        repository,
        kind,
    } = admitted;
    let reporter = &context.reporter;
    let provider = context.providers.get(kind.provider);
    let configured = context.selection.config().location(kind.provider);
    // A shutdown that began before the record is written skips the launch and leaves no
    // record, so no cleanup has to delete a VM that was never created.
    // A shutdown that begins after this step finds the launch under way: the drain lets it
    // end or cancels it at its deadline, and the record written below covers its VM, as
    // ADR 16 decides.
    let Some(location) = until_shutdown(&mut shutdown, provider.location(configured)).await else {
        notify(reporter, &events, Event::VmGone { id });
        return;
    };
    let location = match location {
        Ok(location) => location,
        Err(err) => {
            reporter.vm_eprint(
                &name,
                format!("not launched: {}", error_chain(err.as_ref())),
            );
            notify(reporter, &events, Event::VmGone { id });
            return;
        }
    };
    let mut record = VmRecord {
        name: name.clone(),
        provider: kind.provider,
        location,
        launching_since: Some(unix_now()),
    };
    if let Err(err) = context.records.add_vm(record.clone()) {
        // Without a record the VM was never created.
        reporter.vm_eprint(&name, format!("not launched: {}", error_chain(&err)));
        notify(reporter, &events, Event::VmGone { id });
        return;
    }

    let spec = VmSpec {
        name: name.clone(),
        image: kind.image.clone(),
        cpus: kind.cpus,
        memory: kind.memory,
        disk: kind.disk,
        location: record.location.clone(),
    };
    let launched = provider.launch(&spec).await;
    // Once the launch returned, whatever its result, a deletion that finds no VM drops the
    // record. A failed launch whose VM incus still creates is then left behind, as ADR 16
    // accepts: keeping the record of every failed launch would pile up one per poll while a
    // launch keeps failing, as for a missing image.
    record.launching_since = None;
    if let Err(err) = context.records.vm_launched(&name) {
        reporter.vm_eprint(&name, error_chain(&err));
    }
    match launched {
        Ok(vm) => {
            context.refusals.lock().remove(&kind.provider);
            reporter.vm_print(&name, format!("launched at {}", vm.address));
            let runner = Runner {
                context,
                id,
                name: &name,
                repository: &repository,
                kind: &kind,
                vm,
                events: &events,
            };
            if let Err(err) = runner.serve(&mut shutdown).await {
                reporter.vm_eprint(&name, error_chain(&err));
            }
        }
        Err(LaunchError::NoCapacity { reason }) => {
            // A session event, as it concerns the provider rather than this VM.
            let new = context
                .refusals
                .lock()
                .entry(kind.provider)
                .or_default()
                .insert(reason.clone());
            if new {
                reporter.print(format!(
                    "{} has no capacity now, as {reason}; launches wait until it has",
                    kind.provider
                ));
            }
        }
        Err(LaunchError::Other(err)) => {
            reporter.vm_eprint(
                &name,
                format!("launch failed: {}", error_chain(err.as_ref())),
            );
        }
    }

    notify(
        reporter,
        &events,
        Event::Phase {
            id,
            phase: Phase::Removing,
        },
    );
    remove(context, id, &record, &events, &mut shutdown).await;
}

/// Deletes the VM of the runner `id` until it is gone, then sends [`Event::VmGone`], and
/// deletes the runner's registration, if one is recorded, until that is gone too.
///
/// Each failed try at the VM is followed by one at the registration as well.
/// A failure is reported once for each new reason.
/// A failed try at the VM is followed by the next one [`DELETION_RETRY_INTERVAL`] later,
/// which cuts short a registration deletion that still waits, as for a GitHub rate limit;
/// the registration's record stays for a later try.
/// From a shutdown on, `up` alone deletes registrations, so the shutdown cuts the task's
/// deletion of its registration and its wait short, and the next try at the VM is the last.
/// A VM the last try does not delete keeps its record for the cleanup after the drain.
async fn remove(
    context: &Context,
    id: RunnerId,
    record: &VmRecord,
    events: &mpsc::UnboundedSender<Event>,
    shutdown: &mut watch::Receiver<Stop>,
) {
    let mut reported = None;
    loop {
        // A try that starts once a shutdown began is the last.
        let last = *shutdown.borrow() != Stop::None;
        let VmDeletion::Failed(reason) = delete_vm(context, record).await else {
            notify(&context.reporter, events, Event::VmGone { id });
            let registration =
                resolve_until_gone(context, &record.name, LEFT_REGISTRATION_INTERVAL);
            until_shutdown(shutdown, registration).await;
            return;
        };
        // A reason an earlier try reported already is not repeated.
        if reported.as_ref() != Some(&reason) {
            let retry = if last {
                String::new()
            } else {
                format!(
                    "; trying again every {} seconds",
                    DELETION_RETRY_INTERVAL.as_secs()
                )
            };
            context.reporter.vm_eprint(
                &record.name,
                format!("deleting the VM failed: {reason}{retry}"),
            );
            reported = Some(reason);
        }
        if last {
            return;
        }
        // The deadline starts at the failed try, so the registration cannot delay the next.
        let retry_at = Instant::now() + DELETION_RETRY_INTERVAL;
        let registration = resolve_until_gone(context, &record.name, LEFT_REGISTRATION_INTERVAL);
        let registration = tokio::time::timeout_at(retry_at, registration);
        until_shutdown(shutdown, registration).await;
        until_shutdown(shutdown, tokio::time::sleep_until(retry_at)).await;
    }
}

/// Tries to delete the registration of the runner `name` until its record is gone, every
/// `interval`, and reports each new reason that it stays.
///
/// A registration is tried also while its VM may still run: GitHub refuses one that runs a
/// job, and one it deletes takes no new job.
/// A registration whose VM is still recorded stays on a 404, and a later try drops it once the
/// VM's deletion removed the VM record.
/// The caller bounds the tries, including a request that waits for a rate limit to pass.
/// A record whose request is cut short stays for the next start.
pub(crate) async fn resolve_until_gone(context: &Context, name: &str, interval: Duration) {
    let mut reported = None;
    while let Some(registration) = context.records.registration(name) {
        let Err(reason) = resolve_registration(context, &registration, unix_now()).await else {
            return;
        };
        if reported.as_ref() != Some(&reason) {
            context.reporter.vm_eprint(name, reason.clone());
            reported = Some(reason);
        }
        tokio::time::sleep(interval).await;
    }
}

/// A runner whose VM runs.
struct Runner<'a> {
    context: &'a Context,
    id: RunnerId,
    /// The name of the VM and of the runner on GitHub.
    name: &'a str,
    repository: &'a Repository,
    kind: &'a RunnerKind,
    vm: Vm,
    events: &'a mpsc::UnboundedSender<Event>,
}

impl Runner<'_> {
    /// Registers the runner and runs it until its job ends, it retires, or a shutdown.
    async fn serve(&self, shutdown: &mut watch::Receiver<Stop>) -> Result<(), ServeError> {
        let Self {
            context,
            name,
            repository,
            vm,
            ..
        } = self;

        // Copy the runner package before registering, which keeps the time a registered
        // runner is not yet listening short.
        let prepared = until_shutdown(shutdown, async {
            self.wait_for_ssh().await?;
            self.copy_package().await
        })
        .await;
        let Some(package_name) = prepared else {
            return Ok(());
        };
        let package_name = package_name?;

        let Some(jit_config) = self.register(shutdown).await? else {
            return Ok(());
        };
        context.reporter.vm_print(
            name,
            format!(
                "registered in {} as runner {}",
                repository.name, jit_config.runner_id
            ),
        );
        if *shutdown.borrow() != Stop::None {
            return Ok(());
        }

        // Run
        let sets_disk = self.kind.disk.is_some();
        let start = guest::runner_start(vm.os, &package_name, &jit_config.encoded, sets_disk)?;
        let log_path = self.log_path();
        let log = std::fs::File::create(&log_path).map_err(|source| ServeError::Log {
            path: log_path.clone(),
            source,
        })?;
        let mut session = context.ssh.start_runner(vm, start, log).await?;
        self.notify(Event::Phase {
            id: self.id,
            phase: Phase::Waiting,
        });
        let runner_id = jit_config.runner_id;
        let waiting_since = Instant::now();
        let mut started: Option<StartedJob> = None;
        let mut next_probe = Instant::now() + JOB_CHECK_INTERVAL;
        let mut probe: Option<BoxFuture<'_, JobState>> = None;
        let mut retirement: Option<BoxFuture<'_, bool>> = None;
        loop {
            let may_probe = started.is_none() && probe.is_none() && retirement.is_none();
            tokio::select! {
                // A shutdown wins over anything that is ready at the same time.
                biased;
                () = stopping(shutdown) => {
                    self.stop_runner(vm, &mut session, shutdown).await;
                    return Ok(());
                }
                status = session.wait() => {
                    let status = status.map_err(|source| SshError::Spawn { program: "ssh", source })?;
                    if started.is_none()
                        && let JobState::Started(job) = self.job_state_at_exit(probe.take()).await
                    {
                        started = Some(StartedJob { job, seen_at: None });
                    }
                    self.report_exit(status, started.as_ref(), &log_path);
                    return Ok(());
                }
                () = tokio::time::sleep_until(next_probe), if may_probe => {
                    probe = Some(Box::pin(self.job_state()));
                }
                state = poll_some(&mut probe) => {
                    probe = None;
                    next_probe = Instant::now() + JOB_CHECK_INTERVAL;
                    match state {
                        JobState::Started(job) => {
                            let at = Instant::now();
                            self.notify(Event::JobStarted { id: self.id, job: job.clone(), at });
                            let text = match &job {
                                Some(job) => format!("job {job} started"),
                                None => "job started".to_owned(),
                            };
                            context.reporter.vm_print(name, text);
                            started = Some(StartedJob { job, seen_at: Some(at) });
                        }
                        JobState::NotStarted if waiting_since.elapsed() >= IDLE_LIMIT => {
                            retirement = Some(Box::pin(self.retire(runner_id)));
                        }
                        JobState::NotStarted | JobState::Unknown => {}
                    }
                }
                retired = poll_some(&mut retirement) => {
                    retirement = None;
                    if retired {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Lets the runner of `session` end its job, as [`let_runner_end`] does, and says so when
    /// it did not end in time.
    async fn stop_runner(
        &self,
        vm: &Vm,
        session: &mut RunnerSession,
        shutdown: &mut watch::Receiver<Stop>,
    ) {
        if !let_runner_end(&self.context.ssh, vm, session, shutdown).await {
            self.context.reporter.vm_print(
                self.name,
                format!(
                    "its runner did not end within {} seconds; deleting its VM",
                    JOB_END_LIMIT.as_secs()
                ),
            );
        }
    }

    /// Registers the runner once the admission loop confirms it, or returns `None` when the
    /// loop refuses or a shutdown came before the request was sent.
    ///
    /// The loop confirms it from one read of its repository that started after it asked: a
    /// queued job is left for it, and GitHub still describes the repository by its id and name
    /// as one its kind may serve, a description the loop also applied the safety rule to.
    /// No other request comes between the confirmation and the registration request, so no
    /// later read can find the job gone before the request is sent.
    /// The request does not wait for a rate-limit backoff, so during one the runner asks again
    /// instead, and the next read follows the backoff.
    /// The registration record is saved before the request is sent.
    /// Once sent, the request settles even during a shutdown, as its runner could appear after
    /// the cleanup looked.
    async fn register(
        &self,
        shutdown: &mut watch::Receiver<Stop>,
    ) -> Result<Option<JitConfig>, ServeError> {
        let Self {
            context,
            name,
            repository,
            kind,
            ..
        } = self;
        let label = &kind.label;
        loop {
            if !self.ask(QuestionKind::Confirm).await {
                context.reporter.vm_print(
                    name,
                    "not registering: no queued job is left for it, or its repository changed",
                );
                return Ok(None);
            }
            if !context.github.backing_off() {
                break;
            }
        }
        context.records.add_registration(RegistrationRecord {
            repository: (*repository).clone(),
            name: (*name).to_owned(),
            runner_id: None,
            requested_at: unix_now(),
            label: Some(label.as_str().to_owned()),
            public_consent: kind.allows_public(repository.id.0),
        })?;
        // The last moment a shutdown wins: the request is not sent yet.
        if *shutdown.borrow() != Stop::None {
            context.records.remove_registration(name)?;
            return Ok(None);
        }
        match context
            .github
            .generate_jit_config(
                &repository.name,
                name,
                label,
                guest::work_folder(self.vm.os),
            )
            .await
        {
            Ok(jit_config) => {
                context.records.set_runner_id(name, jit_config.runner_id)?;
                Ok(Some(jit_config))
            }
            // GitHub refused the request, so it created no runner.
            Err(
                err @ (GitHubError::Status {
                    status: 400..=499, ..
                }
                | GitHubError::RateLimited { .. }),
            ) => {
                context.records.remove_registration(name)?;
                Err(err.into())
            }
            // Without an answer the runner may exist, and its record stays for the cleanup.
            Err(err) => Err(err.into()),
        }
    }

    async fn wait_for_ssh(&self) -> Result<(), ServeError> {
        let deadline = Instant::now() + SSH_TIMEOUT;
        while !self.context.ssh.is_reachable(&self.vm).await {
            if Instant::now() >= deadline {
                return Err(ServeError::SshTimeout);
            }
            tokio::time::sleep(SSH_PROBE_INTERVAL).await;
        }
        Ok(())
    }

    /// Copies the runner package into the guest's home directory and returns its file name.
    async fn copy_package(&self) -> Result<String, ServeError> {
        let Self {
            context,
            repository,
            vm,
            ..
        } = self;
        let package = context
            .packages
            .get(
                &context.github,
                &context.reporter,
                &repository.name,
                vm.os,
                vm.arch,
            )
            .await?;
        let package_name = package
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .unwrap_or_default()
            .to_owned();
        context.ssh.copy(vm, &package, &package_name).await?;
        Ok(package_name)
    }

    /// Deletes the registration of a runner that waited long without a job once the loop
    /// agrees, unless GitHub refuses because a job just started; returns whether it retired.
    ///
    /// The loop counts the runner as removing once it agrees, so a runner that did not retire
    /// reports the phase it is in.
    /// A busy runner runs a job, so it covers no queued job, and the next probe names its job.
    /// After a failed deletion the runner waits again and covers a job again.
    async fn retire(&self, runner_id: u64) -> bool {
        if !self.ask(QuestionKind::MayRetire).await {
            return false;
        }
        let name = self.name;
        let reporter = &self.context.reporter;
        let not_retired = match self
            .context
            .github
            .delete_runner(self.repository.id, runner_id)
            .await
        {
            Ok(Deletion::Deleted) => {
                if let Err(err) = self.context.records.remove_registration(name) {
                    reporter.vm_eprint(name, error_chain(&err));
                }
                None
            }
            // The runner is gone, or its repository is out of sight; either way it takes no
            // job once its VM is deleted, and the cleanup after that resolves its record.
            Ok(Deletion::NotFound) => None,
            Ok(Deletion::Busy) => {
                reporter.vm_print(name, "not retired, GitHub reports it busy");
                Some(Phase::Running)
            }
            Err(err) => {
                reporter.vm_eprint(name, format!("not retired: {}", error_chain(&err)));
                Some(Phase::Waiting)
            }
        };
        if let Some(phase) = not_retired {
            self.notify(Event::Phase { id: self.id, phase });
            return false;
        }
        reporter.vm_print(
            name,
            format!(
                "retired after {} minutes without a job; its output is in {}",
                IDLE_LIMIT.as_secs() / 60,
                self.log_path().display()
            ),
        );
        true
    }

    /// Checks whether the runner started a job and, once it did, which.
    ///
    /// The id comes from a second script, so a job that keeps the marker from being read
    /// still counts as started.
    /// Whether the job started, once the wrapper exited: `in_flight`, a probe that may already
    /// have seen the marker, finishes rather than being dropped, and a probe that saw none is
    /// followed by one more, as a short job can end between two probes.
    async fn job_state_at_exit<'a>(
        &'a self,
        in_flight: Option<BoxFuture<'a, JobState>>,
    ) -> JobState {
        if let Some(in_flight) = in_flight
            && let JobState::Started(job) = in_flight.await
        {
            return JobState::Started(job);
        }
        self.job_state().await
    }

    async fn job_state(&self) -> JobState {
        let script = guest::job_started_script(self.vm.os);
        match self.context.ssh.run_script(&self.vm, &script).await {
            Ok(output) if output.trim() == guest::JOB_STARTED => {
                let script = guest::job_id_script(self.vm.os);
                let id = self.context.ssh.run_script(&self.vm, &script).await;
                JobState::Started(id.ok().as_deref().and_then(job_id))
            }
            Ok(_) => JobState::NotStarted,
            Err(err) => {
                self.context.reporter.vm_eprint(
                    self.name,
                    format!("failed to check for a started job: {}", error_chain(&err)),
                );
                JobState::Unknown
            }
        }
    }

    /// Reports how the runner wrapper ended after `started`, the job it ran, if any, also to
    /// the admission for the VM's timeline, and keeps its output unless the job ran and the
    /// wrapper succeeded.
    fn report_exit(
        &self,
        status: ExitStatus,
        started: Option<&StartedJob>,
        log_path: &std::path::Path,
    ) {
        let name = self.name;
        let log = log_path.display();
        let reporter = &self.context.reporter;
        let Some(StartedJob { job, seen_at }) = started else {
            // The wrapper also exits with 0 after some startup failures, such as an expired
            // configuration, so only the job-started marker shows that it ran a job.
            reporter.vm_eprint(
                name,
                format!(
                    "the runner exited with {status} before starting a job; its output is in {log}"
                ),
            );
            return;
        };
        let seconds = seen_at.map(|seen_at| seen_at.elapsed().as_secs());
        let text = job_end_text(job.as_deref(), seconds, status, log_path);
        self.notify(Event::JobEnded {
            id: self.id,
            text: text.clone(),
            at: Instant::now(),
        });
        reporter.vm_print(name, text);
        if status.success()
            && let Err(err) = std::fs::remove_file(log_path)
        {
            reporter.vm_eprint(name, format!("failed to remove {log}: {err}"));
        }
    }

    /// Returns the file that keeps the runner's output.
    fn log_path(&self) -> PathBuf {
        self.context.logs.join(format!("{}.log", self.name))
    }

    fn notify(&self, event: Event) {
        notify(&self.context.reporter, self.events, event);
    }

    /// Asks the admission loop a question; no answer means no.
    async fn ask(&self, kind: QuestionKind) -> bool {
        let (reply, answer) = oneshot::channel();
        self.notify(Event::Ask(Question {
            id: self.id,
            repository: self.repository.id,
            kind,
            asked: Instant::now(),
            reply,
        }));
        answer.await.unwrap_or(false)
    }
}

/// How far `up` is in stopping, which only ever rises.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stop {
    /// `up` serves.
    None,
    /// An interrupt: a runner whose job runs lets it end, within [`JOB_END_LIMIT`], before
    /// its VM goes.
    Interrupt,
    /// The safety rule stopped `up`: every VM goes at once.
    Safety,
}

/// Raises `shutdown` to `stop`, unless it already stands higher.
pub(crate) fn raise(shutdown: &watch::Sender<Stop>, stop: Stop) {
    shutdown.send_modify(|current| *current = stop.max(*current));
}

/// Runs `step` unless a shutdown comes first, which drops it and returns `None`.
pub(crate) async fn until_shutdown<T>(
    shutdown: &mut watch::Receiver<Stop>,
    step: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = stopping(shutdown) => None,
        value = step => Some(value),
    }
}

/// Waits until a shutdown began or its sender is gone, which counts as a shutdown.
pub(crate) async fn stopping(shutdown: &mut watch::Receiver<Stop>) {
    // Either result means a shutdown.
    shutdown.wait_for(|stop| *stop != Stop::None).await.ok();
}

/// Waits until the safety rule stopped `up` or the sender is gone.
async fn tearing_down(shutdown: &mut watch::Receiver<Stop>) {
    shutdown.wait_for(|stop| *stop == Stop::Safety).await.ok();
}

/// Asks the runner of `session` in `vm` to end its job, and waits until it ended, at most
/// [`JOB_END_LIMIT`]; returns `false` when it did not end by then.
///
/// A runner that ends its job reports that it ended, so GitHub neither keeps the job running
/// nor refuses to delete the registration of a runner it still counts busy.
/// A runner without a job ends too.
/// The wait ends when the runner does, even while the request still runs; a request that
/// fails leaves the runner to the limit.
/// The safety rule skips or cuts short the wait, as the VM must go at once.
async fn let_runner_end(
    ssh: &Ssh,
    vm: &Vm,
    session: &mut RunnerSession,
    shutdown: &mut watch::Receiver<Stop>,
) -> bool {
    let end = session.end.take();
    let request = async {
        match end {
            // Closing the input is the request.
            // ast-grep-ignore: no-explicit-drop
            Some(EndRequest::CloseInput(input)) => drop(input),
            Some(EndRequest::Script(script)) => drop(ssh.run_script(vm, script).await),
            None => {}
        }
        std::future::pending::<std::convert::Infallible>().await
    };
    let ended = async {
        tokio::select! {
            status = session.wait() => status,
            never = request => match never {},
        }
    };
    tokio::select! {
        biased;
        () = tearing_down(shutdown) => true,
        ended = tokio::time::timeout(JOB_END_LIMIT, ended) => ended.is_ok(),
    }
}

/// Awaits the future in `slot`, or forever while the slot is empty.
pub(crate) async fn poll_some<T>(slot: &mut Option<BoxFuture<'_, T>>) -> T {
    match slot {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

/// Sends `event` to the admission loop, which outlives every task that sends, so a failed send
/// only happens while the process exits.
pub(crate) fn notify(reporter: &Reporter, events: &mpsc::UnboundedSender<Event>, event: Event) {
    if events.send(event).is_err() {
        reporter.eprint("the admission loop has stopped");
    }
}

/// What [`delete_vm`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VmDeletion {
    /// The VM is deleted, or absent while its launch can no longer create it, and its record
    /// is gone.
    Gone,
    /// The VM is absent, but its launch may still create it, so its record stays for a later
    /// deletion.
    Pending,
    /// The deletion failed for the reason it carries, so the VM may still be there, and its
    /// record stays.
    Failed(String),
}

/// Deletes a VM and says what it did.
///
/// This is the one place a VM record is dropped: once its VM is deleted, or once the VM is
/// absent and its launch can no longer create it, as the launch returned or was requested
/// more than [`LAUNCH_SETTLE_TIME`] ago.
/// The record of an absent VM whose launch may still create it stays, so a later deletion
/// finds the VM once it appears.
/// A failure is left to the caller to report, which knows whether another try follows.
/// An absent VM whose launch returned says nothing new, so only its record goes.
pub(crate) async fn delete_vm(context: &Context, vm: &VmRecord) -> VmDeletion {
    let VmRecord {
        name,
        provider,
        location,
        launching_since,
    } = vm;
    let reporter = &context.reporter;
    let provider = context.providers.get(*provider);
    let destroyed = provider.destroy(name, location.as_deref()).await;
    let launch_age = launching_since.map(|at| unix_now().saturating_sub(at));
    let settle_secs = LAUNCH_SETTLE_TIME.as_secs();
    match (destroyed, launch_age) {
        (Err(err), _) => return VmDeletion::Failed(error_chain(err.as_ref())),
        (Ok(Destroyed::Absent), Some(launch_age)) if launch_age <= settle_secs => {
            reporter.vm_print(
                name,
                "VM not found, but its launch may still create it; its record stays",
            );
            return VmDeletion::Pending;
        }
        (Ok(Destroyed::Absent), Some(_)) => reporter.vm_print(
            name,
            format!(
                "VM not found {} hours after its launch was requested; forgetting it",
                settle_secs / 3600
            ),
        ),
        (Ok(Destroyed::Absent), None) => {}
        (Ok(Destroyed::Deleted), _) => reporter.vm_print(name, "VM deleted"),
    }
    // A record that cannot be removed stays, and `up` reports it as left.
    if let Err(err) = context.records.remove_vm(name) {
        reporter.vm_eprint(name, error_chain(&err));
    }
    VmDeletion::Gone
}

/// How long a registration request without a known runner stays worth looking for: GitHub
/// removes just-in-time runners that never connect, and ephemeral runners that have not
/// connected for more than a day, as
/// <https://docs.github.com/en/actions/how-tos/manage-runners/self-hosted-runners/remove-runners>
/// describes.
const REGISTRATION_EXPIRY_SECS: u64 = 24 * 60 * 60;

/// Deletes the runner a registration record names and drops the record, or returns why the
/// record stays.
///
/// A record with a runner id is deleted by id.
/// GitHub answers 404 both for a runner that is gone and for a repository the `gh` login can
/// no longer see, so a 404 drops the record only once no VM record of its name is left.
/// Until then the VM may still run the runner, and the record keeps its repository held for
/// the safety rule.
/// A record dropped on such a 404 can leave the runner listed on GitHub, which removes an
/// offline ephemeral runner within a day.
///
/// Without an id, the runner is looked up by its exact name, and a miss settles nothing: the
/// request may still create it.
/// Such a record is dropped once it is older than a day, `now` being seconds since the Unix
/// epoch.
pub(crate) async fn resolve_registration(
    context: &Context,
    registration: &RegistrationRecord,
    now: u64,
) -> Result<(), String> {
    let Context {
        github, reporter, ..
    } = context;
    let RegistrationRecord {
        repository,
        name,
        runner_id,
        requested_at,
        ..
    } = registration;
    let runner_id = match runner_id {
        Some(runner_id) => *runner_id,
        None if now.saturating_sub(*requested_at) > REGISTRATION_EXPIRY_SECS => {
            reporter.vm_print(
                name,
                format!(
                    "forgetting its registration request in {} after a day; GitHub removes such runners itself",
                    repository.name
                ),
            );
            return drop_registration(context, name);
        }
        None => match github.find_runner(repository.id, name).await {
            Ok(Some(runner_id)) => runner_id,
            Ok(None) => {
                return Err(format!(
                    "its runner is not listed in {} yet; trying again later",
                    repository.name
                ));
            }
            Err(err) => {
                return Err(format!(
                    "looking up its runner failed: {}",
                    error_chain(&err)
                ));
            }
        },
    };
    match github.delete_runner(repository.id, runner_id).await {
        Ok(Deletion::Deleted) => {
            reporter.vm_print(name, "runner registration deleted");
            drop_registration(context, name)
        }
        Ok(Deletion::NotFound) if context.records.vms().iter().all(|vm| vm.name != *name) => {
            reporter.vm_print(name, "runner registration not found; forgetting it");
            drop_registration(context, name)
        }
        Ok(Deletion::NotFound) => Err(
            "runner registration not found while its VM may still run; trying again later"
                .to_owned(),
        ),
        Ok(Deletion::Busy) => Err("GitHub reports the runner busy; trying again later".to_owned()),
        Err(err) => Err(format!(
            "deleting the runner registration failed: {}",
            error_chain(&err)
        )),
    }
}

fn drop_registration(context: &Context, name: &str) -> Result<(), String> {
    context
        .records
        .remove_registration(name)
        .map_err(|err| error_chain(&err))
}

/// Returns the current time in seconds since the Unix epoch.
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Returns a new VM and runner name for a runner with `label` on `host`.
pub(crate) fn new_name(host: &str, label: &Label) -> String {
    runner_name(host, label, &random_suffix())
}

/// Returns `gh-runner-<host>-<label>-<suffix>`, cutting the host part short, or leaving it
/// out, where the whole name would exceed [`MAX_NAME_LEN`].
///
/// The suffix alone keeps names apart, so cutting the host part never makes two runners
/// share a name; [`Label::MAX_LEN`] makes sure the rest fits.
fn runner_name(host: &str, label: &Label, suffix: &str) -> String {
    let name = format!("{label}-{suffix}");
    // The host part and the dash after it take whatever room is left.
    let room = MAX_NAME_LEN.saturating_sub("gh-runner-".len() + name.len() + 1);
    let host: String = host
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(room)
        .collect();
    match host.trim_matches('-') {
        "" => format!("gh-runner-{name}"),
        host => format!("gh-runner-{host}-{name}"),
    }
}

/// Returns 12 random lowercase letters and digits, about 62 bits, enough to keep every
/// runner's name unique without the host's name.
fn random_suffix() -> String {
    (0..12)
        .map(|_| char::from_digit(fastrand::u32(0..36), 36).unwrap_or('0'))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::ServeError;
    use super::{
        Context, DELETION_RETRY_INTERVAL, Event, LAUNCH_SETTLE_TIME, MAX_NAME_LEN, Providers,
        REGISTRATION_EXPIRY_SECS, Runner, Stop, VmDeletion, delete_vm, job_id, remove,
        resolve_registration, resolve_until_gone, run, runner_name, unix_now,
    };
    use crate::admission::{Admitted, RunnerId};
    use crate::config::{Config, HostResources, ProviderKind};
    use crate::github::test_server::{self, Reply};
    use crate::github::{GitHub, GitHubError, Repository, RepositoryId};
    use crate::package::Packages;
    use crate::provider::{
        Arch, BoxFuture, Destroyed, GuestOs, LaunchError, Provider, ProviderError, Vm, VmSpec,
    };
    use crate::records::{Records, RegistrationRecord, VmRecord};
    use crate::report::{Level, Message, Reporter};
    use crate::selection::Selection;
    use crate::ssh::Ssh;
    use crate::status::Phase;
    use googletest::prelude::*;
    use indoc::{formatdoc, indoc};
    use parking_lot::Mutex;
    use std::num::NonZeroU32;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::{Notify, mpsc, watch};
    use tokio::time::Instant;

    pub(crate) fn config(name: &str, cpus: u32, memory: &str) -> Config {
        Config::parse(
            &formatdoc! {r#"
                [[runners]]
                repositories = ["o/r"]
                provider = "incus"
                image = "i"
                name = "{name}"
                cpus = {cpus}
                memory = "{memory}"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
    }

    /// A job's end says how long it ran only when a probe saw it start, and keeps the log of a
    /// failed wrapper.
    #[cfg(unix)]
    #[test]
    fn job_ends_say_what_is_known() {
        use super::job_end_text;
        use std::os::unix::process::ExitStatusExt as _;

        let log = Path::new("/logs/gh-runner-a.log");
        let success = std::process::ExitStatus::from_raw(0);
        let failure = std::process::ExitStatus::from_raw(1 << 8);
        assert_eq!(
            job_end_text(Some("build"), Some(540), success, log),
            "job build finished after 9m"
        );
        // Only the probe after the end saw the job, so its start is unknown.
        assert_eq!(job_end_text(None, None, success, log), "job finished");
        assert_eq!(
            job_end_text(Some("build"), None, failure, log),
            "job build finished, and the runner exited with exit status: 1; its output is in \
             /logs/gh-runner-a.log"
        );
    }

    /// The id read from the marker counts only as GitHub allows a job id.
    #[test]
    fn job_ids_follow_the_workflow_syntax() {
        assert_eq!(job_id("build\r\n").as_deref(), Some("build"));
        let two_lines = indoc! {"
            _build-2
            ignored"};
        assert_eq!(job_id(two_lines).as_deref(), Some("_build-2"));
        // Nothing, an escape sequence, a space, a leading digit, or one past the limit
        for id in ["", "te\u{1b}[2Jst", "a b", "1st", &"a".repeat(101)] {
            assert_eq!(job_id(id), None, "{id}");
        }
    }

    #[test]
    fn runner_names_are_short_hostnames() {
        let label = config("ubuntu22", 32, "16GiB").runners[0].label.clone();
        assert_eq!(
            runner_name("Romans-MacBook.local", &label, "a1b2c3d4e5f6"),
            "gh-runner-romans-macbook-local-ubuntu22-32c-16g-a1b2c3d4e5f6"
        );

        // A long host name is cut short, keeping the whole suffix.
        let shortened = runner_name(&"h".repeat(80), &label, "a1b2c3d4e5f6");
        assert_eq!(shortened.len(), MAX_NAME_LEN);
        assert_that!(shortened, ends_with("-ubuntu22-32c-16g-a1b2c3d4e5f6"));

        // The longest label fits without the host part.
        let longest = config(&"x".repeat(32), 32, "16GiB").runners[0]
            .label
            .clone();
        let without_host = runner_name("myhost", &longest, "a1b2c3d4e5f6");
        assert_eq!(without_host.len(), MAX_NAME_LEN);
        assert_that!(without_host, starts_with("gh-runner-xxx"));

        // A host name without letters or digits leaves no host part.
        assert_eq!(
            runner_name("..", &label, "a1b2c3d4e5f6"),
            "gh-runner-ubuntu22-32c-16g-a1b2c3d4e5f6"
        );
    }

    /// A provider that never has capacity, records what it launches and destroys, takes its
    /// time to destroy, and fails to launch, to destroy, or never returns from either when
    /// told to.
    #[derive(Default)]
    pub(crate) struct FakeProvider {
        /// The names of the VMs that exist.
        pub(crate) existing: Arc<Mutex<Vec<String>>>,
        pub(crate) launched: Arc<Mutex<Vec<String>>>,
        pub(crate) destroyed: Arc<Mutex<Vec<String>>>,
        /// When set, `launch` fails with an error other than no capacity.
        pub(crate) fail_launch: bool,
        /// How long each `destroy` takes.
        pub(crate) destroy_time: Duration,
        /// While set, `destroy` fails.
        pub(crate) fail_destroy: Arc<AtomicBool>,
        /// When set, `destroy` notifies it and never returns.
        /// The call holds a clone of it, which it drops only when it is cancelled.
        pub(crate) hang_destroy: Option<Arc<tokio::sync::Notify>>,
        /// When set, `launch` creates the VM, notifies it and never returns.
        pub(crate) hang_launch: Option<Arc<tokio::sync::Notify>>,
        /// The reasons the launches refuse with in turn, or "the test says so" when empty.
        pub(crate) refusals: Vec<&'static str>,
    }

    impl Provider for FakeProvider {
        fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>> {
            // Recorded on the call, not when the future first runs, as a provider may start work
            // there.
            let launches = {
                let mut launched = self.launched.lock();
                launched.push(vm.name.clone());
                launched.len()
            };
            Box::pin(async move {
                if let Some(entered) = &self.hang_launch {
                    self.existing.lock().push(vm.name.clone());
                    entered.notify_one();
                    std::future::pending::<()>().await;
                }
                if self.fail_launch {
                    return Err(LaunchError::Other("the provider lost track".into()));
                }
                let reason = match self.refusals.as_slice() {
                    [] => "the test says so",
                    refusals => refusals[(launches - 1) % refusals.len()],
                };
                Err(LaunchError::NoCapacity {
                    reason: reason.to_owned(),
                })
            })
        }

        fn destroy<'a>(
            &'a self,
            name: &'a str,
            _location: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Destroyed, ProviderError>> {
            Box::pin(async move {
                self.destroyed.lock().push(name.to_owned());
                if !self.destroy_time.is_zero() {
                    tokio::time::sleep(self.destroy_time).await;
                }
                if let Some(entered) = &self.hang_destroy {
                    let entered = Arc::clone(entered);
                    entered.notify_one();
                    std::future::pending::<()>().await;
                }
                if self.fail_destroy.load(Ordering::Relaxed) {
                    return Err("the VM is stuck".into());
                }
                let mut existing = self.existing.lock();
                if existing.iter().any(|vm| vm == name) {
                    existing.retain(|vm| vm != name);
                    Ok(Destroyed::Deleted)
                } else {
                    Ok(Destroyed::Absent)
                }
            })
        }
    }

    /// Builds a context whose incus provider is `provider`, with its files in `directory`.
    pub(crate) fn context(provider: FakeProvider, github: GitHub, directory: &Path) -> Context {
        Context {
            selection: Selection::new(config("small", 2, "2GiB"), &[], None, |_| true).unwrap(),
            providers: Providers {
                incus: Box::new(provider),
                tart: Box::new(FakeProvider::default()),
            },
            github,
            records: Records::load(directory).unwrap(),
            // No test logs into a guest.
            ssh: Ssh {
                key: PathBuf::from("unused"),
            },
            packages: Packages::new(directory),
            host: "host".to_owned(),
            logs: directory.to_owned(),
            reporter: Arc::new(Reporter::new()),
            refusals: Mutex::default(),
        }
    }

    /// The repository `o/r` with the id 1.
    fn repository() -> Repository {
        Repository {
            id: RepositoryId(1),
            name: "o/r".parse().unwrap(),
        }
    }

    /// A GitHub client that no test below reaches.
    pub(crate) fn unused_github() -> GitHub {
        GitHub::new("unused".to_owned()).unwrap()
    }

    /// The runner `gh-runner-a` of `o/r`, of the context's only kind.
    fn admitted(context: &Context) -> Admitted {
        Admitted {
            id: RunnerId::default(),
            name: "gh-runner-a".to_owned(),
            repository: repository(),
            kind: context.selection.config().runners[0].clone(),
        }
    }

    /// Runs one admitted runner of the context's only kind to its end, with a shutdown
    /// already begun when `stopping` is set, and returns whether it reported its VM gone,
    /// which frees its reservation.
    async fn run_runner(context: &Context, stopping: bool) -> bool {
        let (events, mut received) = mpsc::unbounded_channel();
        let (_shutdown, shutdown) = watch::channel(if stopping {
            Stop::Interrupt
        } else {
            Stop::None
        });
        run(context, admitted(context), events, shutdown).await;
        reported_gone(&mut received)
    }

    /// Returns whether the events `received` so far report a VM gone.
    fn reported_gone(received: &mut mpsc::UnboundedReceiver<Event>) -> bool {
        std::iter::from_fn(|| received.try_recv().ok())
            .any(|event| matches!(event, Event::VmGone { .. }))
    }

    /// A runner whose VM record cannot be written launches nothing and reports its VM gone,
    /// which frees its reservation.
    #[tokio::test]
    async fn a_failed_record_write_launches_nothing_and_frees_the_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let provider = FakeProvider::default();
        let launched = Arc::clone(&provider.launched);
        let context = context(provider, unused_github(), directory.path());
        // Without its directory, the records file cannot be written.
        std::fs::remove_dir_all(directory.path()).unwrap();

        assert!(run_runner(&context, false).await);
        assert_that!(*launched.lock(), is_empty());
        assert_that!(context.records.vms(), is_empty());
    }

    /// A VM whose deletion failed is tried again on its own deadline, 30 seconds after the
    /// failed try ended, while the registration's deletion that try went on to still waits
    /// for GitHub, and the try that deletes the VM frees the reservation at once.
    #[tokio::test]
    async fn a_failed_deletion_is_retried_on_its_own_deadline() {
        let directory = tempfile::tempdir().unwrap();
        // GitHub takes every connection and never answers, as when a request hangs.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(Notify::new());
        tokio::spawn({
            let accepted = Arc::clone(&accepted);
            async move {
                let mut connections = Vec::new();
                while let Ok((connection, _)) = listener.accept().await {
                    connections.push(connection);
                    accepted.notify_one();
                }
            }
        });
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        // Each try at the VM takes a while, so a deadline started before the try would show.
        let destroy_time = Duration::from_millis(200);
        let fail_destroy = Arc::new(AtomicBool::new(true));
        let provider = FakeProvider {
            fail_destroy: Arc::clone(&fail_destroy),
            destroy_time,
            ..FakeProvider::default()
        };
        let context = context(provider, github, directory.path());
        // The runner registered, so its removal also deletes its registration.
        context
            .records
            .add_registration(registration(Some(7), 60))
            .unwrap();

        let (events, mut received) = mpsc::unbounded_channel();
        let (_shutdown, shutdown) = watch::channel(Stop::None);
        let recover = async {
            // The failed try went on to delete the registration, which now waits for GitHub.
            let reached = tokio::time::timeout(Duration::from_secs(5), accepted.notified()).await;
            assert!(
                reached.is_ok(),
                "the failed try did not delete the registration"
            );
            fail_destroy.store(false, Ordering::Relaxed);
            // Nothing needs real time from here on, so the clock may jump from one timer to
            // the next.
            tokio::time::pause();
        };
        let vm_gone = async {
            let mut removing_since = None;
            while let Some(event) = received.recv().await {
                match event {
                    // The first try at the VM starts right after this.
                    Event::Phase {
                        phase: Phase::Removing,
                        ..
                    } => removing_since = Some(Instant::now()),
                    Event::VmGone { .. } => return removing_since.map(|since| since.elapsed()),
                    _ => {}
                }
            }
            None
        };
        let gone_after = tokio::select! {
            () = run(&context, admitted(&context), events, shutdown) => None,
            (gone_after, ()) = async { tokio::join!(vm_gone, recover) } => gone_after,
        };

        // The second try started 30 seconds after the first ended, and deleted the VM.
        let expected = DELETION_RETRY_INTERVAL + 2 * destroy_time;
        assert_that!(
            gone_after,
            some(all!(
                ge(expected.saturating_sub(Duration::from_millis(50))),
                lt(expected + Duration::from_secs(1))
            ))
        );
        assert_that!(context.records.vms(), is_empty());
    }

    /// A launch without capacity deletes whatever the provider may have left, drops the
    /// record, reports the VM gone, which frees the reservation, and says so as an event of
    /// the session, once for each reason, even when retried launches alternate between two.
    #[tokio::test]
    async fn no_capacity_cleans_up_and_frees_the_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let destroyed = Arc::new(Mutex::new(Vec::new()));
        let provider = FakeProvider {
            destroyed: Arc::clone(&destroyed),
            refusals: vec!["it is busy", "it is full"],
            ..FakeProvider::default()
        };
        let context = context(provider, unused_github(), directory.path());

        for _ in 0..4 {
            assert!(run_runner(&context, false).await);
        }
        assert_that!(*destroyed.lock(), len(eq(4)));
        assert_that!(context.records.vms(), is_empty());

        // The refusals are session events, about no VM, and the retries for the same reasons
        // repeat nothing, not even the absent VM of the refused launch.
        let messages = context.reporter.snapshot(Instant::now()).messages;
        assert_that!(
            messages,
            elements_are![
                matches_pattern!(Message {
                    text: eq(
                        "incus has no capacity now, as it is busy; launches wait until it has"
                    ),
                    vm: none(),
                    ..
                }),
                matches_pattern!(Message {
                    text: eq(
                        "incus has no capacity now, as it is full; launches wait until it has"
                    ),
                    vm: none(),
                    ..
                })
            ]
        );
    }

    /// A runner whose shutdown began before its launch launches nothing, writes no VM record
    /// and frees its reservation.
    #[tokio::test]
    async fn shutdown_before_the_launch_launches_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let launched = Arc::new(Mutex::new(Vec::new()));
        let destroyed = Arc::new(Mutex::new(Vec::new()));
        let provider = FakeProvider {
            launched: Arc::clone(&launched),
            destroyed: Arc::clone(&destroyed),
            ..FakeProvider::default()
        };
        let context = context(provider, unused_github(), directory.path());

        // The reservation is freed, as no VM is there.
        assert!(run_runner(&context, true).await);

        // The provider was asked neither to launch nor to destroy a VM.
        assert_that!(*launched.lock(), is_empty());
        assert_that!(*destroyed.lock(), is_empty());

        // No VM record is left for a cleanup.
        assert_that!(context.records.vms(), is_empty());
    }

    /// A VM whose deletion keeps failing keeps its record and its reservation: its task tries
    /// again until a shutdown, which gives it one more try, still followed by a try at the
    /// registration, and leaves the VM's record to the cleanup after the drain.
    #[tokio::test(start_paused = true)]
    async fn failed_deletion_keeps_the_record_and_the_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let provider = FakeProvider {
            fail_destroy: Arc::new(AtomicBool::new(true)),
            ..FakeProvider::default()
        };
        let destroyed = Arc::clone(&provider.destroyed);
        let context = context(provider, unused_github(), directory.path());
        let (events, mut received) = mpsc::unbounded_channel();
        let (stop, shutdown) = watch::channel(Stop::None);
        // A shutdown begins once the second try failed, with a registration recorded that no
        // try settled yet, and that is old enough to drop without asking GitHub.
        let stop_later = async {
            tokio::time::sleep(DELETION_RETRY_INTERVAL + Duration::from_secs(1)).await;
            assert_that!(*destroyed.lock(), len(eq(2)));
            context
                .records
                .add_registration(registration(None, REGISTRATION_EXPIRY_SECS + 60))
                .unwrap();
            stop.send_replace(Stop::Interrupt);
        };

        let ((), ()) = tokio::join!(
            run(&context, admitted(&context), events, shutdown),
            stop_later
        );

        // The shutdown gave the VM one more try, and no try reported it gone.
        assert_that!(*destroyed.lock(), len(eq(3)));
        assert!(!reported_gone(&mut received));
        // The three tries failed for one reason, which was reported once.
        let mut messages = context.reporter.snapshot(Instant::now()).messages;
        messages.retain(|message| message.level == Level::Error);
        assert_that!(
            messages,
            elements_are![matches_pattern!(Message {
                text: eq("deleting the VM failed: the VM is stuck; trying again every 30 seconds"),
                ..
            })]
        );
        // From the shutdown on, the registration is `up`'s to delete, so the task left it.
        assert_that!(context.records.registrations(), len(eq(1)));
        let reloaded = Records::load(directory.path()).unwrap();
        assert_that!(
            reloaded.vms(),
            elements_are![matches_pattern!(VmRecord {
                name: eq("gh-runner-a"),
                ..
            })]
        );
    }

    /// Answers the first `refusals` deletions of a runner as GitHub does while it still counts the
    /// runner busy, and deletes it after that.
    /// Counts the deletions in `tries`.
    fn busy_at_first(refusals: usize, tries: &Arc<AtomicUsize>) -> test_server::Respond {
        let tries = Arc::clone(tries);
        Arc::new(move |_| {
            Some(if tries.fetch_add(1, Ordering::Relaxed) < refusals {
                Reply::json(
                    422,
                    r#"{"message": "Bad request - Runner gh-runner-a is currently running a job and cannot be deleted."}"#,
                )
            } else {
                Reply::json(204, "")
            })
        })
    }

    /// A registration that GitHub refuses to delete is tried again until GitHub deletes it, and
    /// the reason it stays is reported once.
    #[tokio::test]
    async fn a_refused_registration_is_tried_until_it_is_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let tries = Arc::new(AtomicUsize::new(0));
        let api = test_server::start(busy_at_first(2, &tries)).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        let record = registration(Some(7), 0);
        context.records.add_registration(record.clone()).unwrap();

        resolve_until_gone(&context, &record.name, Duration::from_millis(1)).await;

        assert_eq!(tries.load(Ordering::Relaxed), 3);
        assert_that!(context.records.registrations(), is_empty());
        let mut messages = context.reporter.snapshot(Instant::now()).messages;
        messages.retain(|message| message.level == Level::Error);
        assert_that!(messages, len(eq(1)));
    }

    /// Once its VM is gone, a runner's task still holds on to a registration that GitHub refuses
    /// to delete, until a stop hands it to `up`.
    #[tokio::test]
    async fn a_task_keeps_a_refused_registration_until_a_stop() {
        let directory = tempfile::tempdir().unwrap();
        let tries = Arc::new(AtomicUsize::new(0));
        let api = test_server::start(busy_at_first(usize::MAX, &tries)).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        let record = registration(Some(7), 0);
        context.records.add_registration(record).unwrap();
        let (events, mut received) = mpsc::unbounded_channel();
        let (stop, mut shutdown) = watch::channel(Stop::None);

        let vm = launching(0);
        let removal = async {
            remove(&context, admitted(&context).id, &vm, &events, &mut shutdown).await;
            *shutdown.borrow()
        };
        let stop_later = async {
            while tries.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.send_replace(Stop::Interrupt);
        };
        let (ended_at, ()) = tokio::join!(removal, stop_later);

        assert_eq!(ended_at, Stop::Interrupt);
        assert!(reported_gone(&mut received));
        assert_that!(context.records.registrations(), len(eq(1)));
    }

    /// The record of the VM `gh-runner-a`, whose launch was requested `age_secs` ago and has
    /// not returned.
    fn launching(age_secs: u64) -> VmRecord {
        VmRecord {
            name: "gh-runner-a".to_owned(),
            provider: ProviderKind::Incus,
            location: None,
            launching_since: Some(unix_now() - age_secs),
        }
    }

    /// A VM whose launch was cut short is not found by a first deletion, which keeps its
    /// record, so a later deletion deletes the VM once the launch created it.
    #[tokio::test]
    async fn a_vm_that_appears_after_a_miss_is_deleted_later() {
        let directory = tempfile::tempdir().unwrap();
        let existing = Arc::new(Mutex::new(Vec::new()));
        let provider = FakeProvider {
            existing: Arc::clone(&existing),
            ..FakeProvider::default()
        };
        let context = context(provider, unused_github(), directory.path());
        let record = launching(60);
        context.records.add_vm(record.clone()).unwrap();

        // No VM is there now, but the record stays on disk.
        assert_eq!(delete_vm(&context, &record).await, VmDeletion::Pending);
        assert_that!(
            Records::load(directory.path()).unwrap().vms(),
            elements_are![eq(&record)]
        );

        // The launch creates the VM after all, and the next deletion finds and deletes it.
        existing.lock().push(record.name.clone());
        assert_eq!(delete_vm(&context, &record).await, VmDeletion::Gone);
        assert_that!(*existing.lock(), is_empty());
        assert_that!(context.records.vms(), is_empty());
    }

    /// The record of an absent VM goes when its launch can no longer create the VM: the
    /// launch returned, as for every record of gh-runner 0.1, or was requested longer than
    /// the settle time ago, which is reported.
    #[tokio::test]
    async fn an_absent_vm_is_forgotten_once_its_launch_cannot_create_it() {
        let directory = tempfile::tempdir().unwrap();
        let context = context(FakeProvider::default(), unused_github(), directory.path());
        let returned = VmRecord {
            name: "gh-runner-returned".to_owned(),
            launching_since: None,
            ..launching(0)
        };
        let settled = launching(LAUNCH_SETTLE_TIME.as_secs() + 60);
        for record in [&returned, &settled] {
            context.records.add_vm(record.clone()).unwrap();
            assert_eq!(delete_vm(&context, record).await, VmDeletion::Gone);
        }

        assert_that!(context.records.vms(), is_empty());
        let messages = context.reporter.snapshot(Instant::now()).messages;
        assert_that!(
            messages,
            contains(matches_pattern!(Message {
                text: eq("VM not found 24 hours after its launch was requested; forgetting it"),
                vm: some(eq("gh-runner-a")),
                ..
            }))
        );
    }

    /// A launch that returns an error creates no VM from then on, so the VM not found drops
    /// its record, and the runner reports no VM there, which frees its reservation.
    #[tokio::test]
    async fn a_failed_launch_drops_its_record_and_its_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let provider = FakeProvider {
            fail_launch: true,
            ..FakeProvider::default()
        };
        let context = context(provider, unused_github(), directory.path());

        assert!(run_runner(&context, false).await);
        assert_that!(Records::load(directory.path()).unwrap().vms(), is_empty());
    }

    /// Registers the runner `gh-runner-a` against a test server that answers with `respond`.
    async fn register(
        respond: test_server::Respond,
        directory: &Path,
        shutting_down: bool,
    ) -> (Context, Result<Option<u64>, ServeError>) {
        register_deciding(respond, directory, shutting_down, true).await
    }

    /// Registers as [`register`] does, while a stand-in for the loop answers each confirmation
    /// with `decision`.
    async fn register_deciding(
        respond: test_server::Respond,
        directory: &Path,
        shutting_down: bool,
        decision: bool,
    ) -> (Context, Result<Option<u64>, ServeError>) {
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory);
        let (events, mut received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(event) = received.recv().await {
                if let Event::Ask(question) = event {
                    question.reply.send(decision).ok();
                }
            }
        });
        let (_shutdown, mut shutdown) = watch::channel(if shutting_down {
            Stop::Interrupt
        } else {
            Stop::None
        });
        let runner_id = register_as(&context, RunnerId::default(), &events, &mut shutdown).await;
        (context, runner_id)
    }

    /// Registers the runner `gh-runner-a` of `o/r`, of the context's only kind, as the runner
    /// `id`, which asks the admission loop on `events`, and returns its id on GitHub.
    async fn register_as(
        context: &Context,
        id: RunnerId,
        events: &mpsc::UnboundedSender<Event>,
        shutdown: &mut watch::Receiver<Stop>,
    ) -> Result<Option<u64>, ServeError> {
        let kind = context.selection.config().runners[0].clone();
        let repository = repository();
        let runner = Runner {
            context,
            id,
            name: "gh-runner-a",
            repository: &repository,
            kind: &kind,
            vm: Vm {
                address: [127, 0, 0, 1].into(),
                os: GuestOs::Linux,
                arch: Arch::X64,
            },
            events,
        };
        let jit_config = runner.register(shutdown).await?;
        Ok(jit_config.map(|jit_config| jit_config.runner_id))
    }

    /// Registers as [`register_as`] does, without a shutdown, for a test of the admission
    /// loop, and returns the runner's id on GitHub if it registered.
    pub(crate) async fn register_runner(
        context: &Context,
        id: RunnerId,
        events: &mpsc::UnboundedSender<Event>,
    ) -> Option<u64> {
        let (_shutdown, mut shutdown) = watch::channel(Stop::None);
        register_as(context, id, events, &mut shutdown)
            .await
            .unwrap()
    }

    /// GitHub's answer to a registration request: the runner `gh-runner-a` with the id 7.
    fn registered_reply() -> Reply {
        Reply::json(
            201,
            r#"{"runner": {"id": 7, "name": "gh-runner-a"}, "encoded_jit_config": "abc"}"#,
        )
    }

    /// The registration record is on disk before GitHub sees the request, which names the
    /// guest's work folder, and gets the runner's id from the answer.
    #[tokio::test]
    async fn the_registration_is_saved_before_the_request() {
        let directory = tempfile::tempdir().unwrap();
        let records_file = directory.path().join("records.json");
        let respond: test_server::Respond = Arc::new(move |request| {
            assert_eq!(request.method, "POST");
            assert_that!(request.path, ends_with("/generate-jitconfig"));
            assert_that!(request.body, contains_substring(r#""work_folder":"_work""#));
            let saved = std::fs::read_to_string(&records_file).unwrap();
            assert_that!(saved, contains_substring("gh-runner-a"));
            Some(registered_reply())
        });

        let (context, runner_id) = register(respond, directory.path(), false).await;

        assert_eq!(runner_id.unwrap(), Some(7));
        assert_that!(
            context.records.registration("gh-runner-a"),
            some(field!(RegistrationRecord.runner_id, eq(&Some(7))))
        );
    }

    /// When the loop refuses the confirmation, as when no queued job is left or the repository
    /// changed, no record is left and no request is sent.
    #[tokio::test]
    async fn a_refused_confirmation_sends_no_request() {
        let directory = tempfile::tempdir().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let respond: test_server::Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |_| {
                requests.fetch_add(1, Ordering::Relaxed);
                Some(Reply::json(500, "{}"))
            }
        });

        let (context, runner_id) = register_deciding(respond, directory.path(), false, false).await;

        assert_eq!(runner_id.unwrap(), None);
        assert_that!(context.records.registrations(), is_empty());
        assert_eq!(requests.load(Ordering::Relaxed), 0);
    }

    /// A runner whose confirmation meets a rate-limit backoff asks again instead of sending its
    /// request, and the read that answers then, which found no queued job left, keeps it from
    /// registering.
    #[tokio::test]
    async fn a_confirmation_that_meets_a_backoff_is_asked_again() {
        let directory = tempfile::tempdir().unwrap();
        // GitHub limits the first request and answers every later one, which the runner must
        // not send.
        let requests = Arc::new(AtomicUsize::new(0));
        let respond: test_server::Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |_| {
                if requests.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Some(Reply {
                        headers: vec!["retry-after: 60".to_owned()],
                        ..Reply::json(429, r#"{"message": "slow down"}"#)
                    });
                }
                Some(registered_reply())
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        let (events, mut received) = mpsc::unbounded_channel();
        // A stand-in for the loop confirms the runner from a read with one queued job, as a
        // rate limit begins, and refuses it from the next read, which finds none.
        let decide = async {
            let mut confirmations = 0;
            while let Some(event) = received.recv().await {
                let Event::Ask(question) = event else {
                    continue;
                };
                confirmations += 1;
                let confirmed = confirmations == 1;
                if confirmed {
                    let limited = context.github.repository(&repository().name).await;
                    assert_that!(
                        limited,
                        err(matches_pattern!(GitHubError::RateLimited { .. }))
                    );
                }
                question.reply.send(confirmed).unwrap();
            }
            confirmations
        };
        let register = async {
            let (_shutdown, mut shutdown) = watch::channel(Stop::None);
            let registered =
                register_as(&context, RunnerId::default(), &events, &mut shutdown).await;
            // Closing the sender ends the questions the other future answers.
            // ast-grep-ignore: no-explicit-drop
            drop(events);
            registered
        };

        let (registered, confirmations) = tokio::join!(register, decide);

        // The runner asked twice and sent nothing after the first, limited request.
        assert_eq!(registered.unwrap(), None);
        assert_eq!(confirmations, 2);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_that!(context.records.registrations(), is_empty());
    }

    /// A shutdown before the request is sent leaves no registration and sends nothing.
    #[tokio::test]
    async fn shutdown_before_sending_leaves_no_registration() {
        let directory = tempfile::tempdir().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let respond: test_server::Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |_| {
                requests.fetch_add(1, Ordering::Relaxed);
                Some(Reply::json(500, "{}"))
            }
        });

        let (context, runner_id) = register(respond, directory.path(), true).await;

        assert_eq!(runner_id.unwrap(), None);
        assert_that!(context.records.registrations(), is_empty());
        assert_eq!(requests.load(Ordering::Relaxed), 0);
    }

    /// Resolves the record `registration`, with the VM records `vms`, against a test server
    /// answering with `respond`, and returns the registration records left.
    async fn resolve(
        respond: test_server::Respond,
        registration: RegistrationRecord,
        vms: &[VmRecord],
    ) -> Vec<RegistrationRecord> {
        let directory = tempfile::tempdir().unwrap();
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        for vm in vms {
            context.records.add_vm(vm.clone()).unwrap();
        }
        context
            .records
            .add_registration(registration.clone())
            .unwrap();
        // The records say what the result does.
        resolve_registration(&context, &registration, unix_now())
            .await
            .ok();
        context.records.registrations()
    }

    fn registration(runner_id: Option<u64>, age_secs: u64) -> RegistrationRecord {
        RegistrationRecord {
            repository: repository(),
            name: "gh-runner-a".to_owned(),
            runner_id,
            requested_at: unix_now() - age_secs,
            label: None,
            public_consent: false,
        }
    }

    /// A runner missing from the list may still be created by a request GitHub has not
    /// finished, so the record stays.
    #[tokio::test]
    async fn a_name_miss_keeps_the_registration() {
        let respond: test_server::Respond =
            Arc::new(|_| Some(Reply::json(200, r#"{"total_count": 0, "runners": []}"#)));
        let left = resolve(respond, registration(None, 60), &[]).await;
        assert_that!(left, len(eq(1)));
    }

    /// A registration GitHub deletes is dropped, also while its VM is still recorded, as
    /// GitHub confirmed that the runner is gone.
    #[tokio::test]
    async fn a_deleted_registration_is_dropped() {
        let respond: test_server::Respond = Arc::new(|request| {
            assert_eq!(request.method, "DELETE");
            assert_eq!(request.path, "/repositories/1/actions/runners/7");
            Some(Reply::json(204, ""))
        });
        let vm = VmRecord {
            launching_since: None,
            ..launching(0)
        };
        let left = resolve(respond, registration(Some(7), 60), &[vm]).await;
        assert_that!(left, is_empty());
    }

    /// A 404 for a registration whose VM record is gone is dropped, as no VM is left to run
    /// the runner, whether GitHub removed it or no longer shows its repository.
    #[tokio::test]
    async fn a_404_once_the_vm_is_gone_drops_the_registration() {
        let respond: test_server::Respond = Arc::new(|request| {
            assert_eq!(request.method, "DELETE");
            assert_eq!(request.path, "/repositories/1/actions/runners/7");
            Some(Reply::json(404, r#"{"message": "Not Found"}"#))
        });
        let left = resolve(respond, registration(Some(7), 60), &[]).await;
        assert_that!(left, is_empty());
    }

    /// A request without a known runner is forgotten after a day, without asking GitHub.
    #[tokio::test]
    async fn an_unknown_runner_is_forgotten_after_a_day() {
        let respond: test_server::Respond = Arc::new(|_| Some(Reply::json(500, "{}")));
        let left = resolve(
            respond,
            registration(None, REGISTRATION_EXPIRY_SECS + 60),
            &[],
        )
        .await;
        assert_that!(left, is_empty());
    }

    /// What a retirement did: whether it retired, and the phases the runner reported after.
    struct Retirement {
        retired: bool,
        phases: Vec<Phase>,
    }

    /// Retires the runner `gh-runner-a` as runner 7 of `o/r`, while a stand-in for the loop
    /// answers its question with `decision` and GitHub answers the deletion with `reply`.
    async fn retire(decision: bool, reply: fn() -> Reply) -> Retirement {
        let directory = tempfile::tempdir().unwrap();
        let respond: test_server::Respond = Arc::new(move |request| {
            assert_eq!(request.method, "DELETE");
            assert_eq!(request.path, "/repositories/1/actions/runners/7");
            Some(reply())
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let context = context(FakeProvider::default(), github, directory.path());
        let (events, mut received) = mpsc::unbounded_channel();
        let kind = context.selection.config().runners[0].clone();
        let repository = repository();
        let runner = Runner {
            context: &context,
            id: RunnerId::default(),
            name: "gh-runner-a",
            repository: &repository,
            kind: &kind,
            vm: Vm {
                address: [127, 0, 0, 1].into(),
                os: GuestOs::Linux,
                arch: Arch::X64,
            },
            events: &events,
        };
        let answer = async {
            let Some(Event::Ask(question)) = received.recv().await else {
                panic!("the runner did not ask to retire");
            };
            question.reply.send(decision).unwrap();
        };
        let (retired, ()) = tokio::join!(runner.retire(7), answer);
        // Closing the sender ends the loop below once it has read every event.
        // ast-grep-ignore: no-explicit-drop
        drop(events);
        let mut phases = Vec::new();
        while let Some(event) = received.recv().await {
            if let Event::Phase { phase, .. } = event {
                phases.push(phase);
            }
        }
        Retirement { retired, phases }
    }

    /// The loop counts a runner as removing once it agrees to its retirement, so a runner
    /// GitHub did not retire reports the phase it is in: running when GitHub reports it busy,
    /// and waiting again after another refusal.
    #[tokio::test]
    async fn a_runner_that_did_not_retire_reports_its_phase() {
        // GitHub retired it, and the runner goes on to its removal.
        let retirement = retire(true, || Reply::json(204, "")).await;
        assert!(retirement.retired);
        assert_that!(retirement.phases, is_empty());

        // It took a job just before, so it covers no queued job.
        let retirement = retire(true, || {
            Reply::json(
                422,
                r#"{"message": "Bad request - Runner gh-runner-a is currently running a job and cannot be deleted."}"#,
            )
        })
        .await;
        assert!(!retirement.retired);
        assert_eq!(retirement.phases, [Phase::Running]);

        // The deletion failed, so it still waits for a job.
        let retirement = retire(true, || Reply::json(422, r#"{"message": "Bad request"}"#)).await;
        assert!(!retirement.retired);
        assert_eq!(retirement.phases, [Phase::Waiting]);

        // The loop refused, so the runner stays as it is without asking GitHub.
        let retirement = retire(false, || panic!("GitHub was asked to retire the runner")).await;
        assert!(!retirement.retired);
        assert_that!(retirement.phases, is_empty());
    }

    /// A runner's end at a stop, with local processes in place of the guest's `ssh`.
    #[cfg(unix)]
    mod stop {
        use crate::provider::{Arch, GuestOs, Vm};
        use crate::runner::{JOB_END_LIMIT, Stop, let_runner_end, raise};
        use crate::ssh::{EndRequest, RunnerSession, Ssh};
        use googletest::prelude::*;
        use std::net::{IpAddr, Ipv4Addr};
        use std::path::PathBuf;
        use std::time::Duration;
        use tokio::sync::watch;

        /// Lets the runner of `session` end, with a guest that closing the input asks.
        async fn let_end(
            session: &mut RunnerSession,
            shutdown: &mut watch::Receiver<Stop>,
        ) -> bool {
            let ssh = Ssh {
                key: PathBuf::new(),
            };
            let vm = Vm {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                os: GuestOs::Linux,
                arch: Arch::X64,
            };
            let_runner_end(&ssh, &vm, session, shutdown).await
        }

        /// Returns a session whose `ssh` is the local `script`, with its input open.
        fn local_session(script: &str) -> RunnerSession {
            let mut child = tokio::process::Command::new("sh")
                .args(["-c", script])
                .stdin(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let input = child.stdin.take();
            RunnerSession {
                child,
                output: tokio::task::JoinSet::new(),
                end: input.map(EndRequest::CloseInput),
            }
        }

        /// An interrupt closes the session's input, and the wait ends once the runner ended.
        #[tokio::test]
        async fn an_interrupt_lets_the_runner_end() {
            let mut session = local_session("cat > /dev/null");
            let (_stop, mut shutdown) = watch::channel(Stop::Interrupt);

            assert!(let_end(&mut session, &mut shutdown).await);
            assert!(session.child.try_wait().unwrap().is_some());
        }

        /// A runner that does not end is waited for no longer than the limit.
        #[tokio::test(start_paused = true)]
        async fn a_runner_that_does_not_end_is_waited_for_until_the_limit() {
            let mut session = local_session("exec sleep 600");
            let (_stop, mut shutdown) = watch::channel(Stop::Interrupt);
            let started = tokio::time::Instant::now();

            assert!(!let_end(&mut session, &mut shutdown).await);
            assert_that!(started.elapsed(), eq(JOB_END_LIMIT));
        }

        /// The safety rule cuts short a wait that an interrupt began.
        #[tokio::test(start_paused = true)]
        async fn a_safety_stop_cuts_the_wait_short() {
            let mut session = local_session("exec sleep 600");
            let (stop, mut shutdown) = watch::channel(Stop::Interrupt);
            let started = tokio::time::Instant::now();
            let safety_later = async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                raise(&stop, Stop::Safety);
            };

            let (ended, ()) = tokio::join!(let_end(&mut session, &mut shutdown), safety_later);

            assert!(ended);
            assert_that!(started.elapsed(), eq(Duration::from_secs(5)));
        }
    }
}
