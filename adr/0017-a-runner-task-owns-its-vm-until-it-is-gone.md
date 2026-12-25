# 17. A runner task owns its VM until the VM is gone, and from a stop on `up` alone deletes registrations

**Status:** accepted · **Date:** 2026-11-29 · **Supersedes:** the deletion of registrations after a stop of [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md) and [ADR 16](0016-a-vm-record-goes-only-with-proof-its-vm-is-gone.md)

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
Once a stop began, a registration had two owners, the runner task and the cleanup after the
drain, which skipped the registrations of the runners the drain cancelled, as their VMs might
still run.
Whether a task had ended then decided whether a registration that GitHub would delete was
deleted, and in that cleanup one request that GitHub left waiting held up all the others.

## Decision

A runner task owns its VM from the write of the VM's record until the VM is gone.
A failed deletion is tried again 30 seconds after the failed try, and once more as soon as a
stop began.
While `up` serves, the task tries to delete the runner's registration, if one is recorded,
after each try at the VM.
The next try at the VM does not wait for that deletion, which a GitHub rate limit can delay
for minutes; it is cut short, and its record stays for a later try.
The try after the VM is gone can fail too, as GitHub counts a runner busy for about 10 minutes
after its VM died.
While `up` serves, the task therefore tries again every 5 minutes until the record is gone, after
it released the reservation.
A registration that an earlier run left, and that the cleanup at the start could not delete, gets
the same loop.
More frequent tries could use up GitHub's rate limit, as a registration request that GitHub left
unanswered stays recorded for a day.

From the moment a stop begins, `up` alone deletes registrations.
The runner tasks stop their registration work then, and only finish their VM work.
From the stop on, each recorded registration gets a loop of its own, which tries to delete it
every 5 seconds until its record is gone, so a request that GitHub leaves waiting holds up no
other.
`up` polls these loops alongside the drain and through the minute of cleanup after it, gives a
registration recorded meanwhile a loop too, and is done once no registration is recorded.
Each try keeps the rules for one registration: a deletion GitHub confirms drops the record, a
404 drops it only once its VM's record is gone, as GitHub also answers 404 for a repository the
`gh` login no longer sees, and a request GitHub does not yet list by name stays recorded.
The registrations of cancelled runners are tried like any other: GitHub refuses to delete a
runner that runs a job, and one it deletes takes no new job, while the VM's record stays for
the cleanup.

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
A stop deletes every registration GitHub accepts to delete within the bounds of ADR 15, those of
cancelled runners included, and a safety stop deletes the registrations in the repository that
caused it without waiting for the drain.
A registration that is left is reported, and the next start tries it again.

## References

- [ADR 13](0013-runners-serve-public-repositories-only-by-id.md), whose safety rule reads the
  reservations.
- [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md), whose drain bounds the tries.
- [ADR 16](0016-a-vm-record-goes-only-with-proof-its-vm-is-gone.md), whose `delete_vm` each try
  uses.
- `run`, `remove` and `resolve_until_gone` in `crates/gh-runner-core/src/runner.rs`, `Admission::held` in
  `crates/gh-runner-core/src/admission.rs`, and `Runners::task_ended`,
  `retry_leftover_registrations` and `clean_up_from_stop` in `crates/gh-runner-core/src/up.rs`.
