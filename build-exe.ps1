$ErrorActionPreference = 'Stop'
$env:PATH = "$env:USERPROFILE\.local\bin;$env:PATH"
Set-Location $PSScriptRoot

Write-Host "1/3 Syncing dependencies (including PyInstaller)..." -ForegroundColor Cyan
uv sync --python 3.12 --group dev

Write-Host "2/3 Generating application icon..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path "assets" | Out-Null
uv run python -c @"
from pathlib import Path
from phonecam.app import make_app_icon_image
img = make_app_icon_image('waiting', size=256)
img.save(Path('assets/phonecam.ico'), format='ICO', sizes=[(16,16),(24,24),(32,32),(48,48),(64,64),(128,128),(256,256)])
print('Saved assets/phonecam.ico')
"@

Write-Host "3/3 Building single-file PhoneCam.exe..." -ForegroundColor Cyan
uv run pyinstaller --clean --noconfirm phonecam.spec
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = Get-Item "dist\PhoneCam.exe"
Write-Host ""
Write-Host "Build complete!" -ForegroundColor Green
Write-Host "Output: $($exe.FullName) ($([math]::Round($exe.Length / 1MB, 1)) MB)" -ForegroundColor Green
