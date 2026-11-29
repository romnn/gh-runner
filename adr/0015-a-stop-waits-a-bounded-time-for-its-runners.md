# 15. A stop waits a bounded time for its runners and leaves the rest to the next start

**Status:** accepted, its cleanup after the drain and at the next start superseded by [ADR 16](0016-a-vm-record-goes-only-with-proof-its-vm-is-gone.md), and its deletion of registrations after a stop by [ADR 17](0017-a-runner-task-owns-its-vm-until-it-is-gone.md) · **Date:** 2026-11-29 · **Supersedes:** the shutdown guarantee of [ADR 4](0004-one-job-per-fresh-vm.md)

## Context

ADR 4 promised that stopping gh-runner deletes its VMs and their runner registrations.
Some steps of a runner must not be cut short by a stop: its VM's launch, its registration
request and its VM's deletion, as their results could appear after the cleanup looked for them.
A provider command can hang, such as an `incus` command that never returns, and the stop then
waited for it without end; only a second interrupt ended `up`.
A VM and a registration that a stop leaves are in the cleanup records, which the next start
works through.

## Decision

The first interrupt, or a stop for the safety rule of ADR 13, ends admission at once while `up`
serves runners: it drops the demand read in flight, denies the runners' questions, and tries once
more to delete each VM whose deletion failed.
The runner tasks and these deletions then get 2 minutes from the stop to end.
A runner task still running after them is cancelled, and `up` says how many were.
Its VM and registration records stay, and the status shows its VM as not deleted.

Then `up` tries for up to 1 more minute to delete the remaining registrations, except those of
the cancelled runners, whose VMs may still run.
It ends as soon as no other registration is left.
`up` reports each VM and registration still recorded, and exits with an error when one is.

The next start deletes every recorded VM, then tries to delete every recorded registration, also
when its VM's deletion failed.
A VM it cannot delete keeps `up` from admitting runners.

A second interrupt exits `up` at once, as ADR 12 decided.

## Consequences

Once `up` serves runners, the first interrupt ends it within about 3 minutes of waiting, also
when a provider command hangs; output that blocks, as ADR 12 describes, can still delay it.
A cancelled runner's VM, and its runner, may keep running with its registration until the next
start deletes them.
The cleanup at startup has no time limit, and a VM creation cancelled at the drain deadline can
still create its VM after the next start found none and dropped its record; issue #20 tracks
both.

## References

- [ADR 4](0004-one-job-per-fresh-vm.md), whose fresh VM per job this keeps.
- [ADR 12](0012-up-serves-its-status-to-a-viewer.md), which decides how signals stop `up`.
- [ADR 13](0013-runners-serve-public-repositories-only-by-id.md), whose safety rule stops `up` as
  an interrupt does.
- `admit`, `Admitter::abandon`, `resolve_registrations` and `delete_leftovers` in
  `crates/gh-runner-core/src/up.rs`.
- [Issue #20](https://github.com/romnn/gh-runner/issues/20), the bound for the startup cleanup and
  the VMs a cancelled creation leaves.
