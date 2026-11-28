//! The [`Reporter`], through which `gh-runner up` prints every message of its session and
//! keeps its [`Status`] and latest messages for `gh-runner ps`.

use crate::status::Status;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// How many of the latest messages a [`Reporter`] keeps.
const MESSAGE_TAIL: usize = 200;

/// One message of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// The message, one line.
    pub text: String,
    /// Whether it reports a problem, which is printed to standard error.
    pub error: bool,
}

/// Where `gh-runner up` sends its status and its messages.
///
/// It prints each message, to standard output or, for a problem, standard error, and keeps the
/// latest status and the latest 200 messages for `gh-runner ps`.
#[derive(Debug, Default)]
pub struct Reporter {
    status: Mutex<Status>,
    messages: Mutex<VecDeque<Message>>,
}

impl Reporter {
    /// Returns a reporter that has printed nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reports `text`, a message of the session's progress.
    pub fn print(&self, text: impl Into<String>) {
        self.message(text.into(), false);
    }

    /// Reports `text`, a message about a problem.
    pub fn eprint(&self, text: impl Into<String>) {
        self.message(text.into(), true);
    }

    fn message(&self, text: String, error: bool) {
        if error {
            eprintln!("{text}");
        } else {
            println!("{text}");
        }
        let mut messages = self.messages.lock();
        if messages.len() == MESSAGE_TAIL {
            messages.pop_front();
        }
        messages.push_back(Message { text, error });
    }

    pub(crate) fn publish(&self, status: Status) {
        *self.status.lock() = status;
    }

    /// Returns the latest status and messages, their times as of `now`.
    #[cfg(any(unix, test))]
    pub(crate) fn snapshot(&self, now: tokio::time::Instant) -> crate::status::Snapshot {
        let messages = self.messages.lock().iter().cloned().collect();
        self.status.lock().snapshot(messages, now)
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> Status {
        self.status.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{MESSAGE_TAIL, Message, Reporter};
    use tokio::time::Instant;

    /// The tail keeps the latest messages, oldest first.
    #[test]
    fn keeps_the_latest_messages() {
        let reporter = Reporter::new();
        for number in 0..=MESSAGE_TAIL {
            reporter.print(format!("message {number}"));
        }
        reporter.eprint("a problem");

        let messages = reporter.snapshot(Instant::now()).messages;
        assert_eq!(messages.len(), MESSAGE_TAIL);
        assert_eq!(messages[0].text, "message 2");
        assert_eq!(
            messages.last(),
            Some(&Message {
                text: "a problem".to_owned(),
                error: true,
            })
        );
    }
}
