#!/usr/bin/env bash
# Builds the tart VM `gh-runner-macos-sequoia` from Cirrus Labs' `macos-runner:sequoia` image, which
# installs the software of GitHub's `macos-15` runners, with SSH for the image's `admin` user by
# gh-runner's key alone.
# tart reads a name with a `/` as a remote image, so the local VM's name has none.
#
# `gh-runner image build macos-sequoia` runs it with these variables:
#
# - `GH_RUNNER_KEY`: gh-runner's SSH private key.
# - `GH_RUNNER_WORK`: the directory for the log of the build VM.
# - `TART_HOME`: the tart home from `gh-runner.toml`, when it names one.
#
# The image is a download of about 220 GB that unpacks to about 270 GB.
# A build that fails before its VM passed the SSH checks keeps the earlier VM and leaves its own
# VM `gh-runner-build-macos-sequoia` for inspection; the next build replaces it.
set -euo pipefail

image=ghcr.io/cirruslabs/macos-runner:sequoia
vm=gh-runner-macos-sequoia
# The VM is prepared under this name and cloned to `vm` when it is done, so `vm` only names a
# finished one.
build=gh-runner-build-macos-sequoia
key=$GH_RUNNER_KEY
log=$GH_RUNNER_WORK/tart-run.log

if ! command -v tart >/dev/null; then
  echo "this recipe needs tart" >&2
  exit 1
fi

delete_vm() {
  if tart get "$1" >/dev/null 2>&1; then
    # A VM that is not running refuses to stop.
    tart stop "$1" >/dev/null 2>&1 || true
    tart delete "$1"
  fi
}

# The options of every SSH call to the build VM, isolated as gh-runner's own: the user's SSH
# configuration, agent and other keys stay out, nothing is forwarded, and the VM's host key, new on
# every build, is neither checked nor kept.
ssh_options=(-F none -o IdentitiesOnly=yes -o ForwardAgent=no -o ClearAllForwardings=yes
  -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10)

# Prints the SSH login methods the build VM offers.
# The server lists them in its answer to the client's first request, which carries no credentials.
# ssh ends each line of its debug output with a carriage return.
login_methods() {
  ssh "${ssh_options[@]}" -v -o PubkeyAuthentication=no "admin@$address" exit 2>&1 |
    sed -n 's/^debug1: Authentications that can continue: //p' | sed -n 1p | tr -d '\r' || true
}

delete_vm "$build"
# Cloning a remote image pulls it first.
tart clone "$image" "$build"
mkdir -p "$GH_RUNNER_WORK"
tart run --no-graphics "$build" >"$log" 2>&1 &
run=$!
# Killing `tart run` stops the VM when the build fails.
trap 'kill "$run" 2>/dev/null || true' EXIT

# The image's guest agent runs commands before any key is authorized.
for attempt in $(seq 60); do
  if tart exec "$build" true 2>/dev/null; then
    break
  fi
  if ! kill -0 "$run" 2>/dev/null || ((attempt == 60)); then
    echo "$build did not start its guest agent; see $log" >&2
    exit 1
  fi
  sleep 5
done
# The image's `admin` has a documented password, which SSH stops accepting.
# sshd takes the first value it reads for an option, and the main configuration includes
# `sshd_config.d` at its top, where `000-` sorts first.
# launchd starts sshd anew for every connection, so the change applies at once.
tart exec -i "$build" sh -c 'mkdir -p ~/.ssh && chmod 700 ~/.ssh &&
  cat >~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys' <"$key.pub"
tart exec "$build" sudo sh -c 'printf "%s\n" "PasswordAuthentication no" \
  "KbdInteractiveAuthentication no" >/etc/ssh/sshd_config.d/000-gh-runner.conf'

# The login gh-runner makes
address=$(tart ip --wait 120 "$build")
for attempt in $(seq 12); do
  if ssh "${ssh_options[@]}" -i "$key" -o LogLevel=ERROR "admin@$address" true; then
    break
  fi
  if ((attempt == 12)); then
    echo "$build does not accept gh-runner's SSH key for admin" >&2
    exit 1
  fi
  sleep 5
done
methods=$(login_methods)
if [[ "$methods" != publickey ]]; then
  echo "$build offers the SSH login methods '$methods', not only publickey" >&2
  exit 1
fi

tart stop "$build"
wait "$run" || true
trap - EXIT
# A clone on APFS shares the disk's blocks, and `--overwrite` replaces the earlier VM in one step.
tart clone --overwrite "$build" "$vm"
tart delete "$build"
echo "built the tart VM $vm"
