# 8. macOS runners run in tart VMs on a Mac

**Status:** accepted · **Date:** 2026-11-28

## Context

macOS jobs need macOS guests, which only a Mac can run.
tart runs macOS VMs on Apple Silicon, clones a VM from a local image instantly, and can keep its
images and VMs on another disk.

## Decision

macOS runners are a first-class part of gh-runner.
The `gh-runner-tart` provider runs every macOS job in a fresh tart VM cloned from the runner's base
image, beside the incus provider for Linux and Windows guests.

## Consequences

One `gh-runner.toml` describes runners of either provider.
Apple's virtualization framework runs at most two macOS VMs per host, so the tart provider runs at
most two at a time, whatever the budgets allow.

## References

- `crates/gh-runner-tart`
- [ADR 1](0001-providers-are-pluggable-crates.md)
