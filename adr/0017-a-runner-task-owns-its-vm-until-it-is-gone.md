# 17. A runner task owns its VM until the VM is gone, and only its report of that frees the reservation

**Status:** accepted · **Date:** 2026-11-29

## Context

A runner's reservation holds its CPUs, its memory and a slot on its route, and the safety rule
of [ADR 13](0013-runners-serve-public-repositories-only-by-id.md) needs to know every repository
a runner may still run for.
A VM's deletion can fail, as while the provider is briefly unavailable, and the VM may then
still run its runner.
When the runner task ended after one failed try and the admission loop retried in tasks of its
own, the VM was named by nothing the safety rule read between the tries, and the listing was
checked before each retry started, so a repository that turned public or left the listing
while such a VM ran did not stop `up`.
The reservation was then freed in three places: by the runner's event, by its task's result,
and by a retry that found no record.

## Decision

A runner task owns its VM from the write of the VM's record until the VM is gone.
A failed deletion is tried again 30 seconds after the failed try, and once more as soon as a
stop began.
After each try at the VM, the task tries to delete the runner's registration, if one is
recorded.
The next try at the VM does not wait for that deletion, which a GitHub rate limit can delay
for minutes; it is cut short, and its record stays for a later try.
The deletion after the last try, the one that finds the VM gone or the one after a stop, runs
to its end, which the drain bounds.

The task sends `Event::VmGone` once its VM is deleted or absent, and at once when it launched
none, as when a stop came first or the VM's record could not be written.
That event is the only release of a reservation.
The safety rule holds the repository of every reservation and of every registration record,
so a VM whose deletion failed keeps its repository held, and its CPUs and memory reserved,
while its task tries again.

A runner task that panics sends nothing more.
Its reservation stays until `up` ends, as its VM may be there, and counts as not deleted: it
keeps its budget and its repository held, but covers no queued job, so another runner can start
for it.
The cleanup after the drain deletes its VM.

The drain of [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md) bounds the tries
after a stop: a task still trying at the drain deadline is cancelled like any other, and its
records stay for the cleanup after the drain and the next start.

## Consequences

A provider that recovers gets the next try at a VM within 30 seconds, whatever GitHub's rate
limit does meanwhile.
A VM whose deletion keeps failing holds its CPUs, memory and repository until `up` stops, and
`up` stops when that repository turns public without consent or leaves the listing, or when no
listing completes for 5 minutes.
The last try of ADR 15 and the deletions of ADR 16 while `up` serves are each runner task's
own, so no other task ever deletes a VM a runner task owns.
The VM of a runner task that panicked is not tried again until the cleanup after the drain.

## References

- [ADR 13](0013-runners-serve-public-repositories-only-by-id.md), whose safety rule reads the
  reservations.
- [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md), whose drain bounds the tries.
- [ADR 16](0016-a-vm-record-goes-only-with-proof-its-vm-is-gone.md), whose `delete_vm` each try
  uses.
- `run` and `remove` in `crates/gh-runner-core/src/runner.rs`, `Admission::held` in
  `crates/gh-runner-core/src/admission.rs`, and `Admitter::task_ended` in
  `crates/gh-runner-core/src/up.rs`.
