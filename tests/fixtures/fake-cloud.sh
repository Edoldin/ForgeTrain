#!/bin/sh
# Fake `claude` with cloud sessions. `--cloud <prompt>` does the session's work at once, in a clone of
# the remote; other calls are local runs, handled by the classification below or by fake-agent.sh.
case "$1" in
  cloud)
    # Fake `codex cloud`: a finished task whose diff adds one file.
    case "$2 $3" in
      "exec --help") echo "      --env <ENV_ID>" ;;
      "exec --env") echo "https://chatgpt.com/codex/tasks/task_fake" ;;
      "status task_fake") printf '[READY] fake\nenv  now\n+1/-0 - 1 file\n' ;;
      "diff task_fake")
        printf '%s\n' 'diff --git a/codex.txt b/codex.txt' 'new file mode 100644' '--- /dev/null' '+++ b/codex.txt' '@@ -0,0 +1 @@' '+done in codex cloud' ;;
      *) echo "unexpected: $*" >&2; exit 2 ;;
    esac
    exit 0 ;;
  --help) echo "  --cloud [description]  Create a cloud session"; exit 0 ;;
  --cloud)
    case "$2" in *NOCLOUD*) echo "Error: cloud sessions are not enabled for your account." >&2; exit 1 ;; esac
    token=$(printf '%s\n' "$2" | grep '^ForgeTrain-Cloud-Done: ' | tail -n 1)
    branch=$(git rev-parse --abbrev-ref HEAD)
    url=$(git remote get-url origin)
    vm=$(mktemp -d)
    {
      git clone -q --branch "$branch" "$url" "$vm/repo" && cd "$vm/repo" || exit 1
      commit() { git -c user.name=Cloud -c user.email=cloud@example.com commit -q "$@"; }
      case "$2" in
        *ALREADY*) commit --allow-empty -m "FORGETRAIN: NO_CHANGE solved by abc1234" -m "$token" ;;
        *) echo "done in the cloud" > "cloud-$(basename "$branch").txt"; git add .; commit -m "cloud work" -m "$token" ;;
      esac
      git push -q origin "$branch"
    } >&2 || exit 1
    rm -rf "$vm"
    printf 'Created cloud session: fake\nView: https://claude.ai/code/session_fake?from=cli\n'
    exit 0 ;;
esac
input=$(cat)
case "$input" in
  *"classification step"*)
    local=false
    case "$input" in *ON-HARDWARE*) local=true ;; esac
    printf '{"type":"result","is_error":false,"result":"{\\"needs_local\\": %s, \\"reason\\": \\"fake verdict\\"}"}\n' "$local"
    exit 0 ;;
esac
printf '%s\n' "$input" | "$(dirname "$0")/fake-agent.sh"
