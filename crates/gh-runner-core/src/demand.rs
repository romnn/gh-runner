//! Demand: the queued jobs per route, counted from GitHub's job lists.

use crate::config::Label;
use crate::github::{ListedRunner, Repository, RepositoryId};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use tokio::time::Instant;

/// Where a queued job can run: a repository and the label of a runner kind.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Route {
    pub(crate) repository: RepositoryId,
    pub(crate) label: Label,
}

/// A workflow job as GitHub lists it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Job {
    pub(crate) id: u64,
    pub(crate) status: String,
    pub(crate) labels: Vec<String>,
    /// An RFC 3339 timestamp in UTC, such as `2026-11-28T03:00:00Z`.
    pub(crate) created_at: String,
    /// The runner that took the job, if one did.
    pub(crate) runner_name: Option<String>,
}

/// The queued jobs of one route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RouteDemand {
    pub(crate) queued: usize,
    /// When the oldest queued job was created, as GitHub writes it.
    pub(crate) oldest: String,
    /// Since when one of the jobs has been seen queued.
    pub(crate) since: Instant,
}

/// The queued jobs of one repository per runner label, and the runners that took one of its
/// jobs, from one complete read of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepositoryDemand {
    pub(crate) repository: Repository,
    pub(crate) routes: HashMap<Label, RouteDemand>,
    pub(crate) busy_runners: HashSet<String>,
}

impl RepositoryDemand {
    /// Counts the distinct queued jobs of `repository` whose labels match one of `labels`, the
    /// labels of the runner kinds that serve it.
    ///
    /// `jobs` may contain a job twice, as pages of a changing list can overlap.
    ///
    /// `queued_since` holds since when each job has been seen queued, by its id.
    /// It carries this from one read of the repository to the next, and keeps the jobs that are
    /// still queued.
    pub(crate) fn new(
        repository: Repository,
        jobs: &[Job],
        labels: &[Label],
        queued_since: &mut HashMap<u64, Instant>,
    ) -> Self {
        let mut routes: HashMap<Label, RouteDemand> = HashMap::new();
        let mut busy_runners = HashSet::new();
        let seen_before = std::mem::take(queued_since);
        let now = Instant::now();
        for job in jobs {
            if job.status != "queued" {
                busy_runners.extend(job.runner_name.clone());
                continue;
            }
            let since = seen_before.get(&job.id).copied().unwrap_or(now);
            if queued_since.insert(job.id, since).is_some() {
                continue;
            }
            let Some(label) = matching_label(&job.labels, labels) else {
                continue;
            };
            let entry = routes.entry(label.clone()).or_insert_with(|| RouteDemand {
                queued: 0,
                oldest: job.created_at.clone(),
                since,
            });
            entry.queued += 1;
            entry.since = entry.since.min(since);
            // GitHub writes every timestamp in the same UTC format, so the strings order
            // like the times they name.
            if job.created_at < entry.oldest {
                entry.oldest.clone_from(&job.created_at);
            }
        }
        Self {
            repository,
            routes,
            busy_runners,
        }
    }

    /// Returns the number of queued jobs for `label`.
    pub(crate) fn queued(&self, label: &Label) -> usize {
        self.routes.get(label).map_or(0, |demand| demand.queued)
    }
}

/// Returns the labels of the idle runners in `runners`, a repository's runner list, that
/// gh-runner on other machines registered: online, not busy, named like a runner of
/// gh-runner and not among `own`, the names this machine registered, and with the single
/// label gh-runner gives a runner.
pub(crate) fn idle_peer_labels(runners: &[ListedRunner], own: &HashSet<String>) -> Vec<String> {
    runners
        .iter()
        .filter(|runner| {
            runner.status == "online"
                && !runner.busy
                && runner.name.starts_with("gh-runner-")
                && !own.contains(&runner.name)
        })
        .filter_map(|runner| match runner.labels.as_slice() {
            [label] => Some(label.name.clone()),
            _ => None,
        })
        .collect()
}

/// Returns the runner label a job with `job_labels` runs on: the job asks for exactly one
/// label, a runner kind's, compared case-insensitively as GitHub does.
///
/// A just-in-time runner carries only the label it was registered with, without `self-hosted`,
/// so a job that also asks for `self-hosted` would never run on it.
fn matching_label<'a>(job_labels: &[String], labels: &'a [Label]) -> Option<&'a Label> {
    let [requested] = job_labels else {
        return None;
    };
    labels
        .iter()
        .find(|label| label.as_str().eq_ignore_ascii_case(requested))
}

#[cfg(test)]
mod tests {
    use super::{Job, RepositoryDemand, RouteDemand, idle_peer_labels};
    use crate::config::{Config, HostResources, Label};
    use crate::github::{ListedRunner, Repository, RepositoryId};
    use googletest::prelude::*;
    use indoc::indoc;
    use std::collections::{HashMap, HashSet};
    use std::num::NonZeroU32;
    use std::time::Duration;
    use tokio::time::Instant;

    fn labels() -> Vec<Label> {
        let config = Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["o/r"]
                provider = "incus"
                image = "ubuntu22"
                cpus = 4
                memory = "8GiB"
                [[runners]]
                repositories = ["o/r"]
                provider = "incus"
                image = "win25"
                cpus = 8
                memory = "16GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        config
            .runners
            .into_iter()
            .map(|runner| runner.label)
            .collect()
    }

    fn job(id: u64, status: &str, labels: &[&str], created_at: &str) -> Job {
        Job {
            id,
            status: status.to_owned(),
            labels: labels.iter().map(|&label| label.to_owned()).collect(),
            created_at: created_at.to_owned(),
            runner_name: None,
        }
    }

    fn label(label: &str) -> Label {
        labels()
            .into_iter()
            .find(|candidate| candidate.as_str() == label)
            .unwrap()
    }

    fn demand(jobs: &[Job]) -> RepositoryDemand {
        next_demand(jobs, &mut HashMap::new())
    }

    /// Counts a read of the same repository as the one that left `queued_since`.
    fn next_demand(jobs: &[Job], queued_since: &mut HashMap<u64, Instant>) -> RepositoryDemand {
        let repository = Repository {
            id: RepositoryId(1),
            name: "o/r".parse().unwrap(),
        };
        RepositoryDemand::new(repository, jobs, &labels(), queued_since)
    }

    #[tokio::test(start_paused = true)]
    async fn counts_distinct_queued_jobs_per_label() {
        let demand = demand(&[
            job(1, "queued", &["ubuntu22-4c-8g"], "2026-11-28T03:00:05Z"),
            // The same job again, from an overlapping page
            job(1, "queued", &["ubuntu22-4c-8g"], "2026-11-28T03:00:05Z"),
            job(2, "queued", &["Ubuntu22-4C-8G"], "2026-11-28T03:00:01Z"),
            job(3, "queued", &["win25-8c-16g"], "2026-11-28T03:00:09Z"),
            // Not queued
            Job {
                runner_name: Some("gh-runner-a".to_owned()),
                ..job(
                    4,
                    "in_progress",
                    &["ubuntu22-4c-8g"],
                    "2026-11-28T02:00:00Z",
                )
            },
            job(5, "completed", &["win25-8c-16g"], "2026-11-28T02:00:00Z"),
        ]);

        assert_that!(
            demand.routes.get(&label("ubuntu22-4c-8g")),
            some(eq(&RouteDemand {
                queued: 2,
                oldest: "2026-11-28T03:00:01Z".to_owned(),
                since: Instant::now(),
            }))
        );
        assert_eq!(demand.queued(&label("win25-8c-16g")), 1);
        assert_eq!(demand.routes.len(), 2);
        assert_that!(
            demand.busy_runners,
            unordered_elements_are![eq("gh-runner-a")]
        );
    }

    /// A route has waited as long as the job of it that was seen queued first, and a job that
    /// another read shows running waits anew when it is queued again.
    #[tokio::test(start_paused = true)]
    async fn a_route_waits_since_its_first_queued_job_was_seen() {
        let ubuntu = |id, status| job(id, status, &["ubuntu22-4c-8g"], "2026-11-28T03:00:00Z");
        let mut queued_since = HashMap::new();
        let mut waited = |jobs: &[Job]| {
            next_demand(jobs, &mut queued_since).routes[&label("ubuntu22-4c-8g")]
                .since
                .elapsed()
        };
        let minute = Duration::from_mins(1);

        assert_eq!(waited(&[ubuntu(1, "queued")]), Duration::ZERO);
        tokio::time::advance(minute).await;
        assert_eq!(waited(&[ubuntu(2, "queued"), ubuntu(1, "queued")]), minute);
        tokio::time::advance(minute).await;
        assert_eq!(
            waited(&[ubuntu(1, "in_progress"), ubuntu(2, "queued")]),
            minute
        );
        assert_eq!(
            waited(&[ubuntu(1, "queued"), ubuntu(2, "completed")]),
            Duration::ZERO
        );
    }

    /// Only a job asking for exactly one label, a runner kind's, counts; extra labels, even
    /// `self-hosted` or the same label again, mean the job is not ours.
    #[test]
    fn ignores_jobs_with_other_labels() {
        let demand = demand(&[
            job(1, "queued", &["ubuntu-latest"], "2026-11-28T03:00:00Z"),
            job(
                2,
                "queued",
                &["self-hosted", "linux", "ubuntu22-4c-8g"],
                "2026-11-28T03:00:00Z",
            ),
            job(
                3,
                "queued",
                &["ubuntu22-4c-8g", "win25-8c-16g"],
                "2026-11-28T03:00:00Z",
            ),
            job(4, "queued", &["self-hosted"], "2026-11-28T03:00:00Z"),
            job(
                5,
                "queued",
                &["self-hosted", "ubuntu22-4c-8g"],
                "2026-11-28T03:00:00Z",
            ),
            job(6, "queued", &[], "2026-11-28T03:00:00Z"),
            job(
                7,
                "queued",
                &["ubuntu22-4c-8g", "ubuntu22-4c-8g"],
                "2026-11-28T03:00:00Z",
            ),
        ]);
        assert_that!(demand.routes, is_empty());
    }

    /// Only another machine's idle runner counts: offline, busy, own and foreign runners, and
    /// runners with more labels than gh-runner gives, do not.
    #[test]
    fn counts_only_idle_runners_of_other_machines() {
        let runners: Vec<ListedRunner> = serde_json::from_str(
            indoc! {r#"[
                {"id": 1, "name": "gh-runner-b-ubuntu22-4c-8g-a", "status": "online", "busy": false, "labels": [{"name": "ubuntu22-4c-8g"}]},
                {"id": 2, "name": "gh-runner-b-ubuntu22-4c-8g-b", "status": "offline", "busy": false, "labels": [{"name": "ubuntu22-4c-8g"}]},
                {"id": 3, "name": "gh-runner-b-ubuntu22-4c-8g-c", "status": "online", "busy": true, "labels": [{"name": "ubuntu22-4c-8g"}]},
                {"id": 4, "name": "gh-runner-a-ubuntu22-4c-8g-d", "status": "online", "busy": false, "labels": [{"name": "ubuntu22-4c-8g"}]},
                {"id": 5, "name": "build-box", "status": "online", "busy": false, "labels": [{"name": "ubuntu22-4c-8g"}]},
                {"id": 6, "name": "gh-runner-b-ubuntu22-4c-8g-e", "status": "online", "busy": false, "labels": [{"name": "self-hosted"}, {"name": "ubuntu22-4c-8g"}]},
                {"id": 7, "name": "gh-runner-b-win25-8c-16g-f", "status": "online", "busy": false, "labels": [{"name": "Win25-8C-16G"}]}
            ]"#},
        )
        .unwrap();
        let own = HashSet::from(["gh-runner-a-ubuntu22-4c-8g-d".to_owned()]);

        assert_that!(
            idle_peer_labels(&runners, &own),
            elements_are![eq("ubuntu22-4c-8g"), eq("Win25-8C-16G")]
        );
    }
}
