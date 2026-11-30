# 18. A runner's default name drops the prefix `gh-runner-` of its image

**Status:** accepted · **Date:** 2026-11-30 · **Supersedes:** the default name of [ADR 6](0006-runner-labels-derive-from-image-and-size.md)

## Context

ADR 6 derives a runner's name, when the config sets none, from the last part of its image name.
The incus recipes publish their images under the path `gh-runner/`, as `gh-runner/ubuntu22`, so
their labels read `ubuntu22-4c-8g`.
tart reads a VM name with a `/` as a remote image, so the tart recipe names its VM
`gh-runner-macos-sequoia` instead, and its label read `gh-runner-macos-sequoia-4c-8g`.

## Decision

The default name is the last path part of the image name, without its tag and without the
prefix `gh-runner-`, unless nothing would be left.
The tart VM `gh-runner-macos-sequoia` gives the label `macos-sequoia-4c-8g`.

## Consequences

The recipes' images get labels of the same shape on both providers.
A runner whose image name starts with `gh-runner-` and that sets no `name` gets a new label in
this release; workflows that requested the old one need the new one.

## References

- [ADR 6](0006-runner-labels-derive-from-image-and-size.md)
- [ADR 8](0008-macos-guests-through-tart.md)
- `label_text` in `crates/gh-runner-core/src/config.rs`
