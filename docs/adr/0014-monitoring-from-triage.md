---
status: proposed
---

# Derive monitoring from existing triage

A second job registry would need independent reconciliation after reconnects. Use the same triage snapshot for monitoring, Sidebar and tree views, accepting that offline information can be stale.

## Decision

Count each running job once by Environment and stable job identity. A parent highlighted by a blocked descendant receives an attention indicator without becoming an extra running job. Apply Project, branch and Attention filters to the same snapshot before counting visible results. Keep selection by identity when rows reorder. If a selected item disappears, clear selection rather than activating its replacement.

Opening a Side chat retains its parent. Subagent results navigate to the owning Thread. Preserve the prior Draft and focus on dismissal. Incoming events never take focus. Keep approvals and interruptions in the owning Thread. Inspection issues no Turn mutations.

## Acceptance

Use triage, tree_search and sidebar fixtures with two Projects, a blocked child, running Subagent and Settled chat. Compare counts before and after duplicate updates, reordering and disconnect. Assert zero mutations through a recording Hub client. Measure redraw time against the same fixture before and after changes. Disable the view independently if navigation regresses.
