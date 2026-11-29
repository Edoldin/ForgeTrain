@echo off
rem Fake GitHub Copilot CLI for ForgeTrain end-to-end tests: --version, and headless runs with the
rem prompt on stdin that print --output-format json events. Behaviour depends on the task title.
if "%~1"=="--version" (
    echo GitHub Copilot CLI 1.0.117.
    exit /b 0
)
set "args=%*"
set "usage="
:args
if "%~1"=="" goto run
if "%~1"=="--usage-output-file" set "usage=%~2"
shift
goto args
:run
more > prompt-received.txt
if defined usage echo {"modelMetrics":{"auto":{"usage":{"inputTokens":100,"outputTokens":20}}}}> "%usage%"
set "T=%FORGETRAIN_TASK_TITLE%"
if not "%T:LIMIT=%"=="%T%" goto limit
if not "%T:ALREADY=%"=="%T%" goto already
>task-%FORGETRAIN_TASK_ID%.txt echo args=%args%
>>task-%FORGETRAIN_TASK_ID%.txt echo model=%FORGETRAIN_MODEL% account=%FORGETRAIN_ACCOUNT% home=%COPILOT_HOME% gh_token=%GH_TOKEN%
type prompt-received.txt >> task-%FORGETRAIN_TASK_ID%.txt
echo {"type":"assistant.message","data":{"content":"fake copilot done"},"id":"1","timestamp":"t"}
goto done
:already
echo {"type":"assistant.message","data":{"content":"Checked.\nFORGETRAIN: NO_CHANGE solved by abc1234"},"id":"1","timestamp":"t"}
:done
del prompt-received.txt
echo {"type":"session.usage_checkpoint","data":{"totalNanoAiu":25000000000},"id":"2","timestamp":"t"}
echo {"type":"result","sessionId":"s","exitCode":0,"usage":{"premiumRequests":1}}
exit /b 0
:limit
del prompt-received.txt
echo {"type":"session.error","data":{"errorType":"quota","message":"402 You have no quota","statusCode":402},"id":"3","timestamp":"t"}
echo {"type":"session.usage_checkpoint","data":{"totalNanoAiu":25000000000},"id":"2","timestamp":"t"}
echo {"type":"result","sessionId":"s","exitCode":1,"usage":{"premiumRequests":1}}
exit /b 1
