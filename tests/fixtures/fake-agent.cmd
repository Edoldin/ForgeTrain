@echo off
rem Fake coding agent for ForgeTrain end-to-end tests. Behaviour depends on the task title.
more > prompt-received.txt
set "T=%FORGETRAIN_TASK_TITLE%"
if not "%T:SLEEP=%"=="%T%" (ping -n 121 127.0.0.1 >NUL & goto done)
if not "%T:FAIL=%"=="%T%" (echo fake agent failing on purpose& del prompt-received.txt & exit /b 4)
if not "%T:NOOP=%"=="%T%" (del prompt-received.txt & exit /b 0)
if not "%T:FLAG-A=%"=="%T%" (echo a> a.flag& goto done)
if not "%T:FLAG-B=%"=="%T%" (echo b> b.flag& goto done)
if not "%T:CONFLICT=%"=="%T%" (echo %FORGETRAIN_TASK_ID%> shared.txt& goto done)
move /Y prompt-received.txt task-%FORGETRAIN_TASK_ID%.txt >NUL
:done
if exist prompt-received.txt del prompt-received.txt
echo fake agent done: %T%
