//! The [`Reporter`], through which `gh-runner up` prints every message of its session and
//! keeps its [`Status`] and latest messages for `gh-runner ps`.

use crate::status::Status;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write as _;
use tokio::time::Instant;

/// How many of the latest messages a [`Reporter`] keeps.
const MESSAGE_TAIL: usize = 200;

/// What kind of message a [`Message`] is, which decides how `gh-runner ps --watch` shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// A step that restates the config or that the status already shows, such as the runner
    /// kinds at startup.
    Detail,
    /// The session's progress.
    Info,
    /// A problem, which is printed to standard error.
    Error,
}

/// One message of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// The message, one line, without the name of the VM it is about.
    pub text: String,
    /// What kind of message it is.
    pub level: Level,
    /// The VM, and runner, the message is about, if any.
    pub vm: Option<String>,
    /// The seconds since the message, as of the snapshot that carries it.
    pub age_secs: u64,
}

/// A kept message and when it was reported.
#[derive(Debug)]
#[cfg_attr(
    not(any(unix, test)),
    expect(
        dead_code,
        reason = "only the snapshots for `gh-runner ps`, which needs Unix sockets, read the kept messages"
    )
)]
struct Kept {
    message: Message,
    at: Instant,
}

/// Where `gh-runner up` sends its status and its messages.
///
/// It prints each message on one line, to standard output or, for a problem, standard error, a
/// VM's message after the VM's name, and keeps the latest status and the latest 200 messages for
/// `gh-runner ps`.
#[derive(Debug)]
pub struct Reporter {
    /// When the session started, for its uptime.
    #[cfg_attr(
        not(any(unix, test)),
        expect(
            dead_code,
            reason = "only the snapshots for `gh-runner ps`, which needs Unix sockets, read the uptime"
        )
    )]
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
        self.message(text, Level::Info, None);
    }

    /// Reports `text`, a message about a problem.
    pub fn eprint(&self, text: impl Into<String>) {
        self.message(text, Level::Error, None);
    }

    /// Reports `text`, a message of detail, which `gh-runner ps --watch` leaves out.
    pub(crate) fn detail(&self, text: impl Into<String>) {
        self.message(text, Level::Detail, None);
    }

    /// Reports `text`, a message of the progress of the VM named `vm`.
    pub(crate) fn vm_print(&self, vm: &str, text: impl Into<String>) {
        self.message(text, Level::Info, Some(vm));
    }

    /// Reports `text`, a message about a problem of the VM named `vm`.
    pub fn vm_eprint(&self, vm: &str, text: impl Into<String>) {
        self.message(text, Level::Error, Some(vm));
    }

    fn message(&self, text: impl Into<String>, level: Level, vm: Option<&str>) {
        // A message is one line of plain text, also where it quotes a program's output.
        let text = text.into().replace(char::is_control, " ");
        let line = match vm {
            Some(vm) => format!("{vm}: {text}"),
            None => text.clone(),
        };
        // A write that fails, as to a closed pipe or a full disk, loses only its line: a
        // panic here would skip the cleanup of a stop.
        if level == Level::Error {
            writeln!(std::io::stderr(), "{line}").ok();
        } else {
            writeln!(std::io::stdout(), "{line}").ok();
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
                age_secs: 0,
            },
            at: Instant::now(),
        });
    }

    pub(crate) fn publish(&self, status: Status) {
        *self.status.lock() = status;
    }

    /// Returns the latest status and messages, their times as of `now`.
    #[cfg(any(unix, test))]
    pub(crate) fn snapshot(&self, now: Instant) -> crate::status::Snapshot {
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
                age_secs: 0,
            })
        );
    }

    /// A message that quotes a program's output stays on one line and holds no control characters.
    #[test]
    fn a_message_holds_no_control_characters() {
        let reporter = Reporter::new();
        reporter.vm_eprint("gh-runner-a", "ssh failed: a\u{1b}[1mb\u{9b}c\u{d}\u{a}d");

        let messages = reporter.snapshot(Instant::now()).messages;
        assert_eq!(messages[0].text, "ssh failed: a [1mb c  d");
    }
}
