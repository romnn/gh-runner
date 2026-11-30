# Building your own image

gh-runner's [recipes](../crates/gh-runner/recipes) build `ubuntu22`, `win25` and `macos-sequoia`.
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

## Make it available

With incus, publish a stopped VM as a local image with an alias:

```bash
incus publish my-build-vm --alias my/ubuntu24
# A Windows image also carries the property gh-runner reads to pick the Windows guest.
incus publish my-windows-vm --alias my/win22 os=Windows
```

With tart, the image is any VM in tart's home, as `tart list` shows them. The
[`macos-sequoia`](../crates/gh-runner/recipes/macos-sequoia.sh) recipe shows how to clone one from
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
[`incus.sh`](../crates/gh-runner/recipes/incus.sh): the SSH check, publishing under a final name
only once the build succeeded, and the shared build VM settings. Copying the closest recipe is
the shortest way to a new image.
