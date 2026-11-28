# gh-runner

gh-runner is the simplest way to run a few GitHub Actions jobs on your own machine.
It is for a single developer who wants some jobs on a specific self-hosted runner, at low
concurrency.
It is not for production: there is no cluster, no autoscaling, no load balancing, and nothing
persistent.
`gh-runner up` reads a local config file, runs each queued job in a fresh VM and deletes the VM
afterwards.
After Ctrl-C, every VM and runner registration is gone.
A job that was running fails once GitHub notices its runner is gone, and GitHub refuses to delete
that runner until then; the next `gh-runner up` deletes it.

## Install

```bash
brew install --cask romnn/tap/gh-runner
gh extension install romnn/gh-runner    # runs as `gh runner`
cargo install gh-runner
```

## Setup

1. Write `gh-runner.toml` in the directory you run gh-runner from, as in the example below.
2. Build a base image: `gh-runner image build ubuntu22` or `win25` for the incus images
   `gh-runner/ubuntu22` and `gh-runner/win25` on Linux, or `macos-sequoia` for the tart VM
   `gh-runner-macos-sequoia` on a Mac.
   A build takes hours and tens of gigabytes, and puts the image where `gh-runner.toml` says.
   The incus recipes need packer, patch, git and curl, and `win25` also xorriso.
   `ubuntu22` also needs the GitHub token of step 4, for GitHub's API while it provisions.
3. Select a runner in a workflow by its label, `<name>-<cpus>c-<memory in GiB>g`:
   `runs-on: ubuntu22-32c-16g`.
   The label stands alone: gh-runner's runners carry no `self-hosted` label, so
   `runs-on: [self-hosted, ubuntu22-32c-16g]` never runs on them.
4. Run `gh-runner up`.
   It takes its GitHub token from `gh auth token`, or from `GH_TOKEN`.

gh-runner logs into each VM over SSH with a key in its data directory, `~/.local/state/gh-runner`
on Linux and `~/Library/Application Support/gh-runner` on macOS.
An image of your own works too when it authorizes `id_ed25519.pub` from there for `runner` on
Linux, `Administrator` on Windows, and `admin` on macOS, and accepts no SSH passwords.
Linux and macOS guests need `sh` and `tar`, Windows guests the OpenSSH server and PowerShell, and
an incus image of Windows the property `os=Windows`.

## Configuration

```toml
cpu_budget = 48              # optional, default: this machine's logical CPUs
memory_budget = "64GiB"      # optional, default: this machine's physical memory

[incus]
# Optional, default: incus's default pool. The pool must exist, for example from
# `incus storage create gh-runner dir source=/mnt/ssd/gh-runner`.
storage_pool = "gh-runner"

[tart]
home = "/Volumes/SSD/tart"   # optional, default: tart's own home

[[runners]]
repositories = ["owner/*"]   # "*", "owner/*" or "owner/repo"
provider = "incus"           # "incus" or "tart"
image = "gh-runner/ubuntu22" # an incus image alias, or a tart VM or image
name = "ubuntu22"            # optional, default: the image name's last part, without tag
cpus = 32
memory = "16GiB"
disk = "300GiB"              # optional, incus only: grows the root disk

[[runners]]
repositories = ["owner/app", "other-owner/*"]
provider = "tart"
image = "gh-runner-macos-sequoia"
name = "macos-sequoia"
cpus = 4
memory = "8GiB"
```

A runner's `repositories` choose among the repositories the `gh` login can see and administer:
`*` means all of them, `owner/*` those of one user or organization, and `owner/repo` exactly one,
which must exist, be private and be administered by the login.
Names compare without regard to case, and gh-runner reads the list of repositories again every
30 seconds, so a new repository that matches gets runners without a restart.

VMs run together only while their CPUs and memory fit both budgets, and tart runs at most two.
Sizes take `GiB`, `MiB`, `GB` and `MB`, and unknown keys are errors.
Using incus needs membership in the `incus-admin` group.

## Security

Use gh-runner with private repositories only.
Anyone who can open a pull request on a public repository could run code on your machine, so
gh-runner serves private repositories only and skips public ones that a wildcard matches.
When a repository it serves or has runners for turns public, or one named exactly is public,
`gh-runner up` stops and cleans up as on Ctrl-C.
It does the same when a repository with runners is no longer private or administered by the
`gh` login, and when it cannot list the repositories for 5 minutes while runners exist.
