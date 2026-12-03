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

    releases=https://github.com/Penqguin/Penguins/releases
    latest=$(fetch -o /dev/null -w '%{url_effective}' "$releases/latest?installer=$(date +%s)")
    case "$latest" in "$releases"/tag/*) tag=${latest##*/} ;; *) fail 'Could not find the latest release.' ;; esac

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
    [ ! -d "$dest/penguins" ] || fail "Cannot replace directory $dest/penguins."
    staged=$(mktemp "$dest/.penguins.XXXXXXXX")
    install -m 755 penguins "$staged"
    mv -f "$staged" "$dest/penguins"
    printf 'Installed Penguins %s to %s/penguins\n' "$tag" "$dest"
)
install_penguins
