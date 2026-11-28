# 10. gh-runner builds the base images itself

**Status:** accepted · **Date:** 2026-11-28

## Context

The base images bundle software whose licenses do not allow publishing the built images, such as
Windows Server.
Building one takes GitHub's own actions/runner-images templates, an unattended Windows install, or
Cirrus Labs' macOS runner image, and hours of provisioning.

## Decision

gh-runner ships the recipes for its base images, and `gh-runner image build <recipe>` builds one on
the user's machine.

## Consequences

Users never download a prebuilt image from this project; they build each image once and reuse it
for every job.

## References

- [ADR 4](0004-one-job-per-fresh-vm.md)
