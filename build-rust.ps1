$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$cargoBin = "$env:USERPROFILE\.cargo\bin"
$w64Dir = "$env:USERPROFILE\.local\w64devkit"
$w64Bin = "$w64Dir\bin"

# w64devkit compiles GCC with --disable-shared (EH symbols live inside libgcc.a, no separate libgcc_eh.a).
# Rust's x86_64-pc-windows-gnu target always passes -lgcc_eh -lgcc, so provide an empty archive alongside libgcc.a.
$libgcc = Get-ChildItem "$w64Dir\lib\gcc\x86_64-w64-mingw32" -Recurse -Filter "libgcc.a" -ErrorAction SilentlyContinue |
    Where-Object { $_.Directory.Name -ne "32" } | Select-Object -First 1
if ($libgcc) {
    $ehPath = Join-Path $libgcc.DirectoryName "libgcc_eh.a"
    if (-not (Test-Path $ehPath)) {
        & "$w64Bin\ar.exe" rcs $ehPath
    }
}

$env:PATH = "$cargoBin;$w64Bin;$env:PATH"
$env:CC_x86_64_pc_windows_gnu = "$w64Bin\gcc.exe"
$env:AR_x86_64_pc_windows_gnu = "$w64Bin\ar.exe"
$env:RC_x86_64_pc_windows_gnu = "$w64Bin\windres.exe"

Write-Host "Building native Rust PhoneCam.exe (release)..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$built = Get-Item "target\release\PhoneCam.exe"
New-Item -ItemType Directory -Force -Path "dist" | Out-Null
try {
    Copy-Item $built.FullName "dist\PhoneCam.exe" -Force
    $distNote = "dist\PhoneCam.exe updated"
} catch {
    $distNote = "dist\PhoneCam.exe is currently running (close it or rename before copying)"
}
Write-Host ""
Write-Host "Build complete!" -ForegroundColor Green
Write-Host "Output: $($built.FullName) ($([math]::Round($built.Length / 1MB, 2)) MB) — $distNote" -ForegroundColor Green
