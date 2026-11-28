//! The `gh-runner` command line.
//!
//! The same binary runs as the GitHub CLI extension `gh runner`, so `gh runner up` and
//! `gh-runner up` do the same thing.

use clap::{Parser, Subcommand};
use color_eyre::eyre::{self, WrapErr as _};
use gh_runner_core::config::HostResources;
use gh_runner_core::{Config, Providers};
use std::path::PathBuf;
use std::process::ExitCode;

mod image;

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
    /// Build base images.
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
}

/// Parses the process arguments and runs the requested command.
///
/// Returns [`ExitCode::FAILURE`] when the command fails.
/// Invalid arguments, `--help` and `--version` exit the process from within clap.
pub fn run() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Command::Up { config } => up(&config),
        Command::Image {
            command: ImageCommand::Build { recipe, config },
        } => image::build(recipe, &config),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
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
        let token = gh_runner_core::github::token(std::env::var("GH_TOKEN").ok()).await?;
        let providers = Providers {
            incus: Box::new(gh_runner_incus::Incus),
            tart: Box::new(gh_runner_tart::Tart::default()),
        };
        gh_runner_core::up(config, providers, token).await?;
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
