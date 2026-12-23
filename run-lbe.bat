@echo off
setlocal
pwsh.exe -NoProfile -File "%~dp0launch-lbe.ps1" %*
exit /b %errorlevel%
