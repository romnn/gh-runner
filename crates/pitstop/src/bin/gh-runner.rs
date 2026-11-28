//! The `gh-runner` binary, which the GitHub CLI runs for `gh runner`.

use std::process::ExitCode;

fn main() -> ExitCode {
    pitstop::run("gh runner")
}
