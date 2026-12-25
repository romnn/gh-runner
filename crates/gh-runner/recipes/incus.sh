# shellcheck shell=bash disable=SC2034,SC2154 # The sourcing recipe sets or reads these variables.
# Helpers the incus recipes share.
# A recipe sets `vm`, the name of its build VM, `user`, the guest user gh-runner's key logs in as,
# and `key`, that private key, before it calls them, and creates its VM with `pool`, `cpus` and
# `memory`.

# Fails unless every named program is installed; `type -P` skips the `incus` function below.
require() {
  local program missing=()
  for program in "$@"; do
    type -P "$program" >/dev/null || missing+=("$program")
  done
  if ((${#missing[@]})); then
    echo "this recipe needs ${missing[*]}" >&2
    exit 1
  fi
}

# incus reads instance configuration from a standard input that is not a terminal, and would wait
# on it forever.
# It translates what it prints, which these helpers read.
incus() {
  LC_ALL=C command incus "$@" </dev/null
}

# The arguments that put a new VM on the storage pool from `gh-runner.toml`, or on incus's default
# pool when it names none.
pool=()
if [[ -n "${GH_RUNNER_STORAGE_POOL:-}" ]]; then
  pool=(-s "$GH_RUNNER_STORAGE_POOL")
fi

# The raw query in `publish` names the current project in its URL, so the name must need no
# encoding there.
# incus 6.0.0, which Ubuntu 24.04 ships, has no command that prints the name alone; `incus info`
# prints YAML, which quotes a name that reads as a number.
project=$(incus info | sed -n 's/^  project: //p' | tr -d '"')
if [[ ! "$project" =~ ^[A-Za-z0-9_.-]+$ ]]; then
  echo "the incus project name '$project' has characters other than A-Z, a-z, 0-9, _, . and -" >&2
  exit 1
fi
# Every later incus command uses the project checked here, even if the current one changes
# during the build.
export INCUS_PROJECT="$project"

# Half the host's CPUs build the image, and a build needs 16 GiB of memory.
cpus=$(($(nproc) / 2 > 2 ? $(nproc) / 2 : 2))
memory=16GiB

# Prints the IPv4 address a managed network leased to the build VM's network card, or nothing yet.
# Windows runs no incus agent to report its address, so both recipes read the lease, as the incus
# provider does for such guests.
vm_ip() {
  local mac network address
  mac=$(incus config get "$vm" volatile.eth0.hwaddr)
  [[ -n "$mac" ]] || return 0
  # incus 6.0.0 cannot select the columns: the networks' are the name, the type and whether incus
  # manages it, then others, and the leases' the host name, the MAC address and the IP address.
  for network in $(incus network list -f csv | awk -F, '$3 == "YES" { print $1 }'); do
    address=$(incus network list-leases "$network" -f csv |
      awk -F, -v mac="$mac" '!found && tolower($2) == tolower(mac) && $3 ~ /^[0-9.]+$/ { print $3; found = 1 }')
    if [[ -n "$address" ]]; then
      echo "$address"
      return 0
    fi
  done
}

# The options of every SSH call to the build VM, isolated as gh-runner's own: the user's SSH
# configuration, agent and other keys stay out, nothing is forwarded, and the VM's host key, new on
# every build, is neither checked nor kept.
ssh_options=(-F none -o IdentitiesOnly=yes -o ForwardAgent=no -o ClearAllForwardings=yes
  -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10)

vm_ssh() {
  local address
  address=$(vm_ip)
  [[ -n "$address" ]] || return 1
  ssh "${ssh_options[@]}" -i "$key" -o LogLevel=ERROR "$user@$address" "$@"
}

# Waits up to the given number of minutes for the build VM to accept an SSH login.
wait_for_ssh() {
  local minutes=$1
  for _ in $(seq $((minutes * 6))); do
    if vm_ssh exit 2>/dev/null; then
      return 0
    fi
    sleep 10
  done
  echo "$vm did not accept an SSH login within $minutes minutes" >&2
  return 1
}

# Fails unless the build VM accepts gh-runner's key and its SSH server offers no other way to log
# in, such as a password.
# The server lists the methods it accepts in its answer to the client's first request, which
# carries no credentials.
check_key_only_ssh() {
  local methods
  vm_ssh exit
  # ssh ends each line of its debug output with a carriage return.
  methods=$(ssh "${ssh_options[@]}" -v -o PubkeyAuthentication=no "$user@$(vm_ip)" exit 2>&1 |
    sed -n 's/^debug1: Authentications that can continue: //p' | sed -n 1p | tr -d '\r') || true
  if [[ "$methods" != publickey ]]; then
    echo "$vm offers the SSH login methods '$methods', not only publickey" >&2
    return 1
  fi
}

delete_vm() {
  if incus info "$vm" >/dev/null 2>&1; then
    incus delete --force "$vm"
  fi
}

# Prints the fingerprint of the local image with the given alias, or nothing when there is none.
image_fingerprint() {
  incus image info "$1" 2>/dev/null | awk '/^Fingerprint:/ { print $2 }' || true
}

# Prints when the local image with the given alias was added, in UTC and in a form that sorts by
# time, or nothing when there is none.
image_uploaded() {
  local image
  image=$(image_fingerprint "$1")
  if [[ -n "$image" ]]; then
    incus query "/1.0/images/$image?project=$project" |
      sed -n 's/^.*"uploaded_at": *"\([^"]*\)".*$/\1/p'
  fi
}

# Deletes the image with the given fingerprint once a listing shows that no alias names it.
delete_unnamed_image() {
  local image=$1 aliases
  if ! aliases=$(incus image list "$image" -f csv -c L); then
    echo "kept the image $image, because listing its aliases failed" >&2
  elif [[ -z "$aliases" ]]; then
    incus image delete "$image"
  fi
}

# Publishes the stopped build VM as the local image named by the first argument; the other
# arguments are image properties.
# The new image takes the name only once it is complete, so a failed build keeps the earlier image
# under that name.
# zstd packs a provisioned disk of tens of gigabytes several times faster than incus's default gzip.
publish() {
  local alias=$1 staged=$1-new earlier new
  shift
  incus publish "$vm" --alias "$staged" --reuse --compression zstd "$@"
  new=$(image_fingerprint "$staged")
  earlier=$(image_fingerprint "$alias")
  if [[ -z "$earlier" ]]; then
    incus image alias rename "$staged" "$alias"
    return
  fi
  # The incus command line cannot point an alias at another image, so its API does, which keeps the
  # name on a complete image throughout.
  # A raw query leaves out the project the other commands use, so it names that project itself.
  incus query -X PATCH "/1.0/images/aliases/${alias//\//%2F}?project=$project" \
    --data "{\"target\": \"$new\"}"
  incus image alias delete "$staged"
  delete_unnamed_image "$earlier"
}

# Prints the directory of a checkout of actions/runner-images at the given tag, cloning it on first
# use.
runner_images() {
  local tag=$1 directory=$GH_RUNNER_WORK/runner-images-${1//\//-}
  if [[ ! -d "$directory" ]]; then
    rm -rf "$directory.partial"
    git clone -q -c advice.detachedHead=false --depth 1 --branch "$tag" \
      https://github.com/actions/runner-images "$directory.partial" >&2
    mv "$directory.partial" "$directory"
  fi
  echo "$directory"
}
