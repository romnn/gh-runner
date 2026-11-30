# 19. A stop lets runners end their jobs before their VMs go

**Status:** accepted, its exception for Windows guests superseded by [ADR 21](0021-a-stop-script-lets-windows-runners-end-their-jobs.md) · **Date:** 2026-11-30

## Context

At a stop, each runner task deleted its VM at once, while the GitHub runner in it still held its
job.
The runner never reported the job's end, so GitHub kept the job in progress and the runner busy for
about 10 minutes, and refused to delete the registration of a busy runner during `up`'s cleanup.
`up` then exited with an error and the registrations recorded.
A runner sent an interrupt ends its job and reports it, within about 15 seconds in a test on macOS.
A terminal's Ctrl-C also reached the `ssh` sessions that run the runners, as they shared `up`'s
process group.

## Decision

`ssh` runs in a process group of its own, so only gh-runner ends a runner's session.
On Linux and macOS guests, the session runs a small `bash` supervisor.
It reads the runner's config from the first line of the session's input, starts the upstream
wrapper with `RUNNER_MANUALLY_TRAP_SIG` set and with job control on, and sends the wrapper a TERM
once the input ends.
The wrapper forwards it to the runner as an interrupt.
At an interrupt of `up`, each runner task closes its session's input and waits for the session to
end, at most 1 minute, before it deletes the VM; ADR 15's two minutes of drain cover the wait and
the deletion.
This holds for waiting runners too, as a job can reach one just before the stop.
A stop for the safety rule of ADR 13 deletes VMs at once and cuts short a wait already under way:
the stop is a level that only rises, from serving to an interrupt to the safety rule.
Windows guests keep deleting their VMs at once, as PowerShell over SSH cannot send the runner a
console control event.

## Consequences

A stop with jobs running takes up to a minute longer.
A runner that ends in time reports its job's end, so GitHub ends the job as failed at once rather
than after 10 minutes, and accepts the deletion of its registration.
The supervisor holds the stop handle in its own memory, so a job cannot redirect it by changing a
file.
If `up` exits without closing the input, the session's end closes it, which also asks the runner
to stop, while the VM still runs.
A runner that does not end within the minute, or that loses its connection to GitHub, is deleted
with its VM as before, and GitHub may keep its registration busy until it fails the job.
A stop in the moment the upstream wrapper starts its runner, before the wrapper knows the runner's
process, does not reach the runner, which then meets the same fallback.

## References

- [ADR 13](0013-runners-serve-public-repositories-only-by-id.md)
- [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md)
- [ADR 17](0017-a-runner-task-owns-its-vm-until-it-is-gone.md)
- `SUPERVISOR` in `crates/gh-runner-core/src/guest.rs`
- `let_runner_end` in `crates/gh-runner-core/src/runner.rs`
- [Issue #35](https://github.com/romnn/gh-runner/issues/35)
