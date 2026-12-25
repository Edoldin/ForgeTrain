@echo off
rem Fake coding agent for ForgeTrain end-to-end tests. Behaviour depends on the task title.
rem Like Claude Code with --output-format json, it ends with a JSON result line carrying the cost.
more > prompt-received.txt
set "T=%FORGETRAIN_TASK_TITLE%"
findstr /c:"You are a classification step" prompt-received.txt >NUL && goto classify
findstr /c:"You are reviewing a failed ForgeTrain task" prompt-received.txt >NUL && goto review
findstr /c:"You are judging the finished work" prompt-received.txt >NUL && goto judge
findstr /c:"You are planning a ForgeTrain task" prompt-received.txt >NUL && goto plan
findstr /c:"You are improving the text of a ForgeTrain task" prompt-received.txt >NUL && goto refine
findstr /c:"You are writing scenarios for a ForgeTrain task" prompt-received.txt >NUL && goto scenarios
findstr /c:"You are trying the finished work of a ForgeTrain task" prompt-received.txt >NUL && goto trying
findstr /c:"You are repairing an integration failure" prompt-received.txt >NUL && goto integration
findstr /c:"You are fixing a failed ForgeTrain task" prompt-received.txt >NUL && goto fix
findstr /c:"You are correcting the work of a ForgeTrain task" prompt-received.txt >NUL && goto correct
findstr /c:"You are resolving a merge conflict" prompt-received.txt >NUL && goto repair
if not "%T:WARM=%"=="%T%" goto warm
rem A migration, besides what the rest of the title asks.
if not "%T:DELICATE=%"=="%T%" mkdir db\migrations 2>NUL
if not "%T:DELICATE=%"=="%T%" (echo create table t ^(id int^);> "db\migrations\%FORGETRAIN_TASK_ID%.sql")
rem %T:...% ignores case: "ask" is also in "Server task".
echo "%T%"| findstr /c:"ASK" >NUL && goto ask
if not "%T:SPLIT-BAD=%"=="%T%" goto splitbad
if not "%T:SPLIT=%"=="%T%" goto split
if not "%T:QUOTA-TESTS=%"=="%T%" goto quotatests
if not "%T:PARTIAL=%"=="%T%" goto partial
if not "%T:SLEEP=%"=="%T%" (ping -n 121 127.0.0.1 >NUL & goto done)
if not "%T:WEAKEN=%"=="%T%" (del tests\test_a.py & goto done)
if not "%T:FAIL=%"=="%T%" goto fail
if not "%T:NOOP=%"=="%T%" (del prompt-received.txt & exit /b 0)
if not "%T:ALREADY=%"=="%T%" goto already
if not "%T:LIMIT=%"=="%T%" goto limit
if not "%T:ESCALATE=%"=="%T%" goto escalate
if not "%T:FLAG-A=%"=="%T%" (echo a> a.flag& goto done)
if not "%T:FLAG-B=%"=="%T%" (echo b> b.flag& goto done)
if not "%T:REVIEW-=%"=="%T%" goto reviewable
if not "%T:CONFLICT=%"=="%T%" (echo %FORGETRAIN_TASK_ID%> shared.txt& goto done)
if not "%T:APPEND=%"=="%T%" goto append
move /Y prompt-received.txt task-%FORGETRAIN_TASK_ID%.txt >NUL
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD% account=%FORGETRAIN_ACCOUNT% home=%CODEX_HOME% >> task-%FORGETRAIN_TASK_ID%.txt
:done
if exist prompt-received.txt del prompt-received.txt
echo fake agent done: %T%
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"fake done","usage":{"input_tokens":100,"output_tokens":20}}
exit /b 0
:plan
set "P=# Fake plan\n1. Edit README.md"
findstr /c:"PLAN-REMARK" prompt-received.txt >NUL && set "P=# Second plan\n1. Edit docs.md"
type prompt-received.txt
del prompt-received.txt
echo.
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"%P%"}
exit /b 0
:judge
rem A JUDGE-LACKS task falls short until a targeted fix adds fix.txt, a JUDGE-NEVER one always, and
rem JUDGE-MUTE gets no verdict; JUDGE-SLOW waits. Work with signs of weaker tests falls short too.
set V=met
findstr /c:"may weaken the tests" prompt-received.txt >NUL && set V=unmet
type prompt-received.txt
del prompt-received.txt
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
if not "%T:JUDGE-MUTE=%"=="%T%" (echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"I cannot say"}& exit /b 0)
if not "%T:JUDGE-SLOW=%"=="%T%" ping -n 121 127.0.0.1 >NUL
if not "%T:JUDGE-NEVER=%"=="%T%" set V=unmet
if not "%T:JUDGE-LACKS=%"=="%T%" if not exist fix.txt set V=unmet
if %V%==met (echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"verdict\": \"met\", \"reason\": \"all there\"}"}& exit /b 0)
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"verdict\": \"unmet\", \"reason\": \"JUDGE-SAYS no flag\", \"missing\": [\"the --json flag\"], \"instruction\": \"JUDGE-NOTES: add it\", \"rule\": \"List new flags in FLAGS.md\"}"}
exit /b 0
:refine
rem A REFINE-MUTE task gets no usable answer.
type prompt-received.txt
del prompt-received.txt
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
echo changed> README.md
if not "%T:REFINE-MUTE=%"=="%T%" (echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"I cannot say"}& exit /b 0)
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"title\": \"Export the orders as CSV\", \"description\": \"The orders cannot be exported. Add an export command.\", \"criteria\": [\"The first line is a header\", \"No orders: only the header\"], \"assumptions\": [\"Comma separated\"]}"}
exit /b 0
:scenarios
rem A REFINE-MUTE task gets no usable answer.
type prompt-received.txt
del prompt-received.txt
if not "%T:REFINE-MUTE=%"=="%T%" (echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"I cannot say"}& exit /b 0)
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"scenarios\": [\"PROPOSED-ONE with no orders\", \"PROPOSED-TWO with a comma in a name\"]}"}
exit /b 0
:trying
rem With JUDGE-LACKS the first scenario fails until a targeted fix adds fix.txt, and JUDGE-MUTE can try none.
set "S="
for /f "tokens=1,* delims= " %%a in ('findstr /b /c:"1. " prompt-received.txt') do if not defined S set "S=%%b"
type prompt-received.txt
del prompt-received.txt
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
echo changed> README.md
set O=passed
if not "%T:JUDGE-MUTE=%"=="%T%" set O=untried
if not "%T:JUDGE-LACKS=%"=="%T%" if not exist fix.txt set O=failed
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"results\": [{\"scenario\": 1, \"outcome\": \"%O%\", \"evidence\": \"RAN-IT\", \"problem\": \"TRIED-SAYS it prints nothing. %S%\"}]}"}
exit /b 0
:ask
rem Asks until the answer reaches it.
findstr /b /c:"Answer: " prompt-received.txt >NUL && (echo done> done.txt& goto done)
del prompt-received.txt
echo half> partial.txt
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"Looked around.\n\nFORGETRAIN: QUESTION CSV or JSON?\n- CSV\n- JSON (recommended)"}
exit /b 0
:escalate
rem Only a model above the simple one gets it right.
echo %FORGETRAIN_MODEL%| findstr /c:"simple" >NUL && echo x> broken.flag
echo done> work-%FORGETRAIN_TASK_ID%.txt
goto done
:classify
rem Classification: a task whose title says HARD is hard, any other one standard.
del prompt-received.txt
echo model=%FORGETRAIN_MODEL%
set C=standard
if not "%T:HARD=%"=="%T%" set C=hard
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"needs_local\": false, \"complexity\": \"%C%\", \"reason\": \"fake estimate\"}"}
exit /b 0
:quotatests
del prompt-received.txt
echo assertion failed: expected 429 Too Many Requests (quota, rate limit)
echo {"type":"result","total_cost_usd":0.25,"is_error":true,"result":"the quota and rate limit tests still fail with 429"}
exit /b 1
:partial
rem First run: leaves half the work and dies without a result. Later runs change nothing.
del prompt-received.txt
if exist partial.txt goto partialagain
echo half> partial.txt
echo {"type":"assistant","message":{"id":"m1","model":"claude-sonnet-x","content":[],"usage":{"input_tokens":1000,"output_tokens":2000}}}
exit /b 1
:partialagain
if not "%T:KEEP=%"=="%T%" (echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"FORGETRAIN: NO_CHANGE the earlier work is complete"}) else (echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"nothing to add"})
exit /b 0
:append
if not exist docs mkdir docs
>>CHANGELOG.md echo %FORGETRAIN_TASK_ID%
>>docs\11-backlog-sim.md echo %FORGETRAIN_TASK_ID%
goto done
:already
del prompt-received.txt
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"Checked origin/main.\nFORGETRAIN: NO_CHANGE solved by abc1234"}
exit /b 0
:limit
del prompt-received.txt
echo {"type":"result","total_cost_usd":0.25,"is_error":true,"result":"Claude AI usage limit reached"}
exit /b 1
:fail
echo fake agent failing on purpose
del prompt-received.txt
echo {"type":"result","total_cost_usd":0.25,"is_error":true,"result":"fake agent failing on purpose"}
exit /b 4
:split
del prompt-received.txt
echo changed> README.md
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"```json\n[{\"title\":\"Part one\",\"description\":\"Context: x\",\"priority\":1},{\"title\":\"Old part\",\"done_in\":\"abc1234\"},{\"title\":\"Part two\",\"description\":\"Context: y\",\"depends_on\":[0,1]}]\n```"}
exit /b 0
:splitbad
del prompt-received.txt
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"I could not split this task."}
exit /b 0
:repair
rem Conflict repair: echo the prompt and keep both sides of shared.txt (unless KEEPMARKERS).
type prompt-received.txt
del prompt-received.txt
if not "%T:KEEPMARKERS=%"=="%T%" goto repaired
findstr /v /b /c:"<<<<<<<" /c:"|||||||" /c:"=======" /c:">>>>>>>" shared.txt > shared.tmp
move /Y shared.tmp shared.txt >NUL
:repaired
echo.
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"fake repair"}
exit /b 0
:review
rem The decision depends on the task title; any other task gets none.
type prompt-received.txt
del prompt-received.txt
echo.
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
if not "%T:REVIEW-FIX=%"=="%T%" echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"action\": \"fix\", \"reason\": \"mostly right\", \"instruction\": \"REVIEWER-NOTES: delete broken.flag\"}"}
if not "%T:REVIEW-REDO=%"=="%T%" echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"action\": \"redo\", \"reason\": \"wrong approach\", \"instruction\": \"REVIEWER-NOTES: do not create broken.flag\"}"}
if not "%T:REVIEW-GIVEUP=%"=="%T%" echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"action\": \"give_up\", \"reason\": \"REVIEWER-SAYS the task contradicts itself\"}"}
if not "%T:REVIEW-COMBINED=%"=="%T%" echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"action\": \"integration_repair\", \"reason\": \"combined\", \"instruction\": \"REVIEWER-NOTES: rename your flag\"}"}
if not "%T:REVIEW-FLAKY=%"=="%T%" echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"{\"action\": \"flaky\", \"reason\": \"timing\"}"}
exit /b 0
:correct
type prompt-received.txt
del prompt-received.txt
echo corrected>>corrected.txt
if not "%T:CORRECT-BREAKS=%"=="%T%" echo x>broken.flag
echo.
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
goto done
:fix
rem Targeted fix: echo the prompt and remove what breaks the check (unless STILLBROKEN).
type prompt-received.txt
del prompt-received.txt
if not "%T:STILLBROKEN=%"=="%T%" (echo tried> attempt.txt) else (if exist broken.flag del broken.flag)
if not "%T:JUDGE-=%"=="%T%" echo fix>> fix.txt
echo.
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"fake fix"}
exit /b 0
:reviewable
rem Breaks the check until the reviewer's notes reach it.
findstr /c:"REVIEWER-NOTES" prompt-received.txt >NUL || echo x> broken.flag
echo done> work-%FORGETRAIN_TASK_ID%.txt
goto done
:integration
rem Integration repair: echo the prompt and make both tasks' flags compatible.
type prompt-received.txt
del prompt-received.txt
move /Y b.flag b-repaired.txt >NUL
echo.
echo model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
echo {"type":"result","total_cost_usd":0.25,"is_error":false,"result":"fake integration repair"}
exit /b 0
:warm
rem Warm retries (run as the claude provider): every result names the session, and a resumed run
rem reports the cost of the whole session.
type prompt-received.txt
del prompt-received.txt
set "RESUMED="
echo %* | findstr /c:"--resume sess-1" >NUL && set "RESUMED=sess-1"
echo.
echo resumed=%RESUMED% model=%FORGETRAIN_MODEL% budget=%FORGETRAIN_BUDGET_USD%
if not "%T:WARM-STOP=%"=="%T%" goto warmstop
if not "%T:WARM-ASK=%"=="%T%" goto warmask
if defined RESUMED goto warmfix
echo x> broken.flag
echo done> work.txt
echo {"type":"result","subtype":"success","session_id":"sess-1","total_cost_usd":0.25,"is_error":false,"result":"fake warm"}
exit /b 0
:warmfix
if not "%T:NEVER=%"=="%T%" (echo tried>> attempt.txt) else (if exist broken.flag del broken.flag)
echo {"type":"result","subtype":"success","session_id":"sess-1","total_cost_usd":0.4,"is_error":false,"result":"fake warm"}
exit /b 0
:warmask
if defined RESUMED goto warmanswered
echo half> partial.txt
echo {"type":"result","subtype":"success","session_id":"sess-1","total_cost_usd":0.25,"is_error":false,"result":"FORGETRAIN: QUESTION CSV or JSON?"}
exit /b 0
:warmanswered
echo done> done.txt
echo {"type":"result","subtype":"success","session_id":"sess-1","total_cost_usd":0.4,"is_error":false,"result":"fake warm"}
exit /b 0
:warmstop
if defined RESUMED goto warmdone
echo half> partial.txt
echo {"type":"result","subtype":"error_max_budget_usd","session_id":"sess-1","total_cost_usd":0.5,"is_error":true,"result":"fake warm"}
exit /b 1
:warmdone
echo done> done.txt
echo {"type":"result","subtype":"success","session_id":"sess-1","total_cost_usd":0.75,"is_error":false,"result":"fake warm"}
exit /b 0
