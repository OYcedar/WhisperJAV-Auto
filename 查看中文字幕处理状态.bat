@echo off
setlocal DisableDelayedExpansion
title WhisperJAV-Auto status
set "EXE=%~dp0bin\whisperjav-auto.exe"
if not exist "%EXE%" (
    echo Missing whisperjav-auto.exe. See README.md for the build command.
    pause
    exit /b 1
)
"%EXE%" --config "%~dp0config.json" status
set "RC=%ERRORLEVEL%"
pause
exit /b %RC%
