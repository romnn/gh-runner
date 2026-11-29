# 4. Every job runs in a fresh VM that is deleted afterwards, and nothing outlives gh-runner

**Status:** accepted · **Date:** 2026-11-28

## Context

gh-runner runs ephemeral runners, so no job sees state left by an earlier one.

## Decision

Every job gets a fresh VM created from its base image.
The VM registers through a just-in-time, single-job runner configuration.
The VM is deleted after its job.
Stopping gh-runner deletes its VMs and their runner registrations, so nothing is left behind.
A first interrupt during admission stops within a bounded time: the runner tasks get 2 minutes
to end, including a last attempt to delete each VM left, and the deletion of the remaining
registrations 1 more minute.
A runner task still running after the 2 minutes, such as one waiting on a provider command that
never returns, is cancelled.
Its VM and registration stay in the cleanup records, the final deletion leaves that registration
alone while its VM may still run, and the next start deletes the VM first, then the registration.

## Consequences

Each job starts from its base image.
A provider command that hangs during a stop leaves its VM and registration until the next start.
The cleanup at startup has no such bound and waits for the provider.

## References

- [Create configuration for a just-in-time runner](https://docs.github.com/en/rest/actions/self-hosted-runners), GitHub's REST API for single-job runner registrations.
