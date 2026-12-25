//! Admission: which runners to start, given a repository's demand and the budgets.
//!
//! [`Admission`] is the one owner of the budgets and of every runner's reservation.
//! A runner reserves its CPUs, its memory and a slot on its route before its launch starts,
//! and holds them until its VM is gone.
//! The reservations also name repositories the safety rule must check.
//! Every decision comes from the complete read of one repository that just finished, and
//! concerns that repository's routes only.

use crate::config::{Config, Label, RepositoryName, RunnerKind, Size};
use crate::demand::{RepositoryDemand, Route};
use crate::github::{ListedRepository, Repository};
use crate::runner::{self, IDLE_LIMIT};
use crate::scope::Held;
use crate::status::{JobEnd, Phase, PhaseChange, VmStatus};
use std::collections::{BTreeMap, HashMap};
use tokio::time::Instant;

/// Identifies one reservation, from admission until its VM is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct RunnerId(u64);

/// A runner admission started, with its reservation already held.
#[derive(Debug)]
pub(crate) struct Admitted {
    pub(crate) id: RunnerId,
    /// The name of its VM and of its runner on GitHub.
    pub(crate) name: String,
    pub(crate) repository: Repository,
    pub(crate) kind: RunnerKind,
}

#[derive(Debug)]
struct Reservation {
    route: Route,
    cpus: u64,
    memory: u64,
    phase: Phase,
    /// The VM's name, the repository by the name it was admitted under, the phases it went
    /// through, the last `phase`, and its runner's job and how it ended, for the status.
    name: String,
    repository: RepositoryName,
    phases: Vec<PhaseChange>,
    job: Option<String>,
    job_end: Option<JobEnd>,
}

/// The answer to a runner that is ready to register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Confirmation {
    /// It registers now.
    Register,
    /// It leaves, as its repository changed or no queued job is left for it.
    Leave,
    /// It asks again at the next read: idle runners of other machines could take every job
    /// left for it, and its grace has not passed.
    Wait,
}

/// The budgets and every runner's reservation.
#[derive(Debug)]
pub(crate) struct Admission {
    cpu_budget: u64,
    memory_budget: u64,
    reservations: BTreeMap<RunnerId, Reservation>,
    /// When a VM of each label last failed to launch.
    failed_launches: HashMap<Label, Instant>,
    next_id: u64,
}

impl Admission {
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            cpu_budget: u64::from(config.cpu_budget.get()),
            memory_budget: config.memory_budget.bytes(),
            reservations: BTreeMap::new(),
            failed_launches: HashMap::new(),
            next_id: 0,
        }
    }

    /// Reserves and returns the runners to start now for `demand`, among the runner `kinds`,
    /// each with a new VM name for `host`.
    ///
    /// The repository's routes are walked in the order their jobs were first seen queued, and
    /// oldest job first among those of the same read.
    /// A failed launch sends its label to the back of that line, as it would otherwise take the
    /// budgets again at every read before the other labels get a turn.
    /// A route gets a runner for each queued job not yet covered by one of its pending runners,
    /// as long as the runner's CPUs and memory fit what the budgets have left.
    pub(crate) fn admit(
        &mut self,
        demand: &RepositoryDemand,
        kinds: &[&RunnerKind],
        host: &str,
    ) -> Vec<Admitted> {
        let mut routes: Vec<_> = demand.routes.iter().collect();
        routes.sort_by_key(|&(label, demand)| {
            let failed = self.failed_launches.get(label).copied();
            (failed.max(Some(demand.since)), &demand.oldest, label)
        });

        let mut admitted = Vec::new();
        for (label, _) in routes {
            let Some(kind) = kinds.iter().copied().find(|kind| &kind.label == label) else {
                continue;
            };
            let route = Route {
                repository: demand.repository.id,
                label: label.clone(),
            };
            let cpus = u64::from(kind.cpus.get());
            let memory = kind.memory.bytes();
            while self.unmet(&route, demand) > 0 && self.fits(cpus, memory) {
                let id = RunnerId(self.next_id);
                self.next_id += 1;
                let name = runner::new_name(host, &kind.label);
                self.reservations.insert(
                    id,
                    Reservation {
                        route: route.clone(),
                        cpus,
                        memory,
                        phase: Phase::Launching,
                        name: name.clone(),
                        repository: demand.repository.name.clone(),
                        phases: vec![PhaseChange {
                            phase: Phase::Launching,
                            at: Instant::now(),
                        }],
                        job: None,
                        job_end: None,
                    },
                );
                admitted.push(Admitted {
                    id,
                    name,
                    repository: demand.repository.clone(),
                    kind: kind.clone(),
                });
            }
        }
        admitted
    }

    /// Decides from `demand`, a read of its repository, `row`, the repository as GitHub
    /// described it at the end of that read, and `idle_peers`, the labels of the idle runners
    /// other machines registered for it, whether an unconfirmed runner registers now.
    ///
    /// The row must still describe the repository the runner was admitted for, by its id and
    /// its name, as one the runner's kind in `config` may serve: administered by the `gh`
    /// login, and private, or public with the kind's consent.
    /// Without a row, as when it could not be read, the runner is refused.
    /// Confirmed runners come first: the runner may register only while its route has more
    /// queued jobs than confirmed runners without a job.
    /// While the other machines' idle runners of its label could take all of those jobs, it
    /// waits instead, for at most [`Config::other_runners_grace`] since it became ready, as
    /// GitHub gives a queued job to an idle runner within seconds.
    /// A confirmed runner is registering from then on.
    /// A refused runner leaves, so it is removing from then on and no longer covers a job when
    /// the same read answers the next question.
    pub(crate) fn confirm(
        &mut self,
        id: RunnerId,
        demand: &RepositoryDemand,
        row: Option<&ListedRepository>,
        idle_peers: &[String],
        config: &Config,
    ) -> Confirmation {
        let Some(
            reservation @ Reservation {
                route,
                repository,
                phase: Phase::Launching | Phase::Confirming,
                ..
            },
        ) = self.reservations.get(&id)
        else {
            return Confirmation::Leave;
        };
        if route.repository != demand.repository.id {
            return Confirmation::Leave;
        }
        let unchanged = row.is_some_and(|row| {
            row.id == route.repository
                && row.full_name.eq_ignore_ascii_case(repository)
                && row.is_eligible_for(config.kind(route.label.as_str()))
        });
        let confirmed_without_job = self.count(route, demand, |phase| {
            matches!(phase, Phase::Registering | Phase::Waiting)
        });
        let left = demand
            .queued(&route.label)
            .saturating_sub(confirmed_without_job);
        let peers = idle_peers
            .iter()
            .filter(|label| label.eq_ignore_ascii_case(route.label.as_str()))
            .count();
        let waiting = config.other_runners_grace.is_some_and(|grace| {
            reservation
                .ready_since()
                .is_some_and(|ready| ready.elapsed() < grace)
        });
        let confirmation = if !unchanged || left == 0 {
            Confirmation::Leave
        } else if waiting && peers >= left {
            Confirmation::Wait
        } else {
            Confirmation::Register
        };
        match confirmation {
            Confirmation::Register => self.set_phase(id, Phase::Registering),
            Confirmation::Leave => self.set_phase(id, Phase::Removing),
            Confirmation::Wait => {}
        }
        confirmation
    }

    /// Decides from `demand`, a read of its repository, whether a runner that has waited
    /// [`IDLE_LIMIT`] for a job may retire.
    ///
    /// It may while the other pending runners of its route still cover every queued job, so a
    /// single idle runner stays while a job of its route is queued.
    /// It also may once a job of its route has been queued for that long too, as GitHub gives a
    /// queued job to an idle runner within seconds: this runner will not get it, and a new one
    /// might.
    /// A runner that the read shows with a job stays.
    /// A retiring runner is removing from then on, so the next question the same read answers
    /// no longer counts it; if its retirement fails, its runner reports it waiting again.
    pub(crate) fn may_retire(&mut self, id: RunnerId, demand: &RepositoryDemand) -> bool {
        let Some(Reservation {
            route,
            name,
            phase: Phase::Waiting,
            ..
        }) = self.reservations.get(&id)
        else {
            return false;
        };
        if route.repository != demand.repository.id || demand.busy_runners.contains(name) {
            return false;
        }
        // The runner itself is one of the pending runners, so the others cover every queued
        // job when there are more pending runners than queued jobs.
        let covered = demand.queued(&route.label) < self.count(route, demand, is_pending);
        let passed_over = demand
            .routes
            .get(&route.label)
            .is_some_and(|queued| queued.since.elapsed() >= IDLE_LIMIT);
        let retiring = covered || passed_over;
        if retiring {
            self.set_phase(id, Phase::Removing);
        }
        retiring
    }

    pub(crate) fn set_phase(&mut self, id: RunnerId, phase: Phase) {
        self.enter(id, phase, Instant::now());
    }

    /// Notes that a runner started `job`, its id in the workflow when known, at `at`.
    pub(crate) fn start_job(&mut self, id: RunnerId, job: Option<String>, at: Instant) {
        self.enter(id, Phase::Running, at);
        if let Some(reservation) = self.reservations.get_mut(&id) {
            reservation.job = job;
        }
    }

    /// Notes that a runner's job ended at `at`, as `text` describes.
    pub(crate) fn end_job(&mut self, id: RunnerId, text: String, at: Instant) {
        if let Some(reservation) = self.reservations.get_mut(&id) {
            reservation.job_end = Some(JobEnd { text, at });
        }
    }

    /// Moves a runner to `phase` at `at`, unless it is in it already.
    fn enter(&mut self, id: RunnerId, phase: Phase, at: Instant) {
        if let Some(reservation) = self.reservations.get_mut(&id)
            && reservation.phase != phase
        {
            if (reservation.phase, phase) == (Phase::Launching, Phase::Removing) {
                self.failed_launches
                    .insert(reservation.route.label.clone(), at);
            }
            reservation.phase = phase;
            reservation.phases.push(PhaseChange { phase, at });
        }
    }

    /// Frees a runner's reservation once its VM is gone.
    pub(crate) fn release(&mut self, id: RunnerId) {
        self.reservations.remove(&id);
    }

    /// Returns whether no reservation is held.
    pub(crate) fn is_empty(&self) -> bool {
        self.reservations.is_empty()
    }

    /// Returns the repository of every reservation, with the consent `config` gives its kind,
    /// for the safety rule.
    pub(crate) fn held<'a>(&'a self, config: &'a Config) -> impl Iterator<Item = Held> + 'a {
        self.reservations.values().map(|reservation| {
            let repository = Repository {
                id: reservation.route.repository,
                name: reservation.repository.clone(),
            };
            Held::task(config, &repository, &reservation.route.label)
        })
    }

    /// Returns the VMs of the reservations, oldest first, for the status.
    pub(crate) fn vms(&self) -> Vec<VmStatus> {
        self.reservations
            .values()
            .map(|reservation| VmStatus {
                name: reservation.name.clone(),
                repository: Some(reservation.repository.clone()),
                label: Some(reservation.route.label.clone()),
                phase: reservation.phase,
                phases: reservation.phases.clone(),
                job: reservation.job.clone(),
                job_end: reservation.job_end.clone(),
            })
            .collect()
    }

    /// Returns the CPUs the reservations hold.
    pub(crate) fn reserved_cpus(&self) -> u64 {
        self.reservations
            .values()
            .map(|reservation| reservation.cpus)
            .sum()
    }

    /// Returns the memory the reservations hold.
    pub(crate) fn reserved_memory(&self) -> Size {
        Size::from_bytes(
            self.reservations
                .values()
                .map(|reservation| reservation.memory)
                .sum(),
        )
    }

    /// Returns the queued jobs of `route` in `demand` that none of its pending runners covers:
    /// those without a job yet, confirmed or not.
    fn unmet(&self, route: &Route, demand: &RepositoryDemand) -> usize {
        let pending = self.count(route, demand, is_pending);
        demand.queued(&route.label).saturating_sub(pending)
    }

    /// Returns how many runners of `route` are in a phase that matches, without those that
    /// `demand` shows with a job.
    ///
    /// A runner reports its job only seconds after GitHub lists it as taken, and until then
    /// would seem to wait for one of the jobs the same read still lists as queued.
    fn count(
        &self,
        route: &Route,
        demand: &RepositoryDemand,
        phase_matches: impl Fn(Phase) -> bool,
    ) -> usize {
        self.reservations
            .values()
            .filter(|reservation| {
                &reservation.route == route
                    && phase_matches(reservation.phase)
                    && !demand.busy_runners.contains(&reservation.name)
            })
            .count()
    }

    fn fits(&self, cpus: u64, memory: u64) -> bool {
        self.reserved_cpus() + cpus <= self.cpu_budget
            && self.reserved_memory().bytes() + memory <= self.memory_budget
    }
}

impl Reservation {
    /// Returns when the runner first became ready to register, so that asking again, as after
    /// a rate-limit backoff, does not renew its grace.
    fn ready_since(&self) -> Option<Instant> {
        self.phases
            .iter()
            .find(|change| change.phase == Phase::Confirming)
            .map(|change| change.at)
    }
}

/// Whether a runner in `phase` has no job yet and covers one: launching, confirming,
/// registering or waiting.
fn is_pending(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::Launching | Phase::Confirming | Phase::Registering | Phase::Waiting
    )
}

#[cfg(test)]
mod tests {
    use super::{Admission, Admitted, Confirmation, RunnerId};
    use crate::config::{Config, HostResources, RunnerKind};
    use crate::demand::{Job, RepositoryDemand};
    use crate::github::{ListedRepository, Permissions, Repository, RepositoryId};
    use crate::status::Phase;
    use googletest::prelude::*;
    use indoc::indoc;
    use std::collections::HashMap;
    use std::num::NonZeroU32;
    use std::time::Duration;
    use tokio::time::Instant;

    /// Two kinds on a 16-CPU, 32 GiB machine: `small` (4 CPUs, 8 GiB) and `big` (12 CPUs,
    /// 24 GiB), so one big and one small runner fit together, but not two big ones.
    fn config() -> Config {
        Config::parse(
            indoc! {r#"
                cpu_budget = 16
                memory_budget = "32GiB"
                [[runners]]
                repositories = ["*"]
                provider = "incus"
                image = "small"
                cpus = 4
                memory = "8GiB"
                [[runners]]
                repositories = ["*"]
                provider = "incus"
                image = "big"
                cpus = 12
                memory = "24GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
    }

    fn kinds() -> Vec<RunnerKind> {
        config().runners
    }

    fn admission() -> Admission {
        Admission::new(&config())
    }

    /// Builds the demand of the repository `o/r1` from `(label, created_at)` pairs, one queued
    /// job each.
    fn demand(jobs: &[(&str, &str)]) -> RepositoryDemand {
        demand_of(1, jobs)
    }

    /// Builds the demand of the repository with `id` from `(label, created_at)` pairs.
    fn demand_of(id: u64, jobs: &[(&str, &str)]) -> RepositoryDemand {
        let repository = Repository {
            id: RepositoryId(id),
            name: format!("o/r{id}").parse().unwrap(),
        };
        let jobs: Vec<Job> = jobs
            .iter()
            .zip(1..)
            .map(|(&(label, created_at), id)| Job {
                id,
                status: "queued".to_owned(),
                labels: vec![label.to_owned()],
                created_at: created_at.to_owned(),
                runner_name: None,
            })
            .collect();
        let labels: Vec<_> = kinds().into_iter().map(|kind| kind.label).collect();
        RepositoryDemand::new(repository, &jobs, &labels, &mut HashMap::new())
    }

    /// The repository of `demand` as GitHub describes it: private and administered by the `gh`
    /// login.
    fn row_of(demand: &RepositoryDemand) -> ListedRepository {
        ListedRepository {
            id: demand.repository.id,
            full_name: demand.repository.name.clone(),
            visibility: "private".to_owned(),
            permissions: Permissions { admin: true },
        }
    }

    /// Confirms runner `id` from `demand` and the unchanged row of its repository.
    fn confirm(admission: &mut Admission, id: RunnerId, demand: &RepositoryDemand) -> bool {
        admission.confirm(id, demand, Some(&row_of(demand)), &[], &config())
            == Confirmation::Register
    }

    fn admit(admission: &mut Admission, demand: &RepositoryDemand) -> Vec<Admitted> {
        let kinds = kinds();
        admission.admit(demand, &kinds.iter().collect::<Vec<_>>(), "host")
    }

    fn labels(admitted: &[Admitted]) -> Vec<&str> {
        admitted
            .iter()
            .map(|runner| runner.kind.label.as_str())
            .collect()
    }

    #[test]
    fn admits_one_runner_per_queued_job_within_the_budgets() {
        let mut admission = admission();
        let demand = demand(&[
            ("small-4c-8g", "2026-11-28T03:00:00Z"),
            ("small-4c-8g", "2026-11-28T03:00:01Z"),
        ]);
        assert_eq!(
            labels(&admit(&mut admission, &demand)),
            ["small-4c-8g", "small-4c-8g"]
        );
    }

    /// A launch in flight covers its job, so reading the same demand again starts nothing.
    #[test]
    fn no_double_launch_while_a_launch_is_in_flight() {
        let mut admission = admission();
        let queued = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [first] = admit(&mut admission, &queued).try_into().unwrap();
        assert_that!(admit(&mut admission, &queued), is_empty());

        // A registered runner waiting for its job still covers it.
        assert!(confirm(&mut admission, first.id, &queued));
        assert_that!(admit(&mut admission, &queued), is_empty());
    }

    /// Routes are served oldest job first, and a runner that does not fit what is left is
    /// skipped while smaller ones still start.
    #[test]
    fn oldest_route_first_within_the_remaining_budget() {
        let mut admission = admission();
        let demand = demand(&[
            ("big-12c-24g", "2026-11-28T03:00:00Z"),
            ("big-12c-24g", "2026-11-28T03:00:01Z"),
            ("small-4c-8g", "2026-11-28T03:00:02Z"),
            ("small-4c-8g", "2026-11-28T03:00:03Z"),
        ]);
        // One big runner (12 CPUs, 24 GiB) leaves 4 CPUs and 8 GiB: one small runner.
        assert_eq!(
            labels(&admit(&mut admission, &demand)),
            ["big-12c-24g", "small-4c-8g"]
        );
    }

    /// A label whose launch failed lets the jobs that were queued by then go first, and comes
    /// before the ones queued later.
    #[tokio::test(start_paused = true)]
    async fn a_label_goes_to_the_back_of_the_line_when_its_launch_fails() {
        let config = Config {
            cpu_budget: NonZeroU32::new(12).unwrap(),
            ..config()
        };
        let mut admission = Admission::new(&config);
        let mut queued = demand(&[
            ("big-12c-24g", "2026-11-28T03:00:00Z"),
            ("small-4c-8g", "2026-11-28T03:00:01Z"),
        ]);

        // The provider refuses the big VM, whose job is the oldest and takes the whole budget.
        let [big] = admit(&mut admission, &queued).try_into().unwrap();
        assert_eq!(big.kind.label.as_str(), "big-12c-24g");
        tokio::time::advance(Duration::from_secs(5)).await;
        admission.set_phase(big.id, Phase::Removing);
        admission.release(big.id);

        let [small] = admit(&mut admission, &queued).try_into().unwrap();
        assert_eq!(small.kind.label.as_str(), "small-4c-8g");
        admission.release(small.id);

        // Another small job arrives after the failure.
        tokio::time::advance(Duration::from_secs(5)).await;
        queued.routes.get_mut(&small.kind.label).unwrap().since = Instant::now();
        assert_eq!(labels(&admit(&mut admission, &queued)), ["big-12c-24g"]);
    }

    /// Reservations hold the budgets in every phase until the VM is deleted, not just while
    /// the launch runs, whichever repository's demand comes next.
    #[test]
    fn reservations_are_held_until_release() {
        let mut admission = admission();
        let first_demand = demand(&[("big-12c-24g", "2026-11-28T03:00:00Z")]);
        let [first] = admit(&mut admission, &first_demand).try_into().unwrap();

        // The job started; another repository has a big job.
        admission.set_phase(first.id, Phase::Running);
        let other = demand_of(2, &[("big-12c-24g", "2026-11-28T03:01:00Z")]);
        assert_that!(
            admit(&mut admission, &other),
            is_empty(),
            "the running VM still holds 12 CPUs"
        );

        admission.set_phase(first.id, Phase::Removing);
        assert_that!(
            admit(&mut admission, &other),
            is_empty(),
            "the VM being removed still holds 12 CPUs"
        );

        admission.release(first.id);
        assert_eq!(labels(&admit(&mut admission, &other)), ["big-12c-24g"]);
    }

    /// A VM's phases record each change once, a started job its time and id, and an ended
    /// job how it ended.
    #[test]
    fn phases_record_each_change() {
        let mut admission = admission();
        let demand = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [runner] = admit(&mut admission, &demand).try_into().unwrap();

        admission.set_phase(runner.id, Phase::Launching);
        admission.set_phase(runner.id, Phase::Confirming);
        admission.set_phase(runner.id, Phase::Confirming);
        let started = Instant::now();
        admission.start_job(runner.id, Some("build".to_owned()), started);

        let [vm] = admission.vms().try_into().unwrap();
        let phases: Vec<Phase> = vm.phases.iter().map(|change| change.phase).collect();
        assert_eq!(
            phases,
            [Phase::Launching, Phase::Confirming, Phase::Running]
        );
        assert_eq!(vm.phases.last().map(|change| change.at), Some(started));
        assert_eq!(vm.phase, Phase::Running);
        assert_eq!(vm.job.as_deref(), Some("build"));

        let ended = Instant::now();
        admission.end_job(runner.id, "job build finished after 9m".to_owned(), ended);
        let [vm] = admission.vms().try_into().unwrap();
        let end = vm.job_end.unwrap();
        assert_eq!(end.text, "job build finished after 9m");
        assert_eq!(end.at, ended);
    }

    /// [`config`] with a grace of 15 seconds for other machines' idle runners.
    fn config_with_grace() -> Config {
        Config {
            other_runners_grace: Some(Duration::from_secs(15)),
            ..config()
        }
    }

    /// Answers runner `id` from `demand`, the unchanged row and `idle_peers`, with a grace.
    fn confirm_with_peers(
        admission: &mut Admission,
        id: RunnerId,
        demand: &RepositoryDemand,
        idle_peers: &[&str],
    ) -> Confirmation {
        let idle_peers: Vec<String> = idle_peers.iter().map(|&peer| peer.to_owned()).collect();
        admission.confirm(
            id,
            demand,
            Some(&row_of(demand)),
            &idle_peers,
            &config_with_grace(),
        )
    }

    /// A ready runner waits while another machine's idle runner of its label could take its
    /// job, and registers once its grace has passed, as for a runner that never takes the
    /// job; an idle runner of another label holds no runner back, and neither do offline and
    /// busy runners, which never count as idle.
    #[tokio::test(start_paused = true)]
    async fn a_ready_runner_waits_for_other_machines_runners_until_its_grace_passes() {
        let mut admission = admission();
        let queued = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [runner] = admit(&mut admission, &queued).try_into().unwrap();
        admission.set_phase(runner.id, Phase::Confirming);

        for _ in 0..2 {
            assert_eq!(
                confirm_with_peers(&mut admission, runner.id, &queued, &["SMALL-4C-8G"]),
                Confirmation::Wait
            );
            assert_eq!(phase(&admission, runner.id), Some(Phase::Confirming));
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(
            confirm_with_peers(&mut admission, runner.id, &queued, &["small-4c-8g"]),
            Confirmation::Register
        );

        // An idle runner of another label does not hold a runner back.
        let mut other = Admission::new(&config());
        let [runner] = admit(&mut other, &queued).try_into().unwrap();
        other.set_phase(runner.id, Phase::Confirming);
        assert_eq!(
            confirm_with_peers(&mut other, runner.id, &queued, &["big-12c-24g"]),
            Confirmation::Register
        );
    }

    /// A waiting runner leaves once the other machine's runner took the job.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_runner_leaves_once_another_machine_took_its_job() {
        let mut admission = admission();
        let queued = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [runner] = admit(&mut admission, &queued).try_into().unwrap();
        admission.set_phase(runner.id, Phase::Confirming);
        assert_eq!(
            confirm_with_peers(&mut admission, runner.id, &queued, &["small-4c-8g"]),
            Confirmation::Wait
        );

        assert_eq!(
            confirm_with_peers(&mut admission, runner.id, &demand(&[]), &[]),
            Confirmation::Leave
        );
        assert_eq!(phase(&admission, runner.id), Some(Phase::Removing));
    }

    /// Another machine's idle runners cover only the jobs this machine's confirmed runners do
    /// not: of two runners for two jobs, with one idle runner elsewhere, one registers and one
    /// waits.
    #[tokio::test(start_paused = true)]
    async fn own_runners_come_before_other_machines_runners() {
        let mut admission = admission();
        let queued = demand(&[
            ("small-4c-8g", "2026-11-28T03:00:00Z"),
            ("small-4c-8g", "2026-11-28T03:00:01Z"),
        ]);
        let [first, second] = admit(&mut admission, &queued).try_into().unwrap();
        for runner in [&first, &second] {
            admission.set_phase(runner.id, Phase::Confirming);
        }

        let answers = [first.id, second.id]
            .map(|id| confirm_with_peers(&mut admission, id, &queued, &["small-4c-8g"]));
        assert_eq!(answers, [Confirmation::Register, Confirmation::Wait]);
    }

    /// Before registering, a runner rechecks that its job is still queued in a read of its own
    /// repository; registered runners take the queued jobs first.
    #[test]
    fn confirm_rechecks_demand() {
        let mut admission = admission();
        let both = demand(&[
            ("small-4c-8g", "2026-11-28T03:00:00Z"),
            ("small-4c-8g", "2026-11-28T03:00:01Z"),
        ]);
        let [first, second] = admit(&mut admission, &both).try_into().unwrap();

        // A read of another repository decides nothing for these runners.
        let other = demand_of(2, &[("small-4c-8g", "2026-11-28T03:00:01Z")]);
        assert!(!confirm(&mut admission, first.id, &other));

        // One job was taken elsewhere while both VMs booted.
        let one_left = demand(&[("small-4c-8g", "2026-11-28T03:00:01Z")]);
        assert!(confirm(&mut admission, first.id, &one_left));
        assert!(!confirm(&mut admission, second.id, &one_left));
        // Confirming twice does not register twice.
        assert!(!confirm(&mut admission, first.id, &one_left));
    }

    /// A runner that took its job, as the read shows before the runner reports it, does not
    /// count as waiting for the job that is left, so the next ready runner registers for it.
    #[test]
    fn a_runner_with_a_job_leaves_the_next_job_to_another() {
        let mut admission = admission();
        let both = demand(&[
            ("small-4c-8g", "2026-11-28T03:00:00Z"),
            ("small-4c-8g", "2026-11-28T03:00:01Z"),
        ]);
        let [first, second] = admit(&mut admission, &both).try_into().unwrap();
        assert!(confirm(&mut admission, first.id, &both));
        admission.set_phase(first.id, Phase::Waiting);

        let mut one_left = demand(&[("small-4c-8g", "2026-11-28T03:00:01Z")]);
        one_left.busy_runners.insert(first.name);
        assert!(confirm(&mut admission, second.id, &one_left));
    }

    /// A runner is refused at confirmation, and leaves, unless the row read with the demand
    /// still describes its repository as one its kind may serve.
    #[test]
    fn confirm_rechecks_the_repository() {
        let queued = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let refused = |row: Option<ListedRepository>| {
            let mut admission = admission();
            let [runner] = admit(&mut admission, &queued).try_into().unwrap();
            let confirmed = admission.confirm(runner.id, &queued, row.as_ref(), &[], &config())
                == Confirmation::Register;
            !confirmed && phase(&admission, runner.id) == Some(Phase::Removing)
        };

        // The unchanged row confirms the runner.
        assert!(!refused(Some(row_of(&queued))));
        // A new repository under the old name, a renamed one, one that turned public without
        // the kind's consent, one the login no longer administers, and a row that could not
        // be read
        let changes: [fn(&mut ListedRepository); 4] = [
            |row| row.id = RepositoryId(2),
            |row| row.full_name = "o/renamed".parse().unwrap(),
            |row| row.visibility = "public".to_owned(),
            |row| row.permissions.admin = false,
        ];
        for change in changes {
            let mut row = row_of(&queued);
            change(&mut row);
            assert!(refused(Some(row)));
        }
        assert!(refused(None));
    }

    /// Returns the phase of runner `id`'s reservation.
    fn phase(admission: &Admission, id: RunnerId) -> Option<Phase> {
        admission
            .reservations
            .get(&id)
            .map(|reservation| reservation.phase)
    }

    /// Admits runners for `jobs` queued jobs of the small kind and registers each, so they all
    /// wait for a job.
    fn waiting_runners(admission: &mut Admission, jobs: usize) -> Vec<Admitted> {
        let queued = demand(&vec![("small-4c-8g", "2026-11-28T03:00:00Z"); jobs]);
        let runners = admit(admission, &queued);
        for runner in &runners {
            assert!(confirm(admission, runner.id, &queued));
            admission.set_phase(runner.id, Phase::Waiting);
        }
        runners
    }

    /// A single idle runner stays while a job of its route is queued, and retires once none is.
    #[test]
    fn a_single_idle_runner_stays_while_its_job_is_queued() {
        let mut admission = admission();
        let [runner] = waiting_runners(&mut admission, 1).try_into().unwrap();
        // A big runner launches for a job of the other route, which it covers.
        let big_job = demand(&[("big-12c-24g", "2026-11-28T03:00:00Z")]);
        let [big] = admit(&mut admission, &big_job).try_into().unwrap();

        // The queued job may still go to the runner, and the big runner does not cover it.
        let both = demand(&[
            ("small-4c-8g", "2026-11-28T03:00:00Z"),
            ("big-12c-24g", "2026-11-28T03:00:01Z"),
        ]);
        assert!(!admission.may_retire(runner.id, &both));
        assert_eq!(phase(&admission, runner.id), Some(Phase::Waiting));

        // A job of the other route does not keep it.
        assert!(admission.may_retire(runner.id, &big_job));
        assert_eq!(phase(&admission, runner.id), Some(Phase::Removing));
        assert_eq!(phase(&admission, big.id), Some(Phase::Launching));
    }

    /// An idle runner that GitHub passes over, as one that cannot reach it, retires once its
    /// job has been queued as long as it may be idle, and a new runner starts for the job.
    /// It stays while GitHub lists a job as its own, as it does for a while before it gives up
    /// on a runner that took a job and went silent.
    #[tokio::test(start_paused = true)]
    async fn a_runner_retires_when_its_job_stays_queued() {
        let mut admission = admission();
        let [runner] = waiting_runners(&mut admission, 1).try_into().unwrap();
        let one_job = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);

        tokio::time::advance(Duration::from_mins(9)).await;
        assert!(!admission.may_retire(runner.id, &one_job));

        tokio::time::advance(Duration::from_mins(1)).await;
        let mut taken = one_job.clone();
        taken.busy_runners.insert(runner.name);
        assert!(!admission.may_retire(runner.id, &taken));

        assert!(admission.may_retire(runner.id, &one_job));
        assert_eq!(labels(&admit(&mut admission, &one_job)), ["small-4c-8g"]);
    }

    /// Idle runners retire one after another from one read until the ones that stay just cover
    /// the queued jobs.
    #[test]
    fn idle_runners_leave_enough_for_the_queued_jobs() {
        let mut admission = admission();
        let [first, second, third] = waiting_runners(&mut admission, 3).try_into().unwrap();
        let one_job = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);

        // Two retire, and the third covers the job alone.
        assert!(admission.may_retire(first.id, &one_job));
        assert!(admission.may_retire(second.id, &one_job));
        assert!(!admission.may_retire(third.id, &one_job));
        assert_eq!(phase(&admission, first.id), Some(Phase::Removing));
        assert_eq!(phase(&admission, second.id), Some(Phase::Removing));
        assert_eq!(phase(&admission, third.id), Some(Phase::Waiting));

        // GitHub reported the second busy, so it runs a job and covers none.
        admission.set_phase(second.id, Phase::Running);
        assert!(!admission.may_retire(third.id, &one_job));

        // The first's retirement failed and it waits again, so it covers the job.
        admission.set_phase(first.id, Phase::Waiting);
        assert!(admission.may_retire(third.id, &one_job));
    }

    /// A runner waiting and a runner confirming for one queued job do not both leave, in
    /// whichever order one read answers them.
    #[test]
    fn a_waiting_and_a_confirming_runner_do_not_both_leave() {
        let one_job = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        // Runner `waiting` registered for one job and `confirming` booted for another, which
        // was taken elsewhere since.
        let setup = || {
            let mut admission = admission();
            let two_jobs = demand(&[
                ("small-4c-8g", "2026-11-28T03:00:00Z"),
                ("small-4c-8g", "2026-11-28T03:00:01Z"),
            ]);
            let [waiting, confirming] = admit(&mut admission, &two_jobs).try_into().unwrap();
            assert!(confirm(&mut admission, waiting.id, &two_jobs));
            admission.set_phase(waiting.id, Phase::Waiting);
            admission.set_phase(confirming.id, Phase::Confirming);
            (admission, waiting, confirming)
        };

        // The refused runner leaves, so the waiting one stays for the job.
        let (mut admission, waiting, confirming) = setup();
        assert!(!confirm(&mut admission, confirming.id, &one_job));
        assert_eq!(phase(&admission, confirming.id), Some(Phase::Removing));
        assert!(!admission.may_retire(waiting.id, &one_job));

        // The waiting runner retires, so the confirming one registers for the job.
        let (mut admission, waiting, confirming) = setup();
        assert!(admission.may_retire(waiting.id, &one_job));
        assert!(confirm(&mut admission, confirming.id, &one_job));
        assert_eq!(phase(&admission, confirming.id), Some(Phase::Registering));
    }
}
