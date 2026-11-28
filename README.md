<h1 align="center">gh-runner</h1>

<p align="center">
  Offload GitHub Actions jobs that are too heavy or too costly for hosted runners to your own
  machine, each in a fresh VM.<br>
  No billed minutes, no 6-hour job limit, no runner tokens to manage.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#example">Example</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="#limits">Limits</a>
</p>

<p align="center">
  <a href="https://github.com/romnn/gh-runner/actions/workflows/build.yaml"><img alt="build status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/build.yaml?branch=main&label=build"></a>
  <a href="https://github.com/romnn/gh-runner/actions/workflows/test.yaml"><img alt="test status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/test.yaml?branch=main&label=test"></a>
  <a href="https://deps.rs/repo/github/romnn/gh-runner"><img alt="dependency status" src="https://deps.rs/repo/github/romnn/gh-runner/status.svg"></a>
</p>

**Good for**

- jobs that need more CPUs, memory or disk than GitHub's standard runners
- jobs that run longer than the 6 hours GitHub-hosted runners allow, up to 5 days
- Linux, Windows and macOS jobs, as many at a time as the machine's CPUs and memory allow

**Not for**

- public repositories, which gh-runner refuses
- a shared runner service or a fleet of machines: it runs on one machine, while `gh-runner up` runs
- GPU jobs: the VMs have no GPU
- a quick try: the first base image takes one to several hours to build

## Install

```bash
brew install --cask romnn/tap/gh-runner
gh extension install romnn/gh-runner    # also available as `gh runner`
cargo install gh-runner
```

## Example

A build needs 32 CPUs and 64 GiB of memory, more than GitHub's standard runners have.

Build a base image once:

```bash
gh-runner image build ubuntu22
```

Describe the runner in `gh-runner.toml`:

```toml
[[runners]]
repositories = ["owner/*"]
provider = "incus"
image = "gh-runner/ubuntu22"
cpus = 32
memory = "64GiB"
```

Request it in the workflow by its label:

```yaml
jobs:
  build:
    runs-on: ubuntu22-32c-64g
```

Start gh-runner and keep it running. Each queued job gets a new VM, deleted when the job ends.
Ctrl-C stops gh-runner and removes what it started.

```console
$ gh-runner up
runs-on: ubuntu22-32c-64g  (incus image gh-runner/ubuntu22, 32 CPUs, 64GiB memory)
serving owner/app, runs-on: ubuntu22-32c-64g
waiting for queued jobs; press Ctrl-C to stop
gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: launched at 10.144.119.184
gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: registered in owner/app as runner 13
gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: job started
gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: job finished
gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: VM deleted
gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: runner registration deleted
```

## Configuration

```toml
cpu_budget = 48              # default: all CPUs
memory_budget = "96GiB"      # default: all memory

[incus]
storage_pool = "gh-runner"   # default: incus's default pool

[tart]
home = "/Volumes/SSD/tart"   # default: tart's own home

[[runners]]
repositories = ["owner/*"]   # "*", "owner/*" or "owner/repo"
provider = "incus"           # "incus" or "tart"
image = "gh-runner/ubuntu22" # "gh-runner/win25" for Windows
name = "ubuntu22"            # default: from the image name
cpus = 32
memory = "64GiB"
disk = "300GiB"              # incus only

[[runners]]
repositories = ["owner/app"]
provider = "tart"
image = "gh-runner-macos-sequoia"
cpus = 4
memory = "8GiB"
```

- The label is `<name>-<cpus>c-<memory>g`, used alone in `runs-on`, without `self-hosted`.
- `*` means every repository the `gh` login administers, `owner/*` those of one user or
  organization. New repositories are picked up while gh-runner runs.
- VMs run side by side while their CPUs and memory fit the budgets.

## Limits

- Linux and Windows VMs need a Linux host with incus. macOS VMs need a Mac with tart, which runs at
  most two at a time.
- Base images take tens of gigabytes each; `ubuntu22` is about 27 GB.
- gh-runner stops when a repository it serves turns public, since a pull request from a fork could
  then run code on the machine.

<details>
<summary>Using other images</summary>

An image works when it authorizes gh-runner's SSH key, `id_ed25519.pub` in
`~/.local/state/gh-runner` on Linux or `~/Library/Application Support/gh-runner` on macOS, for
`runner` on Linux, `Administrator` on Windows or `admin` on macOS, and accepts no SSH passwords.
Linux and macOS guests need `sh` and `tar`; Windows guests need the OpenSSH server, PowerShell
and, as an incus image, the property `os=Windows`.

</details>
