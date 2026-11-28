# Changelog

## Unreleased

- `gh-runner up` runs ephemeral runners for queued jobs in incus and tart VMs.
- `gh-runner image build <recipe>` builds the base images `ubuntu22` and `win25` for incus and
  `macos-sequoia` for tart.
- Each `[[runners]]` entry names its own `repositories`, as `*`, `owner/*` or `owner/repo`, among
  the private repositories the `gh` login administers.
