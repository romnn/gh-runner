//! Runs a recipe's script on Unix, where its process group holds every command it starts.

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use std::process::Command;

/// How often to check whether the commands a recipe's script started have exited after it.
const GROUP_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Runs the recipe's script to its end, with the token of `gh-runner up` in
/// `GH_RUNNER_GITHUB_TOKEN` when `github_token` says so.
///
/// The script runs in its own process group, which holds every command it starts.
/// gh-runner passes an interrupt or termination on to the whole group, so the script and its
/// build stop together, and keeps waiting, and holding the lock, until every process in the
/// group has exited.
pub(super) fn run(mut command: Command, name: &str, github_token: bool) -> eyre::Result<()> {
    use std::io::Write as _;
    use std::os::unix::process::CommandExt as _;
    use tokio::signal::unix::{SignalKind, signal};

    // A process outside the terminal's foreground group stops when it reads from the
    // terminal, and the script needs no input.
    command.process_group(0).stdin(std::process::Stdio::null());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")?;
    let status = runtime.block_on(async {
        if github_token {
            let token = gh_runner_core::github::token(std::env::var("GH_TOKEN").ok()).await?;
            command.env("GH_RUNNER_GITHUB_TOKEN", token);
        }
        // Listening for these signals replaces their default action, which would end gh-runner
        // and release the lock while the script still runs.
        // In a group of its own the script no longer gets the terminal's interrupt itself.
        let mut interrupts =
            signal(SignalKind::interrupt()).wrap_err("failed to listen for interrupts")?;
        let mut terminations =
            signal(SignalKind::terminate()).wrap_err("failed to listen for terminations")?;
        let mut child = tokio::process::Command::from(command)
            .spawn()
            .wrap_err("failed to run bash")?;
        // The group's id is the script's process id, and stays in use while any process of
        // the group is alive.
        let group = child.id().ok_or_eyre("bash exited before it started")?;
        let status = loop {
            let signal = tokio::select! {
                status = child.wait() => break status.wrap_err("failed to wait for bash")?,
                _ = interrupts.recv() => "-INT",
                _ = terminations.recv() => "-TERM",
            };
            kill(signal, group).await;
        };
        // A command the script started can outlive it, such as a build VM's tool that has
        // not stopped yet, and a second build must not start beside it.
        // A failed write must not panic and skip the wait below.
        if kill("-0", group).await {
            writeln!(
                std::io::stderr(),
                "waiting for the commands of the {name} recipe to exit"
            )
            .ok();
        }
        while kill("-0", group).await {
            let signal = tokio::select! {
                () = tokio::time::sleep(GROUP_CHECK_INTERVAL) => continue,
                _ = interrupts.recv() => "-INT",
                _ = terminations.recv() => "-TERM",
            };
            kill(signal, group).await;
        }
        eyre::Ok(status)
    })?;
    if status.success() {
        Ok(())
    } else {
        eyre::bail!("the {name} recipe failed with {status}")
    }
}

/// Sends `signal`, an option of `kill` such as `-TERM`, to every process in the process group
/// `group`, and returns whether one received it; `-0` only checks that one exists.
async fn kill(signal: &str, group: u32) -> bool {
    use std::io::Write as _;

    let result = tokio::process::Command::new("kill")
        .args([signal, "--", &format!("-{group}")])
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    match result {
        Ok(status) => status.success(),
        Err(err) => {
            writeln!(
                std::io::stderr(),
                "failed to run kill {signal} -- -{group}: {err}"
            )
            .ok();
            false
        }
    }
}
