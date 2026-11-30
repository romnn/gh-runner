//! The `gh-runner` command line.
//!
//! The same binary runs as the GitHub CLI extension `gh runner`, so `gh runner up` and
//! `gh-runner up` do the same thing.

use clap::{Parser, Subcommand};
use color_eyre::eyre::{self, WrapErr as _};
use gh_runner_core::config::{ConfigFiles, HostResources, ProviderKind, RepositoryName, Sources};
use gh_runner_core::{Providers, Reporter, Selection};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

#[cfg(unix)]
mod dashboard;
mod image;
#[cfg(unix)]
mod ps;

/// Runs ephemeral self-hosted GitHub Actions runners on one machine.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start runners for queued jobs and run until stopped.
    Up {
        /// The runners to start, by label [default: every runner that runs on this host]
        #[arg(value_name = "RUNNER")]
        runners: Vec<String>,
        /// Start only the runners that serve this repository, and serve only it.
        #[arg(long, value_name = "OWNER/NAME")]
        repo: Option<RepositoryName>,
        /// The config file to read instead of discovering them.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Show what the running `gh-runner up` is doing.
    Ps {
        /// Show it in a dashboard that follows it until `q` or Ctrl-C.
        #[arg(long)]
        watch: bool,
    },
    /// Build and list base images.
    Image {
        #[command(subcommand)]
        command: ImageCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ImageCommand {
    /// Build a base image on this machine from one of gh-runner's recipes; this takes hours.
    Build {
        /// The recipe.
        recipe: image::Recipe,
        /// The config file to read instead of discovering them, for the storage pool or tart
        /// home the image goes to.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// List the base images this machine's recipes built.
    Ls {
        /// The config file to read instead of discovering them, for the tart home on a Mac.
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

/// Parses the process arguments and runs the requested command.
///
/// Returns [`ExitCode::FAILURE`] when the command fails.
/// Invalid arguments, `--help` and `--version` exit the process from within clap.
pub fn run() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Command::Up {
            runners,
            repo,
            config,
        } => up(&runners, repo, config),
        #[cfg(unix)]
        Command::Ps { watch: false } => ps::print(),
        #[cfg(unix)]
        Command::Ps { watch: true } => ps::watch(),
        #[cfg(not(unix))]
        Command::Ps { .. } => Err(eyre::eyre!(
            "`gh-runner ps` needs Unix sockets, which this system does not have"
        )),
        Command::Image {
            command: ImageCommand::Build { recipe, config },
        } => sources(config).and_then(|sources| image::build(recipe, sources)),
        Command::Image {
            command: ImageCommand::Ls { config },
        } => sources(config).and_then(image::list),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // A terminal that hung up takes no more output, which must not panic.
            writeln!(std::io::stderr(), "error: {err:#}").ok();
            ExitCode::FAILURE
        }
    }
}

/// Returns the config files to read: the one `config` names, or else those discovery looks
/// for from the working directory.
fn sources(config: Option<PathBuf>) -> eyre::Result<Sources> {
    if let Some(path) = config {
        return Ok(Sources::File(path));
    }
    let working_directory =
        std::env::current_dir().wrap_err("failed to read the working directory")?;
    Ok(Sources::discover(&working_directory))
}

fn up(
    runners: &[String],
    repo: Option<RepositoryName>,
    config: Option<PathBuf>,
) -> eyre::Result<()> {
    let reporter = Arc::new(Reporter::new());
    let files = ConfigFiles::read(sources(config)?)?;
    for path in files.paths() {
        reporter.print(format!("config: {}", path.display()));
    }
    let config = files.config(&HostResources::detect()?)?;
    let selection = Selection::new(config, runners, repo, ProviderKind::runs_here)?;
    let config = selection.config();
    reporter.print(format!(
        "budgets: {} CPUs, {} memory",
        config.cpu_budget, config.memory_budget
    ));
    // The locations of the providers this run starts VMs with
    for provider in [ProviderKind::Incus, ProviderKind::Tart] {
        if !selection.kinds().any(|kind| kind.provider == provider) {
            continue;
        }
        let (name, default) = match provider {
            ProviderKind::Incus => ("incus storage pool", "incus's default"),
            ProviderKind::Tart => ("tart home", "tart's default"),
        };
        let location = config.location(provider).unwrap_or(default);
        reporter.print(format!("{name}: {location}"));
    }

    // The pool's name, if runners of this run launch incus VMs, to check its driver
    let incus_pool = selection
        .kinds()
        .any(|kind| kind.provider == ProviderKind::Incus)
        .then(|| config.location(ProviderKind::Incus).map(str::to_owned));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")?;
    runtime.block_on(async {
        // Only a hint: a pool incus cannot describe fails the first launch with its own error.
        if let Some(pool) = incus_pool
            && let Ok(driver) = gh_runner_incus::pool_driver(pool.as_deref()).await
            && driver == "dir"
        {
            reporter.print(
                "the incus storage pool uses the dir driver, which copies the whole image for every VM; \
                 a copy-on-write pool clones it in seconds: https://romnn.github.io/gh-runner/docs/storage-pool/",
            );
        }
        let providers = Providers {
            incus: Box::new(gh_runner_incus::Incus),
            tart: Box::new(gh_runner_tart::Tart::new(Arc::clone(&reporter))),
        };
        gh_runner_core::up(
            selection,
            providers,
            std::env::var("GH_TOKEN").ok(),
            reporter,
        )
        .await?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    /// Checks the clap definition for conflicts that clap only reports at runtime.
    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
