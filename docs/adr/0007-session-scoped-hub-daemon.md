---
status: accepted
---

# Run a session-scoped Hub daemon over a Unix socket

A lightweight background Hub daemon—compiled into the `penguins` binary and scoped to the tmux server and `penguins` session—owns one persistent WebSocket per `Environment`, refreshes auth tokens, caches live shell/thread/diff state, and coordinates Sidebar-to-pane actions over a local Unix socket.

Each tmux pane runs as a thin TUI client against the Hub instead of opening its own T3 WebSocket and bearer session. This avoids duplicate connections and auth churn, makes opening and switching panes instant, and provides a single owner for multi-Environment subscriptions and unread/deferred attention state.
