#!/bin/sh
# Fake coding agent for ForgeTrain end-to-end tests. Behaviour depends on the task title.
cat > prompt-received.txt
case "$FORGETRAIN_TASK_TITLE" in
  *SLEEP*) sleep 120 ;;
  *FAIL*) echo "fake agent failing on purpose"; exit 4 ;;
  *NOOP*) rm -f prompt-received.txt; exit 0 ;;
  *FLAG-A*) echo a > a.flag ;;
  *FLAG-B*) echo b > b.flag ;;
  *CONFLICT*) echo "$FORGETRAIN_TASK_ID" > shared.txt ;;
  *) mv prompt-received.txt "task-$FORGETRAIN_TASK_ID.txt" ;;
esac
rm -f prompt-received.txt 2>/dev/null; true
echo "fake agent done: $FORGETRAIN_TASK_TITLE"
