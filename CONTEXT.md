# Penguins

Penguins is a tmux-backed terminal workspace and TUI for T3 Code environments, projects, and threads.

## Language

**Environment**  
A T3 Code server instance (local or remote) that hosts projects, threads, and runs.  
_Avoid_: Host, backend, server

**Hub**
The session-scoped daemon that keeps Environments connected and shares their live state with the Sidebar and Thread panes.

**Project**  
A workspace registered in an Environment that groups related threads.

**Thread**  
A conversation stored by an Environment that can be resumed from Penguins or another T3 Code client.

**Running job**
A Turn in progress on a Thread, Side chat or subagent.

**Unsettled chat**
A conversation that T3 still considers open, including one with no running job.

**Settled chat**
A conversation marked settled in T3 that remains available in history.

**New chat**
A conversation being prepared before the first message is sent. It has no saved Thread yet.

**Side chat**
A user-initiated conversation linked to a parent Thread. It has its own Transcript and Draft and can continue while the parent is working.
_Avoid_: Subagent

**Focused thread**  
The thread bound to the currently focused Thread pane.  
_Avoid_: Active thread (ambiguous when multiple Thread panes are open side-by-side)

**Sidebar**
The window’s left navigation area for Environments, Projects, Threads and active Workflows with live Attention states.

**Side chat sidebar**
The right navigation area for Side chats belonging to the selected conversation.

**Thread pane**  
An alt-screen Penguins pane bound to a single Thread, showing its Transcript, activity, and Composer.

**Thread window**  
A tmux window dedicated to a Thread once it gains a Companion shell, secondary panel split, side-by-side split, or explicit pin. Plain single-pane browsing reuses a window in-place.

**Companion shell**  
An interactive tmux shell pane opened in a Thread's checkout or git worktree (locally or via configured SSH for a remote Environment).

**Workflow**  
A durable multi-step run in an Environment that can pause for a human question and surface in Sidebar triage.

**Workflow inspector**
The read-only Sidebar view of a Workflow's latest Triage snapshot details, including stale state when disconnected or removed, without issuing mutations or network calls.

**Triage snapshot**
The shared view of Environments, Projects, Threads, and Workflows derived from triage for monitoring, the Sidebar, and tree views.
_Avoid_: Job registry

**CLI forwarding**
Passing user-invoked T3 Code CLI commands directly to the installed `t3` binary instead of reimplementing version-sensitive commands inside Penguins.

**Background CLI adapter** *(proposed)*
A typed, Hub-owned path shared with standalone mode for local administrative operations not yet served by live RPC. Never acts as a fallback for remote Environments or replaces direct CLI forwarding.
_Avoid_: TUI shell-out, remote CLI fallback

**Capability probe** *(proposed)*
A lazy, cached check keyed by installed binary, data directory, and server version that verifies whether a local Environment supports an administrative operation before invoking it.

**Remote write gate** *(proposed)*
A per-Environment opt-in policy keeping remote Environments read-only until encrypted transport, visible target confirmation, and cross-Environment isolation checks pass.

**Attention state**  
The Sidebar triage state for a Thread or Workflow, ordered by priority: `Blocked`, `Failed`, `Working`, `Done` (unread), or `Idle`. Tracks `Deferred` separately per pending request ID and shows queued follow-up counts alongside the state.

**Transcript**  
The conversation history shown for a thread.

**Composer**  
The place to write a message, pick new-thread options, and attach paths while viewing a Thread pane's transcript.

**Draft**
An unsent message in the Composer, kept separately for each Environment and Thread, that remains editable as live replies arrive.

**Turn**  
One run of the agent in a T3 Code thread. It can continue while Penguins is closed.

**Thread review**
An inspection of code changes in the context of a Thread. The Thread is the destination for feedback, but it may share its worktree with other Threads.

**Shared worktree changes**
Changes visible in a worktree used by multiple Threads. Their presence alone does not establish which Thread, Turn or person made them.

**Review snapshot**
The fixed version of the changes being inspected in a Thread review.

**Reviewed snapshot**
The exact Review snapshot the user finished inspecting through Request changes or Mark reviewed. A full review can establish the Thread-wide baseline even when its comparison automatically falls back to uncommitted changes.

**Originating Thread**
The Thread a review was opened for and the sole destination for its feedback, even when another Thread has focus.

**Thread-wide baseline**
The Reviewed snapshot used to identify changes since the last full review of a Thread. Reviewing a narrower scope can carry file progress forward without moving this baseline.

**Send feedback**
Send comments to the Thread while keeping the review open and its baseline unchanged.

**Request changes**
Finish the review with a request for the agent to revise the work.

**Mark reviewed**
Finish the review without requesting revisions.

**Viewed file**
A file marked as inspected for a particular version of its contents.

**Stale comment**
A pending review comment whose target can no longer be identified reliably in the current code.

**Unified inbox**
A single list of work awaiting attention across Threads, including code reviews, approvals, questions and failures.

**Pending request**  
A request within a turn for the user to make an approval decision or answer a question.

**Deferred request**\
A pending request whose prompt the user has dismissed in Penguins. It remains pending in T3 Code until resolved and can be reopened without losing the Draft.

**Unconfirmed send**
A message whose receipt by the Environment is uncertain. It may already have started a Turn or become a Queued follow-up.

**Queued follow-up**  
A message T3 Code has accepted for a later turn in the same thread.
