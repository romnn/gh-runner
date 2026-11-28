//! The command line shared by the `pitstop` and `gh-runner` binaries.
//!
//! `gh-runner` is the same command line packaged as a GitHub CLI extension, so `gh runner up`
//! and `pitstop up` do the same thing.

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::process::ExitCode;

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
    Up,
}

/// Parses the process arguments and runs the requested command.
///
/// `bin_name` is how the user invoked the command line, such as `pitstop` or `gh runner`.
/// Usage and error messages show it, so they match what the user typed.
///
/// Returns [`ExitCode::FAILURE`] when the command fails.
/// Invalid arguments, `--help` and `--version` exit the process from within clap.
pub fn run(bin_name: &str) -> ExitCode {
    let matches = Cli::command().bin_name(bin_name).get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());

    match cli.command {
        Command::Up => {
            eprintln!("error: `{bin_name} up` is not implemented yet");
            ExitCode::FAILURE
        }
    }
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
