#!/bin/sh
update_penguins() (
    set -eu
    script=$(mktemp "${TMPDIR:-/tmp}/penguins-update.XXXXXXXX")
    trap 'rm -f -- "$script"' EXIT
    trap 'exit 1' HUP INT TERM
    if ! curl -fsSL --proto '=https' --proto-redir '=https' \
        https://penguins.penqguin.com/install.sh -o "$script"; then
        curl -fsSL --proto '=https' --proto-redir '=https' \
            https://raw.githubusercontent.com/Penqguin/Penguins/main/install/install.sh -o "$script"
    fi
    sh "$script" --update
)
update_penguins
