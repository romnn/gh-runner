# 13. Each runner serves the private repositories its patterns name, and only the public ones it lists by id

**Status:** accepted · **Date:** 2026-11-29 · **Supersedes:** [ADR 11](0011-runners-serve-repositories-by-pattern.md)

## Context

A developer often wants the same runner for many repositories, or for every repository of an
owner, without listing each one.
The `gh` login already says which repositories it can administer, which registering a runner
needs.
GitHub's hourly rate limit is shared by polling, registrations and cleanup.
A public repository lets pull requests from forks run code on the machine, so ADR 11 refused
public repositories outright.
Some users still want runners for public repositories whose workflows they control, such as a
project of their own that requires approval for fork pull requests.
The consent must stay with the repositories the user reviewed: a pattern such as `owner/*` would
also match every other repository of that owner the day it turns public, and a name can pass to a
different repository, which in an organization any member allowed to create repositories can do.

## Decision

Each `[[runners]]` entry has its own `repositories` list of patterns: `*`, `owner/*`, or
`owner/name`, and a `public_repositories` list of repository ids, empty by default.
gh-runner lists the repositories of the `gh` login with `GET /user/repos` at startup and every
30 seconds.
A runner kind serves the repositories of that listing that match one of its patterns and that
the login administers, when they are private, or public and the kind lists their id.
Internal repositories are not served.
Every exactly named repository must be such a repository of its own kind at startup.
When a kind's patterns match a public repository it does not list, `up` says so once, with the id.

A repository is identified by its numeric id, so a renamed repository keeps its runners and a new
repository of an old name is a different one.
Runner tasks and cleanup records carry the id, cleanup addresses the repository by id, and every
registration request is preceded by a check that the name still belongs to that id.
A registration record also carries its runner's label and whether that kind listed the
repository's id when the record was written; a held public repository counts as consented only
with that and the current config's consent.
The admission loop applies the safety rule to the check before registering, and the runner sends
the registration request only once the loop agrees.

Demand is read one repository at a time: each every 30 seconds, and every 5 seconds while a
runner of it waits to register.
Conditional requests revalidate the demand lists that fit on one page.
Demand reads stop while 500 requests or fewer of the rate limit are left, until it resets, so the
listing, registrations and cleanup keep that reserve.

At startup, `up` makes one pass over the records an earlier run left before it checks the listing,
so a leftover registration it could not delete there can stop it before admission opens.

`up` stops and cleans up as on Ctrl-C when the listing or a check before registering shows a
repository public that a kind without its id serves, holds a runner task or record of without
consent, or names exactly; when a complete listing shows a repository with runners missing or no
longer eligible; and when no listing has completed for 5 minutes while runners exist.

## Consequences

A runner kind can serve every private repository of an owner, including ones created later,
without a config change.
Patterns that match nothing are fine; a public repository that a kind does not list is skipped.
A public repository needs the user to look up and copy its id once, which `up` prints.
Each job of a public repository still runs in a fresh VM whose disk is deleted afterwards, but the
job reaches the host's network, uses its CPUs and memory, and sees any host directory that an incus
profile shares into the VMs.
GitHub can change a repository's visibility between the check and the registration request, or
while a registered runner waits; polling cannot close that window, and the next listing or check
stops `up`.
The check before registering confirms the id, but the registration request addresses the
repository by name, so a name that passes to another repository the login administers between the
two requests registers the runner there; the cleanup record still names the original id.

## References

- [ADR 2](0002-github-access-through-the-gh-login.md), whose login decides which repositories can
  be served.
- [ADR 3](0003-polling-for-queued-jobs-without-webhooks.md), the polling this schedules.
- [ADR 4](0004-one-job-per-fresh-vm.md), whose cleanup records carry the repository id.
- [ADR 6](0006-runner-labels-derive-from-image-and-size.md), whose labels stay unique across
  runner kinds.
- `Scope` and `Held` in `crates/gh-runner-core/src/scope.rs`, and `ListedRepository::is_eligible_for`
  in `crates/gh-runner-core/src/github.rs`.
- [List repositories for the authenticated user](https://docs.github.com/en/rest/repos/repos#list-repositories-for-the-authenticated-user)
