# Opens SSH to the Administrator account with gh-runner's key alone, on the first logon after setup.
# `autounattend.xml` runs it from the setup medium, whose drive it passes.
param([string] $Medium)
$ErrorActionPreference = 'Stop'

# Setup's automatic logon, which started this script, leaves the Administrator password in the
# registry and allows one more automatic logon.
$winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Set-ItemProperty $winlogon -Name AutoAdminLogon -Value '0'
Remove-ItemProperty $winlogon -Name DefaultPassword, AutoLogonCount -ErrorAction SilentlyContinue

# Windows Server 2025 ships the OpenSSH server installed but stopped.
if ((Get-WindowsCapability -Online -Name 'OpenSSH.Server*').State -ne 'Installed') {
  Add-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0'
}
Set-Service sshd -StartupType Automatic
Start-Service sshd
if (-not (Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue)) {
  New-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -DisplayName 'OpenSSH Server' -Enabled True `
    -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22
}
# The built-in rule admits only the Private profile, and Windows puts the VM's network in Public.
Set-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -Profile Any -Enabled True

# Administrators authenticate against this one file, which sshd ignores unless only
# Administrators and SYSTEM can access it.
$keys = Join-Path $env:ProgramData 'ssh\administrators_authorized_keys'
Copy-Item (Join-Path $Medium 'authorized_keys') $keys -Force
icacls.exe $keys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null

# Keys only: sshd takes the first value it reads for an option, and its default configuration ends
# in a `Match` block, so these lines go first.
# sshd writes its configuration from the default on its first start.
$config = Join-Path $env:ProgramData 'ssh\sshd_config'
if (-not (Test-Path $config)) {
  Copy-Item (Join-Path $env:SystemRoot 'System32\OpenSSH\sshd_config_default') $config
}
$settings = @('PasswordAuthentication no', 'KbdInteractiveAuthentication no')
Set-Content -Path $config -Encoding ascii -Value ($settings + (Get-Content $config))
Restart-Service sshd

# The build runs for hours; an expiring password or a sleeping VM would end it.
net accounts /maxpwage:unlimited | Out-Null
powercfg /change standby-timeout-ac 0
