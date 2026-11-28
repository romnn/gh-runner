//! The `gh-runner` binary, which also runs as the GitHub CLI extension `gh runner`.

use std::process::ExitCode;

fn main() -> ExitCode {
    gh_runner::run()
}
