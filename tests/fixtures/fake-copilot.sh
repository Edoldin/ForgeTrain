#!/bin/sh
# Fake GitHub Copilot CLI for ForgeTrain end-to-end tests: --version, and headless runs with the
# prompt on stdin that print --output-format json events. Behaviour depends on the task title.
if [ "$1" = --version ]; then
    echo 'GitHub Copilot CLI 1.0.117.'
    exit 0
fi
args="$*"
usage=
while [ "$#" -gt 0 ]; do
    [ "$1" = --usage-output-file ] && usage=$2
    shift
done
prompt=$(cat)
[ -n "$usage" ] && echo '{"modelMetrics":{"auto":{"usage":{"inputTokens":100,"outputTokens":20}}}}' > "$usage"
say() { printf '{"type":"assistant.message","data":{"content":"%s"},"id":"1","timestamp":"t"}\n' "$1"; }
finish() {
    echo '{"type":"session.usage_checkpoint","data":{"totalNanoAiu":25000000000},"id":"2","timestamp":"t"}'
    printf '{"type":"result","sessionId":"s","exitCode":%s,"usage":{"premiumRequests":1}}\n' "$1"
    exit "$1"
}
case "$FORGETRAIN_TASK_TITLE" in
*LIMIT*)
    echo '{"type":"session.error","data":{"errorType":"quota","message":"402 You have no quota","statusCode":402},"id":"3","timestamp":"t"}'
    finish 1 ;;
*ALREADY*) say 'Checked.\nFORGETRAIN: NO_CHANGE solved by abc1234' ;;
*)
    {
        printf 'args=%s\n' "$args"
        printf 'model=%s account=%s home=%s gh_token=%s\n' "$FORGETRAIN_MODEL" "$FORGETRAIN_ACCOUNT" "$COPILOT_HOME" "$GH_TOKEN"
        printf '%s\n' "$prompt"
    } > "task-$FORGETRAIN_TASK_ID.txt"
    say 'fake copilot done' ;;
esac
finish 0
