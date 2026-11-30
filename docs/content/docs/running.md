---
title: How up runs
description: How gh-runner finds queued jobs, fits VMs into its budgets, runs one job per VM, retires idle runners, and shows all of it.
weight: 3
---

# How up runs

`gh-runner up` is one process that watches GitHub and the host and starts and deletes VMs. Nothing
of it runs inside GitHub: it asks GitHub, and GitHub never calls it.

## Finding queued jobs

gh-runner polls. It lists the repositories of the `gh` login at startup and every 30 seconds, and
reads each served repository's queued jobs every 30 seconds, every 5 seconds while one of its
runners waits to register. A job counts for a runner when its `runs-on` is that runner's label.

Polling needs no webhook, public address or GitHub App, at the price of up to 30 seconds before a
new job is seen. Requests revalidate with ETags where they can, so an unchanged queue costs little
of the rate limit.

## Budgets

`cpu_budget` and `memory_budget` are what all VMs together may use; the default is all of the
host's. gh-runner starts a VM only while the configured CPUs and memory of all its running VMs,
plus the new one, fit both budgets. It does not measure live load: a budget is a fixed capacity, so
the desktop or other work on the machine keeps what the budgets leave.

A job whose VM does not fit waits, and starts when an earlier VM is deleted. A runner whose VM can
never fit, such as 32 CPUs with a budget of 16, fails at startup.

## The life of a VM

For each queued job of a runner's label, within the budgets:

1. **Launch.** gh-runner creates a VM from the runner's base image, with the runner's CPUs, memory
   and disk, and waits until it accepts an SSH login.
2. **Confirm.** It checks that the job is still queued, and that the repository is still the one it
   served and still allowed, in one read. Another runner may have taken the job meanwhile; then
   this VM is deleted without registering.
3. **Register.** It registers a just-in-time runner in the repository, which takes exactly one job
   and cannot be reused.
4. **Run.** GitHub gives the runner a job of its label. gh-runner follows it until it ends.
5. **Delete.** It deletes the VM and the runner's registration. A failed deletion is tried again
   every 30 seconds until the VM is gone.

Every job gets a VM no earlier job has touched, and its disk is deleted with it.

## Idle runners

A runner that has waited 10 minutes without a job asks to retire. It retires only while the other
waiting runners of its label still cover the queued jobs, so a job that waits for a runner keeps
one. A single idle runner stays as long as a job of its label is queued.

## The rate limit

Each read counts against the `gh` login's GitHub API rate limit, 5,000 requests an hour. gh-runner
stops reading queues while 500 or fewer are left, until the limit resets, so listing repositories,
registering runners and cleaning up keep that reserve. A read that would have to wait for a rate
limit is dropped and made again later, so no decision rests on an outdated count.

## Watching it

`gh-runner ps` prints what the running `up` is doing: its budgets, the queues, every VM with its
phase and job, and the latest messages. `gh-runner ps --watch` follows it in a dashboard:

- the budgets, with the CPUs and memory in use and the rate limit left;
- the queued and running jobs per label;
- one row per VM, with its repository, label, age and phase;
- the events, or, with a VM selected, that VM's timeline from launch to its job.

`↑` `↓` or `j` `k` select a VM, `Esc` returns to the events, and `q` quits the dashboard and leaves
`up` running.
