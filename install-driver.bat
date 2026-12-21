@echo off
cd /d "%~dp0"
where pwsh >nul 2>&1 && (
    pwsh -NoProfile -ExecutionPolicy Bypass -File "%~dp0driver\install-driver.ps1"
) || (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0driver\install-driver.ps1"
)
