@echo off
setlocal
cd /d "%~dp0"

if exist "target\release\stripchat-ui.exe" (
  start "" "target\release\stripchat-ui.exe"
  exit /b 0
)

echo The app is not built yet.
echo Run: cargo build --release
pause
