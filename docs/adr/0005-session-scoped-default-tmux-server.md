---
status: accepted
---

# Run as a session on the default tmux server

Penguins creates and focuses a `penguins` session on the user's default tmux server rather than isolating itself on a separate `-L penguins` server by default. When launched inside tmux it runs `switch-client`; when launched outside tmux it attaches to that session.

This avoids nested tmux (including over SSH and WSL) and keeps Penguins one hop away in the user's normal session switcher. Because it shares the user's tmux server, Penguins scopes visual options strictly to its own session and makes zero global tmux keybinding mutations by default — keeping shortcuts inside Penguins panes and offering an opt-in `.tmux.conf` snippet/generator for session-guarded Herdr shortcuts. An opt-in isolated server flag remains possible without changing the default.
