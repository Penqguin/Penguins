---
status: superseded by ADR-0004
---

# Keep native terminal scrollback

Penguins uses a full-height layout on the normal terminal screen, with a persistent composer at the bottom and the transcript in native scrollback. The terminal owns transcript scrolling, and Penguins keeps each thread's unsent draft in memory for the current session.
