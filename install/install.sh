#!/bin/sh
# Install Penguins v0.1.0 on macOS.

install_penguins() (
    set -eu

    if [ "$(uname -s)" != Darwin ]; then
        printf '%s\n' 'Penguins v0.1.0 is available for macOS.' >&2
        exit 1
    fi
    case "$(uname -m)" in
        arm64) target=aarch64-apple-darwin ;;
        x86_64) target=x86_64-apple-darwin ;;
        *) printf '%s\n' 'Unsupported macOS architecture.' >&2; exit 1 ;;
    esac

    destination=${PENGUINS_INSTALL_DIR:-"${HOME:?HOME is unset}/.local/bin"}
    case "$destination" in
        /*) ;;
        *) printf '%s\n' 'PENGUINS_INSTALL_DIR must be an absolute path.' >&2; exit 1 ;;
    esac

    archive=penguins-$target.tar.gz
    base=https://github.com/Penqguin/Penguins/releases/download/v0.1.0
    temp=$(mktemp -d "${TMPDIR:-/tmp}/penguins-install.XXXXXXXX")
    staged=
    trap 'rm -rf -- "$temp"; if [ -n "$staged" ]; then rm -f -- "$staged"; fi' EXIT
    trap 'exit 1' HUP INT TERM

    for file in "$archive" "$archive.sha256"; do
        curl --fail --silent --show-error --location --proto '=https' \
            --proto-redir '=https' -o "$temp/$file" "$base/$file"
    done
    (
        cd "$temp"
        shasum -a 256 --check "$archive.sha256"
        tar -xOf "$archive" penguins > penguins
    )

    mkdir -p "$destination"
    if [ -d "$destination/penguins" ]; then
        printf '%s\n' "Cannot replace a directory at $destination/penguins." >&2
        exit 1
    fi
    staged=$(mktemp "$destination/.penguins.XXXXXXXX")
    install -m 755 "$temp/penguins" "$staged"
    mv -f "$staged" "$destination/penguins"
    staged=

    printf 'Installed %s\n' "$destination/penguins"
    case ":${PATH:-}:" in
        *:"$destination":*) ;;
        *) printf 'Add %s to PATH to run penguins by name.\n' "$destination" ;;
    esac
    if ! command -v t3 >/dev/null 2>&1; then
        printf '%s\n' 'Penguins requires T3 Code v0.1.13 and the t3 CLI on PATH.'
    fi
)

install_penguins
