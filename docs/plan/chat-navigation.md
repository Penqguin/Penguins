# Chat navigation

## Confirmed behavior

- Plain launch, including reattachment, opens a fresh New chat. Only explicit `--resume` restores the previous workspace view.
- Startup, `/new` and Sidebar `n` share a welcome screen with a focused Composer and selectors for Project, model, reasoning, branch and worktree. Remember defaults per Project. Keep unsent Drafts separate and create a Thread only on first send.
- Provide one left Sidebar per window. Show `Ctrl+S` in the footer and support `/sidebar`. Remember visibility and recover a closed Sidebar without disturbing manually created panes. Follow ADR-0009 for navigation.
- Provide keyboard access to a right Side chat sidebar and a view of all Threads with Side chats branching from their parents. Apply the same welcome and Draft behavior to Side chats.

## Sidebar organization

- Show each conversation once. Running contains expandable Projects only when a root Thread or one of its descendants has a running job. Count root conversations and keep nested activity visible when collapsed.
- Unsettled lists the remaining open conversations across Projects, with blocked, failed, unread, deferred and queued work visible. Settled holds T3-settled history without pending attention. Running and Unsettled start expanded. Settled starts collapsed.
- Keep the highlighted conversation selected as its status changes. Search across all sections and expand matching paths temporarily, preserving collapse choices on clear.
- Check that T3 repository identity updates leave the conversation list intact. A full shell snapshot remains authoritative, including an empty one.

## Verification

- Exercise fresh launch, reattachment and explicit resume with a running Thread and an unsent Draft. Check that repeated New chats create no empty Threads.
- Test two Projects with different defaults. Switch away and back before sending. Verify the first message creates exactly one Thread in the chosen Project.
- In an isolated tmux session, split on both sides, switch chats, hide and close navigation panes, then restore them. Check neighboring pane IDs, processes and chat bindings survive, and that each window remembers visibility independently.
- Check Side chat creation and reopening against T3 lineage. Distinguish Side chats from subagents and verify parent activity and Drafts survive navigation.

## Side chats and navigation

- The right sidebar keeps the parent visible beside one selected Side chat with a compact switcher for multiple Side chats per parent, independent Composer, Transcript and activity. Show unread and attention indicators even when collapsed. Incoming events never take keyboard focus.
- Use native T3 Side chat creation and lineage so both clients can open the same conversations. Require a saved parent, inherit its Project, branch, worktree and model settings, and allow independent model and reasoning choices.
- Remember widths, selected Side chat, Drafts and scroll positions per Thread. On narrow terminals use temporary navigation overlays and restore preferred widths and visibility when space returns.
- Make shortcuts configurable. Defaults are Ctrl+S /sidebar, Ctrl+G /side, Alt+N /side new, Ctrl+F /threads, Ctrl+T /tree, Alt+Left and Alt+Right to move between chat areas.
- /tree opens a full-screen searchable and collapsible hierarchy across projects with keyboard navigation, live status and distinct subagent and Side chat labels. Selecting a Side chat opens its parent alongside it.
- Verify multiple siblings, collapsed unread and attention, focus stability during streaming, restored state, narrow layouts, shortcut overrides and native cross-client compatibility.

## Compatibility check

The installed T3 0.1.13 client uses `EnvironmentCommands.forkSideChat`. Check the outbound `thread.fork` command for `sourceThreadId`, `targetThreadId`, `sourcePoint.type = latest_stable`, `createdBy = user` and `sideChat = true`. Check incoming `lineage.sideChat` separately from subagent ancestry. If first-send delivery fails after a successful fork, retry against the existing target and retain the Draft.
