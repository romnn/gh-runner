# 20. A ready runner may wait for other machines' runners

**Status:** accepted · **Date:** 2026-11-30

## Context

`gh-runner up` on several machines for the same repositories and labels starts a VM per queued
job on each machine, and each registers a runner.
GitHub gives the job to one of them, and the others wait until they retire.
The repository's runner list shows the other machines' runners, with `status` and `busy`.
Measured on 2026-11-30 (issue #4):

- a runner that stops polling, whether its machine died, its network was cut or its process hung,
  shows `offline` about 50 seconds later;
- a hung runner still shown `online` takes a newly queued job at once and shows `busy`; GitHub
  queues the job again about 90 seconds later, when it deletes the registration;
- a healthy idle runner takes a queued job within 3 seconds;
- a VM boots in minutes on an incus `dir` pool, so a job is minutes old when the first runner of any
  machine is ready.

## Decision

`other_runners_grace_secs` in the config, absent or 0 by default, turns the wait on.
When a runner is ready to register, the read that answers it also reads the first page of the
repository's runners, 100 of them, before the repository's row, which stays last.
That read is skipped when the rate limit could spare no request above the reserve for the row, and
cut short after 5 seconds, the interval of a confirmation read; either way it shows no other
runner.
Another machine's idle runner is one that is `online`, not `busy`, named `gh-runner-…`, not among
this machine's registration records, and has exactly the label of the ready runner (compared
without case).
This machine's registered runners without a job cover the queued jobs first, as before.
While the other machines' idle runners could take every job left, the ready runner keeps its VM
and asks again at the next read, every 5 seconds; it leaves when no job is left for it, and
registers once the grace has passed since it first became ready, even when it asks again after a
rate-limit backoff.
A runner list that cannot be read shows no other runner.
Admission and retirement count this machine's runners only, as before.

## Consequences

A job that goes to another machine's runner costs this machine a VM boot, but no registration and
no idle wait of 10 minutes.
The wait is bounded per ready VM, from the moment it is ready, so a runner that never takes the job
delays it by at most the grace, and a list of runners that changes from read to read cannot
renew it.
A job's age cannot bound the wait, since a job is older than any useful grace by the time a VM is
ready.
Two machines whose runners are ready at the same moment, before either is listed, still both
register, as before.
Each waiting read costs one more API request; another machine's runner beyond the first 100 is not
seen, which costs at most a registration, as before.
A runner of another machine whose host name matches this one's counts as another machine's, as
only the registration records name this machine's runners.

## References

- [ADR 3](0003-polling-for-queued-jobs-without-webhooks.md)
- [ADR 4](0004-one-job-per-fresh-vm.md)
- `Admission::confirm` in `crates/gh-runner-core/src/admission.rs`
- `idle_peer_labels` in `crates/gh-runner-core/src/demand.rs`
- [Issue #4](https://github.com/romnn/gh-runner/issues/4)
