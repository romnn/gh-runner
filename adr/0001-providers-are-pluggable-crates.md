# 1. Providers are pluggable crates from the start, with the abstraction in the core crate

**Status:** accepted · **Date:** 2026-11-28

## Context

gh-runner runs ephemeral self-hosted GitHub Actions runners on one machine, as a simpler GARM.
GARM supports several providers that create the machines runners live on.
incus is the first provider gh-runner needs, and others, such as a Kubernetes one, may follow.

## Decision

Providers are pluggable crates from day one, as in GARM.
The provider abstraction lives in the core crate, `gh-runner-core`.
incus is the first provider, in the crate `gh-runner-incus`, which depends on `gh-runner-core`.
A later provider, such as a Kubernetes one, comes as a crate of its own.

## Consequences

The core crate stays free of any provider's details.
Adding a provider means adding a crate, not changing the existing providers.

## References

- `crates/gh-runner-core`
- `crates/gh-runner-incus`
- [GARM](https://github.com/cloudbase/garm)
