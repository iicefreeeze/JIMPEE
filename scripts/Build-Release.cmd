@echo off
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0build_release.ps1" %*
set "RC=%ERRORLEVEL%"
pause
exit /b %RC%
