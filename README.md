<h1 align="center">gh-runner</h1>

<p align="center">
  Self-hosted GitHub Actions runners, one fresh VM per job.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#providers">Providers</a> ·
  <a href="#example">Example</a> ·
  <a href="#configuration">Configuration</a>
</p>

<p align="center">
  <a href="https://github.com/romnn/gh-runner/actions/workflows/build.yaml"><img alt="build status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/build.yaml?branch=main&label=build"></a>
  <a href="https://github.com/romnn/gh-runner/actions/workflows/test.yaml"><img alt="test status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/test.yaml?branch=main&label=test"></a>
  <a href="https://deps.rs/repo/github/romnn/gh-runner"><img alt="dependency status" src="https://deps.rs/repo/github/romnn/gh-runner/status.svg"></a>
</p>

Offload heavy or costly GitHub Actions jobs to your own machine. No hosted-runner minutes, no
6-hour job limit, no runner tokens to manage.

**Good for**

- jobs that need more CPUs, memory or disk than GitHub's standard runners
- jobs that run for hours, up to the 5 days GitHub allows self-hosted jobs
- Linux, Windows and macOS jobs

**Not for**

- runners at scale across machines and clouds, which [GARM](https://github.com/cloudbase/garm)
  is for
- GPU jobs: the VMs have no GPU

## Install

Pick one:

```bash
# As a GitHub CLI extension, run as `gh runner`
gh extension install romnn/gh-runner

# With Homebrew
brew install --cask romnn/tap/gh-runner

# From source, which compiles it and takes a few minutes
cargo install --locked gh-runner
```

It needs the `gh` login, or `GH_TOKEN`, and one of the [providers](#providers).

## Providers

A provider backend starts and deletes the VMs, and an image recipe builds the base image they boot from.

| Image recipe                                                                                              | Runners             | Provider                                    | Host              | Based on                                                                         |
| --------------------------------------------------------------------------------------------------------- | ------------------- | ------------------------------------------- | ----------------- | -------------------------------------------------------------------------------- |
| [`ubuntu22`](https://github.com/romnn/gh-runner/blob/main/crates/gh-runner/recipes/ubuntu22.sh)           | Ubuntu 22.04        | [incus](https://linuxcontainers.org/incus/) | Linux             | [GitHub's runner images](https://github.com/actions/runner-images)               |
| [`win25`](https://github.com/romnn/gh-runner/blob/main/crates/gh-runner/recipes/win25.sh)                 | Windows Server 2025 | [incus](https://linuxcontainers.org/incus/) | Linux             | [GitHub's runner images](https://github.com/actions/runner-images)               |
| [`macos-sequoia`](https://github.com/romnn/gh-runner/blob/main/crates/gh-runner/recipes/macos-sequoia.sh) | macOS 15            | [tart](https://tart.run)                    | Apple Silicon Mac | [Cirrus Labs' runner image](https://github.com/cirruslabs/macos-image-templates) |

- The incus recipes build with [packer](https://developer.hashicorp.com/packer); `win25` also
  needs `xorriso`.
- tart runs at most two macOS VMs at a time, a limit of Apple's virtualization.

## Example

A build needs 32 CPUs and 64 GiB of memory, more than GitHub's standard runners have.

1. Build a base image once, which takes one to several hours and tens of gigabytes:

   ```bash
   gh-runner image build ubuntu22
   ```

2. Describe the runner in `./gh-runner.toml`, in the directory you start gh-runner from:

   ```toml
   [[runners]]
   repositories = ["owner/*"]
   provider = "incus"
   image = "gh-runner/ubuntu22"
   cpus = 32
   memory = "64GiB"
   ```

3. Request it in the workflow by its label:

   ```yaml
   jobs:
     build:
       runs-on: ubuntu22-32c-64g
   ```

4. Start gh-runner and keep it running. Each queued job gets a new VM, deleted when the job ends;
   Ctrl-C stops gh-runner and removes what it started.

   ```text
   $ gh-runner up
   serving owner/app, runs-on: ubuntu22-32c-64g
   waiting for queued jobs; press Ctrl-C to stop
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: launched at 10.144.119.184
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: job started
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: job finished
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: VM deleted
   ```

## Configuration

gh-runner reads `./gh-runner.toml`, or the file `--config <path>` names:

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

<details>
<summary>Using other images</summary>

An image works when it authorizes gh-runner's SSH key, `id_ed25519.pub` in
`~/.local/state/gh-runner` on Linux or `~/Library/Application Support/gh-runner` on macOS, for
`runner` on Linux, `Administrator` on Windows or `admin` on macOS, and accepts no SSH passwords.
Linux and macOS guests need `sh` and `tar`; Windows guests need the OpenSSH server, PowerShell
and, as an incus image, the property `os=Windows`.

</details>
