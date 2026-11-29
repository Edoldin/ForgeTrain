#!/bin/sh
# Fake chat agent: Claude Code with --input-format/--output-format stream-json. Behaviour depends on
# the words of the message. What it received is added to chat-<id>.txt in FORGETRAIN_HOME.
input=$(cat)
record="$FORGETRAIN_HOME/chat-$FORGETRAIN_CHAT_ID.txt"
case "$input" in
  *"You are naming a chat conversation"*)
    printf '%s\n' '{"type":"result","total_cost_usd":0.01,"is_error":false,"result":"Fake title"}'
    exit 0 ;;
esac
resumed=; session=; mode=; context=; previous=
for a in "$@"; do
  case "$previous" in
    --resume) resumed=$a ;;
    --session-id) session=$a ;;
    --permission-mode) mode=$a ;;
    --append-system-prompt-file) context=$a ;;
  esac
  previous=$a
done
[ -n "$resumed" ] && session=$resumed
{
  printf 'run resumed=%s mode=%s model=%s budget=%s cwd=%s\n' "$resumed" "$mode" "$FORGETRAIN_MODEL" "$FORGETRAIN_BUDGET_USD" "$(pwd)"
  printf 'args=%s\ninput=%s\n' "$*" "$input"
  cat "$context"
} >> "$record"
delta() { printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"%s"}},"parent_tool_use_id":null}\n' "$1"; }
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$session"
printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}},"parent_tool_use_id":null}'
delta "Hello "
case "$input" in
  *SLOW*)
    printf '%s\n' '{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-x","content":[],"usage":{"input_tokens":1000,"output_tokens":2000}}}'
    sleep 120 ;;
  *WAIT*) while [ ! -f "$FORGETRAIN_HOME/go" ]; do sleep 0.1; done ;;
  *EDIT*) echo edited > chat-edit.txt ;;
esac
delta "there"
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"mcp__forgetrain__forgetrain_status","input":{}}]}}'
printf '%s\n' '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"queue is empty"}]}}'
# A resumed session reports the cost of all of it.
if [ -n "$resumed" ]; then total=0.5; else total=0.25; fi
printf '{"type":"result","subtype":"success","session_id":"%s","total_cost_usd":%s,"is_error":false,"result":"Hello there","usage":{"input_tokens":100,"output_tokens":20}}\n' "$session" "$total"
