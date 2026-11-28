# 3. gh-runner polls GitHub for queued jobs and uses no webhooks

**Status:** accepted · **Date:** 2026-11-28

## Context

GitHub can announce queued jobs through webhooks, which need an endpoint GitHub can reach.

## Decision

gh-runner asks GitHub for queued jobs by polling.
It does not receive webhooks.

## Consequences

The machine needs no public endpoint.

## References

- [ADR 2](0002-github-access-through-the-gh-login.md), which provides the token the polling uses.
