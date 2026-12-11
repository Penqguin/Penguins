---
status: accepted
---

# Build on an Environment RPC abstraction from day one

Although Penguins ships local-first, all reads, live subscriptions, and mutations go behind an `Environment` abstraction over T3 Code's WebSocket RPC protocol rather than shelling out to the local `t3` CLI for data operations.

Designing around `Environment` upfront keeps remote T3 Code connections (over Tailscale, LAN, or T3 Connect) a clean transport addition rather than a rewrite, while letting the user either connect directly to remote threads or SSH into a remote host's `penguins` tmux session when native remote shells are needed.

Remote Environment metadata lives in a secret-free `~/.config/penguins/config.toml` (dotfiles-safe), with bearer tokens in the OS keychain (falling back to a `0600` file on headless Linux/WSL). Companion shells on remote threads open an SSH tmux pane into the worktree when `ssh_host` is configured rather than embedding a VT100 terminal emulator in Penguins.
