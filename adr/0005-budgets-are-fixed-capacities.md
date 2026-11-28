# 5. CPU and memory budgets are fixed capacities, not live host usage

**Status:** accepted · **Date:** 2026-11-28

## Context

Several VMs share one machine, so gh-runner has to decide how many run at the same time.

## Decision

The config sets a CPU budget and a memory budget for the machine.
VMs run together only while the sum of their configured CPUs and the sum of their configured memory
both fit their budgets.
gh-runner does not measure live host load.

## Consequences

Whether a VM can start depends only on the config and the VMs gh-runner already runs.

## References

- `cpu_budget` and `memory_budget` in `gh-runner.toml`, described in the README.
