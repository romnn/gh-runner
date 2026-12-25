#!/usr/bin/env bash
# Builds the incus image `gh-runner/win25`: Windows Server 2025 Datacenter from Microsoft's
# evaluation ISO, installed without interaction with the VirtIO drivers and SSH for `Administrator`
# with gh-runner's key, then provisioned with the actions/runner-images packer template of GitHub's
# `windows-2025` runners.
# The image keeps the ISO's patch level: the build installs no Windows updates.
#
# `gh-runner image build win25` runs it with these variables:
#
# - `GH_RUNNER_KEY`: gh-runner's SSH private key.
# - `GH_RUNNER_WORK`: the directory for the downloaded ISOs, the setup medium and the
#   runner-images checkout.
# - `GH_RUNNER_STORAGE_POOL`: the storage pool from `gh-runner.toml`, when it names one.
#
# The fresh install is kept as the image `gh-runner/win25-base-<build>`, named after the ISO's
# Windows build, until the runner image is built from it, so a provisioning failure, which can come
# hours in, does not repeat the install.
# The evaluation license runs for 180 days from the install, so every runner image gets an install of
# its own: a base that is older than the runner image was used for it already.
# A failed build keeps the earlier images and leaves its VM `gh-runner-build-win25` for inspection;
# the next build replaces the VM.
set -euo pipefail
# The setup medium holds the Administrator password, so everything the build writes is private.
umask 077

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source-path=SCRIPTDIR source=incus.sh
. "$here/incus.sh"

# The Windows build of the evaluation ISO, January 2026's update.
windows_build=26100.32230
image=gh-runner/win25
base_image=gh-runner/win25-base-$windows_build
vm=gh-runner-build-win25
user=Administrator
key=$GH_RUNNER_KEY
work=$GH_RUNNER_WORK
# The release GitHub's `windows-2025` label runs; bump it to follow GitHub, together with the
# patch.
runner_images_tag=win25/20261101.318
# Every runner's system disk starts at this size, which a runner's `disk` can only grow.
disk=256GiB
# The ISO itself, not the evaluation center's link to it, which moves on to newer ISOs.
windows_iso_url=https://software-static.download.prss.microsoft.com/dbazure/998969d5-f34g-4e03-ac9d-1f9786c66749/26100.32230.260111-0550.lt_release_svc_refresh_SERVER_EVAL_x64FRE_en-us.iso
windows_iso_sha256=7b052573ba7894c9924e3e87ba732ccd354d18cb75a883efa9b900ea125bfd51
# Fedora's VirtIO driver ISO as qemus/virtiso republishes it, trimmed to the drivers:
# fedorapeople.org answers scripted downloads with a bot challenge.
virtio_iso_url=https://github.com/qemus/virtiso/releases/download/v0.1.302-1/virtio-win-0.1.302.iso
virtio_iso_sha256=202eb6c418c2df17cca35bd95fcbf3b770a5bfb17455f4c9a9652a5591a57ac7

# Downloads a URL to a file unless the file is there, and checks the file's SHA-256 checksum; an
# interrupted download resumes.
download() {
  local url=$1 file=$2 sha256=$3
  if [[ ! -f "$file" ]]; then
    curl -fL -C - -o "$file.partial" "$url"
    mv "$file.partial" "$file"
  fi
  if ! echo "$sha256  $file" | sha256sum -c --quiet; then
    rm "$file"
    echo "$file has an unexpected checksum; the next build downloads it again" >&2
    exit 1
  fi
}

# The ISO's UEFI loader boots from it only on a key press, which OVMF also reads from the serial
# console.
# The prompt shows within seconds of power-on; a key press any later could land on setup's Cancel
# button.
# `--foreground` keeps the console command in the recipe's process group, which `image build`
# signals and waits for; without it, `timeout` moves itself and the command into a group of their
# own.
press_any_key() {
  (for _ in $(seq 15); do printf ' '; sleep 1; done) |
    timeout --foreground 20 script -qfec "incus console $vm" /dev/null >/dev/null 2>&1 || true
}

# Installs Windows on a new VM and publishes it as the base image.
install() {
  local isos=$work/iso staging=$work/setup medium=$work/setup.iso
  mkdir -p "$isos"
  local windows_iso=$isos/winserver2025-eval-$windows_build.iso
  download "$windows_iso_url" "$windows_iso" "$windows_iso_sha256"
  download "$virtio_iso_url" "$isos/virtio-win.iso" "$virtio_iso_sha256"

  # The setup medium: the answer file, the first-logon script, the key it authorizes, and the
  # VirtIO storage and network drivers.
  # Setup needs the Administrator password for its one automatic logon, which the first-logon
  # script then turns off along with SSH password logins.
  # The password also stays in the work directory, for logging on at the build VM's screen.
  # It reaches the answer file through Bash alone, never through a process's arguments.
  local password answer_file
  password=Ci-$(od -An -tx1 -N12 /dev/urandom | tr -d ' \n')!
  printf '%s\n' "$password" >"$work/administrator-password"
  if [[ -d "$staging" ]]; then
    chmod -R u+w "$staging"
  fi
  rm -rf "$staging" "$medium"
  mkdir -p "$staging/drivers"
  answer_file=$(<"$here/win25/autounattend.xml")
  printf '%s\n' "${answer_file//ADMIN_PASSWORD/"$password"}" >"$staging/autounattend.xml"
  cp "$here/win25/firstlogon.ps1" "$staging/"
  cp "$key.pub" "$staging/authorized_keys"
  # The ISO's directories are read-only, which `auto_chmod_on` lets the extraction write into.
  xorriso -report_about WARNING -osirrox on:auto_chmod_on -indev "$isos/virtio-win.iso" \
    -extract /NetKVM/2k25/amd64 "$staging/drivers/NetKVM" \
    -extract /vioscsi/2k25/amd64 "$staging/drivers/vioscsi"
  xorriso -as mkisofs -quiet -J -r -V GH_RUNNER_SETUP -o "$medium" "$staging"

  delete_vm
  # Secure Boot is off because the runner image turns on test signing, as GitHub's does.
  # The system disk stays on incus's default VirtIO SCSI bus, which the incus provider gives every
  # runner; setup loads its driver from the setup medium.
  incus init "$vm" --empty --vm "${pool[@]}" \
    -c limits.cpu="$cpus" -c limits.memory="$memory" -c security.secureboot=false \
    -d root,size="$disk"
  # Without a network card for the firmware to try network boot on first, it goes from the empty
  # disk straight to the install ISO; the card goes in once setup runs.
  incus config device add "$vm" eth0 none
  # incus attaches ISO images through VirtIO SCSI, which Windows setup cannot read: it looks for
  # its install media before it loads any driver from the answer file.
  # So both media hang off the machine's built-in AHCI controller instead, the install ISO with a
  # boot index after the root disk's.
  # QEMU opens them before it drops to an unprivileged user that cannot lock them; they are
  # read-only anyway.
  local media=(
    -drive "file=$windows_iso,media=cdrom,if=none,id=install,readonly=on,file.locking=off"
    -device "ide-cd,drive=install,bus=ide.0,bootindex=9"
    -drive "file=$medium,media=cdrom,if=none,id=setup,readonly=on,file.locking=off"
    -device "ide-cd,drive=setup,bus=ide.1"
  )
  incus config set "$vm" raw.qemu="${media[*]}"
  incus start "$vm"
  press_any_key
  # Once setup runs, the placeholder goes and the profile's network card takes its place; after
  # setup's first restart the firmware boots the disk, ahead of any network boot.
  sleep 60
  incus config device remove "$vm" eth0
  # Setup copies the image, restarts twice, and logs on once to run the first-logon script.
  wait_for_ssh 60
  check_key_only_ssh
  incus stop "$vm"
  incus config unset "$vm" raw.qemu
  publish "$base_image" os=Windows description="gh-runner win25 before provisioning"
  delete_vm
  chmod -R u+w "$staging"
  rm -rf "$staging" "$medium"
}

# Provisions a new VM from the base image with the runner-images template and publishes it.
provision() {
  # The template, its variables and its locals, patched to provision the build VM over SSH.
  # The patch applies without fuzz, so a template that changed upstream fails at the changed hunk.
  local images templates
  images=$(runner_images "$runner_images_tag")
  templates=$images/images/windows/templates-gh-runner
  rm -rf "$templates"
  mkdir -p "$templates"
  cp "$images/images/windows/templates/"{variable,locals}.windows.pkr.hcl \
    "$here/win25/ssh.pkr.hcl" "$templates/"
  patch --quiet --fuzz=0 -o "$templates/build.windows-2025.pkr.hcl" \
    "$images/images/windows/templates/build.windows-2025.pkr.hcl" \
    "$here/win25/build.windows-2025.pkr.hcl.patch"
  # The template's tests check the Windows updates its update steps install, which the patch
  # leaves out.
  local tests=images/windows/scripts/tests/WindowsFeatures.Tests.ps1
  git -C "$images" checkout -q -- "$tests"
  patch --quiet --fuzz=0 "$images/$tests" "$here/win25/WindowsFeatures.Tests.ps1.patch"

  # The template's first steps fail on a VM it has already run on, so every build starts from a
  # new one.
  delete_vm
  incus init "$base_image" "$vm" --vm "${pool[@]}" \
    -c limits.cpu="$cpus" -c limits.memory="$memory" -c security.secureboot=false
  incus start "$vm"
  wait_for_ssh 15
  # Windows Update goes off before the template runs, for the reasons `win25/settle.ps1` gives.
  # PowerShell runs a script it reads from standard input line by line and misses multi-line
  # statements, so the script goes as one command, encoded as Base64 of its UTF-16 text.
  local settle
  settle=$(iconv -f UTF-8 -t UTF-16LE "$here/win25/settle.ps1" | base64 -w0)
  vm_ssh "powershell -NoProfile -NonInteractive -EncodedCommand $settle"
  # The template creates an install user with this password and runs its elevated steps as it;
  # packer reads it from the environment, which keeps it out of process arguments.
  # The template keeps its temporary files on Azure's resource disk, `D:`, which this VM lacks.
  local install_password
  install_password=P@$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n')
  (cd "$templates" && PKR_VAR_install_password=$install_password packer build \
    -var image_os=win25 -var image_version="${runner_images_tag#*/}" -var 'temp_dir=C:\temp' \
    -var vm_address="$(vm_ip)" -var ssh_key="$key" .)

  check_key_only_ssh
  incus stop "$vm"
  publish "$image" os=Windows requirements.secureboot=false \
    description="gh-runner win25, actions/runner-images $runner_images_tag"
  delete_vm
  local base
  base=$(image_fingerprint "$base_image")
  incus image alias delete "$base_image"
  delete_unnamed_image "$base"
}

require incus packer patch git curl ssh xorriso script sha256sum iconv base64
# The install media reach QEMU through `raw.qemu`, which incus splits like a shell command line and
# QEMU splits again at commas.
case "$work" in
*[[:space:]\"\'\\,]*)
  echo "the work directory $work contains a space, quote, backslash or comma, which the install" \
    "media's path cannot carry; set XDG_STATE_HOME to a path without them" >&2
  exit 1
  ;;
*) ;;
esac
installed=$(image_uploaded "$base_image")
built=$(image_uploaded "$image")
if [[ -z "$installed" || "$built" > "$installed" ]]; then
  install
fi
provision
echo "built the incus image $image"
