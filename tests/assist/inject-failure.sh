#!/usr/bin/bash
set -euo pipefail

if [[ -e /run/ostree-booted ]]; then
    variant=silverblue
else
    variant=workstation
fi
if [[ $(id -un) != tester || $(systemd-detect-virt --vm) != kvm ||
      $(cat /sys/class/dmi/id/product_name) != "Aileron recovery $variant" ]]; then
    echo "Run only as tester inside a disposable vm.sh guest" >&2
    exit 1
fi
working=$HOME/evidence/working.json
jq -e '.gdm == "active" and .status == 0 and (.entry | length > 0)' "$working" >/dev/null
entry=$(jq -er .entry "$working")
if [[ $variant == workstation ]]; then
    [[ $entry == "$(uname -r)" && $entry =~ ^[[:alnum:]_.+-]+$ ]]
    rpm -q kernel-core --qf '%{VERSION}-%{RELEASE}.%{ARCH}\n' |
        awk -v current="$entry" '$0 != current {other=1} END {exit !other}'
    condition="/usr/bin/grep -Fxq $entry /proc/sys/kernel/osrelease"
else
    rpm-ostree status --json | jq -e --arg working "$entry" '
      .deployments as $all | $all[] | select(.booted) |
      .osname as $os | .checksum != $working and
      any($all[]; .osname == $os and .checksum == $working and (.staged != true))
    ' >/dev/null
    condition=/usr/bin/false
fi
dir=/etc/systemd/system/gdm.service.d
sudo mkdir -p "$dir"
printf '[Service]\nRestart=no\nExecStartPre=%s\n' "$condition" |
    sudo bash -c 'set -C; cat > "$1"' bash "$dir/recovery.conf"
echo "Test failure installed for the next boot. Power off and take the ready snapshot."
