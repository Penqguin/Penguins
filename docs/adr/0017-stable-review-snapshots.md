---
status: accepted
---

# Keep Thread review stable while agents edit

Agents can change a worktree while someone is reading a diff or annotating a line. Penguins keeps the displayed Review snapshot fixed until the user refreshes and signals when newer changes are available. This trades automatic updates for stable reading and comment targets, so refresh must preserve pending comments and flag any whose targets are uncertain.
