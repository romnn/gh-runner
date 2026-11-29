# 16. `up` finds its VMs by owner in every location it used, and one reconciliation deletes the leftovers

**Status:** accepted · **Date:** 2026-11-29 · **Supersedes:** the cleanup of leftover VMs in [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md), and how [ADR 4](0004-one-job-per-fresh-vm.md) and [ADR 12](0012-up-serves-its-status-to-a-viewer.md) find the VMs left behind

## Context

`up` found its leftover VMs only through records written before each launch.
A VM whose creation was still under way when `up` stopped could appear after the next start
looked for it, found nothing and dropped the record: an `incus init` runs in its own process
group, so it outlives a second interrupt, and the drain deadline of ADR 15 cancels launches the
same way.
That VM then ran until someone deleted it by hand.
Settling every creation, down to incus server operations and the exit of a `tart clone`, would
close the gap, but at the price of refusing admission until an operator steps in, for a race
that rarely happens on a machine that runs jobs now and then.
The cleanup at startup also had no time limit, and the first interrupt did not end it.
Several users and machines can share an incus remote or project, and a host's name can change
or be cut out of a VM name, so neither the name nor the host identifies a VM as this
installation's.

## Decision

Each installation has an owner id, six random lowercase letters and digits in the file `owner`
of the data directory, created by the first start and kept across restarts and host renames.
Every VM name is `gh-runner-<host>-<label>-<owner><nonce>`, with a new random nonce of six
characters, so names stay unique across launches.
incus marks each VM at `incus init` with `user.gh-runner` set to its own name in the
instance's own config, so a profile cannot mark an instance and a copy under another name is
not marked.
tart has no such mark, so in tart's home the name shape alone makes a VM this installation's,
which leaves the base images, their `gh-runner-build-*` VMs and the user's own VMs out.

A location is the place one listing covers, resolved exactly: for incus, the default remote
and its current project, written `<remote>:<project>`, and every incus command names that
remote and project, while the configured storage pool only decides where `incus init` puts a
disk; for tart, the absolute path of its home.
`up` finds the location of each provider of the runner kinds it starts once, when it starts,
and records it before it launches anything; a provider that cannot say keeps `up` from
starting.
A location stays recorded: an empty listing does not remove it, as a creation still under way
can fill it later.
A provider lists the VMs of an owner in one location, stopped ones included, and fails when it
cannot list all of them, as when the incus server or project is unreachable, or tart's home or
its `vms` directory is missing, as on a disk that is not mounted.
tart lists only its local VMs, and no pulled image.
A provider checks the owner again right before it deletes a VM.

Reconciliation is the one way leftovers are deleted: a pass lists every recorded location at
once, each until the pass's deadline, and deletes the VMs of each location as soon as its
listing returns, all of them at once, so a location or a VM that hangs holds up no other.
It deletes each VM listed that no running runner task tracks.
A runner task deletes its own VM when its runner is done, as before, and the name is protected
from its admission, before the VM can exist, until its task has ended, the task's own deletion
included.
A pass decides what to delete in a location once its listing returned, from the tasks the
admission loop runs then.
A task that ended without deleting its VM keeps its reservation until a pass deletes the VM, or
lists the VM's location in full and does not find it there; a pass that found the VM while
its task still ran, and so left it alone, shows nothing about it.
A tart VM whose deletion failed, and that a listing of its home no longer shows, gives back
its slot of the two tart runs at once.
A deletion that a deadline cuts short is stopped, incus's included, and the next pass repeats
it.
The cleanup at startup and the final cleanup of a stop each run such a pass; no other path
retries a deletion.

The startup cleanup deletes the VMs the records of gh-runner 0.1 name, by name where they say,
then runs a pass beside the deletion of the recorded registrations, all within 2 minutes; the
first interrupt ends it.
Admission starts only after the pass deleted every VM it listed, and the registrations were
dealt with: a VM listed and not deleted, the 2 minutes running out on the registrations, and an
interrupt each stop `up` with an error, and the records keep everything not known to be
deleted.
A location that cannot be listed is reported, by this pass and every later one, and does not
keep `up` from starting.

While `up` serves, a pass starts 5 minutes after the previous one ended, on a timer of its own,
so neither the GitHub listing nor the rate limit holds it back, and may take 5 minutes itself.
The admission loop polls it beside everything else, so a hung provider call delays neither the
safety rule nor an interrupt.
A stop drops the pass in flight and starts no other.
Once the drain has joined or cancelled the runner tasks, every VM is eligible, and a final pass
runs beside the deletion of the registrations within the existing final minute; the
registrations of the cancelled runners stay for the next start.

The status shows a VM outside admission once a cleanup listed it and could not delete it, and
a VM whose task ended without deleting it keeps its row, as not deleted, with its reservation.
The registration records and their cleanup stay as they were.

## Consequences

A VM whose creation finishes after a pass is deleted by the next pass of this or a later `up`.
One that appears after `up` has stopped for good runs until the next start, and may hold disk
and memory until then; it cannot register a runner on its own, as a runner registers only once
`up` sends the VM its just-in-time configuration.
Changing the configured pool or tart home, or switching incus's default remote or project, does
not lose a VM, as every recorded location is listed again.
A location that is gone for good is reported by every pass until it is removed from
`records.json`.
A listing proves absence only for the place the location names now: an incus remote alias
pointed at another server, or another tart store mounted at the same path, lists that place
instead, and a VM left in the earlier one is not found.
The owner id and the nonce are about 31 bits each: two installations that share an incus
project could draw the same owner and take each other's VMs as their own, and two launches of
one installation could draw the same name, whose second launch fails and whose cleanup could
delete the first one's VM; both are unlikely, and the first matters only for a shared project.
Deleting the `owner` file disowns the VMs of the earlier owner; they then have to be deleted by
hand.
VMs of gh-runner 0.1 that no record names carry no owner and are not found.
Each pass runs one `incus list` per incus location, or one `tart list` per tart home, at once.

## References

- [ADR 4](0004-one-job-per-fresh-vm.md), whose fresh VM per job this keeps.
- [ADR 9](0009-the-config-says-where-vms-live.md), whose locations a launch resolves.
- [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md), whose drain and final minute
  this keeps.
- `Owner`, `Location` and `Provider::inventory` in `crates/gh-runner-core/src/provider.rs`.
- `sweep` in `crates/gh-runner-core/src/sweep.rs`, and `clean_up_at_start`,
  `Admitter::pass_ended` and `clean_up_at_stop` in `crates/gh-runner-core/src/up.rs`.
- [Issue #20](https://github.com/romnn/gh-runner/issues/20).
