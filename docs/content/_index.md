---
title: gh-runner
intro:
  lead: Self-hosted GitHub Actions runners, **one fresh VM per job**, on a machine of your own.
  hosts: Ubuntu 22.04 and Windows Server 2025 runners on a Linux host with incus, macOS 15 runners on an Apple Silicon Mac with tart, built from the same templates as GitHub's own runners.
  install:
    - via: Homebrew
      command: brew install --cask romnn/tap/gh-runner
    - via: Cargo
      command: cargo install --locked gh-runner
  screenshot:
    light: screenshots/hero-light.png
    dark: screenshots/hero.png
    alt: The gh-runner dashboard with its CPU and memory budgets, the queue, the VMs and one VM's timeline.
    caption: "`gh-runner ps --watch` while one VM runs its job and three more jobs wait."
---

## How it works

1. `gh-runner up` reads the jobs your repositories have queued for its runners' labels.
2. For each job it starts a VM from the base image, within the CPU and memory budgets you give it,
   and registers a runner in it that takes exactly that one job.
3. When the job ends, the VM and the runner are deleted. Ctrl-C stops gh-runner and deletes what it
   started.

## Get started

Install [incus](https://linuxcontainers.org/incus/) on Linux or [tart](https://tart.run) on a Mac,
and log in with `gh auth login`, whose token gh-runner uses; `GH_TOKEN` works too. Then build a base
image once, which takes one to several hours:

{{< command "gh-runner image build ubuntu22" >}}

Describe a runner in `gh-runner.toml`, in the directory you start gh-runner from:

```toml {title="gh-runner.toml"}
[[runners]]
repositories = ["owner/app"]
provider = "incus"
image = "gh-runner/ubuntu22"
cpus = 32
memory = "64GiB"
```

Start it, and keep it running:

{{< command "gh-runner up" >}}

A workflow then runs a job on it by its label, which gh-runner derives from the image, the CPUs and
the memory:

```yaml {title=".github/workflows/build.yaml"}
jobs:
  build:
    runs-on: ubuntu22-32c-64g
```

The [README](https://github.com/romnn/gh-runner#configuration) lists every configuration key, and
the [guides]({{< ref "/docs" >}}) cover building your own image and setting up incus's storage.
