#!/bin/sh
# Installs the broker and the notes example for this user, from target/debug.
# `examples/try.sh remove` takes away the same files.
set -eu
cd "$(dirname "$0")/.."

data="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$PWD/target/debug"
services="$data/dbus-1/services"
broker="$services/io.github.app_actions.Broker.service"
notes="$services/org.example.Notes.service"
entry="$data/applications/org.example.Notes.desktop"
manifest="$data/app-actions/org.example.Notes.json"

reload() {
    busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus ReloadConfig
}

case "${1:-install}" in
install)
    cargo build --bins --example notes
    mkdir -p "$services" "$data/applications" "$data/app-actions"
    sed "s|^Exec=.*|Exec=$bin/app-actions-broker|" \
        broker/io.github.app_actions.Broker.service >"$broker"
    sed "s|^Exec=.*|Exec=$bin/examples/notes|" examples/org.example.Notes.service >"$notes"
    sed "s|^Exec=.*|Exec=$bin/examples/notes|" examples/org.example.Notes.desktop >"$entry"
    cp examples/org.example.Notes.json "$manifest"
    reload
    "$bin/app-actions-broker" list
    ;;
remove)
    [ ! -e "$entry" ] || "$bin/app-actions-broker" disallow org.example.Notes
    rm -f "$broker" "$notes" "$entry" "$manifest"
    reload
    ;;
*)
    echo "usage: examples/try.sh [install | remove]" >&2
    exit 1
    ;;
esac
