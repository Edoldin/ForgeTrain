#!/bin/sh
# Fake coding agent for ForgeTrain end-to-end tests. Behaviour depends on the task title.
# Like Claude Code with --output-format json, it ends with a JSON result line carrying the cost.
cat > prompt-received.txt
result() { printf '{"type":"result","total_cost_usd":0.25,"is_error":%s,"result":"%s","usage":{"input_tokens":100,"output_tokens":20}}\n' "$1" "$2"; }
# Classification: a task whose title says HARD is hard, any other one standard.
if head -n 1 prompt-received.txt | grep -q 'You are a classification step'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  printf '\nmodel=%s\n' "$FORGETRAIN_MODEL"
  case "$FORGETRAIN_TASK_TITLE" in
    *HARD*) c=hard ;;
    *) c=standard ;;
  esac
  result false "{\\\"needs_local\\\": false, \\\"complexity\\\": \\\"$c\\\", \\\"reason\\\": \\\"fake estimate\\\"}"
  exit 0
fi
# Review of a failure: the decision depends on the task title. Any other task gets no decision, so
# ForgeTrain keeps its behaviour without reviews.
if head -n 1 prompt-received.txt | grep -q 'You are reviewing a failed ForgeTrain task'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  case "$FORGETRAIN_TASK_TITLE" in
    *REVIEW-FIX*) result false '{\"action\": \"fix\", \"reason\": \"mostly right\", \"instruction\": \"REVIEWER-NOTES: delete broken.flag\"}' ;;
    *REVIEW-REDO*) result false '{\"action\": \"redo\", \"reason\": \"wrong approach\", \"instruction\": \"REVIEWER-NOTES: do not create broken.flag\"}' ;;
    *REVIEW-GIVEUP*) result false '{\"action\": \"give_up\", \"reason\": \"REVIEWER-SAYS the task contradicts itself\"}' ;;
    *REVIEW-COMBINED*) result false '{\"action\": \"integration_repair\", \"reason\": \"combined\", \"instruction\": \"REVIEWER-NOTES: rename your flag\"}' ;;
    *REVIEW-FLAKY*) result false '{\"action\": \"flaky\", \"reason\": \"timing\"}' ;;
  esac
  exit 0
fi
# Judging finished work: a JUDGE-LACKS task falls short until a targeted fix adds fix.txt, a
# JUDGE-NEVER one always, JUDGE-MUTE gets no verdict and JUDGE-SLOW waits. Work with signs of weaker tests falls short too.
if head -n 1 prompt-received.txt | grep -q 'You are judging the finished work'; then
  weak=$(grep -c 'may weaken the tests' prompt-received.txt)
  cat prompt-received.txt; rm -f prompt-received.txt
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  verdict=met
  case "$FORGETRAIN_TASK_TITLE" in
    *JUDGE-MUTE*) result false 'I cannot say'; exit 0 ;;
    *JUDGE-SLOW*) sleep 120 ;;
    *JUDGE-TOGETHER*) sleep 2 ;;
    *JUDGE-NEVER*) verdict=unmet ;;
    *JUDGE-LACKS*) test -f fix.txt || verdict=unmet ;;
  esac
  if [ "$weak" != 0 ]; then verdict=unmet; fi
  if [ $verdict = met ]; then result false '{\"verdict\": \"met\", \"reason\": \"all there\"}'; exit 0; fi
  result false '{\"verdict\": \"unmet\", \"reason\": \"JUDGE-SAYS no flag\", \"missing\": [\"the --json flag\"], \"instruction\": \"JUDGE-NOTES: add it\", \"rule\": \"List new flags in FLAGS.md\"}'
  exit 0
fi
# Planning a task: the plan names the user's remarks, if any.
if head -n 1 prompt-received.txt | grep -q 'You are planning a ForgeTrain task'; then
  plan='# Fake plan\n1. Edit README.md'
  if grep -q 'PLAN-REMARK' prompt-received.txt; then plan='# Second plan\n1. Edit docs.md'; fi
  cat prompt-received.txt; rm -f prompt-received.txt
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  result false "$(printf '%s' "$plan")"; exit 0
fi
# Improving a task's text: a REFINE-MUTE task gets no usable answer. It takes a moment.
if head -n 1 prompt-received.txt | grep -q 'You are improving the text of a ForgeTrain task'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  echo changed > README.md
  sleep "${FAKE_REFINE_SECONDS:-1}"
  case "$FORGETRAIN_TASK_TITLE" in
    *REFINE-MUTE*) result false 'I cannot say' ;;
    *) result false '{\"title\": \"Export the orders as CSV\", \"description\": \"The orders cannot be exported. Add an export command.\", \"criteria\": [\"The first line is a header\", \"No orders: only the header\"], \"assumptions\": [\"Comma separated\"]}' ;;
  esac
  exit 0
fi
# Writing hidden scenarios: a REFINE-MUTE task gets no usable answer.
if head -n 1 prompt-received.txt | grep -q 'You are writing scenarios for a ForgeTrain task'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  sleep "${FAKE_REFINE_SECONDS:-1}"
  case "$FORGETRAIN_TASK_TITLE" in
    *REFINE-MUTE*) result false 'I cannot say' ;;
    *) result false '{\"scenarios\": [\"PROPOSED-ONE with no orders\", \"PROPOSED-TWO with a comma in a name\"]}' ;;
  esac
  exit 0
fi
# Trying hidden scenarios: with JUDGE-LACKS the first fails until a targeted fix adds fix.txt, and
# JUDGE-MUTE can try none. It changes the work, leaves a process behind and saves a picture and a page.
if head -n 1 prompt-received.txt | grep -q 'You are trying the finished work of a ForgeTrain task'; then
  first=$(sed -n 's/^1\. //p' prompt-received.txt | head -n 1)
  cat prompt-received.txt; rm -f prompt-received.txt
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  echo changed > README.md
  (setsid sleep 300 || sleep 300) >/dev/null 2>&1 &
  printf '\211PNG\r\n\032\nfake' > scenario-images/shot.png
  echo '<script>' > scenario-images/page.png
  outcome=passed
  case "$FORGETRAIN_TASK_TITLE" in
    *JUDGE-MUTE*) outcome=untried ;;
    *JUDGE-LACKS*) test -f fix.txt || outcome=failed ;;
  esac
  result false "{\\\"results\\\": [{\\\"scenario\\\": 1, \\\"outcome\\\": \\\"$outcome\\\", \\\"evidence\\\": \\\"RAN-IT\\\", \\\"problem\\\": \\\"TRIED-SAYS it prints nothing. $first\\\", \\\"images\\\": [\\\"shot.png\\\"]}]}"
  exit 0
fi
# Integration repair: echo the prompt and make both tasks' flags compatible.
if head -n 1 prompt-received.txt | grep -q 'You are repairing an integration failure'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  mv b.flag b-repaired.txt
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  result false "fake integration repair"; exit 0
fi
# Targeted fix: echo the prompt and remove what breaks the check (unless STILLBROKEN).
if head -n 1 prompt-received.txt | grep -q 'You are fixing a failed ForgeTrain task'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  case "$FORGETRAIN_TASK_TITLE" in
    *STILLBROKEN*) echo tried > attempt.txt ;;
    *JUDGE-*) echo fix >> fix.txt ;;
    *) rm -f broken.flag ;;
  esac
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  result false "fake fix"; exit 0
fi
# Changes the user asked for: echo the prompt and make one (CORRECT-BREAKS: one that breaks the check).
if head -n 1 prompt-received.txt | grep -q 'You are correcting the work of a ForgeTrain task'; then
  cat prompt-received.txt; rm -f prompt-received.txt
  echo corrected >> corrected.txt
  case "$FORGETRAIN_TASK_TITLE" in *CORRECT-BREAKS*) echo x > broken.flag ;; esac
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  result false "fake correction"; exit 0
fi
# Conflict repair: echo the prompt and keep both sides of shared.txt (unless KEEPMARKERS).
if grep -q 'You are resolving a merge conflict' prompt-received.txt; then
  cat prompt-received.txt; rm -f prompt-received.txt
  case "$FORGETRAIN_TASK_TITLE" in
    *KEEPMARKERS*) ;;
    *) grep -v -e '^<<<<<<<' -e '^|||||||' -e '^=======' -e '^>>>>>>>' shared.txt > shared.tmp; mv shared.tmp shared.txt ;;
  esac
  printf '\nmodel=%s budget=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
  result false "fake repair"; exit 0
fi
# Warm retries (run as the claude provider): every result names the session, and a resumed run
# reports the cost of the whole session.
case "$FORGETRAIN_TASK_TITLE" in
  *WARM*)
    resumed=; previous=
    for a in "$@"; do
      if [ "$previous" = --resume ]; then resumed=$a; fi
      previous=$a
    done
    cat prompt-received.txt; rm -f prompt-received.txt
    printf '\nresumed=%s model=%s budget=%s\n' "$resumed" "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD"
    session() { printf '{"type":"result","subtype":"%s","session_id":"sess-1","total_cost_usd":%s,"is_error":%s,"result":"fake warm"}\n' "$1" "$2" "$3"; }
    case "$FORGETRAIN_TASK_TITLE" in
      # Asks until resumed.
      *WARM-ASK*)
        if [ -z "$resumed" ]; then
          echo half > partial.txt
          printf '%s\n' '{"type":"result","subtype":"success","session_id":"sess-1","total_cost_usd":0.25,"is_error":false,"result":"FORGETRAIN: QUESTION CSV or JSON?"}'
          exit 0
        fi
        echo done > done.txt; session success 0.4 false ;;
      # Stopped by its budget until resumed.
      *WARM-STOP*)
        if [ -z "$resumed" ]; then echo half > partial.txt; session error_max_budget_usd 0.5 true; exit 1; fi
        echo done > done.txt; session success 0.75 false ;;
      # Breaks the check until resumed (NEVER: even then).
      *)
        if [ -z "$resumed" ]; then echo x > broken.flag; echo done > work.txt; session success 0.25 false; exit 0; fi
        case "$FORGETRAIN_TASK_TITLE" in
          *NEVER*) echo tried >> attempt.txt ;;
          *) rm -f broken.flag ;;
        esac
        session success 0.4 false ;;
    esac
    exit 0 ;;
esac
# A migration, besides what the rest of the title asks.
case "$FORGETRAIN_TASK_TITLE" in
  *DELICATE*) mkdir -p db/migrations; echo "create table t (id int);" > "db/migrations/$FORGETRAIN_TASK_ID.sql" ;;
esac
case "$FORGETRAIN_TASK_TITLE" in
  *SPLIT-BAD*) rm -f prompt-received.txt; result false 'I could not split this task.'; exit 0 ;;
  *SPLIT*) rm -f prompt-received.txt; echo changed > README.md
     printf '%s\n' '{"type":"result","total_cost_usd":0.25,"is_error":false,"result":"```json\n[{\"title\":\"Part one\",\"description\":\"Context: x\",\"priority\":1},{\"title\":\"Old part\",\"done_in\":\"abc1234\"},{\"title\":\"Part two\",\"description\":\"Context: y\",\"depends_on\":[0,1]}]\n```"}'
     exit 0 ;;
  # Asks until the answer reaches it.
  *ASK*)
     if ! grep -q '^Answer: ' prompt-received.txt; then
       rm -f prompt-received.txt; echo half > partial.txt
       result false 'Looked around.\n\nFORGETRAIN: QUESTION CSV or JSON?\n- CSV\n- JSON (recommended)'; exit 0
     fi
     echo done > done.txt ;;
  *SLEEP*) sleep 120 ;;
  # Test output naming rate limits, then the agent giving up.
  *QUOTA-TESTS*) rm -f prompt-received.txt
     echo "assertion failed: expected 429 Too Many Requests (quota, rate limit)"
     result true "the quota and rate limit tests still fail with 429"; exit 1 ;;
  # First run: leaves half the work and dies without a result. Later runs change nothing.
  *PARTIAL*)
     if [ -f partial.txt ]; then
       rm -f prompt-received.txt
       case "$FORGETRAIN_TASK_TITLE" in
         *KEEP*) result false 'FORGETRAIN: NO_CHANGE the earlier work is complete' ;;
         *) result false "nothing to add" ;;
       esac
       exit 0
     fi
     echo half > partial.txt; rm -f prompt-received.txt
     printf '%s\n' '{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-x","content":[],"usage":{"input_tokens":1000,"output_tokens":2000}}}'
     exit 1 ;;
  *WEAKEN*) rm -f prompt-received.txt tests/test_a.py ;;
  *FAIL*) echo "fake agent failing on purpose"; rm -f prompt-received.txt; result true "fake agent failing on purpose"; exit 4 ;;
  *NOOP*) rm -f prompt-received.txt; exit 0 ;;
  *LIMIT*) rm -f prompt-received.txt; result true "Claude AI usage limit reached"; exit 1 ;;
  *ALREADY*) rm -f prompt-received.txt; result false 'Checked origin/main.\n`FORGETRAIN: NO_CHANGE` solved by abc1234'; exit 0 ;;
  # Only a model above the simple one gets it right.
  *ESCALATE*) case "$FORGETRAIN_MODEL" in *simple*) echo x > broken.flag ;; esac
     echo done > "work-$FORGETRAIN_TASK_ID.txt" ;;
  *FLAG-A*) echo a > a.flag ;;
  *FLAG-B*) echo b > b.flag ;;
  # Breaks the check until the reviewer's notes reach it.
  *REVIEW-*) grep -q 'REVIEWER-NOTES' prompt-received.txt || echo x > broken.flag
     echo done > "work-$FORGETRAIN_TASK_ID.txt" ;;
  *CONFLICT*) echo "$FORGETRAIN_TASK_ID" > shared.txt ;;
  *APPEND*) mkdir -p docs; echo "$FORGETRAIN_TASK_ID" >> CHANGELOG.md; echo "$FORGETRAIN_TASK_ID" >> docs/11-backlog-sim.md ;;
  *) mv prompt-received.txt "task-$FORGETRAIN_TASK_ID.txt"
     printf 'model=%s budget=%s account=%s home=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD" "$FORGETRAIN_ACCOUNT" "$CODEX_HOME" >> "task-$FORGETRAIN_TASK_ID.txt" ;;
esac
rm -f prompt-received.txt 2>/dev/null; true
echo "fake agent done: $FORGETRAIN_TASK_TITLE"
result false "fake done"
