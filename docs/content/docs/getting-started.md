---
title: Getting started
description: From an empty machine to a workflow job running in a fresh VM, on Linux with incus or on a Mac with tart.
weight: 1
---

# Getting started

This guide takes a machine from nothing to a workflow job that runs in a fresh VM. It needs
administrator access to the repositories the runners serve, and an hour or more for the first base
image.

## 1. Install the provider

{{< tabs group="host" >}}
{{< tab name="linux" label="Linux" >}}
[incus](https://linuxcontainers.org/incus/) runs the Ubuntu and Windows VMs. Install it from your
distribution or the incus packages, and let your user manage it:

```bash
sudo usermod -aG incus-admin "$USER"   # then log in again
incus admin init --minimal
```

The `dir` storage pool `--minimal` creates works, but copies the whole base image for every VM,
which takes minutes; [a copy-on-write pool]({{< ref "storage-pool.md" >}}) starts VMs in seconds.

The image recipes build with [packer](https://developer.hashicorp.com/packer), and `win25` also
needs `xorriso`.
{{< /tab >}}
{{< tab name="mac" label="Mac" >}}
[tart](https://tart.run) runs the macOS VMs on an Apple Silicon Mac:

```bash
brew install cirruslabs/cli/tart
```

Apple's virtualization runs at most two macOS VMs at a time, so a Mac serves at most two jobs at
once.
{{< /tab >}}
{{< /tabs >}}

## 2. Install gh-runner and log in

{{< tabs group="install" >}}
{{< tab name="brew" label="Homebrew" >}}
```bash
brew install --cask romnn/tap/gh-runner
```
{{< /tab >}}
{{< tab name="cargo" label="Cargo" >}}
```bash
cargo install --locked gh-runner
```
{{< /tab >}}
{{< /tabs >}}

gh-runner uses the token of your `gh` login, or `GH_TOKEN` where `gh` is not installed:

```bash
gh auth login
```

It serves only repositories that login administers.

## 3. Build a base image

Every VM boots from a base image. Build one once:

{{< tabs group="host" >}}
{{< tab name="linux" label="Linux" >}}
```bash
gh-runner image build ubuntu22   # or win25 for Windows Server 2025
```
{{< /tab >}}
{{< tab name="mac" label="Mac" >}}
```bash
gh-runner image build macos-sequoia
```
{{< /tab >}}
{{< /tabs >}}

The build runs GitHub's own runner image templates and takes one to several hours, and tens of
gigabytes of disk. `gh-runner image ls` lists what it built:

```text
$ gh-runner image ls
IMAGE               SIZE     CREATED
gh-runner/ubuntu22  27.9 GB  2026-11-28
```

## 4. Describe the runners

A runner describes one kind of VM and the repositories it serves. Put it in
`~/.config/gh-runner/gh-runner.toml` for the whole machine, or in a `gh-runner.toml` in the
directory you start gh-runner from; [Configuration]({{< ref "configuration.md" >}}) shows how the
two layer.

```toml {title="gh-runner.toml"}
# What all VMs together may use; the default is all of the host's.
cpu_budget = 32
memory_budget = "64GiB"

[[runners]]
repositories = ["owner/app"]
provider = "incus"
image = "gh-runner/ubuntu22"
cpus = 16
memory = "32GiB"
```

The runner's label is the image name, its CPUs and its memory: `ubuntu22-16c-32g`.

## 5. Start gh-runner

```bash
gh-runner up
```

It reads the queued jobs of the repositories its runners serve, starts a VM for each job, and
deletes it when the job ends. Keep it running; Ctrl-C stops it and deletes what it started.

## 6. Run a job on it

A workflow asks for the runner by its label, alone, without `self-hosted`:

```yaml {title=".github/workflows/build.yaml"}
jobs:
  build:
    runs-on: ubuntu22-16c-32g
    steps:
      - uses: actions/checkout@v7
      - run: make
```

Push it, and watch the VM start, register, run the job and go away:

```bash
gh-runner ps --watch
```

A job for a label no running gh-runner serves waits in GitHub's queue until one starts.
