//! Admission: which runners to start, given a repository's demand and the budgets.
//!
//! [`Admission`] is the one owner of the budgets and of every runner's reservation.
//! A runner reserves its CPUs, its memory and a slot on its route before its launch starts,
//! and holds them until its VM is deleted.
//! Every decision comes from the complete read of one repository that just finished, and
//! concerns that repository's routes only.

use crate::config::{Config, RepositoryName, RunnerKind, Size};
use crate::demand::{RepositoryDemand, Route};
use crate::github::Repository;
use crate::runner;
use crate::status::{Budget, Phase, VmStatus};
use std::collections::BTreeMap;
use tokio::time::Instant;

/// Identifies one reservation, from admission until its VM is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct RunnerId(u64);

/// A runner admission started, with its reservation already held.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// The VM's name, the repository by the name it was admitted under, when the VM entered
    /// its phase as shown, and its runner's job, for the status.
    name: String,
    repository: RepositoryName,
    phase_since: Instant,
    job: Option<String>,
}

/// The budgets and every runner's reservation.
#[derive(Debug)]
pub(crate) struct Admission {
    cpu_budget: u64,
    memory_budget: u64,
    reservations: BTreeMap<RunnerId, Reservation>,
    next_id: u64,
}

impl Admission {
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            cpu_budget: u64::from(config.cpu_budget.get()),
            memory_budget: config.memory_budget.bytes(),
            reservations: BTreeMap::new(),
            next_id: 0,
        }
    }

    /// Reserves and returns the runners to start now for `demand`, among the runner `kinds`,
    /// each with a new VM name for `host`.
    ///
    /// The repository's routes are walked oldest queued job first.
    /// A route gets a runner for each queued job not yet covered by one of its pending runners,
    /// as long as the runner's CPUs and memory fit what the budgets have left.
    pub(crate) fn admit(
        &mut self,
        demand: &RepositoryDemand,
        kinds: &[RunnerKind],
        host: &str,
    ) -> Vec<Admitted> {
        let mut routes: Vec<_> = demand.routes.iter().collect();
        routes.sort_by(|(left, left_demand), (right, right_demand)| {
            (&left_demand.oldest, left).cmp(&(&right_demand.oldest, right))
        });

        let mut admitted = Vec::new();
        for (label, _) in routes {
            let Some(kind) = kinds.iter().find(|kind| &kind.label == label) else {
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
                        phase_since: Instant::now(),
                        job: None,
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

    /// Decides from `demand`, a read of its repository, whether an unconfirmed runner still has
    /// a job to take, right before it registers.
    ///
    /// Confirmed runners come first: the runner may register only while its route has more
    /// queued jobs than confirmed runners without a job.
    /// A confirmed runner is registering from then on.
    pub(crate) fn confirm(&mut self, id: RunnerId, demand: &RepositoryDemand) -> bool {
        let Some(Reservation {
            route,
            phase: Phase::Launching | Phase::Confirming,
            ..
        }) = self.reservations.get(&id)
        else {
            return false;
        };
        let confirmed_without_job = self.count(route, |phase| {
            matches!(phase, Phase::Registering | Phase::Waiting)
        });
        let confirmed = route.repository == demand.repository.id
            && demand.queued(&route.label) > confirmed_without_job;
        if confirmed {
            self.set_phase(id, Phase::Registering);
        }
        confirmed
    }

    /// Decides from `demand`, a read of its repository, whether a runner that has waited long
    /// for a job may retire: only while its route shows no unmet demand.
    pub(crate) fn may_retire(&self, id: RunnerId, demand: &RepositoryDemand) -> bool {
        self.reservations.get(&id).is_some_and(|reservation| {
            reservation.route.repository == demand.repository.id
                && self.unmet(&reservation.route, demand) == 0
        })
    }

    /// Moves a runner to `phase`, which restarts the time in its phase when the phase shows
    /// differently.
    pub(crate) fn set_phase(&mut self, id: RunnerId, phase: Phase) {
        if let Some(reservation) = self.reservations.get_mut(&id) {
            if reservation.phase.to_string() != phase.to_string() {
                reservation.phase_since = Instant::now();
            }
            reservation.phase = phase;
        }
    }

    /// Notes that a runner started `job`, its id in the workflow when known.
    pub(crate) fn start_job(&mut self, id: RunnerId, job: Option<String>) {
        self.set_phase(id, Phase::Running);
        if let Some(reservation) = self.reservations.get_mut(&id) {
            reservation.job = job;
        }
    }

    /// Returns a runner's reservation once its VM is deleted.
    pub(crate) fn release(&mut self, id: RunnerId) {
        self.reservations.remove(&id);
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
                phase_since: reservation.phase_since,
                job: reservation.job.clone(),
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

    /// Returns the queued jobs of `route` in `demand` that none of its pending runners covers.
    fn unmet(&self, route: &Route, demand: &RepositoryDemand) -> usize {
        demand
            .queued(&route.label)
            .saturating_sub(self.pending(route))
    }

    /// Returns the runners of `route` without a job yet, confirmed or not.
    pub(crate) fn pending(&self, route: &Route) -> usize {
        self.count(route, |phase| {
            matches!(
                phase,
                Phase::Launching | Phase::Confirming | Phase::Registering | Phase::Waiting
            )
        })
    }

    /// Returns the budgets that lack room for one more runner of `kind`.
    pub(crate) fn no_room(&self, kind: &RunnerKind) -> Vec<Budget> {
        let mut budgets = Vec::new();
        if self.reserved_cpus() + u64::from(kind.cpus.get()) > self.cpu_budget {
            budgets.push(Budget::Cpus);
        }
        if self.reserved_memory().bytes() + kind.memory.bytes() > self.memory_budget {
            budgets.push(Budget::Memory);
        }
        budgets
    }

    fn count(&self, route: &Route, phase_matches: impl Fn(Phase) -> bool) -> usize {
        self.reservations
            .values()
            .filter(|reservation| &reservation.route == route && phase_matches(reservation.phase))
            .count()
    }

    fn fits(&self, cpus: u64, memory: u64) -> bool {
        self.reserved_cpus() + cpus <= self.cpu_budget
            && self.reserved_memory().bytes() + memory <= self.memory_budget
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission, Admitted};
    use crate::config::{Config, HostResources, RunnerKind};
    use crate::demand::{Job, RepositoryDemand};
    use crate::github::{Repository, RepositoryId};
    use crate::status::{Budget, Phase};
    use googletest::prelude::*;
    use std::num::NonZeroU32;

    /// Two kinds on a 16-CPU, 32 GiB machine: `small` (4 CPUs, 8 GiB) and `big` (12 CPUs,
    /// 24 GiB), so one big and one small runner fit together, but not two big ones.
    fn config() -> Config {
        Config::parse(
            r#"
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
            "#,
            HostResources {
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
            })
            .collect();
        let labels: Vec<_> = kinds().into_iter().map(|kind| kind.label).collect();
        RepositoryDemand::new(repository, &jobs, &labels)
    }

    fn admit(admission: &mut Admission, demand: &RepositoryDemand) -> Vec<Admitted> {
        admission.admit(demand, &kinds(), "host")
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
        assert!(admission.confirm(first.id, &queued));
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

    /// The time in a phase restarts when the phase shows differently, but not from confirming
    /// to registering, which both show as registering; a started job shows as running with its
    /// id.
    #[test]
    fn the_phase_time_restarts_with_the_shown_phase() {
        let mut admission = admission();
        let demand = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [runner] = admit(&mut admission, &demand).try_into().unwrap();
        let since = |admission: &Admission| admission.vms()[0].phase_since;

        let launched = since(&admission);
        admission.set_phase(runner.id, Phase::Launching);
        assert_eq!(since(&admission), launched);
        admission.set_phase(runner.id, Phase::Confirming);
        let confirming = since(&admission);
        assert!(confirming > launched);
        admission.set_phase(runner.id, Phase::Registering);
        assert_eq!(since(&admission), confirming);

        admission.start_job(runner.id, Some("build".to_owned()));
        let [vm] = admission.vms().try_into().unwrap();
        assert_eq!(vm.phase, Phase::Running);
        assert_eq!(vm.job.as_deref(), Some("build"));
        assert!(vm.phase_since > confirming);
    }

    /// A budget lacks room for a kind once the reservations leave less than the kind needs.
    #[test]
    fn no_room_names_the_full_budgets() {
        let mut admission = admission();
        let [small, big] = kinds().try_into().unwrap();
        assert_that!(admission.no_room(&big), is_empty());

        // One big runner leaves 4 CPUs and 8 GiB, which fit a small runner but not a big one.
        admit(
            &mut admission,
            &demand(&[("big-12c-24g", "2026-11-28T03:00:00Z")]),
        );
        assert_eq!(admission.no_room(&big), [Budget::Cpus, Budget::Memory]);
        assert_that!(admission.no_room(&small), is_empty());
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
        assert!(!admission.confirm(first.id, &other));

        // One job was taken elsewhere while both VMs booted.
        let one_left = demand(&[("small-4c-8g", "2026-11-28T03:00:01Z")]);
        assert!(admission.confirm(first.id, &one_left));
        assert!(!admission.confirm(second.id, &one_left));
        // Confirming twice does not register twice.
        assert!(!admission.confirm(first.id, &one_left));
    }

    /// An idle runner may retire only while its route shows no unmet demand.
    #[test]
    fn may_retire_only_without_unmet_demand() {
        let mut admission = admission();
        let one_job = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [first] = admit(&mut admission, &one_job).try_into().unwrap();
        assert!(admission.confirm(first.id, &one_job));

        // The runner covers the one queued job.
        assert!(admission.may_retire(first.id, &one_job));

        // A second queued job is not covered by any runner yet.
        let two_jobs = demand(&[
            ("small-4c-8g", "2026-11-28T03:00:00Z"),
            ("small-4c-8g", "2026-11-28T03:00:01Z"),
        ]);
        assert!(!admission.may_retire(first.id, &two_jobs));
    }
}
