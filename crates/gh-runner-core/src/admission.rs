//! Admission: which runners to start, given a repository's demand and the budgets.
//!
//! [`Admission`] is the one owner of the budgets and of every runner's reservation.
//! A runner reserves its CPUs, its memory and a slot on its route before its launch starts,
//! and holds them until its VM is deleted.
//! Every decision comes from the complete read of one repository that just finished, and
//! concerns that repository's routes only.

use crate::config::{Config, RunnerKind};
use crate::demand::{RepositoryDemand, Route};
use crate::github::Repository;
use std::collections::BTreeMap;

/// Identifies one reservation, from admission until its VM is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct RunnerId(u64);

/// Where a runner is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The VM is launching or booting, or the runner is not registered yet.
    Starting,
    /// The runner is registered and waits for its first job.
    Waiting,
    /// The runner has started a job.
    Running,
    /// The VM and the registration are being deleted.
    Removing,
}

/// A runner admission started, with its reservation already held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Admitted {
    pub(crate) id: RunnerId,
    pub(crate) repository: Repository,
    pub(crate) kind: RunnerKind,
}

#[derive(Debug)]
struct Reservation {
    route: Route,
    cpus: u64,
    memory: u64,
    phase: Phase,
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

    /// Reserves and returns the runners to start now for `demand`, among the runner `kinds`.
    ///
    /// The repository's routes are walked oldest queued job first.
    /// A route gets a runner for each queued job not yet covered by one of its starting or
    /// waiting runners, as long as the runner's CPUs and memory fit what the budgets have left.
    pub(crate) fn admit(
        &mut self,
        demand: &RepositoryDemand,
        kinds: &[RunnerKind],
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
                self.reservations.insert(
                    id,
                    Reservation {
                        route: route.clone(),
                        cpus,
                        memory,
                        phase: Phase::Starting,
                    },
                );
                admitted.push(Admitted {
                    id,
                    repository: demand.repository.clone(),
                    kind: kind.clone(),
                });
            }
        }
        admitted
    }

    /// Decides from `demand`, a read of its repository, whether a starting runner still has a
    /// job to take, right before it registers.
    ///
    /// Registered runners come first: the runner may register only while its route has more
    /// queued jobs than registered runners waiting for one.
    /// A confirmed runner is waiting from then on.
    pub(crate) fn confirm(&mut self, id: RunnerId, demand: &RepositoryDemand) -> bool {
        let Some(Reservation {
            route,
            phase: Phase::Starting,
            ..
        }) = self.reservations.get(&id)
        else {
            return false;
        };
        let waiting = self.count(route, |phase| phase == Phase::Waiting);
        let confirmed =
            route.repository == demand.repository.id && demand.queued(&route.label) > waiting;
        if confirmed {
            self.set_phase(id, Phase::Waiting);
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

    pub(crate) fn set_phase(&mut self, id: RunnerId, phase: Phase) {
        if let Some(reservation) = self.reservations.get_mut(&id) {
            reservation.phase = phase;
        }
    }

    /// Returns a runner's reservation once its VM is deleted.
    pub(crate) fn release(&mut self, id: RunnerId) {
        self.reservations.remove(&id);
    }

    /// Returns the queued jobs of `route` in `demand` that none of its starting or waiting
    /// runners covers.
    fn unmet(&self, route: &Route, demand: &RepositoryDemand) -> usize {
        let pending = self.count(route, |phase| {
            matches!(phase, Phase::Starting | Phase::Waiting)
        });
        demand.queued(&route.label).saturating_sub(pending)
    }

    fn count(&self, route: &Route, phase_matches: impl Fn(Phase) -> bool) -> usize {
        self.reservations
            .values()
            .filter(|reservation| &reservation.route == route && phase_matches(reservation.phase))
            .count()
    }

    fn fits(&self, cpus: u64, memory: u64) -> bool {
        let used_cpus: u64 = self
            .reservations
            .values()
            .map(|reservation| reservation.cpus)
            .sum();
        let used_memory: u64 = self
            .reservations
            .values()
            .map(|reservation| reservation.memory)
            .sum();
        used_cpus + cpus <= self.cpu_budget && used_memory + memory <= self.memory_budget
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission, Admitted, Phase};
    use crate::config::{Config, HostResources, RunnerKind};
    use crate::demand::{Job, RepositoryDemand};
    use crate::github::{Repository, RepositoryId};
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
            labels(&admission.admit(&demand, &kinds())),
            ["small-4c-8g", "small-4c-8g"]
        );
    }

    /// A launch in flight covers its job, so reading the same demand again starts nothing.
    #[test]
    fn no_double_launch_while_a_launch_is_in_flight() {
        let mut admission = admission();
        let queued = demand(&[("small-4c-8g", "2026-11-28T03:00:00Z")]);
        let [first] = admission.admit(&queued, &kinds()).try_into().unwrap();
        assert_that!(admission.admit(&queued, &kinds()), is_empty());

        // A registered runner waiting for its job still covers it.
        assert!(admission.confirm(first.id, &queued));
        assert_that!(admission.admit(&queued, &kinds()), is_empty());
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
            labels(&admission.admit(&demand, &kinds())),
            ["big-12c-24g", "small-4c-8g"]
        );
    }

    /// Reservations hold the budgets in every phase until the VM is deleted, not just while
    /// the launch runs, whichever repository's demand comes next.
    #[test]
    fn reservations_are_held_until_release() {
        let mut admission = admission();
        let first_demand = demand(&[("big-12c-24g", "2026-11-28T03:00:00Z")]);
        let [first] = admission.admit(&first_demand, &kinds()).try_into().unwrap();

        // The job started; another repository has a big job.
        admission.set_phase(first.id, Phase::Running);
        let other = demand_of(2, &[("big-12c-24g", "2026-11-28T03:01:00Z")]);
        assert_that!(
            admission.admit(&other, &kinds()),
            is_empty(),
            "the running VM still holds 12 CPUs"
        );

        admission.set_phase(first.id, Phase::Removing);
        assert_that!(
            admission.admit(&other, &kinds()),
            is_empty(),
            "the VM being removed still holds 12 CPUs"
        );

        admission.release(first.id);
        assert_eq!(labels(&admission.admit(&other, &kinds())), ["big-12c-24g"]);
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
        let [first, second] = admission.admit(&both, &kinds()).try_into().unwrap();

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
        let [first] = admission.admit(&one_job, &kinds()).try_into().unwrap();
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
