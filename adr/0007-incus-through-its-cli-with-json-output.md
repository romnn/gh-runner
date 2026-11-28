# 7. The incus provider drives incus through its CLI with `--format json`

**Status:** accepted · **Date:** 2026-11-28

## Context

incus can be driven through its command line or through its REST API.
Users already have incus remotes, projects and permissions set up for the command line.

## Decision

`gh-runner-incus` runs the `incus` command line with `--format json` for now.

## Consequences

The provider reuses the user's incus remotes, projects and permissions.
A generated REST client may replace the command line later, behind the same provider crate.

## References

- `crates/gh-runner-incus`
- [ADR 1](0001-providers-are-pluggable-crates.md)
