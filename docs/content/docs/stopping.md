---
title: Stopping and cleaning up
description: What Ctrl-C does, how long a stop takes at most, and how the next start deletes what a stop left behind.
weight: 4
---

# Stopping and cleaning up

gh-runner writes down every VM and runner registration before it creates them, so it knows what to
delete even after a crash.

## Ctrl-C

The first Ctrl-C, or SIGTERM, stops `up`:

1. It starts no new VMs. A VM or a registration already under way may still finish; it is deleted
   with the rest.
2. It deletes the runner registrations from GitHub. A waiting runner can still pick up a job in the
   moment before its registration is gone. GitHub refuses to delete the registration of a runner
   that runs a job; gh-runner tries again every few seconds until the runner's VM is gone.
3. It asks every runner to end its job, and waits up to a minute for it. A runner asked to stop
   cancels its job, which GitHub marks failed, and reports that it ended, so GitHub accepts the
   deletion of its registration.
4. It deletes every runner's VM. For a runner that did not end within the minute, the job loses
   its runner, and GitHub marks it failed after about 10 minutes.
5. Runners get two minutes from the stop to finish deleting their VMs. After that, `up` spends at
   most one more minute deleting the VMs and registrations left.

Once `up` serves runners, a stop therefore takes at most about three minutes. `up` then reports each VM and registration it
could not delete, and exits with an error when one is left.

A second Ctrl-C exits at once and leaves the cleanup to the next start.

## The next start

`gh-runner up` first deletes what an earlier run left: its VMs, then its runner registrations. A VM
it cannot delete keeps it from starting runners, and the cleanup gives up after two minutes, or at
Ctrl-C, without starting any. Run `up` again once the cause is fixed, such
as an incus daemon that was down. A registration that GitHub refuses to delete, as it can still count
the runner busy for about 10 minutes, does not hold `up` up: it tries again while it serves.

A VM whose creation was cut short, by a crash or a stop during its launch, may still appear
afterwards; any start that finds it deletes it. One that has not appeared a day after its launch is
forgotten.

Rarely, a VM can be left without gh-runner knowing about it, such as when incus reports a launch
as failed but still creates the VM. `incus list` shows it by its `gh-runner-` name, and you delete
it with `incus delete --force <name>`.

## Stops gh-runner makes on its own

`up` stops by itself, and deletes its VMs at once without waiting for their jobs, when serving
on would be unsafe:

- a repository it serves turned public, and its runner does not list the repository's id;
- a repository that has runners is gone from the repositories the `gh` login administers, or a
  runner may no longer serve it;
- gh-runner has not been able to list your repositories for five minutes while runners, or
  registrations it has yet to delete, exist.

See [Public repositories]({{< ref "public-repositories.md" >}}) for why.
