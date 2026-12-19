//! The live status of `gh-runner up`, which `gh-runner ps` prints and `gh-runner ps --watch`
//! shows.
//!
//! A [`Status`] is a read-only projection: `up` rebuilds it from the state's owners, the
//! admission, the served repositories, the GitHub client and its own stage, whenever one of
//! them changes, and publishes it through its [`crate::Reporter`].
//! A [`Snapshot`] is what `up` answers `gh-runner ps` with: the status and the latest messages,
//! with every time given as whole seconds before or after the answer.

use crate::config::{Label, RepositoryName, Size};
use crate::report::Message;
use crate::selection::Skipped;
use serde::{Deserialize, Serialize};
use std::fmt;
use tokio::time::Instant;

/// What `gh-runner up` is doing and the VMs, demand, budgets and rate limit as it sees them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) stage: Stage,
    /// This machine's name.
    pub(crate) host: String,
    /// The VMs that hold a reservation, or outside admission, the VMs the cleanup records
    /// name.
    pub(crate) vms: Vec<VmStatus>,
    pub(crate) reserved_cpus: u64,
    pub(crate) cpu_budget: u64,
    pub(crate) reserved_memory: Size,
    pub(crate) memory_budget: Size,
    /// The queued jobs per runner label, in the order of the config, while `up` serves.
    pub(crate) queue: Vec<LabelQueue>,
    /// The GitHub rate limit, once a response reported it and until it resets.
    pub(crate) rate_limit: Option<RateLimitStatus>,
    /// The runner kinds left out because their provider does not run on this host.
    pub(crate) skipped: Vec<Skipped>,
}

/// One VM of the status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VmStatus {
    pub(crate) name: String,
    /// `None` for a VM an earlier run left behind, as is the label.
    pub(crate) repository: Option<RepositoryName>,
    pub(crate) label: Option<Label>,
    pub(crate) phase: Phase,
    /// The phases the VM went through, oldest first, the last its current one; for a VM
    /// outside admission, only that since its cleanup started.
    pub(crate) phases: Vec<PhaseChange>,
    /// The job its runner runs, once started, as the job's id in its workflow.
    pub(crate) job: Option<String>,
    /// How its job ended, once it did.
    pub(crate) job_end: Option<JobEnd>,
}

/// How and when a VM's job ended, as `up` reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobEnd {
    pub(crate) text: String,
    pub(crate) at: Instant,
}

/// When a VM entered a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PhaseChange {
    pub(crate) phase: Phase,
    pub(crate) at: Instant,
}

/// The queued jobs of one runner label, summed over the served repositories it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LabelQueue {
    pub(crate) label: Label,
    /// The queued jobs in the latest complete read of each repository that has one.
    pub(crate) queued: usize,
    /// Whether a served repository is missing from the sum, as it was never read completely,
    /// or counts with an earlier read, as its latest read failed.
    pub(crate) partial: bool,
    /// When the oldest of the counted reads started, `None` while none is counted.
    pub(crate) read_at: Option<Instant>,
}

/// The GitHub rate limit as the latest response reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RateLimitStatus {
    /// The requests allowed per hour, when the response said.
    pub(crate) limit: Option<u64>,
    pub(crate) remaining: u64,
    pub(crate) resets_at: Instant,
    /// Whether demand reads pause until the reset, as the limit is down to its reserve.
    pub(crate) paused: bool,
}

impl Status {
    /// Returns the status with `messages` and the seconds since `up` started, its times as of
    /// `now`.
    #[cfg(any(unix, test))]
    pub(crate) fn snapshot(
        &self,
        messages: Vec<Message>,
        uptime_secs: u64,
        now: Instant,
    ) -> Snapshot {
        let seconds_since = |then: Instant| now.saturating_duration_since(then).as_secs();
        Snapshot {
            stage: self.stage,
            host: self.host.clone(),
            uptime_secs,
            vms: self
                .vms
                .iter()
                .map(|vm| VmSnapshot {
                    name: vm.name.clone(),
                    repository: vm.repository.as_ref().map(ToString::to_string),
                    label: vm.label.as_ref().map(ToString::to_string),
                    phase: vm.phase,
                    phases: vm
                        .phases
                        .iter()
                        .map(|change| PhaseChangeSnapshot {
                            phase: change.phase,
                            age_secs: seconds_since(change.at),
                        })
                        .collect(),
                    job: vm.job.clone(),
                    job_end: vm.job_end.as_ref().map(|end| Message {
                        text: end.text.clone(),
                        level: crate::report::Level::Info,
                        vm: None,
                        age_secs: seconds_since(end.at),
                    }),
                })
                .collect(),
            reserved_cpus: self.reserved_cpus,
            cpu_budget: self.cpu_budget,
            reserved_memory_bytes: self.reserved_memory.bytes(),
            memory_budget_bytes: self.memory_budget.bytes(),
            queue: self
                .queue
                .iter()
                .map(|queue| QueueSnapshot {
                    label: queue.label.to_string(),
                    queued: queue.queued,
                    partial: queue.partial,
                    read_age_secs: queue.read_at.map(seconds_since),
                })
                .collect(),
            // A limit that has reset no longer holds, whatever it said.
            rate_limit: self
                .rate_limit
                .filter(|rate_limit| rate_limit.resets_at > now)
                .map(|rate_limit| RateLimitSnapshot {
                    limit: rate_limit.limit,
                    remaining: rate_limit.remaining,
                    resets_in_secs: rate_limit
                        .resets_at
                        .saturating_duration_since(now)
                        .as_secs(),
                    paused: rate_limit.paused,
                }),
            skipped: self.skipped.clone(),
            messages,
        }
    }
}

/// Where `gh-runner up` is in its run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Taking the lock, preparing its files and listing the repositories to serve.
    #[default]
    Starting,
    /// Deleting the VMs and runner registrations an earlier run left behind.
    CleaningUpLeftovers,
    /// Admitting runners for queued jobs.
    Serving,
    /// Deleting every VM after an interrupt or a stop.
    Stopping,
    /// Deleting the VMs and runner registrations left once every runner task has ended or
    /// was cancelled.
    CleaningUpRegistrations {
        /// The registrations left to delete.
        left: usize,
    },
}

impl fmt::Display for Stage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Starting => formatter.write_str("starting"),
            Self::CleaningUpLeftovers => {
                formatter.write_str("deleting what an earlier run left behind")
            }
            Self::Serving => formatter.write_str("serving"),
            Self::Stopping => formatter.write_str("stopping"),
            Self::CleaningUpRegistrations { left } => {
                write!(formatter, "deleting runner registrations, {left} left")
            }
        }
    }
}

/// Where a runner is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The VM is launching or booting, and the runner package is copied into it.
    Launching,
    /// The VM is ready and its runner waits for a read of its repository to confirm that its
    /// job is still queued and its repository still one it may serve; it shows as registering.
    Confirming,
    /// The runner is confirmed and registers, until its listener runs in the VM.
    Registering,
    /// The runner's listener runs and waits for its job.
    Waiting,
    /// The runner has started its job.
    Running,
    /// The runner leaves: its registration and its VM are being deleted.
    Removing,
    /// The VM is still recorded once its runner ended: its deletion failed, its runner task
    /// failed, or the drain deadline of a stop cancelled its runner; the cleanup when `up`
    /// stops deletes it, or else the next start.
    NotDeleted,
}

impl fmt::Display for Phase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Launching => "launching",
            Self::Confirming | Self::Registering => "registering",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Removing => "removing",
            Self::NotDeleted => "not deleted",
        })
    }
}

/// The status and the latest messages of `gh-runner up` as it answered `gh-runner ps`, one
/// JSON document.
///
/// Times are whole seconds before or after the answer.
/// The document serves the `gh-runner ps` of the same build; it is not a stable format.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Where `up` is in its run.
    pub stage: Stage,
    /// The name of the machine `up` runs on.
    pub host: String,
    /// The seconds since `up` started.
    pub uptime_secs: u64,
    /// The VMs that hold a reservation, or outside admission, the VMs the cleanup records
    /// name.
    pub vms: Vec<VmSnapshot>,
    /// The CPUs the VMs' reservations hold.
    pub reserved_cpus: u64,
    /// The CPUs all VMs together may use.
    pub cpu_budget: u64,
    /// The memory the VMs' reservations hold, in bytes.
    pub reserved_memory_bytes: u64,
    /// The memory all VMs together may use, in bytes.
    pub memory_budget_bytes: u64,
    /// The queued jobs per runner label, in the order of the config, while `up` serves.
    pub queue: Vec<QueueSnapshot>,
    /// The GitHub rate limit, once a response reported it and until it resets.
    pub rate_limit: Option<RateLimitSnapshot>,
    /// The runner kinds left out because their provider does not run on this host.
    pub skipped: Vec<Skipped>,
    /// The latest messages, oldest first.
    pub messages: Vec<Message>,
}

/// One VM of a [`Snapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSnapshot {
    /// The VM's name, which is also its runner's name.
    pub name: String,
    /// The repository its runner is for, `None` for a VM an earlier run left behind.
    pub repository: Option<String>,
    /// Its runner's label, `None` for a VM an earlier run left behind.
    pub label: Option<String>,
    /// Where its runner is.
    pub phase: Phase,
    /// The phases the VM went through, oldest first, the last its current one; for a VM an
    /// earlier run left behind, only that since its cleanup started.
    pub phases: Vec<PhaseChangeSnapshot>,
    /// The job its runner runs, once started, as the job's id in its workflow.
    pub job: Option<String>,
    /// How its job ended, as `up` reported it, once it did.
    pub job_end: Option<Message>,
}

/// When a VM of a [`Snapshot`] entered a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseChangeSnapshot {
    /// The phase.
    pub phase: Phase,
    /// The seconds since the VM entered it.
    pub age_secs: u64,
}

/// The column headings of [`VmSnapshot::cells`].
pub const VM_COLUMNS: [&str; 6] = ["NAME", "REPOSITORY", "LABEL", "PHASE", "TIME", "JOB"];

impl VmSnapshot {
    /// Returns the seconds since the VM entered its current phase.
    #[must_use]
    pub fn phase_secs(&self) -> u64 {
        self.phases.last().map_or(0, |change| change.age_secs)
    }

    /// Returns the VM's cells under [`VM_COLUMNS`].
    #[must_use]
    pub fn cells(&self) -> [String; 6] {
        let unknown = || "unknown".to_owned();
        [
            self.name.clone(),
            self.repository.clone().unwrap_or_else(unknown),
            self.label.clone().unwrap_or_else(unknown),
            self.phase.to_string(),
            age(self.phase_secs()),
            self.job.clone().unwrap_or_default(),
        ]
    }
}

/// The queued jobs of one runner label in a [`Snapshot`], summed over the served repositories
/// it serves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    /// The runner label.
    pub label: String,
    /// The queued jobs in the latest complete read of each repository that has one.
    pub queued: usize,
    /// Whether a served repository is missing from the sum, as it was never read completely,
    /// or counts with an earlier read, as its latest read failed.
    pub partial: bool,
    /// The seconds since the oldest of the counted reads started, `None` while none is
    /// counted.
    pub read_age_secs: Option<u64>,
}

impl QueueSnapshot {
    /// Describes the label's queued jobs and the age of the count.
    #[must_use]
    pub fn text(&self) -> String {
        let Self {
            label,
            queued,
            partial,
            read_age_secs,
        } = self;
        let partial = if *partial { ", partial" } else { "" };
        match read_age_secs {
            Some(seconds) => format!("{label} {queued} (read {} ago{partial})", age(*seconds)),
            None if partial.is_empty() => format!("{label} 0 (no repository to read)"),
            None => format!("{label} not read yet"),
        }
    }
}

/// The GitHub rate limit of a [`Snapshot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    /// The requests allowed per hour, when GitHub said.
    pub limit: Option<u64>,
    /// The requests left until the reset.
    pub remaining: u64,
    /// The seconds until the limit resets.
    pub resets_in_secs: u64,
    /// Whether demand reads pause until the reset, as the limit is down to its reserve.
    pub paused: bool,
}

impl Snapshot {
    /// Describes the CPUs and memory the reservations hold against the budgets.
    #[must_use]
    pub fn reserved_text(&self) -> String {
        format!(
            "{} of {} CPUs, {} of {} memory",
            self.reserved_cpus,
            self.cpu_budget,
            Size::from_bytes(self.reserved_memory_bytes),
            Size::from_bytes(self.memory_budget_bytes)
        )
    }

    /// Describes the GitHub rate limit and the time to its reset.
    #[must_use]
    pub fn rate_limit_text(&self) -> String {
        let Some(RateLimitSnapshot {
            limit,
            remaining,
            resets_in_secs,
            paused,
        }) = self.rate_limit
        else {
            return "rate limit unknown".to_owned();
        };
        let paused = if paused {
            "; reading no jobs until it resets"
        } else {
            ""
        };
        let of_limit = limit
            .map(|limit| format!(" of {limit}"))
            .unwrap_or_default();
        format!(
            "{remaining}{of_limit} requests left, resets in {}{paused}",
            age(resets_in_secs)
        )
    }
}

/// Formats `seconds` in its largest whole unit, such as `45s`, `12m` or `3h4m`.
#[must_use]
pub fn age(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        _ => format!("{}h{}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Formats `rows` under `header` as a plain text table: columns two spaces apart, each as wide
/// as its widest cell, and no padding after the last.
#[must_use]
pub fn table<const N: usize>(header: [&str; N], rows: &[[String; N]]) -> String {
    let mut widths = header.map(str::len);
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    let header = header.map(str::to_owned);
    for row in std::iter::once(&header).chain(rows) {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        text.push_str(cells.join("  ").trim_end());
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{
        LabelQueue, Phase, PhaseChange, RateLimitStatus, Snapshot, Stage, Status, VmStatus, table,
    };
    use crate::config::{Config, HostResources, Label, ProviderKind};
    use crate::report::{Level, Message};
    use crate::selection::Skipped;
    use indoc::{formatdoc, indoc};
    use std::num::NonZeroU32;
    use std::time::Duration;
    use tokio::time::Instant;

    /// Returns the label of a runner kind named `name` with 4 CPUs and 8 GiB of memory.
    fn label(name: &str) -> Label {
        let config = Config::parse(
            &formatdoc! {r#"
                [[runners]]
                repositories = ["*"]
                provider = "incus"
                image = "i"
                name = "{name}"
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
        config.runners[0].label.clone()
    }

    /// A table pads each column to its widest cell and leaves no trailing spaces.
    #[test]
    fn tables_align_their_columns() {
        let rows = [
            ["a".to_owned(), "long cell".to_owned()],
            ["longer".to_owned(), "x".to_owned()],
        ];
        assert_eq!(
            table(["ONE", "TWO"], &rows),
            indoc! {"
                ONE     TWO
                a       long cell
                longer  x
            "}
        );
    }

    /// A status with a leftover VM, a partial and an unread label, and a paused rate limit.
    fn status(now: Instant) -> Status {
        Status {
            stage: Stage::CleaningUpRegistrations { left: 1 },
            host: "builder".to_owned(),
            vms: vec![VmStatus {
                name: "gh-runner-left".to_owned(),
                repository: None,
                label: None,
                phase: Phase::NotDeleted,
                phases: vec![PhaseChange {
                    phase: Phase::NotDeleted,
                    at: now - Duration::from_secs(4),
                }],
                job: None,
                job_end: None,
            }],
            reserved_cpus: 4,
            cpu_budget: 16,
            reserved_memory: "8GiB".parse().unwrap(),
            // A decimal budget, which is not a whole number of MiB
            memory_budget: "34GB".parse().unwrap(),
            queue: vec![
                LabelQueue {
                    label: label("a"),
                    queued: 2,
                    partial: true,
                    read_at: Some(now - Duration::from_secs(75)),
                },
                LabelQueue {
                    label: label("b"),
                    queued: 0,
                    partial: true,
                    read_at: None,
                },
            ],
            rate_limit: Some(RateLimitStatus {
                limit: Some(5000),
                remaining: 400,
                resets_at: now + Duration::from_mins(182),
                paused: true,
            }),
            skipped: vec![Skipped {
                label: label("mac").to_string(),
                provider: ProviderKind::Tart,
            }],
        }
    }

    /// The summaries of a snapshot name partial counts, unread labels, unknown fields and a
    /// pause, with its times in seconds as of the snapshot.
    #[test]
    fn summaries_describe_what_is_known() {
        let now = Instant::now();
        let mut snapshot = status(now).snapshot(Vec::new(), 90, now);
        assert_eq!(
            snapshot.reserved_text(),
            "4 of 16 CPUs, 8GiB of 32424MiB memory"
        );
        assert_eq!(snapshot.queue[0].text(), "a-4c-8g 2 (read 1m ago, partial)");
        assert_eq!(snapshot.queue[1].text(), "b-4c-8g not read yet");
        assert_eq!(
            snapshot.rate_limit_text(),
            "400 of 5000 requests left, resets in 3h2m; reading no jobs until it resets"
        );
        assert_eq!(
            snapshot.skipped[0].to_string(),
            "mac-4c-8g (tart runs only on macOS hosts)"
        );
        assert_eq!(
            snapshot.vms[0].cells(),
            [
                "gh-runner-left",
                "unknown",
                "unknown",
                "not deleted",
                "4s",
                ""
            ]
        );
        assert_eq!(snapshot.vms[0].phases[0].age_secs, 4);

        // A response without the hourly limit leaves it out.
        if let Some(rate_limit) = &mut snapshot.rate_limit {
            rate_limit.limit = None;
        }
        assert_eq!(
            snapshot.rate_limit_text(),
            "400 requests left, resets in 3h2m; reading no jobs until it resets"
        );
    }

    /// A snapshot comes back from its JSON document unchanged.
    #[test]
    fn snapshots_round_trip_through_json() {
        let now = Instant::now();
        let messages = vec![Message {
            text: "VM deleted".to_owned(),
            level: Level::Info,
            vm: Some("gh-runner-left".to_owned()),
            age_secs: 3,
        }];
        let snapshot = status(now).snapshot(messages, 90, now);
        let json = serde_json::to_string(&snapshot).unwrap();
        let decoded = serde_json::from_str::<Snapshot>(&json).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.memory_budget_bytes, 34_000_000_000);
    }

    /// A rate limit that has reset is left out of the snapshot.
    #[test]
    fn a_reset_rate_limit_is_left_out() {
        let now = Instant::now();
        let mut status = status(now);
        status.rate_limit = Some(RateLimitStatus {
            limit: Some(5000),
            remaining: 0,
            resets_at: now - Duration::from_secs(1),
            paused: true,
        });
        assert_eq!(status.snapshot(Vec::new(), 90, now).rate_limit, None);
    }
}
