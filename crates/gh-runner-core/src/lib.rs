//! The provider-independent core of gh-runner: the configuration, the CPU and memory budgets, the
//! scheduling of queued jobs, and the provider abstraction.
//!
//! A provider creates and deletes the VMs that run jobs.
//! Each provider lives in a crate of its own, such as `gh-runner-incus`, and depends on this one.
//!
//! [`up`] runs `gh-runner up` for a [`Selection`] of the config's runner kinds: it polls GitHub
//! for queued jobs, admits a runner for each job that fits the budgets, launches its VM through
//! a [`Provider`], registers it as a just-in-time runner over SSH, and deletes the VM and the
//! registration when the job ends.
//! It sends its [`status::Status`] and its messages to a [`Reporter`], and on Unix serves them
//! to `gh-runner ps`.

mod admission;
pub mod config;
mod demand;
pub mod github;
mod guest;
mod package;
pub mod provider;
#[cfg(unix)]
pub mod ps;
mod records;
mod report;
mod runner;
mod scope;
pub mod selection;
mod ssh;
pub mod status;
mod sweep;
mod up;

pub use config::Config;
pub use provider::Provider;
pub use records::{RecordsError, data_directory};
pub use report::{Level, Message, Reporter};
pub use runner::Providers;
pub use selection::Selection;
pub use ssh::{SshError, ssh_key};
pub use up::{UpError, up};

/// Formats `err` with its sources, as `error: source: source`, for messages that keep going.
pub(crate) fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
