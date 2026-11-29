# 4. Every job runs in a fresh VM that is deleted afterwards, and nothing outlives gh-runner

**Status:** accepted, its shutdown guarantee superseded by [ADR 15](0015-a-stop-waits-a-bounded-time-for-its-runners.md), and how leftover VMs are found by [ADR 16](0016-up-owns-its-vms-and-reconciles-them.md) · **Date:** 2026-11-28

## Context

gh-runner runs ephemeral runners, so no job sees state left by an earlier one.

## Decision

Every job gets a fresh VM created from its base image.
The VM registers through a just-in-time, single-job runner configuration.
The VM is deleted after its job.
Stopping gh-runner deletes its VMs and their runner registrations, so nothing is left behind.

## Consequences

Each job starts from its base image.

## References

- [Create configuration for a just-in-time runner](https://docs.github.com/en/rest/actions/self-hosted-runners), GitHub's REST API for single-job runner registrations.
