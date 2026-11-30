# 21. A stop script lets Windows runners end their jobs

**Status:** accepted · **Date:** 2026-11-30 · **Supersedes:** the exception for Windows guests of
[ADR 19](0019-a-stop-lets-runners-end-their-jobs.md)

## Context

ADR 19 lets Linux and macOS runners end their jobs at a stop by closing their session's input.
Windows guests kept their VMs deleted at once, so GitHub kept the job running and the runner busy
for about 10 minutes, and `up` exited with the registration left.
The runner's listener on Windows ends its job on a console Ctrl-C, but in a test on
`gh-runner/win25`:

- the guest's OpenSSH server never passed the end of a session's input on, not even after the
  client was gone, so the input cannot ask anything;
- a session starts with Ctrl-C turned off, which every process it starts inherits, so the runner
  ignored a Ctrl-C sent to its console;
- a process started with Ctrl-C turned back on took it, and `run.cmd` then exited without
  restarting the runner, as the listener exits with 0 or 1.

## Decision

The Windows start script turns Ctrl-C on, starts `run.cmd` with `Start-Process -NoNewWindow`, which
keeps its output in the session's log, turns Ctrl-C off again, and waits for it.
At a stop, the runner task runs a stop script over a second SSH session: it attaches to the
listener's console and sends Ctrl-C, which the listener and `run.cmd` take and the session's shell
ignores.
The task then waits for the runner's session to end, at most 1 minute, as on Linux and macOS.
Both scripts reach the console functions through a type that PowerShell compiles with `Add-Type`.

## Consequences

In a test, the job ended as cancelled 6 seconds after the stop, GitHub marked it failed and
accepted the deletion of the registration, and `up` exited 13 seconds after the stop.
A stop script that fails, or that finds no listener, as between the wrapper's restarts of it,
leaves the runner to the minute's limit and the deletion of ADR 19.
A job, which runs as the guest's administrator, can keep its runner from ending, and so meets the
same fallback.

## References

- [ADR 19](0019-a-stop-lets-runners-end-their-jobs.md)
- `runner_start` and `windows_stop_script` in `crates/gh-runner-core/src/guest.rs`
- `let_runner_end` in `crates/gh-runner-core/src/runner.rs`
- [Issue #41](https://github.com/romnn/gh-runner/issues/41)
