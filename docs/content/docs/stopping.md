---
title: Stopping and cleaning up
description: What Ctrl-C does, how long a stop takes at most, and how the next start deletes what a stop left behind.
weight: 4
---

# Stopping and cleaning up

gh-runner keeps a record of every VM and runner registration it creates, written before it creates
them, so it always knows what to delete, even after a crash.

## Ctrl-C

The first Ctrl-C, or SIGTERM, stops `up`:

1. It admits nothing more: no new VM starts, and no waiting runner registers.
2. It deletes the runner registrations from GitHub, from the stop on, so a waiting runner takes no
   job. GitHub refuses to delete the registration of a runner that runs a job; gh-runner tries
   again every 5 seconds, and it goes once the runner's VM is gone.
3. Each runner's VM is deleted. A job that runs is cancelled with its VM.
4. Two minutes after the stop, a VM deletion still under way is cancelled, and `up` spends at most
   one more minute deleting the VMs and registrations left.

A stop therefore takes at most about three minutes. `up` then reports each VM and registration it
could not delete, and exits with an error when one is left.

A second Ctrl-C exits at once and leaves the cleanup to the next start.

## The next start

`gh-runner up` first deletes what an earlier run left: every recorded VM, then every recorded
registration. A VM it cannot delete keeps it from starting runners, and the cleanup gives up after
two minutes, or at Ctrl-C, without admitting anything. Run `up` again once the cause is fixed, such
as an incus daemon that was down.

A VM whose creation was cut short, by a crash or a stop during its launch, may appear after the
fact; its record stays for a day, and the next start that finds the VM deletes it.

## Stops gh-runner makes on its own

`up` stops by itself, and cleans up as on Ctrl-C, when serving on would be unsafe:

- a repository it serves turned public, and its runner does not list the repository's id;
- a complete listing no longer shows a repository that has runners, or shows it no longer eligible;
- no listing of the repositories has succeeded for five minutes while runners exist.

See [Public repositories]({{< ref "public-repositories.md" >}}) for why.
