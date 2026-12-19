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
  <a href="https://crates.io/crates/gh-runner"><img alt="crates.io" src="https://img.shields.io/crates/v/gh-runner"></a>
</p>

<p align="center">
  <br />
  <picture>
    <source
      media="(prefers-color-scheme: light)"
      srcset="https://raw.githubusercontent.com/romnn/gh-runner/main/docs/screenshots/hero-light.png"
    />
    <img
      width="90%"
      alt="gh-runner ps --watch with one VM selected: the budgets, the queue, the VM running its job and that VM's timeline"
      src="https://raw.githubusercontent.com/romnn/gh-runner/main/docs/screenshots/hero.png"
    />
  </picture>
  <br />
  <code>gh-runner ps --watch</code> with a VM selected while it runs its job and three more wait.
  <br /><br />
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

Build one with `gh-runner image build <recipe>`, [or build your own image](https://romnn.github.io/gh-runner/docs/images/).

- incus keeps built images in its image store, `/var/lib/incus/images`, and runs the VMs on its
  default storage pool; `storage_pool` in the [config](#configuration) picks another pool, and a
  [copy-on-write pool](https://romnn.github.io/gh-runner/docs/storage-pool/) starts them in seconds.
- tart keeps them in `~/.tart`; `home` in the config, or `TART_HOME`, picks another directory.
- The incus recipes build with [packer](https://developer.hashicorp.com/packer); `win25` also
  needs `xorriso`.
- tart runs at most two macOS VMs at a time, a limit of Apple's virtualization.

## Example

A build needs 32 CPUs and 64 GiB of memory, more than GitHub's standard runners have.

1. Build a base image once, which takes one to several hours and tens of gigabytes:

   ```text
   $ gh-runner image build ubuntu22
   $ gh-runner image ls
   IMAGE               SIZE     CREATED
   gh-runner/ubuntu22  27.9 GB  2026-11-28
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

4. Start gh-runner and keep it running. Each queued job gets a new VM, deleted when the job ends.
   Ctrl-C stops gh-runner and deletes the VMs and runner registrations it started; it reports any
   it could not delete, such as the registration of a runner GitHub still reports busy, and the
   next start tries again.

   ```text
   $ gh-runner up
   config: /home/me/app/gh-runner.toml
   serving owner/app, runs-on: ubuntu22-32c-64g
   waiting for queued jobs; press Ctrl-C to stop
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: launched at 10.144.119.184
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: job build started
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: job build finished after 9m
   gh-runner-host-ubuntu22-32c-64g-n2l5owzhhwe1: VM deleted
   ```

5. See what it is doing from another terminal, once with `gh-runner ps`, or in a dashboard that
   follows it until <kbd>q</kbd> with `gh-runner ps --watch`, where the arrow keys select a VM to
   show its timeline:

   ```text
   $ gh-runner ps
   gh-runner up on builder: serving, up 16m
   reserved: 4 of 8 CPUs, 8GiB of 12GiB memory
   queued: ubuntu22-4c-8g 3 (read 34s ago)
   GitHub: 3581 of 5000 requests left, resets in 3m

   NAME                                           REPOSITORY          LABEL           PHASE    TIME  JOB
   gh-runner-builder-ubuntu22-4c-8g-3iozft9s1u9o  romnn/gh-runner-qa  ubuntu22-4c-8g  running  18s   matrix

   latest messages:
     16m ago  guest images authorize the SSH key ~/.local/state/gh-runner/id_ed25519.pub
     16m ago  runs-on: ubuntu22-4c-8g  (incus image gh-runner/ubuntu22, 4 CPUs, 8GiB memory)
     16m ago  serving romnn/gh-runner-qa, runs-on: ubuntu22-4c-8g
     16m ago  waiting for queued jobs; press Ctrl-C to stop
      8m ago  gh-runner-builder-ubuntu22-4c-8g-97y0dhyp2ypv: launched at 10.144.119.101
      8m ago  gh-runner-builder-ubuntu22-4c-8g-97y0dhyp2ypv: registered in romnn/gh-runner-qa as runner 17
      8m ago  gh-runner-builder-ubuntu22-4c-8g-97y0dhyp2ypv: job matrix started
      7m ago  gh-runner-builder-ubuntu22-4c-8g-97y0dhyp2ypv: job matrix finished after 1m
      7m ago  gh-runner-builder-ubuntu22-4c-8g-97y0dhyp2ypv: VM deleted
      7m ago  gh-runner-builder-ubuntu22-4c-8g-97y0dhyp2ypv: runner registration deleted
     43s ago  gh-runner-builder-ubuntu22-4c-8g-3iozft9s1u9o: launched at 10.144.119.65
     29s ago  gh-runner-builder-ubuntu22-4c-8g-3iozft9s1u9o: registered in romnn/gh-runner-qa as runner 18
     18s ago  gh-runner-builder-ubuntu22-4c-8g-3iozft9s1u9o: job matrix started
   ```

   Both reach `gh-runner up` through `/tmp`, so they do not see one that runs as a service with a
   private `/tmp`.

## Configuration

gh-runner reads each of these files that exists, lowest precedence first:

1. `~/.config/gh-runner/gh-runner.toml`, for the machine's general runners
2. every `gh-runner.toml` from `/` down to the working directory, such as
   `/home/me/app/gh-runner.toml` for the runners of one repository

A nearer file's setting wins key by key, and its runner replaces the one with the same label.
`--config <path>` reads that file alone.

```toml
# CPUs all VMs together may use; default: all of the host's.
# 48 runs one 32-CPU VM at a time, 64 runs two, 16 is refused since none would fit.
cpu_budget = 48

# Memory all VMs together may use; default: all of the host's.
# Two 64 GiB VMs at once need "128GiB" here, as well as the CPUs above.
memory_budget = "96GiB"

# Seconds a VM ready to register waits while another machine's gh-runner has an idle
# runner of its label that could take the job; default: 0, which registers at once.
other_runners_grace_secs = 15

[incus]
# The storage pool that holds the VMs and their disks; default: incus's default pool.
storage_pool = "gh-runner"

[tart]
# The directory that holds the macOS VMs and base images; default: TART_HOME or ~/.tart.
home = "/Volumes/SSD/tart"

[[runners]]
# The repositories it serves: "owner/repo", every repository of "owner/*",
# or "*" for every repository the gh login administers. New ones are picked up live.
repositories = ["owner/*"]

# "incus" on a Linux host, "tart" on a Mac; up skips a runner whose provider
# does not run on the host.
provider = "incus"

# The base image each VM boots from, by its incus alias or tart VM name.
image = "gh-runner/ubuntu22"

# The first part of the label; default: the image name without path, tag and the
# prefix gh-runner-.
name = "ubuntu22"

# CPUs and memory of each VM. Together with the name they make the label
# ubuntu22-32c-64g, which jobs use alone in runs-on, without self-hosted.
cpus = 32
memory = "64GiB"

# The root disk of each VM, incus only; default: the image's own size.
disk = "300GiB"

# Public repositories it may serve, by id; default: none. Not recommended, see below.
public_repositories = [123456789]

[[runners]]
repositories = ["owner/app"]
provider = "tart"
image = "gh-runner-macos-sequoia"
cpus = 4
memory = "8GiB"
```

`gh-runner up [RUNNER...]` starts every runner, or only those it names by label:

```bash
# Only the runner with this label
gh-runner up ubuntu22-32c-64g

# Only the runners whose repositories match owner/app, serving only it
gh-runner up --repo owner/app
```

## Public repositories

gh-runner serves only private repositories unless a runner lists a public one's id in
`public_repositories`; `up` prints the id when its patterns match a public repository. This is not
recommended: a pull request from a fork can run any code in the VM. Each job gets a fresh VM whose
disk is deleted afterwards, but the job still reaches the host's network, uses its CPUs and memory,
and sees any host directory that an incus profile shares into the VMs. In the repository's Actions
settings, require approval for all external contributors.

## License

Licensed under either [MIT](https://github.com/romnn/gh-runner/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/romnn/gh-runner/blob/main/LICENSE-APACHE), at your option.
