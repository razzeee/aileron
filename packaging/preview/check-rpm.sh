#!/usr/bin/bash
set -euo pipefail

rpms=${RPM_OUTPUT:-$PWD/target/preview}/rpmbuild/RPMS/x86_64
dnf install -y --setopt=install_weak_deps=False "$rpms"/aileron-assist-*.rpm
rpm -V aileron-assist
if rpm -q aileron || rpm -q aileron-daemon; then
    echo "Installing Assist pulled in the manager or daemon" >&2
    exit 1
fi
test "$(stat -c '%U:%G:%a' /usr/libexec/aileron-assist-journal)" = root:root:755
desktop-file-validate /usr/share/applications/io.github.razzeee.aileron.Assist.desktop
FIXTURE=healthy PATH="$PWD/crates/aileron-assist/tests/bin:$PATH" \
    /usr/bin/aileron-assist check services --no-ai --json |
    jq -e '.checks[0].outcome == "success" and .ai_availability == "disabled"'

dnf install -y "$rpms"/*.rpm
rpm -V aileron aileron-daemon aileron-assist
test -x /usr/bin/aileron
test -x /usr/bin/aileron-daemon
/usr/bin/aileronctl --help
