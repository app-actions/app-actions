#!/bin/sh
# Installs the broker and the notes example for this user, from target/debug, and
# the examples in other languages when they are in target/examples.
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
others="$PWD/target/examples/share"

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
    for app in org.example.Timer org.example.Shrink; do
        [ -e "$others/applications/$app.desktop" ] || continue
        install -m644 "$others/applications/$app.desktop" "$data/applications/"
        install -m644 "$others/app-actions/$app.json" "$data/app-actions/"
        install -m644 "$others/dbus-1/services/$app.service" "$services/"
    done
    reload
    "$bin/app-actions-broker" list
    ;;
remove)
    for app in org.example.Notes org.example.Timer org.example.Shrink; do
        [ -e "$data/applications/$app.desktop" ] || continue
        "$bin/app-actions-broker" disallow "$app"
        rm -f "$data/applications/$app.desktop" "$data/app-actions/$app.json" \
            "$services/$app.service"
    done
    rm -f "$broker"
    reload
    ;;
*)
    echo "usage: examples/try.sh [install | remove]" >&2
    exit 1
    ;;
esac
