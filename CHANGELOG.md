# Changelog

## Unreleased

- `gh-runner up` finds the VMs it left behind, also one whose creation finished after it stopped,
  in every incus remote, project and storage pool and every tart home it used, and deletes them
  at startup within two minutes, every five minutes while it serves, and when it stops; the first
  Ctrl-C ends the startup cleanup, and a location it cannot list keeps it from starting.
  VM names end in an id of the installation, kept in the file `owner` of the data directory, and
  incus VMs carry their own name in `user.gh-runner` instead of `1`.

## v0.1.0

- `gh-runner up` runs ephemeral runners for queued jobs in incus and tart VMs.
- `gh-runner image build <recipe>` builds the base images `ubuntu22` and `win25` for incus and
  `macos-sequoia` for tart.
- Each `[[runners]]` entry names its own `repositories`, as `*`, `owner/*` or `owner/repo`, among
  the private repositories the `gh` login administers.
- `gh-runner ps` prints the VMs, queued jobs, budgets, GitHub rate limit and latest messages of
  the running `gh-runner up`, `gh-runner ps --watch` shows them in a dashboard where the arrow
  keys select a VM to show its timeline, and `gh-runner image ls` lists the base images built on
  the machine.
- A `[[runners]]` entry can opt in to public repositories by id with `public_repositories`.
- gh-runner reads `~/.config/gh-runner/gh-runner.toml` and every `gh-runner.toml` from `/` down
  to the working directory, the nearer file winning; `gh-runner up [RUNNER...]` and
  `gh-runner up --repo owner/name` start only some runners, and runners whose provider does not
  run on the host are skipped.
- Once `gh-runner up` serves runners, the first Ctrl-C stops it within about three minutes, also
  when a provider command hangs: runner tasks still running after two minutes are cancelled, and
  their VMs and registrations are left to the next start.
