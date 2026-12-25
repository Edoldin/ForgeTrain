#!/bin/sh
# Fake Claude for messages to a working agent. Whatever it is told goes to its log after "GOT".
# With --input-format it reads messages while it works, acknowledging each like --replay-user-messages.
# It works one second, or four if the title says LONG. CONFLICT tasks fight over work.txt.
live=; resumed=; previous=
for a in "$@"; do
  if [ "$a" = --input-format ]; then live=1; fi
  if [ "$previous" = --resume ]; then resumed=$a; fi
  previous=$a
done
steps=5
case "$FORGETRAIN_TASK_TITLE" in *LONG*) steps=20 ;; esac
in=$(mktemp "${TMPDIR:-/tmp}/steer.XXXXXX")
trap 'rm -f "$in"' EXIT
done_work() {
  case "$FORGETRAIN_TASK_TITLE" in
    *CONFLICT*) echo "$FORGETRAIN_TASK_ID" > work.txt ;;
    *) echo run >> work.txt ;;
  esac
}
say() { printf '{"type":"%s","session_id":"sess-1",%s}\n' "$1" "$2"; }
result() { say result "\"subtype\":\"success\",\"total_cost_usd\":0.25,\"is_error\":false,\"result\":\"$1\""; }
work() {
  say assistant '"message":{"id":"m1","model":"claude-haiku","content":[{"type":"tool_use","name":"Bash","input":{"command":"make fake work"}}],"usage":{"input_tokens":10,"output_tokens":10}}'
  i=0
  while [ $i -lt $steps ]; do sleep 0.2; hear; i=$((i + 1)); done
}
# Take the messages that arrived since the last look.
seen=0
hear() {
  if [ -z "$live" ]; then return; fi
  while line=$(sed -n "$((seen + 1))p" "$in") && [ -n "$line" ]; do
    # The rest of a line may still be on its way.
    case "$line" in *'}') ;; *) return ;; esac
    seen=$((seen + 1)); heard=1
    printf 'GOT %s\n' "$line"
    say user "\"isReplay\":true,\"uuid\":\"$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')\""
  done
}
printf 'resumed=%s live=%s\n' "$resumed" "$live"
say system '"subtype":"init"'
if [ -n "$live" ]; then
  exec 3<&0
  (cat <&3 > "$in"; : > "$in.end") &
  while [ "$seen" = 0 ]; do sleep 0.1; hear; done
  work
  done_work
  result "all done"
  heard=
  while :; do
    ended=; if [ -f "$in.end" ]; then ended=1; fi
    hear
    if [ -n "$heard" ]; then echo more >> work.txt; result "and more"; heard=; fi
    if [ -n "$ended" ]; then break; fi
    sleep 0.1
  done
  rm -f "$in.end"
  exit 0
fi
cat > "$in"
sed 's/^/GOT /' "$in"
work
case "$(head -n 1 "$in")" in
  'You are judging'*) result '{\"verdict\": \"met\", \"reason\": \"all there\"}' ;;
  'You are planning'*) result '# Fake plan\n1. Edit work.txt' ;;
  *) done_work; result "all done" ;;
esac
