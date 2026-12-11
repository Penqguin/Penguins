---
status: accepted
---

# Split-mode hybrid: tmux owns multiplexing, Penguins panes use alt-screen

Tmux owns the Herdr-style workspace layout — persistent sidebar, side-by-side thread panes, and real shell panes in each thread's checkout or worktree — while each Penguins pane runs in alternate-screen mode, superseding ADR-0002.

Running Penguins panes in alt-screen lets thread switching, scrollable transcripts, inline diffs, expandable activity, and composer input respond cleanly without fighting tmux copy-mode, while still letting tmux handle splits, detachment, and real interactive shells natively.
