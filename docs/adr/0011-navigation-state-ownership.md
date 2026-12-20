---
status: proposed
---

# Separate pane focus from Thread identity

ADR 0009 preserves the window layout. A pane can show several Threads over its lifetime, so using its ID as the Draft key would carry text to the wrong conversation.

## Decision

Keep the last focused chat pane per window. Resolve it against live tmux membership before switching. If it vanished, choose a surviving Penguins chat in that window or create one. Never replace a shell or Sidebar. Capture the outgoing Draft before changing the binding. On failure keep the previous binding and text recoverable.

Store layout preferences per window, Drafts per Environment and Thread, and unsent New chat text separately from Project defaults. A Side chat has its own Draft. Ignore late events for the previous binding when painting the active pane. Resizing changes presentation only. A Pending request takes priority over the working animation.

## Acceptance

Exercise two chats and a shell split in tmux_layout and thread_pane tests. Delete the remembered pane between selection and dispatch. Assert shell PID and sibling Draft survive. Resize across the overlay threshold twice, restart with --resume and compare focus and text. Plain launch must still start New chat.
