//! The repositories `up` serves, the safety rule that stops it, and which repository's demand
//! to read next.
//!
//! A runner kind serves the repositories of the `gh` login's listing that match one of its
//! patterns, are private, and that the login administers.
//! The listing is read at startup and every 30 seconds by a task of its own.
//! Beside it, the demand of one served repository at a time is read: each every 30 seconds, and
//! every 5 seconds while a runner of it waits to register.

use crate::config::{Label, RepositoryName, RepositoryPattern, RunnerKind};
use crate::github::{ListedRepository, Listing, PageCache, Repository, RepositoryId};
use crate::up::UpError;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::time::Instant;

/// The time between two reads of one repository's demand.
const READ_INTERVAL: Duration = Duration::from_secs(30);

/// The time between two reads of one repository's demand while a runner of it waits to
/// register.
const CONFIRM_INTERVAL: Duration = Duration::from_secs(5);

/// How long runners may exist without a complete listing before `up` stops, as it could
/// otherwise miss a repository turning public.
pub(crate) const STALE_LISTING: Duration = Duration::from_mins(5);

/// A served repository and the state of its demand reads.
#[derive(Debug)]
pub(crate) struct Served {
    pub(crate) repository: Repository,
    /// The labels of the runner kinds that serve it.
    pub(crate) labels: Vec<Label>,
    /// Whether its latest demand read failed, which is reported once.
    pub(crate) failing: bool,
    /// The `ETag`s of its demand reads, which a read takes along while it runs.
    cache: PageCache,
    /// When its latest demand read started.
    read_at: Option<Instant>,
}

/// What the admission loop does next for demand.
#[derive(Debug)]
pub(crate) enum Next {
    /// Read the demand of `repository`, with its `ETag`s, which go back with
    /// [`Scope::finish_read`].
    Read {
        repository: Repository,
        cache: PageCache,
    },
    /// Wait until a read is due, or for a listing while `None`, as nothing is served.
    Wait(Option<Instant>),
}

/// The served repositories and when the latest listing completed.
#[derive(Debug)]
pub(crate) struct Scope<'a> {
    kinds: &'a [RunnerKind],
    served: BTreeMap<RepositoryId, Served>,
    listed_at: Instant,
}

impl<'a> Scope<'a> {
    /// Returns a scope for the runner `kinds` that serves nothing yet.
    pub(crate) fn new(kinds: &'a [RunnerKind], now: Instant) -> Self {
        Self {
            kinds,
            served: BTreeMap::new(),
            listed_at: now,
        }
    }

    /// Applies the safety rule to `rows` from GitHub: a listing, complete when `complete`, or
    /// the repository a runner checks before it registers.
    ///
    /// A public row stops `up` when its repository is served, holds a runner task or a
    /// registration record, as `held` lists them, or matches an exact pattern.
    /// A complete listing also stops it when a repository of `held` is missing from it or not
    /// eligible.
    pub(crate) fn check(
        &self,
        rows: &[ListedRepository],
        complete: bool,
        held: &[Repository],
    ) -> Result<(), UpError> {
        for row in rows.iter().filter(|row| row.is_public()) {
            let ours = self.served.contains_key(&row.id)
                || held.iter().any(|repository| repository.id == row.id)
                || self
                    .exact_patterns()
                    .any(|name| name.eq_ignore_ascii_case(&row.full_name));
            if ours {
                return Err(UpError::PublicRepository {
                    repository: row.full_name.clone(),
                });
            }
        }
        if complete {
            for repository in held {
                let eligible = rows
                    .iter()
                    .any(|row| row.id == repository.id && row.is_eligible());
                if !eligible {
                    return Err(UpError::IneligibleRepository {
                        repository: repository.name.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Stops `up` while it holds runner tasks or registration records, as `holding` says, and
    /// no listing has completed for [`STALE_LISTING`].
    pub(crate) fn check_fresh(&self, now: Instant, holding: bool) -> Result<(), UpError> {
        if holding && now >= self.stale_at() {
            return Err(UpError::StaleListing);
        }
        Ok(())
    }

    /// Returns when the latest complete listing becomes too old for `up` to hold runners.
    pub(crate) fn stale_at(&self) -> Instant {
        self.listed_at + STALE_LISTING
    }

    /// Checks `listing` with the safety rule and, when it is complete, replaces the served set
    /// with its eligible repositories that match a runner kind.
    ///
    /// It returns whether the served set changed: a repository joined, left, or was renamed.
    ///
    /// # Errors
    ///
    /// Returns the error `up` stops with, as [`Scope::check`] finds it.
    pub(crate) fn apply(
        &mut self,
        listing: &Listing,
        held: &[Repository],
        now: Instant,
    ) -> Result<bool, UpError> {
        let complete = listing.error.is_none();
        self.check(&listing.rows, complete, held)?;
        if !complete {
            return Ok(false);
        }
        self.listed_at = now;
        Ok(self.replace(&listing.rows))
    }

    /// Fails unless every exact pattern names a served repository.
    pub(crate) fn check_exact(&self) -> Result<(), UpError> {
        for name in self.exact_patterns() {
            let served = self
                .served
                .values()
                .any(|served| served.repository.name.eq_ignore_ascii_case(name));
            if !served {
                return Err(UpError::IneligibleRepository {
                    repository: name.clone(),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn is_served(&self, repository: RepositoryId) -> bool {
        self.served.contains_key(&repository)
    }

    /// Returns whether `repository` is served under the same name.
    pub(crate) fn serves(&self, repository: &Repository) -> bool {
        self.served
            .get(&repository.id)
            .is_some_and(|served| served.repository.name == repository.name)
    }

    /// Decides the next demand read.
    ///
    /// Nothing is read before `resumes`.
    /// A repository is due [`READ_INTERVAL`] after its latest read started, or
    /// [`CONFIRM_INTERVAL`] after it while `confirming` says a runner of it waits to register,
    /// and at once when it was never read.
    /// The repository due first is read first, and one never read comes before every other,
    /// so a newly served repository waits at most one read of each other one.
    pub(crate) fn next_read(
        &mut self,
        now: Instant,
        confirming: impl Fn(RepositoryId) -> bool,
        resumes: Option<Instant>,
    ) -> Next {
        if let Some(resumes) = resumes.filter(|resumes| *resumes > now) {
            return Next::Wait(Some(resumes));
        }
        let due_at = |served: &Served| {
            let interval = if confirming(served.repository.id) {
                CONFIRM_INTERVAL
            } else {
                READ_INTERVAL
            };
            // `None`, never read, orders before every time.
            served.read_at.map(|read_at| read_at + interval)
        };
        let Some(served) = self.served.values_mut().min_by_key(|served| due_at(served)) else {
            return Next::Wait(None);
        };
        if let Some(due) = due_at(served)
            && due > now
        {
            return Next::Wait(Some(due));
        }
        served.read_at = Some(now);
        Next::Read {
            repository: served.repository.clone(),
            cache: std::mem::take(&mut served.cache),
        }
    }

    /// Takes back the `ETag`s of a finished demand read and returns the repository, unless it
    /// left the served set meanwhile.
    pub(crate) fn finish_read(
        &mut self,
        repository: RepositoryId,
        cache: PageCache,
    ) -> Option<&mut Served> {
        let served = self.served.get_mut(&repository)?;
        served.cache = cache;
        Some(served)
    }

    /// Replaces the served set with the eligible repositories of `rows` that match a runner
    /// kind, keeping the read state of those that stay, and returns whether a repository
    /// joined, left or was renamed.
    fn replace(&mut self, rows: &[ListedRepository]) -> bool {
        let mut changed = false;
        let mut served = BTreeMap::new();
        for row in rows.iter().filter(|row| row.is_eligible()) {
            let labels: Vec<Label> = self
                .kinds
                .iter()
                .filter(|kind| {
                    kind.repositories
                        .iter()
                        .any(|pattern| pattern.matches(&row.full_name))
                })
                .map(|kind| kind.label.clone())
                .collect();
            if labels.is_empty() {
                continue;
            }
            let entry = if let Some(stays) = self.served.remove(&row.id) {
                changed |= stays.repository.name != row.full_name;
                Served {
                    repository: row.repository(),
                    labels,
                    ..stays
                }
            } else {
                changed = true;
                let labels_text: Vec<&str> = labels.iter().map(Label::as_str).collect();
                println!(
                    "serving {}, runs-on: {}",
                    row.full_name,
                    labels_text.join(", ")
                );
                Served {
                    repository: row.repository(),
                    labels,
                    failing: false,
                    cache: PageCache::default(),
                    read_at: None,
                }
            };
            served.insert(row.id, entry);
        }
        for gone in std::mem::replace(&mut self.served, served).into_values() {
            changed = true;
            println!("no longer serving {}", gone.repository.name);
        }
        changed
    }

    fn exact_patterns(&self) -> impl Iterator<Item = &'a RepositoryName> {
        self.kinds
            .iter()
            .flat_map(|kind| &kind.repositories)
            .filter_map(|pattern| match pattern {
                RepositoryPattern::Exact(name) => Some(name),
                RepositoryPattern::Any | RepositoryPattern::Owner(_) => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{CONFIRM_INTERVAL, Next, READ_INTERVAL, STALE_LISTING, Scope};
    use crate::config::{Config, HostResources};
    use crate::github::{
        GitHubError, ListedRepository, Listing, Permissions, Repository, RepositoryId,
    };
    use crate::up::UpError;
    use googletest::prelude::*;
    use std::num::NonZeroU32;
    use std::sync::LazyLock;
    use tokio::time::Instant;

    /// One runner kind serving `romnn/*` and the exact repository `other/exact`.
    static CONFIG: LazyLock<Config> = LazyLock::new(|| {
        Config::parse(
            r#"
                [[runners]]
                repositories = ["romnn/*", "other/exact"]
                provider = "incus"
                image = "ubuntu22"
                cpus = 4
                memory = "8GiB"
            "#,
            HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
    });

    fn scope(now: Instant) -> Scope<'static> {
        Scope::new(&CONFIG.runners, now)
    }

    fn row(id: u64, name: &str, visibility: &str, admin: bool) -> ListedRepository {
        ListedRepository {
            id: RepositoryId(id),
            full_name: name.parse().unwrap(),
            visibility: visibility.to_owned(),
            permissions: Permissions { admin },
        }
    }

    fn held(id: u64, name: &str) -> Repository {
        Repository {
            id: RepositoryId(id),
            name: name.parse().unwrap(),
        }
    }

    fn complete(rows: Vec<ListedRepository>) -> Listing {
        Listing { rows, error: None }
    }

    /// A listing that failed after the pages that gave `rows`.
    fn failed(rows: Vec<ListedRepository>) -> Listing {
        Listing {
            rows,
            error: Some(GitHubError::NoToken),
        }
    }

    /// Lists `romnn/a` (1) and `other/exact` (2), both private and administered.
    fn listed(scope: &mut Scope, now: Instant) {
        let rows = vec![
            row(1, "romnn/a", "private", true),
            row(2, "other/exact", "private", true),
        ];
        assert!(scope.apply(&complete(rows), &[], now).unwrap());
    }

    #[test]
    fn serves_eligible_matches_and_requires_exact_patterns() {
        let now = Instant::now();
        let mut scope = scope(now);
        let rows = vec![
            row(1, "Romnn/A", "private", true),
            // Not eligible: no admin, internal, or no matching pattern
            row(2, "romnn/b", "private", false),
            row(3, "romnn/c", "internal", true),
            row(4, "someone/d", "private", true),
        ];
        assert!(scope.apply(&complete(rows.clone()), &[], now).unwrap());
        assert!(scope.is_served(RepositoryId(1)));
        assert!(!scope.is_served(RepositoryId(2)));
        assert!(!scope.is_served(RepositoryId(3)));
        assert!(!scope.is_served(RepositoryId(4)));
        // The same listing again changes nothing, and a rename is a change.
        assert!(!scope.apply(&complete(rows), &[], now).unwrap());
        let renamed = vec![row(1, "romnn/renamed", "private", true)];
        assert!(scope.apply(&complete(renamed), &[], now).unwrap());

        // `other/exact` is not in the listing.
        assert_that!(
            scope.check_exact(),
            err(matches_pattern!(UpError::IneligibleRepository { .. }))
        );
    }

    /// A public repository stops `up` when it is served, holds a runner, or is named exactly,
    /// even in a listing that failed after the page that shows it.
    #[test]
    fn a_public_repository_of_ours_stops_up() {
        let now = Instant::now();
        let mut scope = scope(now);
        listed(&mut scope, now);

        // Served
        assert_that!(
            scope.apply(&failed(vec![row(1, "romnn/a", "public", true)]), &[], now),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
        // Holding a runner, under a name no pattern matches any more
        assert_that!(
            scope.check(
                &[row(9, "renamed/x", "public", true)],
                false,
                &[held(9, "romnn/x")]
            ),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
        // Named exactly, though never served
        assert_that!(
            scope.check(&[row(7, "Other/Exact", "public", true)], false, &[]),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
    }

    /// A new public repository that only a wildcard matches is skipped without a word, and a
    /// failed listing leaves the served set as it was.
    #[test]
    fn a_new_public_wildcard_match_is_skipped() {
        let now = Instant::now();
        let mut scope = scope(now);
        listed(&mut scope, now);
        let rows = vec![
            row(1, "romnn/a", "private", true),
            row(2, "other/exact", "private", true),
            row(5, "romnn/new", "public", true),
        ];
        assert!(!scope.apply(&complete(rows), &[], now).unwrap());
        assert!(!scope.is_served(RepositoryId(5)));

        assert!(!scope.apply(&failed(Vec::new()), &[], now).unwrap());
        assert!(scope.is_served(RepositoryId(1)));
    }

    /// A complete listing stops `up` when a repository holding a runner is missing or no
    /// longer eligible; one without runners just leaves the served set.
    #[test]
    fn a_runner_repository_that_is_no_longer_eligible_stops_up() {
        let now = Instant::now();
        let mut scope = scope(now);
        listed(&mut scope, now);

        let lost_admin = vec![
            row(1, "romnn/a", "private", false),
            row(2, "other/exact", "private", true),
        ];
        assert_that!(
            scope.apply(&complete(lost_admin.clone()), &[held(1, "romnn/a")], now),
            err(matches_pattern!(UpError::IneligibleRepository { .. }))
        );
        let missing = vec![row(2, "other/exact", "private", true)];
        assert_that!(
            scope.apply(&complete(missing), &[held(1, "romnn/a")], now),
            err(matches_pattern!(UpError::IneligibleRepository { .. }))
        );

        assert!(scope.apply(&complete(lost_admin), &[], now).unwrap());
        assert!(!scope.is_served(RepositoryId(1)));
    }

    /// Without a complete listing for five minutes, `up` stops only while it holds runners.
    #[test]
    fn a_stale_listing_stops_up_while_runners_exist() {
        let now = Instant::now();
        let mut scope = scope(now);
        listed(&mut scope, now);
        assert!(
            !scope
                .apply(&failed(Vec::new()), &[], now + READ_INTERVAL)
                .unwrap()
        );

        let later = now + STALE_LISTING;
        assert_that!(
            scope.check_fresh(later, true),
            err(matches_pattern!(UpError::StaleListing))
        );
        assert_that!(scope.check_fresh(later, false), ok(anything()));
        assert_that!(
            scope.check_fresh(later - READ_INTERVAL, true),
            ok(anything())
        );
    }

    /// Returns the id of the repository to read, or describes the wait.
    fn describe(next: Next, now: Instant) -> String {
        match next {
            Next::Read { repository, .. } => {
                let RepositoryId(id) = repository.id;
                format!("read {id}")
            }
            Next::Wait(Some(at)) => format!("wait {}s", (at - now).as_secs()),
            Next::Wait(None) => "wait for a listing".to_owned(),
        }
    }

    /// Repositories are read every 30 seconds, or every 5 while a runner of them waits to
    /// register, the one due first going first; a pause for the rate limit holds every read.
    #[test]
    fn reads_rotate_and_confirmations_come_first() {
        let now = Instant::now();
        let mut scope = scope(now);
        let nobody = |_| false;
        assert_eq!(
            describe(scope.next_read(now, nobody, None), now),
            "wait for a listing"
        );
        listed(&mut scope, now);

        // Both were never read, so both are due; the second has a waiting runner.
        let second = |repository| repository == RepositoryId(2);
        assert_eq!(describe(scope.next_read(now, second, None), now), "read 1");
        // A repository never read stays ahead of one that is due again, however late it is.
        let late = now + READ_INTERVAL * 2;
        assert_eq!(
            describe(scope.next_read(late, nobody, None), late),
            "read 2"
        );
        scope.served.get_mut(&RepositoryId(2)).unwrap().read_at = None;
        assert_eq!(describe(scope.next_read(now, second, None), now), "read 2");
        // The waiting runner's repository is due again before the other.
        assert_eq!(describe(scope.next_read(now, second, None), now), "wait 5s");

        let soon = now + CONFIRM_INTERVAL;
        assert_eq!(
            describe(scope.next_read(soon, second, None), soon),
            "read 2"
        );
        // Without a waiting runner, the next read of either is 30 seconds after its last.
        assert_eq!(
            describe(scope.next_read(soon, nobody, None), soon),
            "wait 25s"
        );

        // A pause for the rate limit holds the read that is due.
        let later = now + READ_INTERVAL;
        let resumes = later + READ_INTERVAL;
        assert_eq!(
            describe(scope.next_read(later, nobody, Some(resumes)), later),
            "wait 30s"
        );
        assert_eq!(
            describe(scope.next_read(later, nobody, None), later),
            "read 1"
        );
    }
}
