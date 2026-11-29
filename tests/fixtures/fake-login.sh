#!/bin/sh
# Fake logins of the agent CLIs, installed in tests as "claude", "codex", "grok" and "copilot".
# $FAKE_LOGIN_STATE/approve plays the user approving a device code in the browser.

wait_for_approval() {
    i=0
    while [ ! -f "$FAKE_LOGIN_STATE/approve" ]; do
        i=$((i + 1))
        [ "$i" -gt 600 ] && exit 1
        sleep 0.1
    done
}

case "$(basename "$0") $*" in
"codex login --device-auth")
    printf '1. Open this link in your browser\n   \033[94mhttps://auth.example/codex/device\033[0m\n\n'
    printf '2. Enter this one-time code (expires in 15 minutes)\n   \033[94mABCD-12345\033[0m\n'
    wait_for_approval
    echo '{}' > "$CODEX_HOME/auth.json"
    echo 'Logged in, access_token: sk-fake-0123456789abcdef'
    ;;
"claude auth login --claudeai")
    echo "If the browser didn't open, visit:"
    echo 'https://claude.example/oauth/authorize?state=s1'
    printf 'Paste code here if prompted > '
    read -r code
    if [ "$code" != good-code ]; then
        echo "Login failed: $code was not accepted" >&2
        exit 1
    fi
    echo '{}' > "$CLAUDE_CONFIG_DIR/.credentials.json"
    echo 'Login successful.'
    ;;
"grok login --device-auth")
    echo 'To sign in, open this URL in your browser:'
    echo '  https://accounts.example/oauth2/device?user_code=WXYZ-9876'
    wait_for_approval
    ;;
"copilot login --device-code")
    # As on a computer without a system keychain.
    echo 'To authenticate, visit https://github.com/login/device and enter code 4DB9-2745'
    echo 'Waiting for authorization...'
    wait_for_approval
    printf 'System keychain unavailable. Store token in plaintext config file? (y/N) '
    read -r answer
    [ "$answer" = y ] || exit 1
    echo '{"lastLoggedInUser":{"host":"https://github.com","login":"octo"}}' > "$COPILOT_HOME/config.json"
    echo 'Signed in successfully as octo.'
    ;;
*)
    echo "unexpected arguments: $*" >&2
    exit 2
    ;;
esac
