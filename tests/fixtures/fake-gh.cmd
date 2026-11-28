@echo off
rem Fake GitHub CLI for ForgeTrain end-to-end tests. State lives in %FAKE_GH_STATE%:
rem "logged-in" = gh has its own login, "approve" = the pending browser login is approved.
rem Tokens: ghp_good (all scopes), ghp_noscope (lacks required scopes); any other is rejected.
if "%~1"=="--version" (echo gh version 9.9.9& exit /b 0)
if "%~1 %~2"=="api --include" goto api
if "%~1 %~2"=="auth login" goto login
if "%~1 %~2"=="auth logout" (del "%FAKE_GH_STATE%\logged-in" 2>NUL & exit /b 0)
if defined GH_TOKEN (echo []& exit /b 0)
if not exist "%FAKE_GH_STATE%\logged-in" goto notloggedin
echo []
exit /b 0

:api
if "%GH_TOKEN%"=="ghp_good" goto good
if "%GH_TOKEN%"=="ghp_noscope" goto noscope
if defined GH_TOKEN goto bad
if not exist "%FAKE_GH_STATE%\logged-in" goto notloggedin
echo X-Oauth-Scopes: gist, repo, read:org
echo.
echo {"login":"octocat"}
exit /b 0

:good
echo X-Oauth-Scopes: repo, read:org
echo.
echo {"login":"token-user"}
exit /b 0

:noscope
echo X-Oauth-Scopes: gist
echo.
echo {"login":"token-user"}
exit /b 0

:bad
echo gh: Bad credentials (HTTP 401)>&2
exit /b 1

:notloggedin
echo To get started with GitHub CLI, please run:  gh auth login>&2
exit /b 4

:login
if defined GH_TOKEN exit /b 1
if defined GITHUB_TOKEN exit /b 1
echo ! First copy your one-time code: ABCD-1234>&2
echo Open this URL to continue in your web browser: https://github.com/login/device>&2
set /a n=0
:wait
if exist "%FAKE_GH_STATE%\approve" goto approved
set /a n+=1
if %n% gtr 60 exit /b 1
ping -n 2 127.0.0.1 >NUL
goto wait
:approved
type NUL > "%FAKE_GH_STATE%\logged-in"
exit /b 0
