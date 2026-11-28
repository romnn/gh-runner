# 9. The config says where the VMs live

**Status:** accepted · **Date:** 2026-11-28

## Context

Runner images and VMs take tens to hundreds of gigabytes each.
A laptop's internal disk is often too small, so they live on a larger or external disk.

## Decision

`gh-runner.toml` names where each provider keeps its images and VMs: the incus storage pool, and
tart's home directory.

## Consequences

gh-runner creates every VM in the configured place, on Linux and on macOS alike.

## References

- [ADR 7](0007-incus-through-its-cli-with-json-output.md)
- [ADR 8](0008-macos-guests-through-tart.md)
