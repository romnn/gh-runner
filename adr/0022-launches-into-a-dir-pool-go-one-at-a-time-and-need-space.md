# 22. Launches into a dir pool go one at a time and need space

**Status:** accepted · **Date:** 2026-11-30

## Context

incus creates a VM in a `dir` pool by unpacking its image in its image store,
`/var/lib/incus/images`, and converting it into the pool, so one launch briefly writes the image
twice: about 130 GB for `gh-runner/win25`.
`up` launched a VM as soon as the CPU and memory budgets of ADR 5 admitted it, so two or three
Windows runners that started together could fill the filesystem, and take incus and everything
else on it down.
A disk budget in the config would not see the space that images, other VMs and other programs
take.
incus's own pool space counts the blocks reserved for root as free, about 180 GB more than users
may write on this machine.

## Decision

The incus provider creates one VM at a time in a `dir` pool: a launch into one, while incus
creates another VM in such a pool for this `up`, refuses with `LaunchError::NoCapacity`, which now
carries its reason, and the core retries it on a later poll while its job stays queued.
Before it creates the VM, a launch reads the space users may write, with `statvfs`, on the
filesystems of the pool's directory and of the image store, and refuses the same way unless each
has room for two copies of the image's archive and 10 GiB more.
Each filesystem needs both copies, as two directories can share their space without showing it,
as Btrfs subvolumes do.
The launch holds its turn until `incus init` returns, so a VM that hangs while it starts holds up
no other launch.
Copy-on-write pools clone one copy of the image, and launch as before.

## Consequences

Launches into a `dir` pool no longer run in parallel, which they did slower than one after the
other anyway, as they share the disk.
A launch that waits for its turn or for space is retried on every poll, and gives each reason
once until a launch on the provider gets through.
Refusing rather than waiting keeps a launch from starting after a stop began, and from leaving
the record of a VM it never created.
The room needed is an estimate from the archive's size, which an image whose disk unpacks much
larger than its archive can exceed.
The check needs the local daemon, with its state in `/var/lib/incus`: with a remote incus as the
default, or an image it does not list locally, a launch proceeds unchecked.
gh-runner's images carry the `default` profile, so the pool is the one `storage_pool` names or the
`default` profile's root disk pool; a custom image whose own profile puts its disk elsewhere is
checked against the wrong pool.
A running job's writes, other programs, and a second `up` on the same machine can still fill the
disk.

## References

- [ADR 5](0005-budgets-are-fixed-capacities.md)
- `lacking_space` in `crates/gh-runner-incus/src/lib.rs`
- [Issue #46](https://github.com/romnn/gh-runner/issues/46)
