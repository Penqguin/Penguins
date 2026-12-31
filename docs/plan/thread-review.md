# Thread review implementation plan

Help users inspect concurrent agents’ work and send targeted feedback without losing their place. Start after the [stabilization release](roadmap.md). Ship Phases 1–4 together. Git access stays read-only. Remote review is deferred.

## Delivery and verification

Use Helium agents for the remaining Phase 3 fixes and Phase 4 implementation, with separate Astra review of each integrated phase. Give each agent ownership of distinct modules and tests. Agree on snapshot and identity types before parallelizing UI and storage. Resolve review findings and rerun affected tests before moving on. Phase numbers below are local to this plan.

## Phase 1 — Capture and compare local snapshots

Resolve the originating Thread’s actual checkout through the Hub. Never silently substitute the Project root. Capture the commit, comparison source, tracked and eligible untracked contents, paths, modes and deletions as one stable view. Detect concurrent changes during capture and flag incomplete comparisons. Keep enough content outside Git to reconstruct uncommitted baselines without writing Git objects, refs or the index.

- Support direct work on `main`. Always show the active comparison. Choose the first reliable baseline in order of preference — previous Reviewed snapshot, configured base, branch divergence, then uncommitted changes alone. Include uncommitted edits in broader comparisons. Remember a manually selected base branch or commit per worktree. Allow switching between branch, uncommitted, since-review and reliably attributed Turn scopes.
- For shared worktrees, show all changes in scope with a prominent warning, the path, known participating Threads and any limits on attribution.
- Offer Turn scope only with reliable evidence linking the changes to that Turn. A shared checkout or timing alone cannot establish authorship.
- Distinguish automatic full-review fallback from an explicitly narrowed scope. Explain skipped baselines. On main without a usable base, a full review of uncommitted changes can establish the first baseline.
- Compare resulting file versions, independent of staging and commit identity. A commit of exactly the reviewed contents produces no new changes. A later edit shows only its delta.

**Acceptance** — Use temporary repositories covering main with no upstream, a configured base, a divergent feature branch, a rebase, separate and shared worktrees, missing attribution and a commit of previously reviewed untracked and staged files. Verify unchanged Git state and no silent fallback to a different checkout.

## Phase 2 — Navigate a unified diff

- Open review from `/review`, a keyboard shortcut, a completed Turn or a Sidebar Thread action.
- Include non-ignored untracked files, deletions and renames. Collapse generated files, lockfiles and oversized changes by default. Show metadata for binary and oversized files, with bounded previews where practical. Account for every change.
- Open beside the conversation in tmux. Fullscreen and return must preserve neighboring panes, focus and the Composer Draft. Share the review model, commands and renderer with standalone.
- Always identify the originating Thread, pin state and active comparison. Follow Thread selection by default, saving and restoring each review independently. Pinning keeps the current review on its original Thread until unpinned.
- Provide a collapsible file navigator, baseline selector, readable unified hunks and remembered layout preferences. Keep keyboard commands local to review and out of text entry.

| Keys | Action |
| --- | --- |
| j / k, gg / G | Move by line or jump to start / end |
| Ctrl+d / Ctrl+u | Scroll half a page down / up |
| n / p, ] / [ | Next / previous hunk, next / previous file |
| Tab | Switch navigator and diff focus |
| v / c | Select a range / comment |
| Space / m | Toggle viewed / mark viewed and advance to next unviewed file |
| f / r | Toggle fullscreen / refresh |
| /, ?, Esc | Search, show help, return to previous context |

**Acceptance** — Exercise all entry points in both modes, narrow terminals, resize, collapsed files, search, first and last hunks, pinning and switching. Verify a remote Thread cannot open a local diff. Opening or scrolling never marks a file viewed.

## Phase 3 — Resume progress and refresh safely

- Keep the [Review snapshot](../adr/0017-stable-review-snapshots.md) fixed while reading. Notify users of newer changes. Preserve position and pending comments across refreshes and sessions. Persist the last reviewed revision and viewed files. Clear a file's viewed status when its contents change.
- Keep the latest Reviewed snapshot and lightweight review summaries. Bound older history and offer explicit cleanup. Never automatically discard unfinished reviews or unresolved comments.
- Store review state locally outside repositories, scoped by Environment, Project, Thread and worktree identity.
- Carry explicit viewed status across scopes for matching file versions only. Invalidate it on content changes. Keep narrower review completion separate from the Thread-wide baseline.
- Restore cursor, scroll and navigator state on return. On refresh, reattach comments only to unambiguous targets. Preserve original excerpts for stale comments.

**Acceptance** — Restart with pending comments, edit a viewed file, switch scopes, duplicate a commented block and refresh. Verify progress survives only for matching versions, ambiguous comments remain available and history cleanup preserves protected state.

## Phase 4 — Deliver feedback and finish reviews

- Support file, line and range comments. Preview and send a batch by default, with an immediate send option. Preserve and flag stale comments.
- Let users send valid comments separately. Keep stale comments until the user reattaches them, discards them or explicitly sends them with their original context.
- **Send feedback** keeps the review open. **Request changes** and **Mark reviewed** finish it. Warn about unviewed files and unsent comments before finishing. Advance the baseline only to the snapshot inspected, even if newer edits have arrived.
- For Request changes, wait for confirmed acceptance, including an accepted Queued follow-up. If delivery is uncertain, preserve the submitted snapshot and comments, keep completion pending and reconcile without automatic retries.
- Show an editable, concise outgoing message with the requested action, comments grouped by relative path, line ranges, only relevant excerpts, snapshot identity and applicable stale-context warnings. Avoid a second confirmation after preview.
- Bind every draft, preview and delivery acknowledgement to its originating Thread and snapshot. Show that Thread in the preview. Switching focus must never retarget feedback. Mark reviewed sends nothing.
- Advance the Thread-wide baseline only for full comparisons, including the automatic fallback in Phase 1. Explicitly choosing uncommitted or Turn scope cannot advance it. A rejected request leaves the review open and comments editable.

**Release tests** — Switch Threads with a preview open, edit files after capture, submit a batch with stale comments excluded, and simulate rejection, queued acceptance, lost acknowledgement and reconnect. Verify one delivery to the origin, no duplicate sends and no baseline advancement beyond the inspected snapshot. Commit unchanged reviewed content and verify an empty subsequent comparison.

**Ship gate** — Pass the phase scenarios, formatting, locked Clippy with warnings denied, locked tests and release build. Smoke-test tmux and standalone with isolated local fixtures. Obtain Astra review of the integrated result. Ship without waiting for Phase 5.

## Phase 5 — Independently deliverable polish

Add adaptive side-by-side rendering for wide views with manual overrides and remembered preferences. Keep unified rendering available. Verify resizing and layout changes preserve selection, progress and comments. Optional refinements do not gate release or inbox development.

## Phase 6 — Unified inbox

After the review release, bring reviews, approvals, questions and failures together across Threads. Open the originating context without losing the current review.
