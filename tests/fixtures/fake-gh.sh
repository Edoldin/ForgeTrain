#!/bin/sh
# Fake GitHub CLI for ForgeTrain end-to-end tests. State lives in $FAKE_GH_STATE:
# "logged-in" = gh has its own login, "approve" = the pending browser login is approved.
# Tokens: ghp_good (all scopes), ghp_noscope (lacks required scopes); any other is rejected.
state=$FAKE_GH_STATE
not_logged_in() {
  echo "To get started with GitHub CLI, please run:  gh auth login" >&2
  exit 4
}
answer() {
  printf 'HTTP/2.0 200 OK\r\nX-Oauth-Scopes: %s\r\n\r\n{"login":"%s"}\n' "$2" "$1"
}
case "$1 $2" in
  "--version ") echo "gh version 9.9.9 (2026-01-01)" ;;
  "api --include")
    case "$GH_TOKEN" in
      ghp_good) answer token-user "repo, read:org" ;;
      ghp_noscope) answer token-user "gist" ;;
      "") [ -f "$state/logged-in" ] || not_logged_in; answer octocat "gist, repo, read:org" ;;
      *) echo "gh: Bad credentials (HTTP 401)" >&2; exit 1 ;;
    esac ;;
  "auth login")
    if [ -n "$GH_TOKEN$GITHUB_TOKEN" ]; then echo "clear GH_TOKEN first" >&2; exit 1; fi
    echo "! First copy your one-time code: ABCD-1234" >&2
    echo "Open this URL to continue in your web browser: https://github.com/login/device" >&2
    n=0
    while [ ! -f "$state/approve" ]; do
      n=$((n + 1))
      [ "$n" -gt 600 ] && exit 1
      sleep 0.1
    done
    : > "$state/logged-in" ;;
  "auth logout") rm -f "$state/logged-in" ;;
  *) [ -n "$GH_TOKEN" ] || [ -f "$state/logged-in" ] || not_logged_in; echo "[]" ;;
esac
