//! `gh-runner image build`: runs one of the recipe scripts embedded in the binary.

use clap::ValueEnum;
use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use gh_runner_core::Config;
use gh_runner_core::config::{HostResources, ProviderKind};
use std::fs::File;
use std::path::Path;
use std::process::Command;

/// A base image gh-runner has a recipe for.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum Recipe {
    /// Ubuntu 22.04 with the software of GitHub's ubuntu-22.04 runners, as the incus image
    /// gh-runner/ubuntu22.
    Ubuntu22,
    /// Windows Server 2025 with the software of GitHub's windows-2025 runners, as the incus image
    /// gh-runner/win25.
    Win25,
    /// macOS Sequoia from Cirrus Labs' runner image, as the tart VM gh-runner-macos-sequoia.
    MacosSequoia,
}

/// A file a recipe's script reads beside it.
struct RecipeFile {
    /// The path relative to the script's directory.
    path: &'static str,
    contents: &'static str,
}

const INCUS_HELPERS: RecipeFile = RecipeFile {
    path: "incus.sh",
    contents: include_str!("../recipes/incus.sh"),
};

impl Recipe {
    fn provider(self) -> ProviderKind {
        match self {
            Self::Ubuntu22 | Self::Win25 => ProviderKind::Incus,
            Self::MacosSequoia => ProviderKind::Tart,
        }
    }

    /// Returns whether the recipe gets the GitHub token of `gh-runner up`: the ubuntu22 build's
    /// downloads look up releases through GitHub's API, which answers only 60 requests an hour
    /// without a token.
    fn needs_github_token(self) -> bool {
        matches!(self, Self::Ubuntu22)
    }

    fn script(self) -> &'static str {
        match self {
            Self::Ubuntu22 => include_str!("../recipes/ubuntu22.sh"),
            Self::Win25 => include_str!("../recipes/win25.sh"),
            Self::MacosSequoia => include_str!("../recipes/macos-sequoia.sh"),
        }
    }

    fn files(self) -> &'static [RecipeFile] {
        match self {
            Self::Ubuntu22 => &[
                INCUS_HELPERS,
                RecipeFile {
                    path: "ubuntu22/ssh.pkr.hcl",
                    contents: include_str!("../recipes/ubuntu22/ssh.pkr.hcl"),
                },
                RecipeFile {
                    path: "ubuntu22/build.ubuntu-22_04.pkr.hcl.patch",
                    contents: include_str!("../recipes/ubuntu22/build.ubuntu-22_04.pkr.hcl.patch"),
                },
                RecipeFile {
                    path: "ubuntu22/install.sh.patch",
                    contents: include_str!("../recipes/ubuntu22/install.sh.patch"),
                },
            ],
            Self::Win25 => &[
                INCUS_HELPERS,
                RecipeFile {
                    path: "win25/autounattend.xml",
                    contents: include_str!("../recipes/win25/autounattend.xml"),
                },
                RecipeFile {
                    path: "win25/firstlogon.ps1",
                    contents: include_str!("../recipes/win25/firstlogon.ps1"),
                },
                RecipeFile {
                    path: "win25/ssh.pkr.hcl",
                    contents: include_str!("../recipes/win25/ssh.pkr.hcl"),
                },
                RecipeFile {
                    path: "win25/build.windows-2025.pkr.hcl.patch",
                    contents: include_str!("../recipes/win25/build.windows-2025.pkr.hcl.patch"),
                },
            ],
            Self::MacosSequoia => &[],
        }
    }
}

/// Builds the base image of `recipe` into the storage pool or tart home the config at
/// `config_path` names.
///
/// The recipe works in `images/<recipe>` in the data directory, which holds what it downloads,
/// and gh-runner holds a lock there until the recipe's script and every command it started
/// have ended.
pub(crate) fn build(recipe: Recipe, config_path: &Path) -> eyre::Result<()> {
    let name = recipe
        .to_possible_value()
        .ok_or_eyre("the recipe has no name")?;
    let config = Config::load(config_path, HostResources::detect()?)?;
    let data_directory = gh_runner_core::data_directory()?;
    let key = gh_runner_core::ssh_key(&data_directory)?;
    let work = data_directory.join("images").join(name.get_name());
    std::fs::create_dir_all(&work)
        .wrap_err_with(|| format!("failed to create {}", work.display()))?;
    let _lock = lock(&work, name.get_name())?;

    // Write the script and its files
    let recipe_directory = work.join("recipe");
    let script = recipe_directory.join("build.sh");
    write(&script, recipe.script())?;
    for file in recipe.files() {
        write(&recipe_directory.join(file.path), file.contents)?;
    }

    let mut command = Command::new("bash");
    command
        .arg(&script)
        .env("GH_RUNNER_KEY", &key)
        .env("GH_RUNNER_WORK", &work);
    if let Some(location) = config.location(recipe.provider()) {
        let variable = match recipe.provider() {
            ProviderKind::Incus => "GH_RUNNER_STORAGE_POOL",
            ProviderKind::Tart => "TART_HOME",
        };
        command.env(variable, location);
    }
    run(command, name.get_name(), recipe.needs_github_token())
}

/// Takes the lock that keeps a second build of the same recipe from deleting this build's VM and
/// files; it lasts as long as the returned file is open.
fn lock(work: &Path, name: &str) -> eyre::Result<File> {
    let path = work.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .wrap_err_with(|| format!("failed to open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(eyre::eyre!(
            "another `gh-runner image build {name}` is running (it holds {})",
            path.display()
        )),
        Err(std::fs::TryLockError::Error(err)) => {
            Err(err).wrap_err_with(|| format!("failed to lock {}", path.display()))
        }
    }
}

fn write(path: &Path, contents: &str) -> eyre::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(path, contents).wrap_err_with(|| format!("failed to write {}", path.display()))
}

/// How often to check whether the commands a recipe's script started have exited after it.
#[cfg(unix)]
const GROUP_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Runs the recipe's script to its end, with the token of `gh-runner up` in
/// `GH_RUNNER_GITHUB_TOKEN` when `github_token` says so.
///
/// The script runs in its own process group, which holds every command it starts.
/// gh-runner passes an interrupt or termination on to the whole group, so the script and its
/// build stop together, and keeps waiting, and holding the lock, until every process in the
/// group has exited.
#[cfg(unix)]
fn run(mut command: Command, name: &str, github_token: bool) -> eyre::Result<()> {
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
        if kill("-0", group).await {
            eprintln!("waiting for the commands of the {name} recipe to exit");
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
#[cfg(unix)]
async fn kill(signal: &str, group: u32) -> bool {
    let result = tokio::process::Command::new("kill")
        .args([signal, "--", &format!("-{group}")])
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    match result {
        Ok(status) => status.success(),
        Err(err) => {
            eprintln!("failed to run kill {signal} -- -{group}: {err}");
            false
        }
    }
}

#[cfg(not(unix))]
fn run(_command: Command, _name: &str, _github_token: bool) -> eyre::Result<()> {
    eyre::bail!("image recipes run on Linux and macOS")
}

#[cfg(all(test, unix))]
mod tests {
    use super::run;
    use color_eyre::eyre;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// A command the script leaves running keeps the build waiting, and so holding its lock,
    /// after the script itself has exited.
    #[test]
    fn the_build_waits_for_commands_that_outlive_the_script() -> eyre::Result<()> {
        let mut command = Command::new("bash");
        command.args(["-c", "sleep 1 &"]);
        let started = Instant::now();
        run(command, "test", false)?;
        assert!(started.elapsed() >= Duration::from_secs(1));
        Ok(())
    }
}
