//! The [`Reporter`], through which `gh-runner up` prints every message of its session and
//! keeps its [`Status`] and latest messages for `gh-runner ps`.

use crate::config::RepositoryName;
use crate::status::Status;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tokio::time::Instant;

/// How many of the latest messages a [`Reporter`] keeps.
const MESSAGE_TAIL: usize = 200;

/// What a message is about, which decides where `gh-runner ps` shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// A step that restates the config or that the status already shows, such as the runner
    /// kinds at startup.
    Detail,
    /// The session's progress.
    Info,
    /// A constraint that holds the session back, such as a pause for the rate limit.
    Warning,
    /// A problem, which is printed to standard error.
    Error,
}

/// One message of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// The message, one line, without the name of the VM or repository it is about.
    pub text: String,
    /// What the message is about.
    pub level: Level,
    /// The VM, and runner, the message is about, if any.
    pub vm: Option<String>,
    /// The served repository the message is about, if any, and no VM.
    pub repository: Option<String>,
    /// The seconds since the message, as of the snapshot that carries it.
    pub age_secs: u64,
}

impl Message {
    /// Returns whether the message is one of the session's events, which `gh-runner ps` shows:
    /// a message about no VM and no mere detail, or a VM's warning or problem.
    #[must_use]
    pub fn is_event(&self) -> bool {
        match self.level {
            Level::Detail => false,
            Level::Info => self.vm.is_none(),
            Level::Warning | Level::Error => true,
        }
    }
}

/// What a message is about, whose name `gh-runner up` prints before it.
#[derive(Clone, Copy)]
enum About<'a> {
    Session,
    Vm(&'a str),
    Repository(&'a RepositoryName),
}

/// A kept message and when it was reported.
#[derive(Debug)]
struct Kept {
    message: Message,
    at: Instant,
}

/// Where `gh-runner up` sends its status and its messages.
///
/// It prints each message, to standard output or, for a problem, standard error, a VM's
/// message after the VM's name, and keeps the latest status and the latest 200 messages for
/// `gh-runner ps`.
#[derive(Debug)]
pub struct Reporter {
    /// When the session started, for its uptime.
    started: Instant,
    status: Mutex<Status>,
    messages: Mutex<VecDeque<Kept>>,
}

impl Default for Reporter {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            status: Mutex::default(),
            messages: Mutex::default(),
        }
    }
}

impl Reporter {
    /// Returns a reporter that has printed nothing yet, whose session starts now.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reports `text`, a message of the session's progress.
    pub fn print(&self, text: impl Into<String>) {
        self.message(text.into(), Level::Info, About::Session);
    }

    /// Reports `text`, a message about a problem.
    pub fn eprint(&self, text: impl Into<String>) {
        self.message(text.into(), Level::Error, About::Session);
    }

    /// Reports `text`, a message about a constraint that holds the session back.
    pub(crate) fn warn(&self, text: impl Into<String>) {
        self.message(text.into(), Level::Warning, About::Session);
    }

    /// Reports `text`, a message of detail, which `gh-runner ps` leaves out.
    pub fn detail(&self, text: impl Into<String>) {
        self.message(text.into(), Level::Detail, About::Session);
    }

    /// Reports `text`, a message of the progress of the VM named `vm`.
    pub fn vm_print(&self, vm: &str, text: impl Into<String>) {
        self.message(text.into(), Level::Info, About::Vm(vm));
    }

    /// Reports `text`, a message about a constraint that holds the VM named `vm` back.
    pub(crate) fn vm_warn(&self, vm: &str, text: impl Into<String>) {
        self.message(text.into(), Level::Warning, About::Vm(vm));
    }

    /// Reports `text`, a message about a problem of the VM named `vm`.
    pub fn vm_eprint(&self, vm: &str, text: impl Into<String>) {
        self.message(text.into(), Level::Error, About::Vm(vm));
    }

    /// Reports `text`, a message about the repository named `repository`.
    pub(crate) fn repository_print(&self, repository: &RepositoryName, text: impl Into<String>) {
        self.message(text.into(), Level::Info, About::Repository(repository));
    }

    /// Reports `text`, a message about a constraint on the repository named `repository`.
    pub(crate) fn repository_warn(&self, repository: &RepositoryName, text: impl Into<String>) {
        self.message(text.into(), Level::Warning, About::Repository(repository));
    }

    /// Reports `text`, a message about a problem of the repository named `repository`.
    pub(crate) fn repository_eprint(&self, repository: &RepositoryName, text: impl Into<String>) {
        self.message(text.into(), Level::Error, About::Repository(repository));
    }

    fn message(&self, text: String, level: Level, about: About) {
        let (vm, repository, line) = match about {
            About::Session => (None, None, text.clone()),
            About::Vm(vm) => (Some(vm), None, format!("{vm}: {text}")),
            About::Repository(repository) => (
                None,
                Some(repository.to_string()),
                format!("{repository}: {text}"),
            ),
        };
        if level == Level::Error {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
        let mut messages = self.messages.lock();
        if messages.len() == MESSAGE_TAIL {
            messages.pop_front();
        }
        messages.push_back(Kept {
            message: Message {
                text,
                level,
                vm: vm.map(str::to_owned),
                repository,
                age_secs: 0,
            },
            at: Instant::now(),
        });
    }

    pub(crate) fn publish(&self, status: Status) {
        *self.status.lock() = status;
    }

    /// Returns the latest status and messages, their times as of `now`, as `gh-runner up`
    /// answers `gh-runner ps`.
    #[must_use]
    pub fn snapshot(&self, now: Instant) -> crate::status::Snapshot {
        let seconds_since = |then: Instant| now.saturating_duration_since(then).as_secs();
        let messages = self
            .messages
            .lock()
            .iter()
            .map(|kept| Message {
                age_secs: seconds_since(kept.at),
                ..kept.message.clone()
            })
            .collect();
        self.status
            .lock()
            .snapshot(messages, seconds_since(self.started), now)
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> Status {
        self.status.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{Level, MESSAGE_TAIL, Message, Reporter};
    use tokio::time::Instant;

    /// The tail keeps the latest messages, oldest first, each with the VM it is about.
    #[test]
    fn keeps_the_latest_messages() {
        let reporter = Reporter::new();
        for number in 0..=MESSAGE_TAIL {
            reporter.print(format!("message {number}"));
        }
        reporter.vm_eprint("gh-runner-a", "launch failed");

        let messages = reporter.snapshot(Instant::now()).messages;
        assert_eq!(messages.len(), MESSAGE_TAIL);
        assert_eq!(messages[0].text, "message 2");
        assert_eq!(
            messages.last(),
            Some(&Message {
                text: "launch failed".to_owned(),
                level: Level::Error,
                vm: Some("gh-runner-a".to_owned()),
                repository: None,
                age_secs: 0,
            })
        );
    }

    /// The events are the messages about no VM, except details, and every warning and problem.
    #[test]
    fn events_leave_out_details_and_the_progress_of_vms() {
        let message = |level, vm: Option<&str>| Message {
            text: String::new(),
            level,
            vm: vm.map(str::to_owned),
            repository: None,
            age_secs: 0,
        };
        assert!(message(Level::Info, None).is_event());
        assert!(message(Level::Error, None).is_event());
        assert!(message(Level::Error, Some("vm")).is_event());
        assert!(message(Level::Warning, Some("vm")).is_event());
        assert!(!message(Level::Detail, None).is_event());
        assert!(!message(Level::Info, Some("vm")).is_event());
    }
}
