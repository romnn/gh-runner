# 11. Each runner serves the repositories its patterns name, among those the `gh` login administers

**Status:** superseded by [ADR 13](0013-runners-serve-public-repositories-only-by-id.md) · **Date:** 2026-11-28

## Context

A developer often wants the same runner for many repositories, or for every repository of an
owner, without listing each one.
The `gh` login already says which repositories it can administer, which registering a runner
needs.
GitHub's hourly rate limit is shared by polling, registrations and cleanup.
A repository that turns public must never get a runner, because pull requests from forks could
then run code on the machine.

## Decision

Each `[[runners]]` entry has its own `repositories` list of patterns: `*`, `owner/*`, or
`owner/name`.
gh-runner lists the repositories of the `gh` login with `GET /user/repos` at startup and every
30 seconds.
A runner kind serves the repositories of that listing that match one of its patterns, are
private, and that the login administers.
Every exactly named repository must be such a repository at startup.

A repository is identified by its numeric id, so a renamed repository keeps its runners and a new
repository of an old name is a different one.
Runner tasks and cleanup records carry the id, cleanup addresses the repository by id, and every
registration request is preceded by a check that the name still belongs to that id.

Demand is read one repository at a time: each every 30 seconds, and every 5 seconds while a
runner of it waits to register.
Conditional requests revalidate the demand lists that fit on one page.
Demand reads stop while 500 requests or fewer of the rate limit are left, until it resets, so the
listing, registrations and cleanup keep that reserve.

`up` stops and cleans up as on Ctrl-C when the listing or a check before registering shows a
repository public that is served, has runners, or is named exactly; when a complete listing shows
a repository with runners missing or no longer eligible; and when no listing has completed for
5 minutes while runners exist.

## Consequences

A runner kind can serve every private repository of an owner, including ones created later,
without a config change.
Patterns that match nothing are fine; a public repository that only a wildcard matches is skipped.
Demand reads stop below a reserve of 500 requests until the reset.

## References

- [ADR 2](0002-github-access-through-the-gh-login.md), whose login decides which repositories can
  be served.
- [ADR 3](0003-polling-for-queued-jobs-without-webhooks.md), the polling this schedules.
- [ADR 4](0004-one-job-per-fresh-vm.md), whose cleanup records now carry the repository id.
- [ADR 6](0006-runner-labels-derive-from-image-and-size.md), whose labels stay unique across
  runner kinds.
- [List repositories for the authenticated user](https://docs.github.com/en/rest/repos/repos#list-repositories-for-the-authenticated-user)
