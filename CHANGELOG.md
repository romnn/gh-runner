# Changelog

## Unreleased

- While `gh-runner up` serves, it tries every 5 minutes again to delete a runner registration that
  GitHub refused to delete, also one that an earlier run left. A runner that GitHub counted busy for a
  while no longer stops an idle `up` that loses its network.
- VMs of the `ubuntu22` image each generate their own machine id, so each gets an IP address of its
  own. Build the image again with `gh-runner image build ubuntu22` to get this, and clear the machine
  id of a Linux image of your own before you publish it, as the page on base images shows.
- gh-runner assigns each incus VM a free IPv4 address before it starts, and incus lets the VM use no
  other, where incus leases the addresses on a Linux bridge, as on its default `incusbr0`. This needs
  full access to incus, as members of the group `incus-admin` have, and a network interface without
  `vlan` settings.
- `gh-runner up` deletes each incus VM in the remote and project it was launched in, so
  `incus project switch` or `incus remote switch` no longer makes it lose the VMs it runs.
- incus VMs no longer start again when the host restarts, so after a crash `gh-runner up` deletes
  the VMs it left behind instead of failing on a VM that incus is booting.
- A VM that is ready to register no longer leaves while its job is still queued, when another runner
  took a job seconds before.
- A runner that has waited 10 minutes beside a job queued just as long, as in a VM that cannot reach
  GitHub, is replaced by a new VM, and `gh-runner up` names the file with a retired runner's output.
- When VMs of one label cannot launch, as without the disk space or the image they need, the
  repository's jobs for other labels no longer wait for them.
- `gh-runner image build ubuntu22` needs no GitHub login and gives its build VM no token. It looks up
  about 30 releases through GitHub's API, which allows 60 requests an hour without a login, and
  waits up to an hour when they are used up.
- `gh-runner image build win25` installs Windows again for every image it builds, so a new image's 180
  days of evaluation start with it.
- `disk` also grows drive `C:` of Windows runners, where it is the last partition, as on `win25`.
- `gh-runner image build ubuntu22` and `win25` use only commands that incus 6.0.0 has, which Ubuntu
  24.04 ships, instead of stopping at `unknown command "get-current"`.
- The messages `gh-runner up` prints while it runs, which `gh-runner ps` repeats, each stay on one
  line and hold no control characters, also where they quote what a VM printed. A runner's log keeps
  the first 64 KiB of each of its two outputs.

## v0.2.1

- `gh-runner ps --watch` draws its phase glyphs from the few that every common monospace font has,
  so they line up in fonts such as SF Mono and Ubuntu Sans Mono, and shows a selected VM's row in
  the terminal's own colors reversed, which stays readable in every theme.
- Windows runners run their jobs in `C:\a`, as short a path as hosted runners' `D:\a`, instead of
  below the guest user's home, so builds whose paths a hosted runner keeps within Windows' 260
  characters, such as CMake sub-projects under MSBuild, no longer exceed them.

## v0.2.0

- A launch that a provider refuses for lack of capacity, as an incus `dir` pool while it creates
  another VM, or tart at its two VMs, gives each reason once until a launch on that provider gets
  through, instead of on every poll, and no longer reports the VM it never created as gone.
- `gh-runner up` creates one VM at a time in an incus `dir` pool, and only while incus's
  filesystems have room for the two copies of the image it writes and 10 GiB more, so concurrent
  launches no longer fill the disk; a launch that does not fit says why and is retried later.
- A stop of `gh-runner up` also asks Windows runners to end their jobs, and waits up to a minute
  before it deletes their VMs, so GitHub ends their jobs at once and deletes their runners.
- `other_runners_grace_secs` lets a VM that is ready to register wait, for up to that many seconds,
  while another machine's gh-runner has an idle runner online that could take its job, so machines
  that serve the same repositories no longer all register a runner for one job.
- `gh-runner up` says at startup when its incus storage pool uses the `dir` driver, which copies
  the whole image for every VM, and links to the page on copy-on-write pools.
- `gh-runner up` no longer panics when its output can no longer be written, as when the `tee` it
  writes to exits at Ctrl-C, so the stop still deletes its VMs and runner registrations.
- A runner's VM deletion that keeps failing for the same reason says so once, with the retry every
  30 seconds, instead of on every try, and names a VM that incus is still creating as such.
- A stop of `gh-runner up` asks Linux and macOS runners to end their jobs, and waits up to a minute
  before it deletes their VMs, so GitHub can end the jobs at once and delete their runners.
  A terminal's Ctrl-C no longer cuts off the runners' SSH sessions.
- **Breaking:** a runner's default label drops the prefix `gh-runner-` of its image name, so the
  tart VM `gh-runner-macos-sequoia` gives the label `macos-sequoia-4c-8g`, like `ubuntu22-4c-8g`
  for the incus image `gh-runner/ubuntu22`. Workflows request the new label, or the runner sets
  `name = "gh-runner-macos-sequoia"` to keep the old one.
- `gh-runner image build macos-sequoia` no longer fails at its check of the SSH login methods,
  and leaves gh-runner's key as the only one authorized for the image's `admin` user.
- macOS jobs get the `PATH` and variables of the image's login shell, so the image's tools,
  such as Homebrew and Node.js, are found.
- `gh-runner up` keeps the record of a VM whose creation was cut short until it deletes the
  VM, or for 24 hours if the VM never appears, so such a VM is no longer left behind; a stop
  now deletes the VMs of the runners it cancelled, and the cleanup at startup ends at Ctrl-C or
  after two minutes, admitting nothing.
- When `gh-runner up` stops on its own, as when a served repository turns public, the first
  Ctrl-C no longer exits it in the middle of its cleanup; the second one exits at once.
- Idle runners of `gh-runner up` no longer all retire while a job waits for one of them: each
  retires only while the others still cover the queued jobs, and a single idle runner stays
  while a job for its label is queued.
- `gh-runner up` keeps a runner registration whose deletion GitHub answers with 404 until the
  runner's VM is deleted, as GitHub answers so also for a repository the `gh` login can no
  longer see, so the public-repository check still covers that repository while the runner
  may run; GitHub removes such a forgotten registration within a day.
- Once a stop of `gh-runner up` began, a runner it admitted earlier no longer launches its VM
  unless the launch had already started.
- `gh-runner up` keeps a runner whose VM it could not delete until the VM is gone: it tries
  again every 30 seconds and once more when it stops, and the runner's repository stays under
  the public-repository check meanwhile, so `up` stops when that repository goes out of sight,
  or turns public while the runner's kind does not list its id; from the start of a stop, `up`
  deletes the runner registrations, those of runners it cancels included.
- A runner of `gh-runner up` registers right after one read of its repository's jobs and of the
  repository itself confirms it, with no request in between, and a read that would have to wait
  for a GitHub rate limit, or during which one begins, is dropped and made again later, so no
  runner is confirmed or allowed to retire from a job count that such a wait made old.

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
