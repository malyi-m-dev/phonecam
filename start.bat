@echo off
cd /d "%~dp0"
uv run python -m phonecam %*
if errorlevel 1 pause
