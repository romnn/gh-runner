---
title: Public repositories
description: Why gh-runner serves only private repositories by default, how to allow a public one, and what it costs.
weight: 5
---

# Public repositories

A self-hosted runner runs whatever a workflow tells it to. In a public repository, a pull request
from a fork can change the workflow, so anyone on GitHub could run code on your machine. gh-runner
therefore serves only private repositories, unless a runner allows a public one by its id.

## What gh-runner does

- A runner serves the repositories its `repositories` patterns match, that the `gh` login
  administers, and that are private. Internal repositories are never served.
- When a runner's wildcard pattern, such as `owner/*`, matches a public repository, `up` skips it
  and says so once, with the repository's id. A runner that names a public repository exactly,
  without allowing its id, keeps `up` from starting.
- When a repository it serves turns public, and its runner does not list the repository's id,
  `up` stops and deletes its runners and VMs at once, without waiting for their jobs. It also checks the repository again right before each runner registers. A repository
  that turns public in the seconds between that check and the registration can still get one
  runner, which the next check stops.
- Permission to serve a public repository is given by id, so it does not carry over to another
  repository that later takes the same name.

## Allowing a public repository

A runner allows a public repository by listing its id, which `up` prints:

```toml {title="gh-runner.toml"}
[[runners]]
repositories = ["owner/site"]
provider = "incus"
image = "gh-runner/ubuntu22"
cpus = 4
memory = "8GiB"
public_repositories = [123456789]
```

This is not recommended. Each job still gets a fresh VM whose disk is deleted afterwards, but the
job reaches the host's network and the other VMs on it, uses its CPUs and memory, and sees any host
directory an incus profile shares into the VMs.

On a Linux bridge whose IPv4 addresses incus leases, such as the `incusbr0` that `incus admin init`
creates, gh-runner assigns each VM an address, and incus lets the VM use no other. On any other
network, and with tart, the network decides which addresses a VM may use, so run a public
repository's jobs there on a machine of their own.

If you allow one anyway, require approval for all external contributors in the repository's
**Settings → Actions → General**, so a fork's pull request runs only after you have read it. That
approval does not cover workflows triggered by `pull_request_target`, which run without it; do not
let such a workflow run on these runners.
