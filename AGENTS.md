# Agent instructions

gh-runner runs ephemeral self-hosted GitHub Actions runners on one machine.
The workspace has four crates:

- `crates/gh-runner`: the published binary crate with the `gh-runner` binary, which also runs as
  the GitHub CLI extension `gh runner`.
  Its `recipes/` holds the base image scripts that `gh-runner image build` embeds.
- `crates/gh-runner-core`: the configuration, budgets, scheduling and the provider abstraction.
- `crates/gh-runner-incus`: the incus provider, for Linux and Windows guests.
- `crates/gh-runner-tart`: the tart provider, for macOS guests on a Mac.

## Decisions

Read the architecture decision records in [`adr/`](adr/) before changing an area they govern.
A change that alters a recorded decision comes with a new ADR that supersedes the old one.

## Commands

Run checks through the taskfile, as CI does:

- `task test` and `task test:fc` run the tests, `task test:doc` the doctests.
- `task lint:fc` lints every feature combination on Linux, Windows and macOS targets.
  It also runs ast-grep with the rules in `.ast-grep/shared`, which `task lint:ast` runs alone.
  Never edit that copy: `mise install` writes it from the release `mise.lock` pins.
- `task cooldown:check` fails on a dependency younger than the window in `cooldown.toml`.
- `task spellcheck` checks spelling, and `task lint:actions` checks the workflows.
- `task lint:shell` checks the image recipes with ShellCheck.
- `task format` formats the code.
- `task docs` previews the documentation site in `docs/` (Hugo with the recto theme), and
  `task docs:build` builds it as the pages workflow does.

Tools come from `mise.toml`; install them with `mise install`.

## Versioning and changelog

These are the surfaces a patch release must keep working:

- the `gh-runner.toml` config format;
- the commands and flags of `gh-runner`;
- the names of the release assets, which the GitHub CLI extension install depends on.

`gh-runner-core` and the provider crates serve the `gh-runner` binary and make no stability promise of their
own yet.

A pull request with a user-facing change adds one bullet under `## Unreleased` in `CHANGELOG.md`,
and a breaking change leads with `**Breaking:**`.
CI, tooling, tests, refactors and dependency bumps get no entry.

## Tone

README, documentation, comments and command output are plain and factual: no marketing words,
no emoji, no exclamation marks.
