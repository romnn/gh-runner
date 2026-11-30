# 16. A VM record goes only once its VM is deleted or can no longer appear

**Status:** accepted, its deletion of registrations after the drain superseded by [ADR 17](0017-a-runner-task-owns-its-vm-until-it-is-gone.md) · **Date:** 2026-11-29 · **Supersedes:** the cleanup after the drain and at the next start of [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md)

## Context

A VM record is the only reference gh-runner keeps to a VM it creates.
A launch that a stop cancels at its drain deadline, or that a killed `up` never sees return, can
still create its VM after a deletion found none.
That deletion dropped the record, so the VM was left for good.
The cleanup at startup had no time limit, so a hung provider command or GitHub request kept `up`
from ending, and the VMs of runners a stop cancelled kept running until the next start.

## Decision

A VM record is removed only when its VM was deleted, or when the VM is absent and its creation
can no longer be under way: the launch returned, with either result, in the run that wrote the
record, or was requested more than 24 hours ago.
The record holds the time its launch was requested until the launch returns.
Keeping it after a failed launch would add one record per poll while launches keep failing, as
for a missing image, more than the bounded startup cleanup can check.
The provider's deletion says whether the VM existed.
The record of an absent VM whose launch may still create it stays, does not count as an
undeleted VM, and is looked at again by the next stop and the next start.
A VM that is absent frees its reservation at once, whatever its record says.
An absent VM whose launch was requested more than 24 hours ago is forgotten, and `up` says so.
The limit is long, as wall time also passes while the machine sleeps.
While `up` serves, each runner task deletes its own VM, and only the cleanups at startup and
after the drain, when no runner task runs, judge a record without its task.

The cleanup at startup runs within 2 minutes and until the first interrupt; either ends it, and
`up` reports what is recorded and exits with an error without admitting anything.

After the drain, `up` deletes every recorded VM, those of cancelled runners included, while it
deletes the registrations within the same final minute.
The registrations of cancelled runners still stay for the next start.

## Consequences

A cancelled launch leaves no VM that no record names, so no provider listing is needed.
A late VM is stopped, as the command that starts it never ran, and holds only disk until a
later stop or start deletes it.
An `incus` command that fails while the incus daemon still creates the VM, as on a lost
connection, drops the record, and that VM stays, stopped and never a runner, until deleted by
hand.
A launch that creates its VM more than 24 hours after it was requested, after a cleanup found
none and forgot it, still leaves that VM.
A record of gh-runner 0.1 has no launch time and counts as one whose launch returned: a
creation 0.1 left under way at an upgrade can still leave its VM, and the VMs 0.1 already lost
their records for stay until deleted by hand.
tart reports a VM as absent once its `config.json` is gone, so a `tart delete` killed after it
removed that file and before the VM's disk leaves the disk behind, with no record of it.
A start that cannot finish its cleanup within 2 minutes, as when a provider command hangs,
admits nothing.

## References

- [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md), whose drain this keeps.
- `delete_vm` and `LAUNCH_SETTLE_TIME` in `crates/gh-runner-core/src/runner.rs`, and
  `clean_up_at_start` and `clean_up_after_drain` in `crates/gh-runner-core/src/up.rs`.
- [Issue #20](https://github.com/romnn/gh-runner/issues/20)
