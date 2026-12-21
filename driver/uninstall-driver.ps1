$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $shell = if (Get-Command pwsh -ErrorAction SilentlyContinue) { "pwsh" } else { "powershell" }
    Start-Process -FilePath $shell -ArgumentList "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"" -Verb RunAs -Wait
    exit $LASTEXITCODE
}

$driverDir = Split-Path -Parent $PSCommandPath
$dll64 = Join-Path $driverDir "UnityCaptureFilter64.dll"
$dll32 = Join-Path $driverDir "UnityCaptureFilter32.dll"

if (Test-Path $dll64) {
    Start-Process -FilePath "$env:SystemRoot\System32\regsvr32.exe" -ArgumentList "/s", "/u", "`"$dll64`"" -Wait
}
if ((Test-Path $dll32) -and (Test-Path "$env:SystemRoot\SysWOW64\regsvr32.exe")) {
    Start-Process -FilePath "$env:SystemRoot\SysWOW64\regsvr32.exe" -ArgumentList "/s", "/u", "`"$dll32`"" -Wait
}

Get-NetFirewallRule -DisplayName "PhoneCam*" -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue

Write-Host "PhoneCam virtual camera driver and firewall rules removed." -ForegroundColor Green
Start-Sleep -Seconds 2
