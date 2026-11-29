//! Which runner kinds of the config one `gh-runner up` starts runners for, and for which
//! repository.
//!
//! The [`Config`] stays whole, as the consent of every label it defines decides whether a
//! registration an earlier run left may hold a public repository.
//! A [`Selection`] only narrows what this run admits new runners for: the kinds named on the
//! command line, those whose patterns match the one repository `--repo` names, and those whose
//! provider runs on this host.

use crate::config::{Config, Label, ProviderKind, RepositoryName, RunnerKind, Size};
use crate::github::{Listing, Repository};
use crate::up::UpError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::num::NonZeroU32;

/// The config and the runner kinds of it that this `gh-runner up` starts runners for.
#[derive(Debug)]
pub struct Selection {
    config: Config,
    /// The kinds this run may start runners for, in the order of the config.
    kinds: Vec<RunnerKind>,
    /// Whether the kinds were named on the command line, so each must serve `repository`.
    named: bool,
    /// The one repository to serve, as `--repo` names it.
    repository: Option<RepositoryName>,
    skipped: Vec<Skipped>,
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
            "{} ({} does not run on this host)",
            self.label, self.provider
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
    #[error("runner {label} uses {provider}, which does not run on this host")]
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
    /// Every candidate runner's provider does not run on this host.
    #[error("no runner runs on this host: {}", join(skipped))]
    NothingRuns {
        /// The runners left out.
        skipped: Vec<Skipped>,
    },
    /// A selected runner kind needs more CPUs than the CPU budget.
    #[error("runner {label} needs {cpus} CPUs, more than the CPU budget of {budget}")]
    ExceedsCpuBudget {
        /// The runner's label.
        label: Label,
        /// The runner's CPUs.
        cpus: NonZeroU32,
        /// The CPU budget.
        budget: NonZeroU32,
    },
    /// A selected runner kind needs more memory than the memory budget.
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
    /// A candidate whose provider does not run on this host is skipped, unless it was named.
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
    ) -> Result<Self, SelectionError> {
        Self::select(config, labels, repository, ProviderKind::runs_here)
    }

    /// Selects as [`Selection::new`] does, with `runs_here` saying which providers run on this
    /// host.
    fn select(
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
        let mut kinds = Vec::new();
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
            if kind.cpus > config.cpu_budget {
                return Err(SelectionError::ExceedsCpuBudget {
                    label: kind.label.clone(),
                    cpus: kind.cpus,
                    budget: config.cpu_budget,
                });
            }
            if kind.memory > config.memory_budget {
                return Err(SelectionError::ExceedsMemoryBudget {
                    label: kind.label.clone(),
                    memory: kind.memory,
                    budget: config.memory_budget,
                });
            }
            kinds.push(kind.clone());
        }
        if kinds.is_empty() {
            return Err(match repository {
                Some(repository) if !covered => SelectionError::NoRunnerCovers { repository },
                _ => SelectionError::NothingRuns { skipped },
            });
        }
        Ok(Self {
            config,
            kinds,
            named,
            repository,
            skipped,
        })
    }

    /// Returns the whole config, every runner kind included.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the runner kinds this run starts runners for, in the order of the config.
    #[must_use]
    pub fn kinds(&self) -> &[RunnerKind] {
        &self.kinds
    }

    /// Returns the runner kinds left out because their provider does not run on this host.
    #[must_use]
    pub fn skipped(&self) -> &[Skipped] {
        &self.skipped
    }

    /// Returns the repository `--repo` names, by its id in `listing`, the startup listing, so
    /// that a later repository of the same name is never served.
    ///
    /// It returns `None` without `--repo`, and when the listing failed before the page that
    /// shows the repository, as `up` then stops with the listing's error.
    ///
    /// # Errors
    ///
    /// Returns [`UpError::IneligibleRepository`] when a complete listing does not show the
    /// repository, and [`UpError::PublicRepository`] or [`UpError::IneligibleRepository`]
    /// when a runner named on the command line cannot serve it.
    pub(crate) fn pin(&self, listing: &Listing) -> Result<Option<Repository>, UpError> {
        let Some(name) = &self.repository else {
            return Ok(None);
        };
        let Some(row) = listing
            .rows
            .iter()
            .find(|row| row.full_name.eq_ignore_ascii_case(name))
        else {
            if listing.error.is_some() {
                return Ok(None);
            }
            return Err(UpError::IneligibleRepository {
                repository: name.clone(),
            });
        };
        let refused = self.named
            && self
                .kinds
                .iter()
                .any(|kind| !row.is_eligible_for(Some(kind)));
        if !refused {
            Ok(Some(row.repository()))
        } else if row.is_public() {
            Err(UpError::PublicRepository {
                repository: row.full_name.clone(),
                id: row.id.0,
            })
        } else {
            Err(UpError::IneligibleRepository {
                repository: row.full_name.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Selection, SelectionError, Skipped};
    use crate::config::{Config, HostResources, ProviderKind};
    use crate::github::{Repository, RepositoryId};
    use crate::records::RegistrationRecord;
    use crate::scope::Held;
    use googletest::prelude::*;
    use std::num::NonZeroU32;

    /// Parses `runners` with a budget of 8 CPUs and 16 GiB of memory.
    fn config(runners: &str) -> Config {
        Config::parse(
            &format!("cpu_budget = 8\nmemory_budget = \"16GiB\"\n{runners}"),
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
        format!(
            "[[runners]]\nrepositories = {repositories}\nprovider = \"{provider}\"\n\
             image = \"i\"\nname = \"{name}\"\ncpus = 2\nmemory = \"4GiB\"\n{extra}\n"
        )
    }

    fn select(
        config: Config,
        labels: &[&str],
        repository: Option<&str>,
    ) -> Result<Selection, SelectionError> {
        let labels: Vec<String> = labels.iter().map(|label| (*label).to_owned()).collect();
        let repository = repository.map(|repository| repository.parse().unwrap());
        // tart does not run on this pretended host, whatever the real one is.
        Selection::select(config, &labels, repository, |provider| {
            provider == ProviderKind::Incus
        })
    }

    fn labels(selection: &Selection) -> Vec<&str> {
        selection
            .kinds()
            .iter()
            .map(|kind| kind.label.as_str())
            .collect()
    }

    /// A runner too large for the budgets fails only when this run would start it.
    #[gtest]
    fn fit_checks_apply_only_to_selected_runners() {
        let config = config(&format!(
            "{}{}{}",
            runner("small", r#"["o/*"]"#, "incus", ""),
            runner("big", r#"["o/*"]"#, "incus", "").replace("cpus = 2", "cpus = 16"),
            runner("huge", r#"["o/*"]"#, "incus", "").replace("\"4GiB\"", "\"64GiB\""),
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
}
