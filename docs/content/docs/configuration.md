---
title: Configuration
description: Where gh-runner reads its configuration, how a machine-wide file and a repository's own file layer, and how up picks the runners it starts.
weight: 2
---

# Configuration

The [README](https://github.com/romnn/gh-runner#configuration) lists every key. This page shows
where gh-runner reads them and how several files combine.

## Where gh-runner looks

Without `--config`, gh-runner reads each of these files that exists, lowest precedence first:

1. `~/.config/gh-runner/gh-runner.toml`, for the machine's own settings and its general runners;
2. every `gh-runner.toml` from `/` down to the directory you start it from.

`gh-runner up` prints the files it read, in that order. `--config <path>` reads that file alone, in
place of all of them. A missing file is skipped; a file that cannot be read or parsed stops
gh-runner with its path, and so does finding no file at all.

## How files layer

Each file parses on its own, and unknown keys fail. Then:

- **The machine settings** — `cpu_budget`, `memory_budget`, `storage_pool` in `[incus]` and `home`
  in `[tart]` — merge key by key: the nearer file wins, and the host's own values fill in what no
  file sets.
- **The runners** merge by label: a nearer file's runner replaces the one with the same label
  from a farther file, as a whole. Runners with other labels add up.

That splits the configuration by who owns it. The machine-wide file says what the machine can
spare; a repository's own file adds the runners that repository needs.

```toml {title="~/.config/gh-runner/gh-runner.toml"}
cpu_budget = 32
memory_budget = "40GiB"

[incus]
storage_pool = "gh-runner"

[[runners]]
repositories = ["owner/*"]
provider = "incus"
image = "gh-runner/ubuntu22"
cpus = 8
memory = "16GiB"
```

```toml {title="~/code/app/gh-runner.toml"}
# The app's release build needs larger VMs.
[[runners]]
repositories = ["owner/app"]
provider = "incus"
image = "gh-runner/ubuntu22"
cpus = 16
memory = "20GiB"
disk = "200GiB"
```

Started in `~/code/app`, gh-runner serves `ubuntu22-8c-16g` for every repository of `owner` and
`ubuntu22-16c-20g` for `owner/app`, within the machine's budgets. Started anywhere else, it serves
only the first.

A relative `home` in `[tart]` is relative to the file that sets it.

## Labels

A runner's label is its name, its CPUs and its memory, such as `ubuntu22-16c-20g`. The name is the
image name without its path, its tag and the prefix `gh-runner-`, unless the runner sets `name`:

| `image`                   | Label with `cpus = 4`, `memory = "8GiB"` |
| ------------------------- | ---------------------------------------- |
| `gh-runner/ubuntu22`      | `ubuntu22-4c-8g`                         |
| `gh-runner/win25`         | `win25-4c-8g`                            |
| `gh-runner-macos-sequoia` | `macos-sequoia-4c-8g`                    |
| `my/ubuntu24:2026-11`     | `ubuntu24-4c-8g`                         |

A workflow names the label alone in `runs-on`. Two runners of one file with the same label fail,
unless a nearer file replaces that label.

## Which runners up starts

`gh-runner up` starts every runner whose provider runs on this host: incus runners on Linux, tart
runners on a Mac. It skips the others, says so, and `ps` lists them as skipped, so one
configuration can serve both machines.

```bash
# Only the runners with these labels
gh-runner up ubuntu22-16c-20g win25-16c-20g

# Only the runners whose repositories match owner/app, serving only it
gh-runner up --repo owner/app
```

A runner named on the command line whose provider does not run here fails instead of being
skipped.

## Repositories

`repositories` takes `owner/name`, `owner/*` for every repository of an owner, or `*` for every
repository the `gh` login administers. gh-runner lists those repositories at startup and every 30
seconds, so a new repository is served without a restart.

A repository is identified by its id: a renamed repository keeps its runners while a pattern still
matches its new name, and a new repository under an old name is a different one. gh-runner serves
only private repositories, unless a runner lists a public one's id; see
[Public repositories]({{< ref "public-repositories.md" >}}).
