## gh-runner

[<img alt="build status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/build.yaml?branch=main&label=build">](https://github.com/romnn/gh-runner/actions/workflows/build.yaml)
[<img alt="test status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/test.yaml?branch=main&label=test">](https://github.com/romnn/gh-runner/actions/workflows/test.yaml)
[![dependency status](https://deps.rs/repo/github/romnn/gh-runner/status.svg)](https://deps.rs/repo/github/romnn/gh-runner)
[<img alt="docs.rs" src="https://img.shields.io/docsrs/gh-runner/latest?label=docs.rs">](https://docs.rs/gh-runner)
[<img alt="crates.io" src="https://img.shields.io/crates/v/gh-runner">](https://crates.io/crates/gh-runner)

Run the GitHub Actions jobs of your private repositories in fresh VMs on your own machine.

Your release build takes five hours on GitHub's 2-vCPU runners and runs out of disk, while your
workstation has 48 threads sitting idle. Start `gh-runner up`, set `runs-on: ubuntu22-32c-16g`,
and the job runs in a new VM on your machine in a fraction of the time. Press Ctrl-C when you are
done.

| gh-runner is                                          | gh-runner is not                 |
| ----------------------------------------------------- | -------------------------------- |
| for one developer and a few jobs at a time            | for teams or production          |
| one command in a terminal, stopped with Ctrl-C        | a service, daemon or cluster     |
| a fresh VM for every job, deleted afterwards          | a pool of long-lived runners     |
| Linux and Windows VMs with incus, macOS VMs with tart | autoscaling or load balancing    |
| a config file and your existing `gh` login            | tokens, webhooks or a GitHub App |

## Install

```bash
brew install --cask romnn/tap/gh-runner
gh extension install romnn/gh-runner    # then use it as `gh runner`
cargo install gh-runner
```

## Quick start

1. Build a base image once, which takes a few hours:
   `gh-runner image build ubuntu22` (or `win25`, or `macos-sequoia` on a Mac).
2. Write a `gh-runner.toml`:

   ```toml
   [[runners]]
   repositories = ["your-name/*"]
   provider = "incus"
   image = "gh-runner/ubuntu22"
   cpus = 16
   memory = "16GiB"
   ```

3. Use the runner's label in a workflow: `runs-on: ubuntu22-16c-16g`.
4. Run `gh-runner up` and leave it running.

## Good to know

- **Private repositories only.** A pull request to a public repository could run code on your
  machine, so gh-runner skips public repositories and stops if one it serves turns public.
- **Labels.** A runner's label is `<name>-<cpus>c-<memory>g`. Use it alone, without `self-hosted`.
- **Repositories.** `*` means every repository your `gh` login administers, `owner/*` those of one
  user or organization. New repositories are picked up while gh-runner runs.
- **Budgets.** VMs run side by side only while their CPUs and memory fit the budgets, which
  default to the whole machine.
- **Requirements.** incus on Linux for Linux and Windows VMs, tart on a Mac for macOS VMs.
  Images take tens of gigabytes each.

<details>
<summary>All configuration options</summary>

```toml
cpu_budget = 48              # default: all CPUs
memory_budget = "64GiB"      # default: all memory

[incus]
storage_pool = "gh-runner"   # default: incus's default pool

[tart]
home = "/Volumes/SSD/tart"   # default: tart's own home

[[runners]]
repositories = ["owner/*"]   # "*", "owner/*" or "owner/repo"
provider = "incus"           # "incus" or "tart"
image = "gh-runner/ubuntu22"
name = "ubuntu22"            # default: from the image name
cpus = 32
memory = "16GiB"
disk = "300GiB"              # incus only
```

</details>

<details>
<summary>Using your own images</summary>

An image works when it authorizes gh-runner's SSH key, `id_ed25519.pub` in
`~/.local/state/gh-runner` on Linux or `~/Library/Application Support/gh-runner` on macOS, for
`runner` on Linux, `Administrator` on Windows or `admin` on macOS, and accepts no SSH passwords.
Linux and macOS guests need `sh` and `tar`; Windows guests need the OpenSSH server, PowerShell
and, as an incus image, the property `os=Windows`.

</details>
