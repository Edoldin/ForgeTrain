#!/bin/sh
# Fake coding agent for ForgeTrain end-to-end tests. Behaviour depends on the task title.
# Like Claude Code with --output-format json, it ends with a JSON result line carrying the cost.
cat > prompt-received.txt
result() { printf '{"type":"result","total_cost_usd":0.25,"is_error":%s,"result":"%s","usage":{"input_tokens":100,"output_tokens":20}}\n' "$1" "$2"; }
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
case "$FORGETRAIN_TASK_TITLE" in
  *SPLIT-BAD*) rm -f prompt-received.txt; result false 'I could not split this task.'; exit 0 ;;
  *SPLIT*) rm -f prompt-received.txt; echo changed > README.md
     printf '%s\n' '{"type":"result","total_cost_usd":0.25,"is_error":false,"result":"```json\n[{\"title\":\"Part one\",\"description\":\"Context: x\",\"priority\":1},{\"title\":\"Old part\",\"done_in\":\"abc1234\"},{\"title\":\"Part two\",\"description\":\"Context: y\",\"depends_on\":[0,1]}]\n```"}'
     exit 0 ;;
  *SLEEP*) sleep 120 ;;
  *FAIL*) echo "fake agent failing on purpose"; rm -f prompt-received.txt; result true "fake agent failing on purpose"; exit 4 ;;
  *NOOP*) rm -f prompt-received.txt; exit 0 ;;
  *LIMIT*) rm -f prompt-received.txt; result true "Claude AI usage limit reached"; exit 1 ;;
  *ALREADY*) rm -f prompt-received.txt; result false 'Checked origin/main.\n`FORGETRAIN: NO_CHANGE` solved by abc1234'; exit 0 ;;
  *FLAG-A*) echo a > a.flag ;;
  *FLAG-B*) echo b > b.flag ;;
  *CONFLICT*) echo "$FORGETRAIN_TASK_ID" > shared.txt ;;
  *APPEND*) mkdir -p docs; echo "$FORGETRAIN_TASK_ID" >> CHANGELOG.md; echo "$FORGETRAIN_TASK_ID" >> docs/11-backlog-sim.md ;;
  *) mv prompt-received.txt "task-$FORGETRAIN_TASK_ID.txt"
     printf 'model=%s budget=%s account=%s home=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD" "$FORGETRAIN_ACCOUNT" "$CODEX_HOME" >> "task-$FORGETRAIN_TASK_ID.txt" ;;
esac
rm -f prompt-received.txt 2>/dev/null; true
echo "fake agent done: $FORGETRAIN_TASK_TITLE"
result false "fake done"
