## gh-runner

[<img alt="build status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/build.yaml?branch=main&label=build">](https://github.com/romnn/gh-runner/actions/workflows/build.yaml)
[<img alt="test status" src="https://img.shields.io/github/actions/workflow/status/romnn/gh-runner/test.yaml?branch=main&label=test">](https://github.com/romnn/gh-runner/actions/workflows/test.yaml)
[![dependency status](https://deps.rs/repo/github/romnn/gh-runner/status.svg)](https://deps.rs/repo/github/romnn/gh-runner)
[<img alt="docs.rs" src="https://img.shields.io/docsrs/gh-runner/latest?label=docs.rs">](https://docs.rs/gh-runner)
[<img alt="crates.io" src="https://img.shields.io/crates/v/gh-runner">](https://crates.io/crates/gh-runner)

The simplest way to run a few GitHub Actions jobs on your own machine.

| gh-runner is                                         | gh-runner is not                      |
| ---------------------------------------------------- | ------------------------------------- |
| for one developer and a few jobs at a time           | for production or teams               |
| one command, `gh-runner up`, stopped with Ctrl-C     | a service, cluster or daemon          |
| a fresh VM for every job, deleted afterwards         | persistent runners                    |
| Linux and Windows VMs with incus, macOS VMs with tart | autoscaling or load balancing         |
| a local config file and your `gh` login              | token or webhook setup                |

## Install

```bash
brew install --cask romnn/tap/gh-runner
gh extension install romnn/gh-runner    # runs as `gh runner`
cargo install gh-runner
```

## Quick start

1. Build a base image, once: `gh-runner image build ubuntu22` (or `win25`, or `macos-sequoia` on
   a Mac). This takes a few hours.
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
4. Run `gh-runner up`.

## Configuration

```toml
cpu_budget = 48              # optional, default: all CPUs
memory_budget = "64GiB"      # optional, default: all memory

[incus]
storage_pool = "gh-runner"   # optional, an existing pool

[tart]
home = "/Volumes/SSD/tart"   # optional, where tart keeps its VMs

[[runners]]
repositories = ["owner/*"]   # "*", "owner/*" or "owner/repo"
provider = "incus"           # "incus" or "tart"
image = "gh-runner/ubuntu22"
name = "ubuntu22"            # optional, default: from the image name
cpus = 32
memory = "16GiB"
disk = "300GiB"              # optional, incus only

[[runners]]
repositories = ["owner/app"]
provider = "tart"
image = "gh-runner-macos-sequoia"
name = "macos-sequoia"
cpus = 4
memory = "8GiB"
```

- **Labels** are `<name>-<cpus>c-<memory>g`, such as `ubuntu22-32c-16g`. Use the label alone,
  without `self-hosted`.
- **Repositories**: `*` is every repository your `gh` login administers, `owner/*` those of one
  user or organization. New repositories are picked up while `gh-runner up` runs.
- **Budgets**: VMs run side by side only while their CPUs and memory fit the budgets.

## Private repositories only

Anyone who can open a pull request on a public repository could run code on your machine.
gh-runner skips public repositories, and stops if one it serves becomes public.

<details>
<summary>Using your own images</summary>

An image works when it authorizes gh-runner's SSH key, `id_ed25519.pub` in
`~/.local/state/gh-runner` on Linux or `~/Library/Application Support/gh-runner` on macOS, for
`runner` on Linux, `Administrator` on Windows or `admin` on macOS, and accepts no SSH passwords.
Linux and macOS guests need `sh` and `tar`; Windows guests need the OpenSSH server, PowerShell
and, as an incus image, the property `os=Windows`.

</details>
