#!/bin/sh
install_penguins() (
    set -eu
    fail() { printf '%s\n' "$*" >&2; exit 1; }
    fetch() { curl -fsSL --proto '=https' --proto-redir '=https' "$@"; }

    case "$(uname -s):$(uname -m)" in
        Darwin:arm64) target=aarch64-apple-darwin ;;
        Darwin:x86_64) target=x86_64-apple-darwin ;;
        *) fail 'Penguins requires macOS on Apple silicon or Intel.' ;;
    esac
    dest=${PENGUINS_INSTALL_DIR:-"${HOME:?HOME is unset}/.local/bin"}
    case "$dest" in /*) ;; *) fail 'PENGUINS_INSTALL_DIR must be absolute.' ;; esac

    binary=$dest/penguins
    [ ! -d "$binary" ] && [ ! -L "$binary" ] || fail "Cannot replace $binary."
    if [ -f "$binary" ]; then
        action=Updated
    elif [ "${1:-}" = --update ]; then
        fail "No Penguins installation found at $binary. Set PENGUINS_INSTALL_DIR if you installed elsewhere."
    elif [ -z "${PENGUINS_INSTALL_DIR:-}" ] && existing=$(command -v penguins); then
        fail "Penguins already exists at $existing. Use its original install method or set PENGUINS_INSTALL_DIR to its directory and run /update.sh."
    else
        action=Installed
    fi

    releases=https://github.com/Penqguin/Penguins/releases
    latest=$(fetch -o /dev/null -w '%{url_effective}' "$releases/latest?installer=$(date +%s)")
    case "$latest" in "$releases"/tag/*) tag=${latest##*/} ;; *) fail 'Could not find the latest release.' ;; esac

    if [ "$action" = Updated ] && [ -x "$binary" ] &&
        [ "$("$binary" --version 2>/dev/null)" = "penguins ${tag#v}" ]; then
        printf 'Penguins %s is already up to date at %s\n' "$tag" "$binary"
        exit 0
    fi

    tmp=$(mktemp -d "${TMPDIR:-/tmp}/penguins.XXXXXXXX")
    staged=
    trap 'rm -rf -- "$tmp"; [ -z "$staged" ] || rm -f -- "$staged"' EXIT
    trap 'exit 1' HUP INT TERM
    cd "$tmp"
    archive=penguins-$target.tar.gz
    for file in "$archive" "$archive.sha256"; do
        fetch -o "$file" "$releases/download/$tag/$file"
    done
    shasum -a 256 -c "$archive.sha256"
    tar -xOf "$archive" penguins > penguins

    mkdir -p "$dest"
    [ ! -d "$binary" ] && [ ! -L "$binary" ] || fail "Cannot replace $binary."
    staged=$(mktemp "$dest/.penguins.XXXXXXXX")
    install -m 755 penguins "$staged"
    staged_version=$("$staged" --version 2>/dev/null) || fail "Staged binary failed its version check."
    [ "$staged_version" = "penguins ${tag#v}" ] ||
        fail "Staged binary reported unexpected version '$staged_version' (expected 'penguins ${tag#v}')."
    mv -f "$staged" "$binary"
    staged=
    printf '%s Penguins %s at %s\n' "$action" "$tag" "$binary"
)
install_penguins "$@"
