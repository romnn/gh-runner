#!/usr/bin/env bash
# Builds the incus image `gh-runner/ubuntu22`: Ubuntu 22.04 provisioned with the actions/runner-images
# packer template of GitHub's `ubuntu-22.04` runners, with a passwordless-sudo `runner` user that
# authorizes gh-runner's SSH key.
#
# `gh-runner image build ubuntu22` runs it with these variables:
#
# - `GH_RUNNER_KEY`: gh-runner's SSH private key.
# - `GH_RUNNER_WORK`: the directory for the runner-images checkout.
# - `GH_RUNNER_STORAGE_POOL`: the storage pool from `gh-runner.toml`, when it names one.
#
# A failed build keeps the earlier image and leaves its VM `gh-runner-build-ubuntu22` for
# inspection; the next build replaces the VM.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source-path=SCRIPTDIR source=incus.sh
. "$here/incus.sh"

image=gh-runner/ubuntu22
vm=gh-runner-build-ubuntu22
user=runner
key=$GH_RUNNER_KEY
# The release GitHub's `ubuntu-22.04` label runs; bump it to follow GitHub, together with the
# patch.
runner_images_tag=ubuntu22/20261111.360
# The packages of Canonical's Ubuntu 22.04 server cloud image, the base of the Azure image GitHub
# provisions.
canonical_manifest=https://cloud-images.ubuntu.com/releases/22.04/release/ubuntu-22.04-server-cloudimg-amd64.manifest
# Every runner's root disk starts at this size, which a runner's `disk` can only grow.
disk=150GiB

require incus packer patch git curl ssh

# The template, its variables and its locals, patched to provision the build VM over SSH.
# The patch applies without fuzz, so a template that changed upstream fails at the changed hunk.
images=$(runner_images "$runner_images_tag")
templates=$images/images/ubuntu/templates-gh-runner
rm -rf "$templates"
mkdir -p "$templates"
cp "$images/images/ubuntu/templates/"{variable,locals}.ubuntu.pkr.hcl "$here/ubuntu22/ssh.pkr.hcl" \
  "$templates/"
patch --quiet --fuzz=0 -o "$templates/build.ubuntu-22_04.pkr.hcl" \
  "$images/images/ubuntu/templates/build.ubuntu-22_04.pkr.hcl" \
  "$here/ubuntu22/build.ubuntu-22_04.pkr.hcl.patch"
# The template's scripts look up about 30 releases through GitHub's API without a login, for which
# GitHub allows 60 requests an hour from this host's address, so their helper waits for the next
# hour's when others used them up.
helpers=images/ubuntu/scripts/helpers/install.sh
git -C "$images" checkout -q -- "$helpers"
patch --quiet --fuzz=0 "$images/$helpers" "$here/ubuntu22/install.sh.patch"

# The template's first step fails on a VM it has already run on, so every build starts from a new
# one.
delete_vm
user_data=$(
  cat <<EOF
#cloud-config
users:
  - name: runner
    shell: /bin/bash
    sudo: "ALL=(ALL) NOPASSWD:ALL"
    groups: [adm, sudo]
    ssh_authorized_keys: ["$(cat "$key.pub")"]
# The linuxcontainers.org cloud image has no SSH server of its own.
packages: [openssh-server]
EOF
)
incus init images:ubuntu/22.04/cloud "$vm" --vm "${pool[@]}" \
  -c limits.cpu="$cpus" -c limits.memory="$memory" -d root,size="$disk" \
  -c cloud-init.user-data="$user_data"
incus start "$vm"
wait_for_ssh 10
# cloud-init reports recoverable errors with a nonzero status, which leave the VM usable.
vm_ssh 'cloud-init status --wait >/dev/null || true'

# The template's scripts edit the base system of Canonical's server cloud image, which the minimal
# image here lacks, so every package of its manifest is installed, except the kernel and boot
# loader the VM brings itself.
# The Azure agent's configuration, which the scripts also edit, is satisfied by an empty file.
packages=$(curl -fsSL "$canonical_manifest" | cut -f1 | grep -v '^snap:' | sed 's/:amd64$//' |
  grep -vE '^(linux-|grub-|os-prober$|shim)' | tr '\n' ' ')
vm_ssh "sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $packages >/dev/null &&
  sudo touch /etc/waagent.conf"

(cd "$templates" && packer build -var image_os=ubuntu22 -var image_version="${runner_images_tag#*/}" \
  -var vm_address="$(vm_ip)" -var ssh_key="$key" .)

# GitHub's runner user belongs to the `docker` group, which the image leaves to the runner's own
# setup.
vm_ssh 'sudo usermod -aG docker runner'

# systemd-networkd makes its DHCP client id from the machine id, so VMs that shared the build VM's
# would get the same IP address.
# Each VM generates its own at its first boot when `/etc/machine-id` is empty and D-Bus's file holds
# no copy to take it from.
vm_ssh 'sudo rm -f /var/lib/dbus/machine-id && sudo truncate -s 0 /etc/machine-id'

incus stop "$vm"
publish "$image" description="gh-runner ubuntu22, actions/runner-images $runner_images_tag"
delete_vm
echo "built the incus image $image"
