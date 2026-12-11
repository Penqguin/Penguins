---
status: accepted
---

# Promote threads lazily to dedicated tmux windows

Plain single-pane thread browsing from the docked Sidebar reuses a window and swaps the Thread pane in-place. Once a thread gains a Companion shell, secondary panel split (Diff, Activity, Workflows), side-by-side thread split, or is explicitly opened in a new window, it becomes a dedicated Thread window whose panes stay intact when switching away.

This gives active multi-pane threads true per-worktree persistence (keeping watchers, shells, and diffs alive) without spamming tmux windows when quickly scanning or triaging threads.
