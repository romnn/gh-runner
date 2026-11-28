# 2. GitHub access goes through the user's `gh` login, with `GH_TOKEN` as the alternative

**Status:** accepted · **Date:** 2026-11-28

## Context

gh-runner needs a GitHub token to find queued jobs and register runners.
Personal access tokens and GitHub Apps are extra credentials a user has to create, store and
rotate.

## Decision

gh-runner takes its token from `gh auth token`, the user's existing `gh` login.
Where `gh` is absent, the token comes from the `GH_TOKEN` environment variable instead.
There are no personal access tokens or GitHub Apps to manage.
The GitHub client is `octocrab`.

## Consequences

gh-runner acts with the permissions of the user's `gh` login.

## References

- `gh auth token`
- [octocrab](https://crates.io/crates/octocrab)
