@echo off
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0Install-JIMPEE.ps1"
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" (
    echo.
    echo JIMPEE installation failed ^(exit code %RC%^).
    pause
)
exit /b %RC%
