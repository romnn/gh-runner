# 22. Launches into a dir pool wait for each other and for space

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

The incus provider launches one VM at a time into a `dir` pool: a launch waits for the one before
it until that one's VM runs.
Before it creates the VM, it reads the space users may write, with `statvfs`, on the filesystems
of the pool's directory and of the image store, and requires one copy of the image's archive on
each, or two when one filesystem holds both, and 10 GiB to spare.
A launch that lacks the space refuses with `LaunchError::NoCapacity`, which now carries the reason,
and the core retries it on a later poll, while its job stays queued.
Copy-on-write pools clone one copy of the image, and launch as before.

## Consequences

Launches into a `dir` pool no longer run in parallel, which they did slower than one after the
other anyway, as they share the disk.
A launch that does not fit prints why on every poll until space frees up.
The check needs a local daemon in `/var/lib/incus`: with a remote incus, or an image it does not
list locally, a launch proceeds unchecked.
A running job's writes, other programs, and a second `up` on the same machine can still fill the
disk.

## References

- [ADR 5](0005-budgets-are-fixed-capacities.md)
- `lacking_space` in `crates/gh-runner-incus/src/lib.rs`
- [Issue #46](https://github.com/romnn/gh-runner/issues/46)
