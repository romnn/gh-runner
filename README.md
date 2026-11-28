# pitstop

pitstop runs ephemeral self-hosted GitHub Actions runners on one machine.
It asks GitHub for queued jobs, starts a fresh VM for each job, registers it as a single-job
runner, and deletes the VM when the job ends.
Stopping pitstop deletes its VMs and runner registrations.

pitstop is early work.
The command line exists, but `pitstop up` does not run runners yet.

## How it works

- GitHub access uses your `gh` login: the token comes from `gh auth token`, or from `GH_TOKEN` where
  `gh` is not installed.
- pitstop polls GitHub for queued jobs, so the machine needs no public endpoint.
- Every job gets a fresh VM from its base image, and the VM is deleted afterwards.
- VMs are created by a provider.
  The first provider is incus, which pitstop drives through the `incus` command line, so your incus
  remotes, projects and permissions apply.
- The config sets a CPU budget and a memory budget.
  VMs run at the same time only while the sum of their configured CPUs and memory fits both budgets.
- Each runner's label is derived from its image and size as `<image name>-<cpus>c-<memory>g`, for
  example `ubuntu22-32c-16g`.

The design decisions are recorded in [`adr/`](adr/).

## Configuration

pitstop reads `pitstop.toml`.
The intended format, not parsed yet:

```toml
cpu_budget = 48
memory_budget = "20GiB"

[[runners]]
provider = "incus"
image = "airtype-ci/runner-ubuntu22"
cpus = 32
memory = "16GiB"
disk = "300GiB"

[[runners]]
provider = "incus"
image = "airtype-ci/runner-win25"
cpus = 32
memory = "16GiB"
```

## Installation

```bash
cargo install pitstop
```

This installs two binaries with the same command line: `pitstop` and `gh-runner`.
Each release also has prebuilt archives for Linux, macOS and Windows.

On macOS and Linux, Homebrew installs `pitstop` from a cask:

```bash
brew install --cask romnn/tap/pitstop
```

## Use as a GitHub CLI extension

`gh-runner` is also published as a GitHub CLI extension binary, so the command line runs as
`gh runner`:

```bash
gh runner up
```

The GitHub CLI installs extensions only from repositories whose name starts with `gh-`, so
`gh extension install romnn/pitstop` does not work.
Each release instead carries the extension binaries as `gh-runner-<os>-<arch>`, such as
`gh-runner-linux-amd64` or `gh-runner-darwin-arm64`.
On Linux and macOS, put one of them into a directory named `gh-runner` as an executable named
`gh-runner`, and install that directory as a local extension:

```bash
mkdir -p ~/.local/share/pitstop/gh-runner
cd ~/.local/share/pitstop/gh-runner
curl -fsSL -o gh-runner \
  https://github.com/romnn/pitstop/releases/latest/download/gh-runner-linux-amd64
chmod +x gh-runner
gh extension install .
```

The GitHub CLI links to this directory, so keep it in place.
To update, download the new binary into the same directory.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
