#!/bin/sh
rm -rf /run/cosmic-greeter/cosmic/com.system76.CosmicSettingsDaemon/v1/* > /dev/null 2>&1

# greetd can start this script just before logind has finished activating the
# new session and granting it DRM/input device access. Starting cosmic-comp
# too early can make it fail with "Permission denied" and leave the VT at a
# text console. Wait briefly for our own session to become active.
if [ -n "${XDG_SESSION_ID:-}" ] && command -v loginctl > /dev/null 2>&1; then
    i=0
    while [ "$i" -lt 50 ]; do
        if [ "$(loginctl show-session "$XDG_SESSION_ID" -p Active --value 2>/dev/null)" = "yes" ]; then
            break
        fi
        i=$((i + 1))
        sleep 0.1
    done
fi

exec cosmic-comp cosmic-greeter > /dev/null 2>&1