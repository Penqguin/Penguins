#!/bin/sh
uninstall_penguins() (
    set -eu
    fail() { printf '%s\n' "$*" >&2; exit 1; }
    dest=${PENGUINS_INSTALL_DIR:-"${HOME:?HOME is unset}/.local/bin"}
    case "$dest" in /*) ;; *) fail 'PENGUINS_INSTALL_DIR must be absolute.' ;; esac
    binary=$dest/penguins

    if [ ! -e "$binary" ] && [ ! -L "$binary" ]; then
        printf 'No Penguins installation found at %s\n' "$binary"
        exit 0
    fi
    [ -f "$binary" ] && [ -x "$binary" ] && [ ! -L "$binary" ] || fail "Cannot uninstall $binary."
    case "$("$binary" --version 2>/dev/null)" in
        penguins\ [0-9]*) ;;
        *) fail "Could not identify $binary as Penguins." ;;
    esac
    rm -- "$binary"
    printf 'Uninstalled Penguins from %s\n' "$binary"
)
uninstall_penguins
