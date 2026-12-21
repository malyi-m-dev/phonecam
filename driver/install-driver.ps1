param(
    [string]$CameraName = "PhoneCam",
    [int]$HttpsPort = 8443,
    [string]$AppExe = ""
)

$ErrorActionPreference = 'Stop'

# Self-elevate if not Administrator
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "Requesting Administrator privileges (UAC)..." -ForegroundColor Yellow
    $shell = if (Get-Command pwsh -ErrorAction SilentlyContinue) { "pwsh" } else { "powershell" }
    $argList = @(
        "-NoProfile",
        "-ExecutionPolicy", "Bypass",
        "-File", "`"$PSCommandPath`"",
        "-CameraName", "`"$CameraName`"",
        "-HttpsPort", "$HttpsPort"
    )
    if ($AppExe) {
        $argList += @("-AppExe", "`"$AppExe`"")
    }
    Start-Process -FilePath $shell -ArgumentList $argList -Verb RunAs -Wait
    exit $LASTEXITCODE
}

$driverDir = Split-Path -Parent $PSCommandPath
$projectDir = Split-Path -Parent $driverDir
$dll64 = Join-Path $driverDir "UnityCaptureFilter64.dll"
$dll32 = Join-Path $driverDir "UnityCaptureFilter32.dll"

if (-not (Test-Path $dll64) -or -not (Test-Path $dll32)) {
    Write-Host "Missing UnityCapture DLLs in $driverDir" -ForegroundColor Red
    exit 1
}

# Grant read/execute to Users and AppContainer/Restricted sandboxes so Chrome/Edge video_capture can load the DLL
Write-Host "Granting sandbox read permissions on driver folder..." -ForegroundColor Cyan
& icacls.exe "$projectDir" /grant "*S-1-15-2-1:(OI)(CI)(RX)" /grant "*S-1-15-2-2:(OI)(CI)(RX)" /grant "BUILTIN\Users:(OI)(CI)(RX)" | Out-Null

Write-Host "Registering virtual camera driver as '$CameraName'..." -ForegroundColor Cyan

$p64 = Start-Process -FilePath "$env:SystemRoot\System32\regsvr32.exe" -ArgumentList "/s", "`"$dll64`"", "`"/i:UnityCaptureName=$CameraName`"" -Wait -PassThru
if ($p64.ExitCode -ne 0) {
    Write-Host "Failed to register 64-bit filter (exit code $($p64.ExitCode))." -ForegroundColor Red
    exit $p64.ExitCode
}

$regsvr32_32 = "$env:SystemRoot\SysWOW64\regsvr32.exe"
if (Test-Path $regsvr32_32) {
    $p32 = Start-Process -FilePath $regsvr32_32 -ArgumentList "/s", "`"$dll32`"", "`"/i:UnityCaptureName=$CameraName`"" -Wait -PassThru
    if ($p32.ExitCode -ne 0) {
        Write-Host "Warning: 32-bit filter registration returned $($p32.ExitCode)." -ForegroundColor Yellow
    }
}

# Verify registration in HKCR
$clsidPath = "Registry::HKEY_CLASSES_ROOT\CLSID\{5C2CD55C-92AD-4999-8666-912BD3E70010}"
if (Test-Path $clsidPath) {
    $regName = (Get-ItemProperty -Path $clsidPath).'(default)'
    Write-Host "Virtual camera registered successfully: $regName" -ForegroundColor Green
} else {
    Write-Host "Warning: CLSID key not found after regsvr32." -ForegroundColor Yellow
}

# Configure Windows Firewall rules for PhoneCam (HTTPS + WebRTC UDP)
Write-Host "Configuring Windows Firewall rules for PhoneCam..." -ForegroundColor Cyan

Get-NetFirewallRule -DisplayName "PhoneCam*" -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue

New-NetFirewallRule `
    -DisplayName "PhoneCam HTTPS (Port $HttpsPort)" `
    -Direction Inbound `
    -Protocol TCP `
    -LocalPort $HttpsPort `
    -Action Allow `
    -Profile Private,Public,Domain | Out-Null

# Collect executables to allow for WebRTC UDP ICE traffic
$candidates = @()
if ($AppExe -and (Test-Path $AppExe)) {
    $candidates += $AppExe
}
$venvPython = Join-Path $projectDir ".venv\Scripts\python.exe"
$venvPythonw = Join-Path $projectDir ".venv\Scripts\pythonw.exe"
foreach ($exe in @($venvPython, $venvPythonw)) {
    if (Test-Path $exe) { $candidates += $exe }
}

$targets = @()
foreach ($exe in $candidates) {
    $targets += $exe
    try {
        $resolved = (Get-Item $exe).Target
        if ($resolved) { $targets += $resolved }
    } catch {}
}

$idx = 0
foreach ($t in ($targets | Select-Object -Unique)) {
    if (Test-Path $t) {
        $idx++
        $leaf = Split-Path -Leaf $t
        New-NetFirewallRule `
            -DisplayName "PhoneCam WebRTC #$idx ($leaf)" `
            -Direction Inbound `
            -Program $t `
            -Protocol UDP `
            -Action Allow `
            -Profile Private,Public,Domain | Out-Null
    }
}

Write-Host ""
Write-Host "All done! Camera '$CameraName' is ready." -ForegroundColor Green
Write-Host "Note: Restart Zoom / Chrome / Discord / Telegram if they were already open." -ForegroundColor Gray
Start-Sleep -Seconds 1
