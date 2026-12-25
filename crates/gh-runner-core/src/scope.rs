//! The repositories `up` serves, the safety rule that stops it, and which repository's demand
//! to read next.
//!
//! A runner kind serves the repositories of the `gh` login's listing that match one of its
//! patterns and that the login administers, when they are private, or public and the kind lists
//! their id in `public_repositories`.
//! With `--repo`, it serves only that repository, by the id the startup listing gave it.
//! The listing is read at startup and every 30 seconds by a task of its own.
//! Beside it, the demand of one served repository at a time is read: each every 30 seconds, and
//! every 5 seconds while a runner of it waits to register.

use crate::config::{Config, Label, RepositoryName, RepositoryPattern, RunnerKind};
use crate::demand::RepositoryDemand;
use crate::github::{ListedRepository, Listing, PageCache, Repository, RepositoryId};
use crate::records::RegistrationRecord;
use crate::report::Reporter;
use crate::status::LabelQueue;
use crate::up::UpError;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;
use tokio::time::Instant;

/// The time between two reads of one repository's demand.
const READ_INTERVAL: Duration = Duration::from_secs(30);

/// The time between two reads of one repository's demand while a runner of it waits to
/// register.
pub(crate) const CONFIRM_INTERVAL: Duration = Duration::from_secs(5);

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
    /// Its latest complete demand read, for the status.
    pub(crate) counted: Option<Counted>,
    /// Since when each job its latest complete demand read shows queued has been seen queued.
    pub(crate) queued_since: HashMap<u64, Instant>,
    /// The `ETag`s of its demand reads, which a read takes along while it runs.
    cache: PageCache,
    /// When its latest demand read started.
    read_at: Option<Instant>,
}

/// The queued jobs per label of a complete demand read, and when the read started.
#[derive(Debug)]
pub(crate) struct Counted {
    pub(crate) read_at: Instant,
    pub(crate) queued: HashMap<Label, usize>,
}

impl Counted {
    pub(crate) fn new(read_at: Instant, demand: &RepositoryDemand) -> Self {
        Self {
            read_at,
            queued: demand
                .routes
                .iter()
                .map(|(label, route)| (label.clone(), route.queued))
                .collect(),
        }
    }
}

/// A repository a runner or a registration record holds, for the safety rule.
///
/// A runner holds its repository from its admission until its VM is gone.
#[derive(Clone, Debug)]
pub(crate) struct Held {
    pub(crate) repository: Repository,
    /// Whether its runner's kind may hold it as a public repository: the current config lists
    /// its id for that kind, and for a record, the kind listed it when the record was written.
    pub(crate) public_consent: bool,
}

impl Held {
    /// The repository a runner of the kind with `label` holds.
    pub(crate) fn task(config: &Config, repository: &Repository, label: &Label) -> Self {
        Self {
            repository: repository.clone(),
            public_consent: config
                .kind(label.as_str())
                .is_some_and(|kind| kind.allows_public(repository.id.0)),
        }
    }

    /// The repository a registration record holds.
    /// A record written before records named their kind never has consent.
    pub(crate) fn record(config: &Config, record: &RegistrationRecord) -> Self {
        let consented_now = record
            .label
            .as_deref()
            .and_then(|label| config.kind(label))
            .is_some_and(|kind| kind.allows_public(record.repository.id.0));
        Self {
            repository: record.repository.clone(),
            public_consent: record.public_consent && consented_now,
        }
    }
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
    kinds: Vec<&'a RunnerKind>,
    /// The one repository to serve, as `--repo` named it at startup.
    pinned: Option<Repository>,
    /// Where changes of the served set are reported.
    reporter: &'a Reporter,
    served: BTreeMap<RepositoryId, Served>,
    listed_at: Instant,
    /// The public repositories that a kind matches without consent, each reported once per
    /// kind.
    refused: BTreeSet<(Label, RepositoryId)>,
}

impl<'a> Scope<'a> {
    /// Returns a scope for the runner `kinds` that serves nothing yet, and of the repositories
    /// they match only `pinned`, if given.
    pub(crate) fn new(
        kinds: Vec<&'a RunnerKind>,
        pinned: Option<Repository>,
        reporter: &'a Reporter,
        now: Instant,
    ) -> Self {
        Self {
            kinds,
            pinned,
            reporter,
            served: BTreeMap::new(),
            listed_at: now,
            refused: BTreeSet::new(),
        }
    }

    /// Applies the safety rule to `rows` from GitHub: a listing, complete when `complete`, or
    /// the row of a repository whose runner waits to register, which a demand read fetched.
    ///
    /// A public row stops `up` when a kind without consent for its id serves it or names it
    /// in an exact pattern, or when a runner or registration record without consent holds
    /// it, as `held` lists them.
    /// With a pinned repository, an exact pattern counts only for the row of its id, so a new
    /// repository under an old name of it does not stop `up`.
    /// A complete listing also stops it when a repository of `held` is missing from it or no
    /// longer eligible.
    pub(crate) fn check(
        &self,
        rows: &[ListedRepository],
        complete: bool,
        held: &[Held],
    ) -> Result<(), UpError> {
        for row in rows.iter().filter(|row| row.is_public()) {
            let refuses = |kind: &RunnerKind| !kind.allows_public(row.id.0);
            let served = self.served.get(&row.id).is_some_and(|served| {
                served
                    .labels
                    .iter()
                    .any(|label| self.kind(label).is_none_or(refuses))
            });
            let named = self
                .pinned
                .as_ref()
                .is_none_or(|pinned| pinned.id == row.id)
                && self.kinds.iter().filter(|kind| refuses(kind)).any(|kind| {
                    exact_names(kind).any(|name| name.eq_ignore_ascii_case(&row.full_name))
                });
            let held = held
                .iter()
                .any(|held| held.repository.id == row.id && !held.public_consent);
            if served || named || held {
                return Err(UpError::PublicRepository {
                    repository: row.full_name.clone(),
                    id: row.id.0,
                });
            }
        }
        if complete {
            for held in held {
                let eligible = rows.iter().any(|row| {
                    row.id == held.repository.id && row.is_eligible_with(held.public_consent)
                });
                if !eligible {
                    return Err(UpError::IneligibleRepository {
                        repository: held.repository.name.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Stops `up` while it holds runners or registration records, as `holding` says, and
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
        held: &[Held],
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

    /// Fails unless every exact pattern names a repository its own kind serves.
    ///
    /// With a pinned repository it checks nothing: [`crate::selection::Selection::serve`]
    /// checked the exact patterns for it, and `--repo` ignores those for others.
    pub(crate) fn check_exact(&self) -> Result<(), UpError> {
        if self.pinned.is_some() {
            return Ok(());
        }
        for kind in &self.kinds {
            for name in exact_names(kind) {
                let served = self.served.values().any(|served| {
                    served.repository.name.eq_ignore_ascii_case(name)
                        && served.labels.contains(&kind.label)
                });
                if !served {
                    return Err(UpError::IneligibleRepository {
                        repository: name.clone(),
                    });
                }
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

    /// Returns the queued jobs per runner label, summed over the served repositories of each
    /// from their latest complete reads.
    pub(crate) fn queue(&self) -> Vec<LabelQueue> {
        self.kinds
            .iter()
            .map(|kind| {
                let mut queue = LabelQueue {
                    label: kind.label.clone(),
                    queued: 0,
                    partial: false,
                    read_at: None,
                };
                for served in self.served.values() {
                    if !served.labels.contains(&kind.label) {
                        continue;
                    }
                    queue.partial |= served.failing || served.counted.is_none();
                    if let Some(Counted { read_at, queued }) = &served.counted {
                        queue.queued += queued.get(&kind.label).copied().unwrap_or(0);
                        queue.read_at = Some(
                            queue
                                .read_at
                                .map_or(*read_at, |oldest| oldest.min(*read_at)),
                        );
                    }
                }
                queue
            })
            .collect()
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
        let pinned = self.pinned.as_ref().map(|pinned| pinned.id);
        for row in rows
            .iter()
            .filter(|row| pinned.is_none_or(|id| row.id == id))
        {
            let matching = self.kinds.iter().filter(|kind| {
                kind.repositories
                    .iter()
                    .any(|pattern| pattern.matches(&row.full_name))
            });
            let (eligible, refusing): (Vec<&RunnerKind>, Vec<&RunnerKind>) =
                matching.partition(|kind| row.is_eligible_for(Some(kind)));
            // Only an administered public repository could be served with consent.
            if row.is_public() && row.permissions.admin {
                self.report_refused(row, &refusing);
            }
            let labels: Vec<Label> = eligible.iter().map(|kind| kind.label.clone()).collect();
            if labels.is_empty() {
                continue;
            }
            let entry = if let Some(stays) = self.served.remove(&row.id) {
                changed |= stays.repository.name != row.full_name;
                // A count of other labels says nothing about the new ones, as after a transfer
                // to an owner that other runner kinds serve.
                let counted = if stays.labels == labels {
                    stays.counted
                } else {
                    None
                };
                Served {
                    repository: row.repository(),
                    labels,
                    counted,
                    ..stays
                }
            } else {
                changed = true;
                let labels_text: Vec<&str> = labels.iter().map(Label::as_str).collect();
                self.reporter.print(format!(
                    "serving {}, runs-on: {}",
                    row.full_name,
                    labels_text.join(", ")
                ));
                Served {
                    repository: row.repository(),
                    labels,
                    failing: false,
                    counted: None,
                    queued_since: HashMap::new(),
                    cache: PageCache::default(),
                    read_at: None,
                }
            };
            served.insert(row.id, entry);
        }
        for gone in std::mem::replace(&mut self.served, served).into_values() {
            changed = true;
            self.reporter
                .print(format!("no longer serving {}", gone.repository.name));
        }
        changed
    }

    /// Says once per kind that the public repository `row` is not served by the kinds
    /// `refusing`, whose patterns match it, with the id that would let them.
    fn report_refused(&mut self, row: &ListedRepository, refusing: &[&RunnerKind]) {
        let labels: Vec<&str> = refusing
            .iter()
            .filter(|kind| self.refused.insert((kind.label.clone(), row.id)))
            .map(|kind| kind.label.as_str())
            .collect();
        if !labels.is_empty() {
            self.reporter.print(refused_text(row, &labels));
        }
    }

    /// Returns the runner kinds whose runners the scope serves repositories with.
    pub(crate) fn kinds(&self) -> &[&'a RunnerKind] {
        &self.kinds
    }

    fn kind(&self, label: &Label) -> Option<&'a RunnerKind> {
        self.kinds.iter().copied().find(|kind| &kind.label == label)
    }
}

/// Says that the public repository `row` is not served with the runner kinds of `labels`,
/// whose patterns match it, and which id would let them.
pub(crate) fn refused_text(row: &ListedRepository, labels: &[&str]) -> String {
    format!(
        "not serving {}, a public repository; to serve it with {}, add its id {} to \
         `public_repositories`",
        row.full_name,
        labels.join(", "),
        row.id.0
    )
}

/// The repositories `kind` names exactly.
fn exact_names(kind: &RunnerKind) -> impl Iterator<Item = &RepositoryName> {
    kind.repositories
        .iter()
        .filter_map(|pattern| match pattern {
            RepositoryPattern::Exact(name) => Some(name),
            RepositoryPattern::Any | RepositoryPattern::Owner(_) => None,
        })
}

#[cfg(test)]
mod tests {
    use super::{CONFIRM_INTERVAL, Counted, Held, Next, READ_INTERVAL, STALE_LISTING, Scope};
    use crate::config::{Config, HostResources};
    use crate::demand::{Job, RepositoryDemand};
    use crate::github::{
        GitHubError, ListedRepository, Listing, Permissions, Repository, RepositoryId,
    };
    use crate::records::RegistrationRecord;
    use crate::report::Reporter;
    use crate::selection::{Selection, Serving};
    use crate::status::LabelQueue;
    use crate::up::UpError;
    use googletest::prelude::*;
    use indoc::indoc;
    use std::num::NonZeroU32;
    use std::sync::LazyLock;
    use std::time::Duration;
    use tokio::time::Instant;

    /// One runner kind serving `romnn/*` and the exact repository `other/exact`.
    static CONFIG: LazyLock<Config> = LazyLock::new(|| {
        Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["romnn/*", "other/exact"]
                provider = "incus"
                image = "ubuntu22"
                cpus = 4
                memory = "8GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
    });

    static REPORTER: LazyLock<Reporter> = LazyLock::new(Reporter::new);

    fn scope(now: Instant) -> Scope<'static> {
        Scope::new(CONFIG.runners.iter().collect(), None, &REPORTER, now)
    }

    fn row(id: u64, name: &str, visibility: &str, admin: bool) -> ListedRepository {
        ListedRepository {
            id: RepositoryId(id),
            full_name: name.parse().unwrap(),
            visibility: visibility.to_owned(),
            permissions: Permissions { admin },
        }
    }

    fn held(id: u64, name: &str) -> Held {
        Held {
            repository: Repository {
                id: RepositoryId(id),
                name: name.parse().unwrap(),
            },
            public_consent: false,
        }
    }

    /// Two kinds serving `romnn/*`: `small-2c-4g` may serve the public repository 5,
    /// `big-8c-16g` no public repository.
    static TWO_KINDS: LazyLock<Config> = LazyLock::new(|| {
        Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["romnn/*"]
                provider = "incus"
                image = "small"
                cpus = 2
                memory = "4GiB"
                public_repositories = [5]

                [[runners]]
                repositories = ["romnn/*"]
                provider = "incus"
                image = "big"
                cpus = 8
                memory = "16GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
    });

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

    /// Counts `queued` jobs of the only runner kind as the latest complete read of the served
    /// repository `id`, which started at `read_at`.
    fn count(scope: &mut Scope, id: u64, queued: u64, read_at: Instant) {
        let label = CONFIG.runners[0].label.clone();
        let served = scope.served.get_mut(&RepositoryId(id)).unwrap();
        let jobs: Vec<Job> = (0..queued)
            .map(|job| Job {
                id: job,
                status: "queued".to_owned(),
                labels: vec![label.to_string()],
                created_at: "2026-11-28T03:00:00Z".to_owned(),
                runner_name: None,
            })
            .collect();
        let demand = RepositoryDemand::new(
            served.repository.clone(),
            &jobs,
            &[label],
            &mut served.queued_since,
        );
        served.counted = Some(Counted::new(read_at, &demand));
    }

    /// A label's total sums the latest complete read of every served repository, is as old as
    /// the oldest of them, and is partial while one is unread or its latest read failed.
    #[test]
    fn the_queue_sums_complete_reads_and_marks_partial_totals() {
        let now = Instant::now();
        let mut scope = scope(now);
        listed(&mut scope, now);
        let total = |scope: &Scope| scope.queue().into_iter().next().unwrap();
        let label = CONFIG.runners[0].label.clone();

        // Nothing read yet
        assert_eq!(
            total(&scope),
            LabelQueue {
                label: label.clone(),
                queued: 0,
                partial: true,
                read_at: None,
            }
        );

        // One of two repositories read
        count(&mut scope, 1, 2, now);
        assert_that!(
            total(&scope),
            matches_pattern!(LabelQueue {
                queued: eq(&2),
                partial: eq(&true),
                read_at: eq(&Some(now)),
                ..
            })
        );

        // Both read: complete, and as old as the older read
        count(&mut scope, 2, 1, now + Duration::from_secs(5));
        assert_eq!(
            total(&scope),
            LabelQueue {
                label,
                queued: 3,
                partial: false,
                read_at: Some(now),
            }
        );

        // A failing repository keeps its earlier count, which makes the total partial.
        scope.served.get_mut(&RepositoryId(2)).unwrap().failing = true;
        assert_that!(
            total(&scope),
            matches_pattern!(LabelQueue {
                queued: eq(&3),
                partial: eq(&true),
                ..
            })
        );
    }

    /// A repository whose labels change, as after a transfer to an owner other runner kinds
    /// serve, keeps no count until it is read again, so its new label's total is partial.
    #[test]
    fn a_label_change_drops_the_count() {
        let config = Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["first/*"]
                provider = "incus"
                image = "a"
                cpus = 4
                memory = "8GiB"
                [[runners]]
                repositories = ["second/*"]
                provider = "incus"
                image = "b"
                cpus = 4
                memory = "8GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        let now = Instant::now();
        let mut scope = Scope::new(config.runners.iter().collect(), None, &REPORTER, now);
        let listing = |name| complete(vec![row(1, name, "private", true)]);
        assert!(scope.apply(&listing("first/r"), &[], now).unwrap());
        let served = scope.served.get_mut(&RepositoryId(1)).unwrap();
        let demand = RepositoryDemand::new(
            served.repository.clone(),
            &[],
            &served.labels,
            &mut served.queued_since,
        );
        served.counted = Some(Counted::new(now, &demand));
        assert!(!scope.queue()[0].partial);

        // Transferred to `second`, the repository has the other label and no count yet.
        assert!(scope.apply(&listing("second/r"), &[], now).unwrap());
        assert_that!(
            scope.queue(),
            elements_are![
                matches_pattern!(LabelQueue {
                    partial: eq(&false),
                    read_at: none(),
                    ..
                }),
                matches_pattern!(LabelQueue {
                    partial: eq(&true),
                    read_at: none(),
                    ..
                })
            ]
        );
    }

    /// A public repository is served only by the kinds that list its id, and a private one by
    /// every kind whose patterns match it.
    #[gtest]
    fn a_public_repository_is_served_only_with_consent() {
        let now = Instant::now();
        let mut scope = Scope::new(TWO_KINDS.runners.iter().collect(), None, &REPORTER, now);
        let rows = vec![
            row(4, "romnn/private", "private", true),
            row(5, "romnn/allowed", "public", true),
            row(6, "romnn/other", "public", true),
        ];
        assert!(scope.apply(&complete(rows), &[], now).unwrap());
        let labels = |id| scope.served[&RepositoryId(id)].labels.clone();
        expect_that!(labels(4), len(eq(2)));
        expect_that!(labels(5), elements_are![eq(&TWO_KINDS.runners[0].label)]);
        expect_false!(scope.is_served(RepositoryId(6)));
    }

    /// A repository turning public stops `up` while a kind without consent serves it, even
    /// when another kind may serve it.
    #[gtest]
    fn turning_public_under_a_kind_without_consent_stops_up() {
        let now = Instant::now();
        let mut scope = Scope::new(TWO_KINDS.runners.iter().collect(), None, &REPORTER, now);
        let rows = vec![row(5, "romnn/allowed", "private", true)];
        assert!(scope.apply(&complete(rows), &[], now).unwrap());
        expect_that!(
            scope.check(&[row(5, "romnn/allowed", "public", true)], false, &[]),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
    }

    /// A held public repository needs the consent of its runner's kind.
    #[gtest]
    fn a_held_public_repository_needs_consent() {
        let scope = Scope::new(
            TWO_KINDS.runners.iter().collect(),
            None,
            &REPORTER,
            Instant::now(),
        );
        let public = [row(5, "romnn/allowed", "public", true)];
        let consented = Held {
            public_consent: true,
            ..held(5, "romnn/allowed")
        };
        expect_that!(scope.check(&public, true, &[consented]), ok(anything()));
        expect_that!(
            scope.check(&public, false, &[held(5, "romnn/allowed")]),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
    }

    /// A record counts as consented only when it was written with consent and the current
    /// config still gives it.
    #[gtest]
    fn a_record_needs_consent_then_and_now() {
        let record = |label: Option<&str>, public_consent| RegistrationRecord {
            repository: held(5, "romnn/allowed").repository,
            name: "gh-runner-a".to_owned(),
            runner_id: Some(1),
            requested_at: 0,
            label: label.map(str::to_owned),
            public_consent,
        };
        let small = TWO_KINDS.runners[0].label.as_str();
        let big = TWO_KINDS.runners[1].label.as_str();
        expect_true!(Held::record(&TWO_KINDS, &record(Some(small), true)).public_consent);
        expect_false!(Held::record(&TWO_KINDS, &record(Some(small), false)).public_consent);
        expect_false!(Held::record(&TWO_KINDS, &record(Some(big), true)).public_consent);
        expect_false!(Held::record(&TWO_KINDS, &record(None, true)).public_consent);
    }

    /// Selects the runner kinds of `config` for `--repo repository`, as if every provider ran
    /// here.
    fn for_repo(config: &Config, labels: &[String], repository: &str) -> Selection {
        Selection::new(
            config.clone(),
            labels,
            Some(repository.parse().unwrap()),
            |_| true,
        )
        .unwrap()
    }

    /// Of two kinds on `romnn/*`, only the one that lists the public repository's id serves it
    /// under `--repo`, which serves nothing else; named, the other kind is an error.
    #[gtest]
    fn repo_keeps_public_repository_consent() {
        let now = Instant::now();
        let listing = complete(vec![
            row(4, "romnn/private", "private", true),
            row(5, "romnn/allowed", "public", true),
        ]);
        let selection = for_repo(&TWO_KINDS, &[], "romnn/allowed");
        let Serving { kinds, pinned } = selection.serve(&listing, &REPORTER).unwrap();
        let mut scope = Scope::new(kinds, pinned, &REPORTER, now);
        assert!(scope.apply(&listing, &[], now).unwrap());
        expect_that!(
            scope.served.keys().collect::<Vec<_>>(),
            elements_are![eq(&&RepositoryId(5))]
        );
        expect_that!(
            scope.served[&RepositoryId(5)].labels,
            elements_are![eq(&TWO_KINDS.runners[0].label)]
        );

        let big = TWO_KINDS.runners[1].label.to_string();
        let named = for_repo(&TWO_KINDS, &[big], "romnn/allowed");
        expect_that!(
            named.serve(&listing, &REPORTER),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
    }

    /// Under `--repo`, an exact pattern for its repository needs consent, while an exact
    /// pattern for another repository, here a public one, is ignored.
    #[gtest]
    fn repo_checks_only_its_own_exact_pattern() {
        let now = Instant::now();
        let listing = complete(vec![
            row(1, "romnn/a", "private", true),
            row(7, "other/exact", "public", true),
        ]);
        let other = for_repo(&CONFIG, &[], "romnn/a");
        let Serving { kinds, pinned } = other.serve(&listing, &REPORTER).unwrap();
        let mut scope = Scope::new(kinds, pinned, &REPORTER, now);
        expect_that!(scope.apply(&listing, &[], now), ok(eq(&true)));
        expect_that!(scope.check_exact(), ok(anything()));

        expect_that!(
            for_repo(&CONFIG, &[], "other/exact").serve(&listing, &REPORTER),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
    }

    /// `--repo` pins its repository's id: renamed, it is still served while a pattern matches
    /// it, and a new repository under its old name never is; a listing without it is an error.
    #[gtest]
    fn repo_pins_the_repository_id() {
        let now = Instant::now();
        let selection = for_repo(&CONFIG, &[], "romnn/a");
        let Serving { kinds, pinned } = selection
            .serve(
                &complete(vec![row(1, "romnn/a", "private", true)]),
                &REPORTER,
            )
            .unwrap();
        let mut scope = Scope::new(kinds, pinned, &REPORTER, now);

        let renamed = complete(vec![
            row(1, "romnn/renamed", "private", true),
            row(9, "romnn/a", "private", true),
        ]);
        assert!(scope.apply(&renamed, &[], now).unwrap());
        expect_true!(scope.is_served(RepositoryId(1)));
        expect_false!(scope.is_served(RepositoryId(9)));

        expect_that!(
            selection.serve(
                &complete(vec![row(9, "romnn/b", "private", true)]),
                &REPORTER
            ),
            err(matches_pattern!(UpError::IneligibleRepository { .. }))
        );
    }

    /// With `--repo`, a public repository created under the pinned repository's old name does
    /// not stop `up`, though a kind names that name exactly, but one a registration holds
    /// without consent still does.
    #[gtest]
    fn a_new_repository_under_the_pinned_name_stops_up_only_when_held() {
        let now = Instant::now();
        let config = Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["o/app", "o/*"]
                provider = "incus"
                image = "ubuntu22"
                cpus = 4
                memory = "8GiB"
            "#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap();
        let selection = for_repo(&config, &[], "o/app");
        let Serving { kinds, pinned } = selection
            .serve(&complete(vec![row(1, "o/app", "private", true)]), &REPORTER)
            .unwrap();
        let mut scope = Scope::new(kinds, pinned, &REPORTER, now);

        // Renamed within `o`, so `o/*` still serves it, and `o/app` is new and public.
        let reused = complete(vec![
            row(1, "o/renamed", "private", true),
            row(9, "o/app", "public", true),
        ]);
        expect_that!(scope.apply(&reused, &[], now), ok(eq(&true)));
        expect_true!(scope.is_served(RepositoryId(1)));
        expect_that!(
            scope.check(&reused.rows, true, &[held(9, "o/app")]),
            err(matches_pattern!(UpError::PublicRepository { .. }))
        );
    }
}
