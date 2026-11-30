# Turns Windows Update off for the build and waits until servicing is idle.
# The build installs no Windows updates: the image keeps the patch level of the evaluation ISO.
# Windows Update would otherwise install them on its own and restart the VM in the middle of a step,
# whatever the template's policy says, and leave restarts pending that block its cleanup.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# PowerShell reports an error to a redirected stream as CLIXML, which the build log would show raw.
trap { [Console]::Error.WriteLine($_); exit 1 }

$au = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU'
New-Item -Path $au -Force | Out-Null
Set-ItemProperty -Path $au -Name NoAutoUpdate -Value 1 -Type DWord
Set-ItemProperty -Path $au -Name AUOptions -Value 1 -Type DWord
# Windows Update and its Update Orchestrator, disabled through the service manager, which a change
# in the registry reaches only at the next restart: until then, Windows could start them again.
foreach ($service in 'wuauserv', 'UsoSvc') {
  Set-Service -Name $service -StartupType Disabled
  Stop-Service -Name $service -Force
}
# Delivery Optimization, which downloads for both, refuses that change, so its setting goes into the
# registry and takes effect at the template's first restart.
Stop-Service -Name DoSvc -Force
Set-ItemProperty -Path HKLM:\SYSTEM\CurrentControlSet\Services\DoSvc -Name Start -Value 4 -Type DWord

# Servicing can still be finishing work from the first boot; it is idle once these processes have
# been gone for a minute.
$deadline = (Get-Date).AddMinutes(20)
$quietSince = $null
while ($true) {
  $busy = @(Get-Process -Name TiWorker, TrustedInstaller, msiexec -ErrorAction SilentlyContinue)
  if ($busy.Count -eq 0) {
    if ($null -eq $quietSince) { $quietSince = Get-Date }
    if (((Get-Date) - $quietSince).TotalSeconds -ge 60) { break }
  } else {
    $quietSince = $null
  }
  if ((Get-Date) -gt $deadline) {
    throw "servicing is still busy after 20 minutes: $(($busy | ForEach-Object Name) -join ', ')"
  }
  Start-Sleep -Seconds 5
}
if (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending') {
  throw 'Windows has a servicing restart pending'
}
