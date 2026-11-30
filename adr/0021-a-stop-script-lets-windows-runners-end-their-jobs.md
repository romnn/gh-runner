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

The Windows start script reads its whole input, so it supervises the runner itself.
It turns Ctrl-C on, starts `run.cmd` with `Start-Process -NoNewWindow`, which keeps its output in
the session's log, and turns Ctrl-C off again for itself.
It then waits for the runner, and looks every second for a stop marker, the file `stop-runner` in
the guest user's home directory.
Once the marker exists, it sends Ctrl-C to its console every second until `run.cmd` exits; the
listener and `run.cmd` take it, a listener that `run.cmd` starts again after a retryable error or
an update gets it too, and the listener takes a repeated one as the same request.
It looks for the marker before it starts `run.cmd` too, and exits without starting it when the
marker exists, so a stop that comes while it unpacks the runner is not lost.
At a stop, the runner task creates the marker over a second SSH session, and waits for the
runner's session to end, at most 1 minute, as on Linux and macOS; a runner that ends meanwhile
ends the wait.
The start script reaches the console functions through a type that PowerShell compiles with
`Add-Type`.

## Consequences

In a test, the job ended as cancelled 4 seconds after the stop, GitHub marked it failed and
accepted the deletion of the registration, and `up` exited 8 seconds after the stop.
A marker that cannot be created leaves the runner to the minute's limit and the deletion of
ADR 19.
A job, which runs as the guest's administrator, can keep its runner from ending, and so meets the
same fallback.
A Windows image that forbids `Add-Type`, as PowerShell's constrained language mode does, cannot
start runners.

## References

- [ADR 19](0019-a-stop-lets-runners-end-their-jobs.md)
- `runner_start` and `WINDOWS_STOP_SCRIPT` in `crates/gh-runner-core/src/guest.rs`
- `let_runner_end` in `crates/gh-runner-core/src/runner.rs`
- [Issue #41](https://github.com/romnn/gh-runner/issues/41)
