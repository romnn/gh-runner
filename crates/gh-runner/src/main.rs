//! The `gh-runner` binary, which also runs as the GitHub CLI extension `gh runner`.

use std::process::ExitCode;

// musl's own allocator serializes every allocation and holds on to freed memory, which a
// long-running, multithreaded `gh-runner up` feels; the other targets keep their system allocator.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    gh_runner::run()
}
