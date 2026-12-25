---
title: Base images
description: The images gh-runner builds, and what your own image must provide to run as a runner.
weight: 6
---

# Base images

## The built-in recipes

`gh-runner image build <recipe>` builds a base image on this machine:

| Recipe          | Builds                    | From                                                                                       | Disk              |
| --------------- | ------------------------- | ------------------------------------------------------------------------------------------ | ----------------- |
| `ubuntu22`      | `gh-runner/ubuntu22`      | GitHub's [runner images](https://github.com/actions/runner-images), Ubuntu 22.04           | about 28 GB       |
| `win25`         | `gh-runner/win25`         | GitHub's runner images, Windows Server 2025                                                | about 66 GB       |
| `macos-sequoia` | `gh-runner-macos-sequoia` | [Cirrus Labs' runner image](https://github.com/cirruslabs/macos-image-templates), macOS 15 | about 270 GB      |

A build takes one to several hours; `win25` took about four and a half. `gh-runner image ls` lists
the images built on this machine.

- **ubuntu22** runs GitHub's own template in an incus VM, so a workflow finds largely the same
  tools as on GitHub's `ubuntu-22.04`. Its glibc 2.35 suits binaries meant to run on older Linux systems too.
- **win25** installs Windows Server 2025 from Microsoft's evaluation ISO, pinned by its SHA-256,
  then runs GitHub's template for `windows-2025`. It turns Windows Update off before the template
  runs and leaves it off, so updates cannot restart the VM mid-build and the system stays at the
  ISO's patch level. The tools the template installs are still their newest versions, so two builds
  can differ. The installed system is kept as
  `gh-runner/win25-base-<build>` until the runner image is built from it, so a build that failed in
  the template starts again from there. Evaluation editions must be activated online within 10 days
  and expire 180 days after the installation, so build the image again before then. Their license
  forbids redistributing the image.
- **macos-sequoia** clones Cirrus Labs' Sequoia image with tart, a download of about 220 GB, and
  adds gh-runner's SSH key. tart runs at most two macOS VMs at a time.

## Building your own image

gh-runner's [recipes](https://github.com/romnn/gh-runner/tree/main/crates/gh-runner/recipes) build `ubuntu22`, `win25` and `macos-sequoia`.
Any other image works when it meets the requirements below.

## Requirements

The image accepts gh-runner's SSH key for its guest user and no SSH passwords. The key is
`id_ed25519.pub` in gh-runner's data directory, created the first time gh-runner runs:

- `~/.local/state/gh-runner` on Linux;
- `~/Library/Application Support/gh-runner` on macOS.

| Guest   | User            | Also needs                                                            |
| ------- | --------------- | --------------------------------------------------------------------- |
| Linux   | `runner`        | `sh` and `tar`                                                        |
| Windows | `Administrator` | the OpenSSH server, PowerShell, and the incus property `os=Windows`   |
| macOS   | `admin`         | `sh`, `tar`, and a login shell such as zsh or bash that takes `-l -c` |

A runner's `disk` grows drive `C:` of a Windows guest only when `C:` is its last partition.

## Make it available

With incus, publish a stopped VM as a local image with an alias:

```bash
# A Linux image has no machine id, so each VM generates its own at its first boot.
incus exec my-build-vm -- sh -c 'rm -f /var/lib/dbus/machine-id && truncate -s 0 /etc/machine-id'
incus stop my-build-vm
incus publish my-build-vm --alias my/ubuntu24
# A Windows image carries the property gh-runner reads to pick the Windows guest.
incus publish my-windows-vm --alias my/win22 os=Windows
```

Linux guests commonly derive the id they send to the DHCP server from the machine id, so two VMs
with the same one can get the same IP address.

With tart, the image is any VM in tart's home, as `tart list` shows them. The
[`macos-sequoia`](https://github.com/romnn/gh-runner/blob/main/crates/gh-runner/recipes/macos-sequoia.sh) recipe shows how to clone one from
a registry and add the key.

## Use it

Name the alias or VM as the runner's `image`:

```toml
[[runners]]
repositories = ["owner/*"]
provider = "incus"
image = "my/ubuntu24"
cpus = 16
memory = "32GiB"
```

Jobs request it as `ubuntu24-16c-32g`: the label takes the image name without path, tag and the
prefix `gh-runner-`.

## Start from a recipe

The recipes are bash scripts. The incus ones share their helpers in
[`incus.sh`](https://github.com/romnn/gh-runner/blob/main/crates/gh-runner/recipes/incus.sh): the SSH check, publishing under a final name
only once the build succeeded, and the shared build VM settings. Copying the closest recipe is
the shortest way to a new image.
