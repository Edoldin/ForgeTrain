@echo off
rem Fake Claude for messages to a working agent, see fake-steer.sh. Batch files cannot read their
rem input while they do something else, so PowerShell does it all.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0fake-steer.ps1" %*
exit /b %errorlevel%
