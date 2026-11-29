@echo off
rem Fake logins of the agent CLIs, installed in tests as "claude", "codex", "grok" and "copilot".
rem %FAKE_LOGIN_STATE%\approve plays the user approving a device code in the browser.
if "%~n0 %1 %2"=="codex login --device-auth" goto codex
if "%~n0 %1 %2 %3"=="claude auth login --claudeai" goto claude
if "%~n0 %1 %2"=="grok login --device-auth" goto grok
if "%~n0 %1 %2"=="copilot login --device-code" goto copilot
echo unexpected arguments: %* 1>&2
exit /b 2

:codex
echo 1. Open this link in your browser
echo    https://auth.example/codex/device
echo 2. Enter this one-time code (expires in 15 minutes)
echo    ABCD-12345
call :wait_for_approval || exit /b 1
echo {}> "%CODEX_HOME%\auth.json"
echo Logged in, access_token: sk-fake-0123456789abcdef
exit /b 0

:claude
echo If the browser didn't open, visit:
echo https://claude.example/oauth/authorize?state=s1
echo Paste code here if prompted:
set "code="
set /p code=
if not "%code%"=="good-code" (
    echo Login failed: %code% was not accepted 1>&2
    exit /b 1
)
echo {}> "%CLAUDE_CONFIG_DIR%\.credentials.json"
echo Login successful.
exit /b 0

:grok
echo To sign in, open this URL in your browser:
echo   https://accounts.example/oauth2/device?user_code=WXYZ-9876
call :wait_for_approval
exit /b %errorlevel%

:copilot
rem As on a computer without a system keychain.
echo To authenticate, visit https://github.com/login/device and enter code 4DB9-2745
echo Waiting for authorization...
call :wait_for_approval || exit /b 1
echo System keychain unavailable. Store token in plaintext config file? (y/N)
set "answer="
set /p answer=
if not "%answer%"=="y" exit /b 1
echo {"lastLoggedInUser":{"host":"https://github.com","login":"octo"}}> "%COPILOT_HOME%\config.json"
echo Signed in successfully as octo.
exit /b 0

:wait_for_approval
for /l %%i in (1,1,60) do (
    if exist "%FAKE_LOGIN_STATE%\approve" exit /b 0
    ping -n 2 127.0.0.1 >NUL
)
exit /b 1
