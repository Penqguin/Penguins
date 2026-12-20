---
status: accepted
---

# Keep thread navigation local to the focused chat pane

Each Penguins window owns one recoverable left Sidebar and remembers its visibility. Switching Threads replaces only the focused chat, using the last focused chat pane when navigation has focus, so manual tmux splits and neighboring chats survive. This supersedes the automatic window promotion in ADR-0008 for ordinary thread switching. Explicit window creation remains available.
