# The build VM that packer provisions over SSH, in place of the template's Azure builder.

variable "vm_address" {
  type = string
}

variable "ssh_key" {
  type = string
}

source "null" "ssh" {
  communicator         = "ssh"
  ssh_host             = var.vm_address
  ssh_username         = "Administrator"
  ssh_private_key_file = var.ssh_key
  # Packer reads no SSH configuration and forwards no ports, but forwards the user's agent unless
  # told not to.
  ssh_disable_agent_forwarding = true
  ssh_timeout          = "30m"
}

locals {
  # Packer's default PowerShell command, adapted to the SSH session the template runs in here
  # instead of GitHub's WinRM session.
  # Packer offers no variable for a step's `execution_policy`, so every step bypasses the policy,
  # which allows whatever the steps' own `unrestricted` or `remotesigned` would.
  ssh_execute_command = format("powershell -executionpolicy bypass \"& { %s }\"", join("; ", [
    "if (Test-Path variable:global:ProgressPreference) { set-variable -name variable:global:ProgressPreference -value 'SilentlyContinue' }",
    # PowerShell reports a missing script with an exit code of zero.
    "if (-not (Test-Path '{{.Path}}')) { Write-Error 'the uploaded script is missing'; exit 1 }",
    # An SSH session inherits the environment sshd started with, while a WinRM session reads it
    # from the registry, where earlier steps put tools such as Python on the machine PATH.
    # `Update-Environment` is the image's own, and exists once an earlier step has installed it.
    "if (Get-Command Update-Environment -ErrorAction SilentlyContinue) { Update-Environment }",
    ". {{.Vars}}",
    "&'{{.Path}}'",
    "$code = $LastExitCode",
    # Packer uploads every script to `C:\Windows\Temp`, and the image's cleanup deletes the
    # directory, which over WinRM survives because the session holds files in it.
    "New-Item -ItemType Directory -Force -Path $env:SystemRoot\\Temp | Out-Null",
    "exit $code",
  ]))
}
