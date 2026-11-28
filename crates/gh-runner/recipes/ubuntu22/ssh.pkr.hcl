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
  ssh_username         = "runner"
  ssh_private_key_file = var.ssh_key
  # Packer reads no SSH configuration and forwards no ports, but forwards the user's agent unless
  # told not to.
  ssh_disable_agent_forwarding = true
}
