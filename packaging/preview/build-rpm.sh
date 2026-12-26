#!/bin/sh
set -eu

number=${1:?usage: build-rpm.sh PREVIEW_NUMBER}
case "$number" in *[!0-9]*) exit 2 ;; esac
out=$PWD/target/preview
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

DESTDIR="$stage" PREFIX=/usr sh crates/aileron/install.sh target/release/aileron
install -m755 target/release/aileronctl target/release/aileron-assist target/release/aileron-daemon "$stage/usr/bin/"
install -Dm755 target/release/aileron-assist-journal "$stage/usr/libexec/aileron-assist-journal"
install -m644 crates/aileron-assist/io.github.razzeee.aileron.Assist.desktop "$stage/usr/share/applications/"
install -Dm644 systemd/aileron-daemon.service "$stage/usr/lib/systemd/user/aileron-daemon.service"
mkdir -p "$stage/usr/share/aileron"
cp -r manifests "$stage/usr/share/aileron/"
mkdir -p "$out/rpmbuild/SOURCES"
tar -czf "$out/rpmbuild/SOURCES/aileron-host.tar.gz" -C "$stage" usr
rpmbuild -bb --define "_topdir $out/rpmbuild" --define "preview_number $number" \
    packaging/preview/aileron.spec
