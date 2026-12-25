---
title: How to start runners
description: Start all runners or only some, keep gh-runner running, and follow your jobs as they run.
weight: 3
---

# How to start runners

`gh-runner up` is a single process on your machine. It asks GitHub for work and starts VMs for it;
GitHub never connects to it, so it needs no public address, webhook or GitHub App.

## Start all of them

```bash
gh-runner up
```

`up` prints the configuration files it read, its budgets and the runners it serves, then waits for
jobs. It starts every runner whose provider runs on this host: incus runners on Linux, tart runners
on a Mac. It skips the others and says so, so one configuration can serve both machines.

## Start only some

Name the runners by their labels to start only those:

```bash
gh-runner up ubuntu22-16c-32g win25-16c-32g
```

Or serve only one repository, with the runners whose patterns match it:

```bash
gh-runner up --repo owner/app
```

A runner named on the command line whose provider does not run on this host is an error, not
skipped.

## Keep it running

gh-runner serves jobs only while `up` runs. Run it in a terminal you keep open, in a terminal
multiplexer, or under your service manager. Ctrl-C stops it and deletes what it started; see
[Stopping and cleaning up]({{< ref "stopping.md" >}}).

With systemd, use a service of the user whose `gh` login it takes:

```ini {title="~/.config/systemd/user/gh-runner.service"}
[Unit]
Description=Ephemeral GitHub Actions runners

[Service]
# The path that `command -v gh-runner` prints; %h is your home directory.
ExecStart=%h/.cargo/bin/gh-runner up
# A stop signals gh-runner alone, which then lets the runners end their jobs over their SSH sessions.
KillMode=mixed
# A stop takes about three minutes at most.
TimeoutStopSec=4min
# gh-runner also stops on its own, for example after five minutes without GitHub.
Restart=on-failure
RestartSec=1min

[Install]
WantedBy=default.target
```

```bash
systemctl --user enable --now gh-runner
loginctl enable-linger   # keeps it running while you are logged out
```

`KillMode` and `TimeoutStopSec` matter. By default, systemd signals the SSH sessions too, so the VMs go
before their runners report the end of their jobs, and GitHub shows those jobs as running for about 10
more minutes. It also kills a stop that takes longer than 90 seconds, which leaves VMs behind until the
next start.

## Watch it

`gh-runner ps` prints what `up` is doing: the budgets, the queues, each VM with its phase and job,
and the latest messages.

`gh-runner ps --watch` shows the same as a live dashboard, as on the
[home page]({{< ref "/_index.md" >}}). Select a VM with `↑` `↓` or `j` `k` to see its timeline,
press `Esc` to return to the events, and `q` to close the dashboard; `up` keeps running.

## What you will see

Each job of a runner's label gets its own VM, and `ps` shows the phase it is in:

| Phase         | What it means                                                                         |
| ------------- | ------------------------------------------------------------------------------------- |
| `launching`   | The VM starts from the base image. This takes seconds to minutes, see [the storage pool]({{< ref "storage-pool.md" >}}). |
| `confirming`  | The VM is up, and gh-runner checks that a job of its label is still queued.           |
| `registering` | gh-runner registers a runner in the VM that takes one job.                            |
| `waiting`     | The runner waits for GitHub to hand it a job.                                         |
| `running`     | The job runs; `ps` shows its name.                                                    |
| `removing`    | The VM and its runner are being deleted: its job ended, it was not needed, or its launch failed. |
| `not deleted` | gh-runner could not delete the VM and leaves it until `up` stops, which tries again. It still counts against the budgets; see [Stopping and cleaning up]({{< ref "stopping.md" >}}). |

A new job is usually noticed within about 30 seconds; with many repositories, or close to GitHub's
rate limit, it takes longer. A runner takes the next queued job of its label, which is not always
the one that made gh-runner start it. If no job of its label is left by the time its VM is up, the
VM is deleted without running anything. Every job gets a VM no other job has used, and the VM's disk is deleted with it.

## Budgets

`cpu_budget` and `memory_budget` say what all VMs together may use. They default to everything the
host has; set them lower to keep room for your own work. gh-runner adds up the CPUs and memory of its VMs
as configured, from the moment it decides to start one until the VM is deleted. It does not watch the host's actual load, so a budget behaves
like a fixed reservation.

A runner whose VM could never fit, such as 32 CPUs within a budget of 16, is refused when `up`
starts.

## Runners that wait

Sometimes a job goes to another runner, and a runner is left waiting. A runner that has waited 10
minutes without a job removes itself, unless a job that was queued only since then needs it. When a
job of its label has been queued for 10 minutes too, GitHub does not give it to this runner, for
example because the VM cannot reach GitHub. A new VM then starts for the job, and `up` names the file
with the old runner's output.

## Several machines

`gh-runner up` can run on several machines for the same repositories and labels. Each machine starts
a VM for each queued job, and GitHub gives the job to whichever runner asks first, so the others
wait and remove themselves later. Nothing runs twice, but every machine registers a runner.

`other_runners_grace_secs` lets a machine skip that registration:

```toml
other_runners_grace_secs = 15
```

When its VM is ready to register, the machine first reads the repository's runners. While another
machine's gh-runner has an idle runner of the same label online for each job left, the VM waits, and
it leaves once the job is taken. GitHub gives a queued job to an idle runner within seconds, so a job
still queued after the grace gets this machine's runner anyway, even when the other machine died or
its runner hangs. Each wait costs one more GitHub API request every 5 seconds.

## GitHub's rate limit

gh-runner's checks count against your `gh` login's limit of 5,000 GitHub API requests an hour. When 500
or fewer are left, gh-runner stops checking queues until the limit resets, so it can still register
runners and clean up. Jobs queued meanwhile wait until then.
