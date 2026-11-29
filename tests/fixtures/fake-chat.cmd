@echo off
rem Fake chat agent: see fake-chat.sh.
setlocal
set "IN=%FORGETRAIN_HOME%\chat-in-%FORGETRAIN_CHAT_ID%.txt"
set "REC=%FORGETRAIN_HOME%\chat-%FORGETRAIN_CHAT_ID%.txt"
rem The title is asked for while the answer is being written: it gets its own input file.
if "%~1"=="-p" if not "%~2"=="--input-format" set "IN=%IN%.title"
more > "%IN%"
findstr /c:"You are naming a chat conversation" "%IN%" >NUL && goto title
set "RESUMED="
set "SESSION="
set "MODE="
set "CONTEXT="
set "ARGS=%*"
:next
if "%~1"=="" goto run
if "%~1"=="--resume" set "RESUMED=%~2"
if "%~1"=="--session-id" set "SESSION=%~2"
if "%~1"=="--permission-mode" set "MODE=%~2"
if "%~1"=="--append-system-prompt-file" set "CONTEXT=%~2"
shift
goto next
:run
if defined RESUMED set "SESSION=%RESUMED%"
>>"%REC%" echo run resumed=%RESUMED% mode=%MODE% model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD% cwd=%CD%
>>"%REC%" echo args=%ARGS%
>>"%REC%" <nul set /p "=input="
>>"%REC%" type "%IN%"
>>"%REC%" type "%CONTEXT%"
echo {"type":"system","subtype":"init","session_id":"%SESSION%"}
echo {"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}},"parent_tool_use_id":null}
echo {"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello "}},"parent_tool_use_id":null}
findstr /c:"SLOW" "%IN%" >NUL && goto slow
findstr /c:"WAIT" "%IN%" >NUL && goto wait
findstr /c:"EDIT" "%IN%" >NUL && echo edited> chat-edit.txt
goto answer
:wait
if exist "%FORGETRAIN_HOME%\go" goto answer
ping -n 2 127.0.0.1 >NUL
goto wait
:slow
echo {"type":"assistant","message":{"id":"m1","model":"claude-sonnet-x","content":[],"usage":{"input_tokens":1000,"output_tokens":2000}}}
ping -n 121 127.0.0.1 >NUL
:answer
echo {"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"there"}},"parent_tool_use_id":null}
echo {"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"mcp__forgetrain__forgetrain_status","input":{}}]}}
echo {"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"queue is empty"}]}}
set "TOTAL=0.25"
if defined RESUMED set "TOTAL=0.5"
echo {"type":"result","subtype":"success","session_id":"%SESSION%","total_cost_usd":%TOTAL%,"is_error":false,"result":"Hello there","usage":{"input_tokens":100,"output_tokens":20}}
exit /b 0
:title
echo {"type":"result","total_cost_usd":0.01,"is_error":false,"result":"Fake title"}
exit /b 0
