# Agent instructions

pitstop runs ephemeral self-hosted GitHub Actions runners on one machine.
The workspace has three crates:

- `crates/pitstop`: the published binary crate, with the `pitstop` and `gh-runner` binaries.
  Both run the same command line; `gh-runner` is the GitHub CLI extension behind `gh runner`.
- `crates/pitstop-core`: the configuration, budgets, scheduling and the provider abstraction.
- `crates/pitstop-incus`: the incus provider.

## Decisions

Read the architecture decision records in [`adr/`](adr/) before changing an area they govern.
A change that alters a recorded decision comes with a new ADR that supersedes the old one.

## Commands

Run checks through the taskfile, as CI does:

- `task test` and `task test:fc` run the tests, `task test:doc` the doctests.
- `task lint:fc` lints every feature combination on Linux, Windows and macOS targets.
- `task spellcheck` checks spelling, and `task lint:actions` checks the workflows.
- `task format` formats the code.

Tools come from `mise.toml`; install them with `mise install`.

## Versioning and changelog

These are the surfaces a patch release must keep working:

- the `pitstop.toml` config format;
- the commands and flags of `pitstop` and `gh-runner`;
- the names of the release assets, which the GitHub CLI extension install depends on.

`pitstop-core` and `pitstop-incus` serve the `pitstop` binary and make no stability promise of their
own yet.

A pull request with a user-facing change adds one bullet under `## Unreleased` in `CHANGELOG.md`,
and a breaking change leads with `**Breaking:**`.
CI, tooling, tests, refactors and dependency bumps get no entry.

## Tone

README, documentation, comments and command output are plain and factual: no marketing words,
no emoji, no exclamation marks.
