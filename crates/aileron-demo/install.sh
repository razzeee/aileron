#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    echo "Usage: $0 PATH_TO_BUILT_AILERON_DEMO" >&2
    exit 1
fi

prefix=${DESTDIR:-}${PREFIX:-/usr/local}
data=$(dirname "$0")/data
id=io.github.razzeee.aileron.Demo

install -Dm755 "$1" "$prefix/bin/aileron-demo"
install -Dm644 "$data/$id.desktop" "$prefix/share/applications/$id.desktop"
install -Dm644 "$data/$id.svg" "$prefix/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 "$data/$id-symbolic.svg" "$prefix/share/icons/hicolor/symbolic/apps/$id-symbolic.svg"
install -Dm644 "$data/$id.metainfo.xml" "$prefix/share/metainfo/$id.metainfo.xml"
