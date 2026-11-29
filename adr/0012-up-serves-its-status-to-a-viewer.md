# 12. `gh-runner up` serves its live status, and `gh-runner ps --watch` shows it

**Status:** accepted, its rows of VMs outside admission superseded by [ADR 16](0016-up-owns-its-vms-and-reconciles-them.md) · **Date:** 2026-11-28

## Context

A developer running `gh-runner up` wants to see what it does: each VM and its phase, the queued
jobs per label, the CPUs and memory in use against the budgets, the GitHub rate limit, and recent
messages, from the terminal that runs it or from another one, also when `up` runs under `nohup`,
tmux or a service manager.
`up` runs in the foreground and needs no daemon, and the user wants none.
The state behind these answers already has owners: the admission holds the reservations, the
served repositories hold their demand reads, the GitHub client holds the rate limit, and `up`
itself knows its stage.
A second copy of that state, kept from printed lines, records or provider listings, would give
different answers exactly when a developer looks, during startup and cleanup.

`up` owes cleanup, so it takes the interrupts and must stay responsive to them.
A process that also holds a terminal mode, such as the alternate screen, must hand it back
before every exit, stop and print, while the terminal driver and the shell decide when its
writes block, as after Ctrl-S, who owns the foreground, and when it stops, as on Ctrl-Z.
A dashboard inside `up` needed a bounded wait or an acknowledgement for each of these, and no
bound was right.

## Decision

`up` rebuilds one read-only status from those owners whenever one of them changes and keeps
it, from its start until it returns, including the cleanup of leftovers at startup and the final
deletion of registrations.
A VM is shown for as long as its reservation lasts, and outside admission for as long as the
cleanup records name it.
A label's queue count sums the latest complete read of each served repository and says how old
it is, and whether a repository is missing from it.
Every message of the session goes through one reporter, which prints it as `up` always did and
keeps the latest 200.
`up` never changes terminal modes.

`up` reads its config, then listens for SIGINT and SIGTERM before it does anything else, the
`gh auth token` lookup included, so a first signal cancels that lookup and kills `gh`.
Once the scheduler runs, the first signal stops it, including its first listing of the
repositories, and a later one exits at once without writing anything first.

A lock that keeps a second `up` of a user away, and the Unix socket `ps.sock`, are in the
user's runtime directory, `gh-runner-<effective user id>` in the sticky system temporary
directory: `/tmp`, or `/private/tmp` on macOS.
It is created with one `mkdir` as owner-only, and an entry already there is used only when it is
a real directory, not a link, that the user owns and only the user may enter.
No other user can then rename it, reach the socket or answer in its place, as the status names
private repositories.
The lock is on the directory itself, which cleaners of old temporary files leave in place.
The data directory keeps its own lock beside the cleanup records, so they have one writer even
when two users' runs share a data directory, as under `sudo`.
A socket that cannot be bound stops `up` before it admits anything, but after it deleted what an
earlier run left.

`up` answers each connection to the socket, one at a time and within a second, with one JSON
snapshot of the status and the latest messages, with its times in whole seconds as of the
answer, and closes it; there is no request.
The snapshot serves the `gh-runner ps` of the same build and is not a stable format.
A client reads to the end and decodes one object, so a reply cut short is an incomplete reply,
and anything else that does not decode, as from another version, is an invalid or unsupported
one.
Each read checks the runtime directory again.

`gh-runner ps` prints one snapshot as text.
`gh-runner ps --watch` is a dashboard in a process of its own, which reads a snapshot every
second and replaces the one it shows with each answer.
It starts only when its input and output are its controlling terminal, under any name such as
`/dev/tty`, and it is in that terminal's foreground, which it checks again right before it
takes the terminal.
It takes the terminal in raw mode on the alternate screen, where Ctrl-C, Ctrl-Z and Ctrl-S
arrive as keys; `q` or Ctrl-C quit it, and so do SIGINT, SIGTERM, SIGHUP and a hangup of
the terminal.
A SIGTSTP from outside restores the terminal before the viewer stops.
It restores the terminal on every way out, a failed setup and a panic included, as far as the
terminal still lets it.
While nothing answers, it says so with the age of the latest answer, and keeps asking.
The dashboard keeps rows for its title, the summaries, one label, one VM and the latest message,
and says what it leaves out, which `gh-runner ps` shows.

`gh-runner image ls` lists the images the recipes of the host's provider build, by their exact
final names, as incus and tart report them.

## Consequences

The dashboard and `ps` show the same state the scheduler acts on.
A viewer that stops reading, panics or is killed delays the next viewer's answer by at most a
second and never the scheduler or its shutdown; a viewer may miss an answer and asks again.
Any number of viewers can run, and none holds anything `up` waits for.
Like any program, `up` blocks when its output does, as after Ctrl-S, until the terminal takes
output again.
A viewer stopped with SIGSTOP or killed with SIGKILL leaves its terminal as it was at that
moment.
A service whose `/tmp` is private to it is not reachable from a viewer's `/tmp`.
A forced exit can leave a socket behind, which serves nothing and the next `up` replaces.
A user can run one `up` at a time, whatever data directory it uses.
An entry another user plants under the runtime directory's name keeps `up` from starting, and
`up` says so, but it cannot read the status.
`ps` and its viewer need Unix sockets, so they do not work on Windows.
Image listing stays out of the provider trait the scheduler uses.

## References

- [ADR 1](0001-providers-are-pluggable-crates.md) and
  [ADR 7](0007-incus-through-its-cli-with-json-output.md) to
  [ADR 10](0010-gh-runner-builds-its-base-images.md), whose providers and recipes `image ls`
  asks.
- [ADR 3](0003-polling-for-queued-jobs-without-webhooks.md) and
  [ADR 11](0011-runners-serve-repositories-by-pattern.md), whose demand reads and rate-limit
  reserve the queue and rate-limit summaries show.
- [ADR 4](0004-one-job-per-fresh-vm.md), [ADR 5](0005-budgets-are-fixed-capacities.md) and
  [ADR 6](0006-runner-labels-derive-from-image-and-size.md), whose VM lifetime, reservations
  and labels the VM table shows.
