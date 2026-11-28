# 6. Runner labels are derived from image and size, so a label matches the VM it gets

**Status:** accepted · **Date:** 2026-11-28

## Context

A workflow selects a runner by its labels, and the label has to describe the VM that runs the job.

## Decision

A runner's label is `<image name>-<cpus>c-<memory>g`, derived from its configured image, CPUs and
memory.
For example, a runner with the `ubuntu22` image, 32 CPUs and 16 GiB of memory gets the label
`ubuntu22-32c-16g`.

## Consequences

A label never disagrees with the VM it gets.

## References

- `[[runners]]` in `pitstop.toml`, described in the README.
