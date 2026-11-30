---
title: Documentation
description: How to set gh-runner up, configure it, run it and stop it, and the details the README leaves out.
toc: false
---

# Documentation

The [README](https://github.com/romnn/gh-runner#readme) shows how to install gh-runner, an example,
and every configuration key. These pages go into the details.

- **[Getting started]({{< ref "getting-started.md" >}})** — from an empty machine to a workflow job
  in a fresh VM, on Linux or a Mac.
- **[Configuration]({{< ref "configuration.md" >}})** — where gh-runner reads its configuration, how
  a machine-wide file and a repository's own file layer, and labels.
- **[How to start runners]({{< ref "starting.md" >}})** — starting all runners or some, keeping
  gh-runner running, and following your jobs as they run.
- **[Stopping and cleaning up]({{< ref "stopping.md" >}})** — what Ctrl-C does, how long a stop
  takes, and what the next start deletes.
- **[Public repositories]({{< ref "public-repositories.md" >}})** — why only private repositories
  are served by default, and how to allow a public one.
- **[Base images]({{< ref "images.md" >}})** — the images gh-runner builds, and what your own image
  must provide.
- **[The incus storage pool]({{< ref "storage-pool.md" >}})** — why a copy-on-write pool starts VMs
  in seconds, and how to set one up.
