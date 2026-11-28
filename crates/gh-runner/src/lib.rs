//! The `gh-runner` command line.
//!
//! The same binary runs as the GitHub CLI extension `gh runner`, so `gh runner up` and
//! `gh-runner up` do the same thing.

use clap::{Parser, Subcommand};
use color_eyre::eyre::{self, WrapErr as _};
use gh_runner_core::config::HostResources;
use gh_runner_core::{Config, Providers, Reporter};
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
        /// The config file.
        #[arg(long, default_value = "gh-runner.toml")]
        config: PathBuf,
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
        /// The config file, which names the storage pool or tart home the image goes to.
        #[arg(long, default_value = "gh-runner.toml")]
        config: PathBuf,
    },
    /// List the base images this machine's recipes built.
    Ls {
        /// The config file, which names the tart home on a Mac [default: gh-runner.toml if it
        /// exists]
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
        Command::Up { config } => up(&config),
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
        } => image::build(recipe, &config),
        Command::Image {
            command: ImageCommand::Ls { config },
        } => image::list(config.as_deref()),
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

fn up(config_path: &std::path::Path) -> eyre::Result<()> {
    let host = HostResources::detect()?;
    let config = Config::load(config_path, host)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")?;
    runtime.block_on(async {
        let reporter = Arc::new(Reporter::new());
        let providers = Providers {
            incus: Box::new(gh_runner_incus::Incus),
            tart: Box::new(gh_runner_tart::Tart::new(Arc::clone(&reporter))),
        };
        gh_runner_core::up(config, providers, std::env::var("GH_TOKEN").ok(), reporter).await?;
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
