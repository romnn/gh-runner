# 6. Runner labels are derived from image and size, so a label matches the VM it gets

**Status:** accepted, its default name superseded by [ADR 18](0018-the-default-label-drops-gh-runners-prefix.md) · **Date:** 2026-11-28

## Context

A workflow selects a runner by its labels, and the label has to describe the VM that runs the job.

## Decision

A runner's label is `<name>-<cpus>c-<memory>g`, derived from its configured name, CPUs and memory.
The name is optional and defaults to the last part of the runner's image name.
For example, a runner named `ubuntu22` with 32 CPUs and 16 GiB of memory gets the label
`ubuntu22-32c-16g`.

## Consequences

A label never disagrees with the VM it gets.

## References

- `[[runners]]` in `gh-runner.toml`, described in the README.
