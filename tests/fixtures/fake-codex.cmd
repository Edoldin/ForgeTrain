@echo off
rem Fake "codex app-server": JSON-RPC over stdio. account/rateLimits/read answers with the line in
rem %CODEX_HOME%\fake-limits.json (default %USERPROFILE%\.codex); without that file it fails.
rem The client sends initialize, waits for the answer, then sends the rest. "set /p" may lose
rem further lines already in a pipe, so each batch is answered after reading its first line.
if not "%~1"=="app-server" exit /b 2
set "limits=%CODEX_HOME%\fake-limits.json"
if not defined CODEX_HOME set "limits=%USERPROFILE%\.codex\fake-limits.json"
set /p line=
echo {"method":"configWarning","params":{}}
echo {"id":1,"result":{"userAgent":"fake"}}
set /p line=
if not exist "%limits%" exit /b 1
type "%limits%"
rem Stay until the client ends the process.
ping -n 30 127.0.0.1 >nul
