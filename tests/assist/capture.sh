#!/usr/bin/bash
set -eu -o pipefail

if [[ -e /run/ostree-booted ]]; then
    entry=$(rpm-ostree status --json | jq -er '.deployments[] | select(.booted) | .checksum')
else
    entry=$(uname -r)
fi
boot=$(cat /proc/sys/kernel/random/boot_id)
gdm=$(systemctl show gdm.service -p ActiveState --value)
status=0
report=$(aileron-assist check services --no-ai --json) || status=$?
jq -es --arg entry "$entry" --arg boot "$boot" --arg gdm "$gdm" \
    --argjson status "$status" '
    if length != 1 then error("Expected one service report")
    else .[0] + {$entry, $boot, $gdm, $status} end
' <<< "$report"
