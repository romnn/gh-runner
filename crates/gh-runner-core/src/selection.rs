//! Which runner kinds of the config one `gh-runner up` starts runners for, and for which
//! repository.
//!
//! The [`Config`] stays whole, as the consent of every label it defines decides whether a
//! registration an earlier run left may hold a public repository.
//! A [`Selection`] only narrows what this run admits new runners for: the kinds named on the
//! command line, those whose patterns match the one repository `--repo` names, and those whose
//! provider runs on this host.

use crate::config::{
    Config, Label, ProviderKind, RepositoryName, RepositoryPattern, RunnerKind, Size,
};
use crate::github::{Listing, Repository};
use crate::report::Reporter;
use crate::scope;
use crate::up::UpError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;

/// The config and which of its runner kinds this `gh-runner up` starts runners for.
#[derive(Debug)]
pub struct Selection {
    config: Config,
    /// The labels of the kinds this run may start runners for.
    labels: BTreeSet<Label>,
    /// Whether the kinds were named on the command line, so each must serve `repository`.
    named: bool,
    /// The one repository to serve, as `--repo` names it.
    repository: Option<RepositoryName>,
    skipped: Vec<Skipped>,
}

/// The runner kinds `up` admits runners for, each checked against the budgets, and the one
/// repository it serves with `--repo`, by id.
#[derive(Debug)]
pub(crate) struct Serving<'a> {
    pub(crate) kinds: Vec<&'a RunnerKind>,
    pub(crate) pinned: Option<Repository>,
}

/// A runner kind left out because its provider does not run on this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    /// The kind's label.
    pub label: String,
    /// The kind's provider.
    pub provider: ProviderKind,
}

impl fmt::Display for Skipped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({} runs only on {} hosts)",
            self.label,
            self.provider,
            self.provider.host()
        )
    }
}

/// A selection of runners that names an unknown runner, one that cannot run, or nothing to run.
#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    /// A named label is not one the config defines.
    #[error("no runner has the label {label}; the labels are {}", join(known))]
    UnknownLabel {
        /// The label as named.
        label: String,
        /// The labels the config defines.
        known: Vec<Label>,
    },
    /// A named runner's provider does not run on this host.
    #[error("runner {label} uses {provider}, which runs only on {} hosts", provider.host())]
    Unsupported {
        /// The runner's label.
        label: Label,
        /// Its provider.
        provider: ProviderKind,
    },
    /// A named runner's patterns do not match the repository `--repo` names.
    #[error("runner {label} does not serve {repository}")]
    DoesNotCover {
        /// The runner's label.
        label: Label,
        /// The repository.
        repository: RepositoryName,
    },
    /// No runner's patterns match the repository `--repo` names.
    #[error("no runner's `repositories` match {repository}")]
    NoRunnerCovers {
        /// The repository.
        repository: RepositoryName,
    },
    /// No candidate runner's provider runs on this host.
    #[error("no runner runs on this host: {}", join(skipped))]
    NothingRuns {
        /// The runners left out.
        skipped: Vec<Skipped>,
    },
    /// A runner kind this run starts needs more CPUs than the CPU budget.
    #[error("runner {label} needs {cpus} CPUs, more than the CPU budget of {budget}")]
    ExceedsCpuBudget {
        /// The runner's label.
        label: Label,
        /// The runner's CPUs.
        cpus: NonZeroU32,
        /// The CPU budget.
        budget: NonZeroU32,
    },
    /// A runner kind this run starts needs more memory than the memory budget.
    #[error("runner {label} needs {memory} of memory, more than the memory budget of {budget}")]
    ExceedsMemoryBudget {
        /// The runner's label.
        label: Label,
        /// The runner's memory.
        memory: Size,
        /// The memory budget.
        budget: Size,
    },
}

/// Formats `items` separated by commas.
fn join(items: &[impl fmt::Display]) -> String {
    let texts: Vec<String> = items.iter().map(ToString::to_string).collect();
    texts.join(", ")
}

impl Selection {
    /// Selects the runner kinds of `config` that this run starts runners for: those with the
    /// `labels` named, or every kind when none is, among those whose patterns match
    /// `repository` when `--repo` names one.
    ///
    /// A candidate whose provider `runs_here` denies is skipped, unless it was named; the
    /// command line passes [`ProviderKind::runs_here`].
    /// Without `--repo`, each selected kind must fit the budgets now; with it, the kinds that
    /// may serve the repository must, once the startup listing shows which those are.
    ///
    /// # Errors
    ///
    /// Returns [`SelectionError::UnknownLabel`], [`SelectionError::Unsupported`] or
    /// [`SelectionError::DoesNotCover`] for a named runner that is unknown, cannot run here
    /// or does not serve `repository`, [`SelectionError::NoRunnerCovers`] and
    /// [`SelectionError::NothingRuns`] when nothing is selected, and
    /// [`SelectionError::ExceedsCpuBudget`] or [`SelectionError::ExceedsMemoryBudget`] for a
    /// selected kind too large for the budgets.
    pub fn new(
        config: Config,
        labels: &[String],
        repository: Option<RepositoryName>,
        runs_here: impl Fn(ProviderKind) -> bool,
    ) -> Result<Self, SelectionError> {
        if let Some(label) = labels.iter().find(|label| config.kind(label).is_none()) {
            return Err(SelectionError::UnknownLabel {
                label: label.clone(),
                known: config
                    .runners
                    .iter()
                    .map(|kind| kind.label.clone())
                    .collect(),
            });
        }
        let named = !labels.is_empty();
        let mut selected = BTreeSet::new();
        let mut skipped = Vec::new();
        let mut covered = false;
        for kind in &config.runners {
            if named && !labels.iter().any(|label| label == kind.label.as_str()) {
                continue;
            }
            if let Some(repository) = &repository
                && !kind
                    .repositories
                    .iter()
                    .any(|pattern| pattern.matches(repository))
            {
                if named {
                    return Err(SelectionError::DoesNotCover {
                        label: kind.label.clone(),
                        repository: repository.clone(),
                    });
                }
                continue;
            }
            covered = true;
            if !runs_here(kind.provider) {
                if named {
                    return Err(SelectionError::Unsupported {
                        label: kind.label.clone(),
                        provider: kind.provider,
                    });
                }
                skipped.push(Skipped {
                    label: kind.label.to_string(),
                    provider: kind.provider,
                });
                continue;
            }
            selected.insert(kind.label.clone());
        }
        if selected.is_empty() {
            return Err(match repository {
                Some(repository) if !covered => SelectionError::NoRunnerCovers { repository },
                _ => SelectionError::NothingRuns { skipped },
            });
        }
        let selection = Self {
            config,
            labels: selected,
            named,
            repository,
            skipped,
        };
        if selection.repository.is_none() {
            selection.check_fit(selection.kinds())?;
        }
        Ok(selection)
    }

    /// Returns the whole config, every runner kind included.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the runner kinds this run may start runners for, in the order of the config;
    /// with `--repo`, `up` starts only those of them that may serve the repository.
    pub fn kinds(&self) -> impl Iterator<Item = &RunnerKind> {
        self.config
            .runners
            .iter()
            .filter(|kind| self.labels.contains(&kind.label))
    }

    /// Returns the runner kinds left out because their provider does not run on this host.
    #[must_use]
    pub fn skipped(&self) -> &[Skipped] {
        &self.skipped
    }

    /// Returns the runner kinds `up` admits runners for and, with `--repo`, the repository by
    /// its id in `listing`, the startup listing, so that a later repository of the same name is
    /// never served.
    ///
    /// With `--repo`, the kinds are those that may serve the repository, and each must fit the
    /// budgets; a kind whose wildcard pattern matches a public repository it does not list is
    /// left out, which it reports through `reporter`.
    /// It returns no kinds when the listing failed before the page that shows the repository,
    /// as `up` then stops with the listing's error.
    ///
    /// # Errors
    ///
    /// Returns [`UpError::IneligibleRepository`] when a complete listing does not show the
    /// repository, [`UpError::PublicRepository`] or [`UpError::IneligibleRepository`] when a
    /// kind named on the command line or by an exact pattern, or every kind, cannot serve it,
    /// and [`UpError::Selection`] when a kind that may serve it does not fit the budgets.
    pub(crate) fn serve(
        &self,
        listing: &Listing,
        reporter: &Reporter,
    ) -> Result<Serving<'_>, UpError> {
        let Some(name) = &self.repository else {
            return Ok(Serving {
                kinds: self.kinds().collect(),
                pinned: None,
            });
        };
        let Some(row) = listing
            .rows
            .iter()
            .find(|row| row.full_name.eq_ignore_ascii_case(name))
        else {
            if listing.error.is_some() {
                return Ok(Serving {
                    kinds: Vec::new(),
                    pinned: None,
                });
            }
            return Err(UpError::IneligibleRepository {
                repository: name.clone(),
            });
        };
        let refusal = || {
            if row.is_public() {
                UpError::PublicRepository {
                    repository: row.full_name.clone(),
                    id: row.id.0,
                }
            } else {
                UpError::IneligibleRepository {
                    repository: row.full_name.clone(),
                }
            }
        };
        let mut kinds = Vec::new();
        let mut refused = Vec::new();
        for kind in self.kinds() {
            if row.is_eligible_for(Some(kind)) {
                kinds.push(kind);
                continue;
            }
            let exact = kind.repositories.iter().any(|pattern| match pattern {
                RepositoryPattern::Exact(exact) => exact.eq_ignore_ascii_case(&row.full_name),
                RepositoryPattern::Any | RepositoryPattern::Owner(_) => false,
            });
            if self.named || exact {
                return Err(refusal());
            }
            refused.push(kind.label.as_str());
        }
        if kinds.is_empty() {
            return Err(refusal());
        }
        if !refused.is_empty() {
            reporter.print(scope::refused_text(row, &refused));
        }
        self.check_fit(kinds.iter().copied())?;
        Ok(Serving {
            kinds,
            pinned: Some(row.repository()),
        })
    }

    /// Fails unless each of `kinds` fits the budgets on its own.
    fn check_fit<'a>(
        &self,
        kinds: impl IntoIterator<Item = &'a RunnerKind>,
    ) -> Result<(), SelectionError> {
        let Config {
            cpu_budget,
            memory_budget,
            ..
        } = self.config;
        for kind in kinds {
            if kind.cpus > cpu_budget {
                return Err(SelectionError::ExceedsCpuBudget {
                    label: kind.label.clone(),
                    cpus: kind.cpus,
                    budget: cpu_budget,
                });
            }
            if kind.memory > memory_budget {
                return Err(SelectionError::ExceedsMemoryBudget {
                    label: kind.label.clone(),
                    memory: kind.memory,
                    budget: memory_budget,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Selection, SelectionError, Skipped};
    use crate::config::{Config, HostResources, ProviderKind};
    use crate::github::{ListedRepository, Listing, Permissions, Repository, RepositoryId};
    use crate::records::RegistrationRecord;
    use crate::report::Reporter;
    use crate::scope::Held;
    use crate::up::UpError;
    use googletest::prelude::*;
    use indoc::formatdoc;
    use std::num::NonZeroU32;

    /// Parses `runners` with a budget of 8 CPUs and 16 GiB of memory.
    fn config(runners: &str) -> Config {
        Config::parse(
            &formatdoc! {r#"
                cpu_budget = 8
                memory_budget = "16GiB"
                {runners}"#},
            &HostResources {
                cpus: NonZeroU32::new(64).unwrap(),
                memory: "128GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
    }

    /// A `[[runners]]` entry named `name` with 2 CPUs and 4 GiB, so its label is
    /// `<name>-2c-4g`, and with `extra` lines.
    fn runner(name: &str, repositories: &str, provider: &str, extra: &str) -> String {
        formatdoc! {r#"
            [[runners]]
            repositories = {repositories}
            provider = "{provider}"
            image = "i"
            name = "{name}"
            cpus = 2
            memory = "4GiB"
            {extra}
        "#}
    }

    fn select(
        config: Config,
        labels: &[&str],
        repository: Option<&str>,
    ) -> Result<Selection, SelectionError> {
        let labels: Vec<String> = labels.iter().map(|label| (*label).to_owned()).collect();
        let repository = repository.map(|repository| repository.parse().unwrap());
        // Only incus runs on this pretended host, whatever the real one is.
        Selection::new(config, &labels, repository, |provider| {
            provider == ProviderKind::Incus
        })
    }

    fn labels(selection: &Selection) -> Vec<&str> {
        selection.kinds().map(|kind| kind.label.as_str()).collect()
    }

    /// A runner too large for the budgets fails only when this run would start it.
    #[gtest]
    fn fit_checks_apply_only_to_selected_runners() {
        let config = config(&format!(
            "{}{}{}",
            runner("small", r#"["o/*"]"#, "incus", ""),
            runner("big", r#"["o/*"]"#, "incus", "").replace("cpus = 2", "cpus = 16"),
            runner("huge", r#"["o/*"]"#, "incus", "").replace(r#""4GiB""#, r#""64GiB""#),
        ));
        expect_that!(
            select(config.clone(), &["small-2c-4g"], None)
                .map(|selection| labels(&selection).join(",")),
            ok(eq("small-2c-4g"))
        );
        expect_that!(
            select(config.clone(), &[], None),
            err(matches_pattern!(SelectionError::ExceedsCpuBudget { .. }))
        );
        expect_that!(
            select(config, &["huge-2c-64g"], None),
            err(matches_pattern!(SelectionError::ExceedsMemoryBudget { .. }))
        );
    }

    /// A runner is named by its label, whatever sets it, and an unknown label fails with the
    /// labels there are.
    #[gtest]
    fn an_unknown_label_lists_the_known_ones() {
        let config = config(&runner("small", r#"["o/*"]"#, "incus", ""));
        let unknown = select(config, &["small"], None);
        expect_that!(
            unknown,
            err(matches_pattern!(SelectionError::UnknownLabel { .. }))
        );
        expect_that!(
            unknown.unwrap_err().to_string(),
            eq("no runner has the label small; the labels are small-2c-4g")
        );
    }

    /// A runner whose provider does not run here is skipped, an error when named, and leaving
    /// nothing to run is an error.
    #[gtest]
    fn unsupported_runners_are_skipped_unless_named() {
        let both = config(&format!(
            "{}{}",
            runner("linux", r#"["o/*"]"#, "incus", ""),
            runner("mac", r#"["o/*"]"#, "tart", "")
        ));
        let selection = select(both.clone(), &[], None).unwrap();
        expect_that!(labels(&selection), elements_are![eq(&"linux-2c-4g")]);
        expect_that!(
            selection.skipped(),
            elements_are![eq(&Skipped {
                label: "mac-2c-4g".to_owned(),
                provider: ProviderKind::Tart,
            })]
        );
        expect_that!(
            select(both, &["mac-2c-4g"], None),
            err(matches_pattern!(SelectionError::Unsupported { .. }))
        );
        expect_that!(
            select(config(&runner("mac", r#"["o/*"]"#, "tart", "")), &[], None),
            err(matches_pattern!(SelectionError::NothingRuns { .. }))
        );
    }

    /// `--repo` keeps the runners whose patterns match it; a named runner must match it, and
    /// so must one runner at least.
    #[gtest]
    fn repo_keeps_the_runners_whose_patterns_match() {
        let config = config(&format!(
            "{}{}{}",
            runner("owner", r#"["o/*"]"#, "incus", ""),
            runner("exact", r#"["o/app"]"#, "incus", ""),
            runner("other", r#"["x/*"]"#, "incus", "")
        ));
        expect_that!(
            select(config.clone(), &[], Some("O/App"))
                .map(|selection| labels(&selection).join(",")),
            ok(eq("owner-2c-4g,exact-2c-4g"))
        );
        expect_that!(
            select(config.clone(), &["other-2c-4g"], Some("o/app")),
            err(matches_pattern!(SelectionError::DoesNotCover { .. }))
        );
        expect_that!(
            select(config, &[], Some("y/z")),
            err(matches_pattern!(SelectionError::NoRunnerCovers { .. }))
        );
    }

    /// A registration of a kind this run does not start keeps the consent the whole config
    /// gives it, so selecting other runners never makes a held public repository stop `up`.
    #[gtest]
    fn held_consent_comes_from_the_whole_config() {
        let config = config(&format!(
            "{}{}",
            runner("small", r#"["o/*"]"#, "incus", "public_repositories = [5]"),
            runner("big", r#"["o/*"]"#, "incus", "")
        ));
        let selection = select(config, &["big-2c-4g"], None).unwrap();
        let record = RegistrationRecord {
            repository: Repository {
                id: RepositoryId(5),
                name: "o/app".parse().unwrap(),
            },
            name: "gh-runner-a".to_owned(),
            runner_id: Some(1),
            requested_at: 0,
            label: Some("small-2c-4g".to_owned()),
            public_consent: true,
        };
        expect_true!(Held::record(selection.config(), &record).public_consent);
    }

    /// With `--repo`, a kind too large for the budgets that may not serve the repository does
    /// not keep a fitting one from serving it, and only the fitting one is admitted; without
    /// `--repo`, or for a private repository both may serve, it is an error.
    #[gtest]
    fn repo_checks_the_budgets_after_consent() {
        let config = config(&format!(
            "{}{}",
            runner("small", r#"["o/*"]"#, "incus", "public_repositories = [5]"),
            runner("big", r#"["o/*"]"#, "incus", "").replace("cpus = 2", "cpus = 16"),
        ));
        let listing = |visibility: &str| Listing {
            rows: vec![ListedRepository {
                id: RepositoryId(5),
                full_name: "o/app".parse().unwrap(),
                visibility: visibility.to_owned(),
                permissions: Permissions { admin: true },
            }],
            error: None,
        };
        let reporter = Reporter::new();
        let selection = select(config.clone(), &[], Some("o/app")).unwrap();

        let serving = selection.serve(&listing("public"), &reporter).unwrap();
        let admitted: Vec<&str> = serving
            .kinds
            .iter()
            .map(|kind| kind.label.as_str())
            .collect();
        expect_that!(admitted, elements_are![eq(&"small-2c-4g")]);
        expect_that!(
            selection.serve(&listing("private"), &reporter),
            err(matches_pattern!(UpError::Selection(matches_pattern!(
                SelectionError::ExceedsCpuBudget { .. }
            ))))
        );
        expect_that!(
            select(config, &[], None),
            err(matches_pattern!(SelectionError::ExceedsCpuBudget { .. }))
        );
    }
}
