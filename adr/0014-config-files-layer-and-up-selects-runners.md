# 14. Config files layer from the user's to the working directory's, and `up` selects runners

**Status:** accepted · **Date:** 2026-11-29

## Context

A machine's generic runners, such as small ones for every repository of one owner, belong in a
user config that dotfiles manage, and runners for one repository belong in that repository.
One `gh-runner.toml` in the working directory cannot hold both.
A developer also wants to start only some runners, or only those for one repository, from any
directory, and one shared config can name tart runners that a Linux host cannot run.
A registration record carries its runner's label and its public-repository consent
([ADR 13](0013-runners-serve-public-repositories-only-by-id.md)), so a label has to mean one
runner kind across all files, and a run that starts only some kinds must still judge the
records of all of them.

## Decision

Without `--config`, gh-runner reads `~/.config/gh-runner/gh-runner.toml`, then every
`gh-runner.toml` from `/` down to the working directory, lowest precedence first.
A file that does not exist is skipped; any other read error, and a TOML error, fails with the
file's path, and finding no file at all fails with the paths looked at.
`--config <file>` replaces discovery and must name a readable file.
`up` prints the files it read, in that order, then the budgets and the locations of the
providers it uses.

Each file parses on its own: unknown keys and values of the wrong type fail, a runner's label
derives in its file, and a relative tart home is relative to its own file's directory.
The machine settings `cpu_budget`, `memory_budget`, `incus.storage_pool` and `tart.home` merge
key by key, the nearer file winning, and the host's values fill what no file sets.
Runners merge by label: a nearer file's runner replaces the farther one with the same label as
a whole.
Only the runner that wins its label is checked, and only by `up`: its label must be a hostname
part, its `repositories` not empty, and a tart runner sets no `disk`.
Two runners of one file with the same label fail there, as neither wins, unless a nearer file
replaces that label.

`up [RUNNER...]` starts runners only for the kinds with the labels it names.
`up --repo owner/name` starts runners only for the kinds whose patterns match the repository,
and serves only it, by the id the startup listing shows for that name, so a new repository
under the old name is never served, nor stops `up` by matching an exact pattern for that name.
A renamed repository keeps being served only while one of the kind's patterns still matches its
new name.
Its patterns and public-repository consent apply as without `--repo`: a kind that matches by
wildcard and lacks consent for a public repository is skipped, while one that matches it by an
exact pattern, or was named, fails; exact patterns for other repositories are ignored.
A kind whose provider does not run on this host's operating system is skipped, which `up`
prints and the status shows, or fails when named: incus runs on Linux hosts and tart on macOS
hosts, as the README's providers table says.
So one shared config can hold both, and each host starts the runners of its own provider.
Each kind `up` starts must fit the budgets on its own; with `--repo`, that is checked once the
startup listing shows which kinds may serve the repository, and `up` starts only those.
Selecting nothing to run fails.

The config stays whole: the safety rule judges every registration record and runner task
against the consent the merged config gives its label, whatever kinds `up` starts.

`gh-runner image build` and `gh-runner image ls` read the same files for the provider location
they need, do not check the runners, and fall back to the provider's default.

## Consequences

Discovery trusts every file it reads with the full authority of the config: a
`gh-runner.toml` in any directory above the working directory can raise the budgets, move the
VMs, or consent to a public repository.
Whoever starts `up` in a checkout they do not trust names their own file with `--config`.
A stray `/gh-runner.toml` applies to every run that does not name a file, which the printed
list of files shows.
Replacing a runner by label in a nearer file changes the VMs that label gets, and a record of
the earlier definition keeps its consent only if the new one lists the same repository id.

## References

- [ADR 5](0005-budgets-are-fixed-capacities.md), whose budgets merge key by key.
- [ADR 6](0006-runner-labels-derive-from-image-and-size.md), whose labels key the merge.
- [ADR 9](0009-the-config-says-where-vms-live.md), whose locations merge key by key.
- [ADR 13](0013-runners-serve-public-repositories-only-by-id.md), whose consent the selection
  keeps.
- `ConfigFiles` in `crates/gh-runner-core/src/config.rs` and `Selection` in
  `crates/gh-runner-core/src/selection.rs`.
