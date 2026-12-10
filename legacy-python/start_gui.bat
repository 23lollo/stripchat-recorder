@echo off
setlocal
cd /d "%~dp0"
where pythonw >nul 2>nul
if errorlevel 1 goto console
start "" pythonw stripchat_gui.py %*
exit /b 0
:console
where python >nul 2>nul
if errorlevel 1 (
  echo Python was not found on PATH. Install Python 3.9 or newer, then try again.
  pause
  exit /b 1
)
python stripchat_gui.py %*
if errorlevel 1 pause
