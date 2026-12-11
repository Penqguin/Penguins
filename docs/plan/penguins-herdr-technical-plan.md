# Penguins Technical Plan: T3 Code + Tmux Herdr Workspace

This plan translates the settled design in [CONTEXT.md](../../CONTEXT.md) and ADRs [0001](../adr/0001-use-live-t3-thread-updates.md)–[0008](../adr/0008-lazy-thread-windows-with-docked-sidebar.md) into an executable multi-agent implementation plan for **Hydrogen** and **Luna**, followed by automated verification and final reviews from **Sol** and **Neon**.

---

## 1. Agent Roster & Execution Workflow

Verified against the active T3 Code orchestrator capabilities:

| Role | Agent | Provider / Model | Options | Responsibility |
| :--- | :--- | :--- | :--- | :--- |
| **Coordinator** | Current session | `antigravity / gemini-4-neon` | `thought_level: high` | Wave 0 contracts & test migration, Wave 2 integration & E2E verification, fixing review findings |
| **Builder A (Backend / Systems)** | **Luna** | `codex / gpt-6-luna` | `reasoningEffort: high` | `Environment` RPC client, `Triage` engine, session-scoped `Hub` daemon/IPC, `Tmux` controller + backend tests |
| **Builder B (TUI / UX)** | **Hydrogen** | `antigravity / gemini-4-hydrogen` | `thought_level: high` | `Clipboard` (OSC 52 + fallback), alt-screen `ThreadPane`, docked `Sidebar`, `--no-tmux` standalone mode + UI tests |
| **Final Reviewer A (Systems / Safety)** | **Sol** | `codex / gpt-6.2-sol` | `reasoningEffort: high` | Post-test review: RPC/concurrency/IPC safety, auth scopes, tmux quoting & zero-global-binding guarantee, worktree deletion safety |
| **Final Reviewer B (Design / Spec)** | **Neon** | `antigravity / gemini-4-neon` | `thought_level: high` | Post-test review: ADR & `CONTEXT.md` compliance, deep-module seams, Phase 1 UX/spec completeness, strict test-file separation |

### Execution Order
1. **Wave 0 (Coordinator — Foundations & Contract Freeze):** Crate library split (`src/lib.rs`), migration of all existing inline tests out of `src/` into `tests/`, frozen shared interface contracts, and minimal `Cargo.toml` additions.
2. **Wave 1 (Parallel `delegate_task` — Luna & Hydrogen):** Disjoint module ownership with zero overlapping files. Both write tests exclusively under `tests/`.
3. **Wave 2 (Coordinator — Integration & Verification):** Wire `src/main.rs` CLI and pane entrypoints, remove obsolete normal-screen code, write cross-module E2E tests in `tests/end_to_end.rs`, run full test/lint/separation gates, and run a local smoke check against `t3` v0.1.14 + `tmux` 3.7c.
4. **Wave 3 (Parallel `delegate_task` — Sol & Neon Final Review):** Triggered only after Wave 2 is completely green. Both reviewers receive the diff, test output, ADRs, and spec. Coordinator fixes any P0/P1 findings, re-runs all gates, and runs a fresh re-check delegate if substantive code changed.

---

## 2. Strict Test Separation Policy

**All tests MUST live outside application code files.**

- **Location:** Every test lives under top-level `tests/` (`tests/*.rs` + shared test doubles in `tests/common/mod.rs`).
- **Rule:** Zero `#[test]` attributes and zero `#[cfg(test)]` blocks inside `src/**/*.rs`.
- **Verification Gate:** `rg '#\[test\]|cfg\(test\)' src/` must exit with **0 matches** before Wave 2 is considered complete and before Sol/Neon review begins.
- **Design Alignment:** Exposing clean crate-level interfaces from `src/lib.rs` ensures every deep module is tested across its real seam using interchangeable adapters (`FakeEnvironment`, `FakeTmux`, `FakeHubClient`, ratatui `TestBackend`) rather than poking into private internals.

### Wave 0 Migration of Existing 36 Tests
Existing inline test blocks across 15 files (`commands.rs`, `files.rs`, `history.rs`, `live.rs`, `markdown.rs`, `models.rs`, `overlay.rs`, `requests.rs`, `requests/pending.rs`, `skills.rs`, `t3.rs`, `theme.rs`, `turn.rs`/`turn/tests.rs`, `ui.rs`, `watch.rs`) are moved into `tests/` (e.g., `tests/commands.rs`, `tests/requests.rs`, `tests/skills_and_files.rs`, `tests/markdown_and_theme.rs`, `tests/models.rs`, etc.), removing `src/turn/tests.rs` and replacing test-only `#[cfg(test)]` guards (`t3.rs` `Option<String>` session ID, `live.rs` explicit endpoint constructor).

---

## 3. Target Module Architecture (Deep Modules & Seams)

```text
src/
├── lib.rs                    # Public crate surface for main.rs and tests/
├── main.rs                   # Thin CLI dispatcher (launch / --no-tmux / __hub / __sidebar / __thread)
├── protocol.rs               # [Frozen in Wave 0] Domain DTOs, Hub IPC messages, Pane & Sidebar commands
├── config.rs                 # Secret-free ~/.config/penguins/config.toml loader (mouse, thresholds, envs)
├── env/                      # [Luna] Environment RPC abstraction (ADR-0006)
│   ├── mod.rs                # Environment trait + EnvironmentId + ScopeSet + EventStream
│   ├── local.rs              # Local T3 discovery, scoped token issue/refresh/revoke, persistent WS RPC
│   └── rpc.rs                # Effect RPC frame codec, multiplexed request IDs, subscription demux
├── triage.rs                 # [Luna] Pure Attention state machine (5 states, Deferred per ID, subagent tree)
├── hub/                      # [Luna] Session-scoped Hub daemon & Unix socket client (ADR-0007)
│   ├── mod.rs                # Socket path derivation (tmux server + session), lifecycle guard
│   ├── server.rs             # Owns Environment connections, TriageState, snapshot cache, client fanout
│   └── client.rs             # HubClient trait + UnixSocketHubClient adapter for TUI panes
├── tmux/                     # [Luna] Tmux session & lazy Thread window controller (ADR-0005, ADR-0008)
│   ├── mod.rs                # TmuxRunner trait (seam) + RealTmux CLI adapter
│   ├── layout.rs             # Session create/switch-client/attach, docked Sidebar, lazy window promotion
│   └── shell.rs              # Companion shell spawning (local & quoted SSH), active-job detection
├── clipboard.rs              # [Hydrogen] OSC 52 (with tmux DCS passthrough) + local clipboard fallback
├── tui/                      # [Hydrogen] Alt-screen Ratatui views (ADR-0004)
│   ├── mod.rs                # Shared alt-screen terminal lifecycle, mouse toggle, input dispatch
│   ├── thread_pane.rs        # ThreadPane state + renderer (viewport, activity, inline requests, composer)
│   ├── composer.rs           # Fast-path /new pills (+worktree, model/options, runtime/interaction modes), queues
│   ├── sidebar.rs            # Docked Sidebar state + renderer (Envs/Projects/Threads/Subagents, filter, keys)
│   ├── modals.rs             # In-pane modals (model+options, worktree branch picker, archive/delete, palette)
│   └── standalone.rs         # --no-tmux single-pane runner reusing ThreadPane + direct Environment client
├── commands.rs               # [Existing, extended] Slash command registry & parser
├── files.rs                  # [Existing] Workspace @file fuzzy index
├── markdown.rs               # [Existing] Markdown -> ratatui Lines renderer
├── models.rs                 # [Existing, extended] Model + provider options + context usage tracker
├── requests.rs               # [Existing] Request decoding & ADR-0003 recheck-before-respond state machine
├── requests/pending.rs       # [Existing] Pending request lifecycle
├── skills.rs                 # [Existing] $skill discovery & ranking
├── t3.rs                     # [Existing, slimmed] Local runtime discovery & `t3 auth session` helper only
└── theme.rs                  # [Existing] Palette & NO_COLOR styling

tests/                        # 100% of unit, module, and integration tests
├── common/mod.rs             # FakeEnvironment, FakeTmux, FakeHubClient, MockT3WsServer, TestBackend helpers
├── commands.rs               # Migrated + new slash command tests
├── markdown_and_theme.rs     # Migrated markdown & theme tests
├── models.rs                 # Migrated + provider options tests
├── requests.rs               # Migrated ADR-0003 pending request & deferral tests
├── skills_and_files.rs       # Migrated skills & @file index tests
├── env_rpc.rs                # [Luna] Effect RPC codec, multiplex, reconnect, token refresh/revoke, Tier 1 ops
├── triage.rs                 # [Luna] 5-state priority, Done unread clear, per-ID Deferred, subagent bubbling
├── hub_ipc.rs                # [Luna] Hub Unix socket server/client fanout, focus/peek/split/next-blocked
├── tmux_layout.rs            # [Luna] Session attach/switch-client, zero global bind-key, lazy promotion, shell jobs
├── clipboard.rs              # [Hydrogen] OSC 52 encoding, tmux DCS passthrough, local fallback dispatch
├── thread_pane.rs            # [Hydrogen] Alt-screen scroll, expand activity, y-copy, ADR-0003 inline requests
├── composer_pills.rs         # [Hydrogen] Fast-path /new pills, +worktree sub-picker, modes, queued follow-ups
├── sidebar.rs                # [Hydrogen] Tree render, j/k/Space/Enter/v/w/b/filter, subagent auto-expand
└── end_to_end.rs             # [Coordinator] Mock WS T3 server -> Hub -> Sidebar + ThreadPane + FakeTmux flows
```

---

## 4. Frozen Shared Contracts (Wave 0)

Before Wave 1 starts, the Coordinator freezes `src/protocol.rs` and `src/env/mod.rs` so Luna and Hydrogen compile against identical types:

### 4.1 `Environment` Seam (`src/env/mod.rs`)
- **Identity & Capabilities:** `EnvironmentId`, `EnvironmentKind::Local | Remote`, `EnvironmentSummary { id, label, connected, ssh_host }`.
- **Read / Subscribe:**
  - `subscribe_shell() -> EventStream<ShellEvent>` (projects, threads, run statuses, subagent parent links, pending request summaries, queued counts, active workflows slot).
  - `subscribe_thread(thread_id) -> EventStream<ThreadEvent>` (messages, streaming deltas, activity items, pending requests, queued follow-ups, context usage, model/mode metadata).
  - `server_config()` (models + per-model provider options + server skills).
  - `list_branches(project_id)` (for `+worktree` base branch sub-picker).
  - `pending_requests_snapshot(thread_id)` (fresh snapshot for ADR-0003 recheck-before-respond).
- **Tier 1 Mutations:**
  - `add_project(path)` / `rename_project(id, title)` / `remove_project(id)`
  - `create_thread(CreateThreadSpec)` — supports `WorkspaceTarget::CurrentCheckout | NewWorktree { base_ref, branch_name }`, `model`, `provider_options`, `runtime_mode`, `interaction_mode`, initial prompt.
  - `send_message(thread_id, text, options)` (auto-queues if a turn is active).
  - `interrupt_turn(thread_id, run_id, hold_queue)`.
  - `respond_request(thread_id, request_id, Response)`.
  - `set_model(thread_id, model, provider_options)` / `set_runtime_mode(thread_id, mode)` / `set_interaction_mode(thread_id, mode)`.
  - `rename_thread(thread_id, title)` / `archive_thread(thread_id)` / `delete_thread(thread_id, remove_clean_worktree)`.
  - `edit_queued_message` / `cancel_queued_message` / `resume_held_queue`.
- **Phase 2 / 3 Reserved Extension Points:** Stubbed trait methods with `UnsupportedInPhase1` or clean separate sub-traits (`SourceControlRpc`, `WorkflowRpc`, `SettingsRpc`) so Phase 2–3 plug in without breaking existing callers.

### 4.2 `AttentionState` & `Triage` (`src/triage.rs`)
- **Priority enum:** `Blocked > Failed > Working > DoneUnread > Idle`.
- **Per-thread metadata:** `attention: AttentionState`, `deferred_request_ids: BTreeSet<String>`, `queued_count: usize`, `parent_thread_id: Option<String>`, `bubbled_blocked: bool`.
- **Invariants:**
  - `Deferred` is tracked per `request_id`: a new request ID immediately returns the thread to fresh `Blocked`.
  - `next_blocked(current)` selects fresh `Blocked` threads (including collapsed children, returning `expand_ancestors: Vec<ThreadId>`) strictly before `Deferred`-only threads.
  - `DoneUnread` clears only when a `ThreadPane` reports `FocusedAtBottom { thread_id }`.

### 4.3 Hub IPC (`src/protocol.rs`)
Length-prefixed or newline-delimited JSON frames over a `0600` Unix domain socket in a user-private runtime dir (`$XDG_RUNTIME_DIR/penguins/` or `/tmp/penguins-$UID/`):
- **Client → Hub:** `SubscribeSidebar`, `SubscribeThread { pane_id, thread_id }`, `SwitchPaneThread { pane_id, env_id, thread_id }`, `SidebarAction(Open | Peek | Split | NewWindow | NewThread | NextBlocked | OpenShell | Rename | Archive | Delete)`, `PaneCommand(...)`, `ReportFocusAtBottom { thread_id }`, `DeferRequest { thread_id, request_id }`, `Ping`.
- **Hub → Client:** `SidebarSnapshot`, `SidebarDelta`, `ThreadSnapshot`, `ThreadEvent`, `SwitchToThread { env_id, thread_id }`, `ActionError { message }`, `Shutdown`.

---

## 5. Detailed Phase 1 Workstreams

### 5.1 Luna's Workstream (Backend, Hub & Tmux)
Owned files: `src/env/*`, `src/triage.rs`, `src/hub/*`, `src/tmux/*`, `src/config.rs`, `src/t3.rs` (slimmed), plus `tests/env_rpc.rs`, `tests/triage.rs`, `tests/hub_ipc.rs`, `tests/tmux_layout.rs`.

1. **Local T3 RPC Adapter (`src/env/local.rs`, `src/env/rpc.rs`):**
   - Replace per-call WebSocket creation with one persistent connection per `Environment`, multiplexing concurrent RPC calls and subscriptions via unique request IDs.
   - Request minimal needed scopes on Hub startup (`orchestration:read`, `orchestration:operate`, `source-control:write`, `providers:manage`, `settings:write`, `filesystem:read`), refresh proactively before TTL expiry, and revoke the session cleanly on Hub exit.
   - Reconnect with exponential backoff + automatic resubscription and snapshot catch-up without duplicating transcript text (preserving ADR-0001).
   - Verify exact T3 Code v0.1.14 RPC command tags/payloads for Tier 1 thread mutations (worktree creation, runtime/interaction modes, provider options, rename/archive/delete, queue management); fall back cleanly with explicit typed errors if a specific RPC command differs or is unsupported.
2. **Triage Engine (`src/triage.rs`):**
   - Implement exact 5-state priority, unread `Done` transitions, per-request-ID `Deferred` tracking, `+N` queue badge counts, collapsible parent→child subagent hierarchy, bubbled `Blocked` computation, and `next_blocked` resolution (fresh `Blocked` first, then `Deferred`, returning ancestor IDs to auto-expand).
3. **Hub Daemon & Client (`src/hub/`):**
   - Socket path keyed by tmux server socket + session name (`penguins` or custom `-L`), created inside a `0700` directory with `0600` socket permissions.
   - Single-instance lock/probe so launching `penguins` twice connects to the running Hub instead of spawning a second daemon.
   - Clean shutdown when the `penguins` tmux session disappears or on explicit shutdown, revoking T3 bearer sessions on Drop.
4. **Tmux Controller (`src/tmux/`):**
   - Default tmux server (`penguins` session): `switch-client -t penguins` when `$TMUX` is set; `attach-session -t penguins` otherwise; optional `-L <name>` override.
   - Scope visual options strictly to the `penguins` session (`set-option -t penguins ...`); **zero** global `bind-key` calls (ADR-0005).
   - Lazy Thread windows (ADR-0008):
     - Reusable browse window (`@penguins_window_role=browse`) holds docked Sidebar + single Thread pane; `Enter`/`Space` swaps the Thread pane in-place via Hub IPC without spawning a window.
     - Adding a Companion shell, secondary split, side-by-side Thread pane (`v`/`s`), or explicit new window (`w`) promotes the thread into a dedicated Thread window (`@penguins_window_role=thread`, `@penguins_thread_id=<id>`), keeping its panes intact when switching away.
     - Docked Sidebar stays on the left of whichever window is active (either synced thin Sidebar pane per window backed by Hub shared state for zero layout flicker, or `join-pane` on switch — prefer Hub-synced per-window Sidebar pane so native tmux window switching never shifts panes!).
   - Companion shell spawning: local `tmux split-window -c <worktree_path>` for local threads; safely POSIX-quoted `ssh -t <ssh_host> "cd '<escaped>' && exec \$SHELL -l"` when `ssh_host` is configured on a remote Environment; clear hint error otherwise.
   - Archive/delete safety: inspect pane processes (`pane_current_command` / child PIDs) in the thread's window to warn on active non-shell jobs before closing panes; never delete dirty worktrees.
   - Dir-aware launch: resolve `$PWD` (or `--project`) against registered projects to focus/open it (or trigger register flow); resume last focus outside projects or when `--resume` is passed.

### 5.2 Hydrogen's Workstream (Alt-Screen TUI & Clipboard)
Owned files: `src/clipboard.rs`, `src/tui/*`, `src/commands.rs` (extensions), `src/models.rs` (provider options), plus `tests/clipboard.rs`, `tests/thread_pane.rs`, `tests/composer_pills.rs`, `tests/sidebar.rs`.

1. **Clipboard (`src/clipboard.rs`):**
   - OSC 52 (`\x1b]52;c;<base64>\x07`) with tmux DCS passthrough (`\x1bPtmux;\x1b\x1b]52;c;<base64>\x07\x1b\\`) when running inside tmux.
   - Local clipboard fallback (`pbcopy`, `wl-copy`, `xclip`, `clip.exe`) when available.
2. **Alt-Screen Thread Pane (`src/tui/thread_pane.rs`, `src/tui/composer.rs`):**
   - Full alt-screen ratatui viewport (ADR-0004) with mouse capture ON by default (`config.mouse = true` default, toggleable).
   - Smooth scrollable transcript (`markdown.rs` + `theme.rs`) with mouse wheel, `PgUp`/`PgDn`, `g`/`G`, auto-tail when at bottom, and `↓ New messages` badge when scrolled up; notifies Hub when focused at bottom to clear `Done` unread.
   - Collapsible inline activity cells (tool calls, commands, file edits, reasoning, subagent progress) toggled by click or keyboard, plus hotkey to open full Activity split pane.
   - `y` copy action: copy focused message, last assistant reply, or code block under selection using `clipboard.rs` with brief status toast.
   - Fast-path `/new` composer with compact interactive pills:
     - `[checkout | +worktree <base>]` (opens branch/base sub-picker when toggling `+worktree`)
     - `[model + provider options]` (e.g. reasoning effort)
     - `[Supervised | Auto-accept | Full]` (runtime/permission mode)
     - `[Default | Plan]` (interaction mode)
   - Inline pending approval/question card preserving ADR-0003 (fresh snapshot check before dispatch, `Esc` defers by `request_id` without losing Draft, `/requests` reopens).
   - Queued follow-up chips above the composer with edit, cancel, and resume-held-queue actions.
   - In-pane modals (`src/tui/modals.rs`): Model + options picker, Worktree branch/base picker, Project switcher/register, Skills browser, Rename thread, Archive/Delete confirm (showing running-shell warning + unchecked opt-in clean-worktree removal checkbox), and Command Palette (`Ctrl+P`).
3. **Docked Sidebar (`src/tui/sidebar.rs`):**
   - Renders Environment headers (when >1 configured), Projects, Threads with collapsible nested subagent trees, and an auto-hidden Workflows section (hidden when 0 active).
   - Displays 5-state Attention badges (`Blocked`, `Failed`, `Working`, `Done`, `Idle`), muted `Deferred` badge, `+N` queue count, and bubbled `Blocked` indicator on collapsed parents.
   - Keys: `j`/`k` or arrows highlight; `Space` peeks thread in-place while keeping Sidebar focus; `Enter` opens/focuses thread & moves focus to Composer; `v`/`s` side-by-side split; `w` new Thread window; `n` new thread; `b` jump to next blocked (auto-expanding collapsed subagents); `t` Companion shell; `/` live fuzzy filter; `r` rename; `x` archive/delete; click/double-click/wheel mouse support.
4. **Standalone `--no-tmux` Mode (`src/tui/standalone.rs`):**
   - Runs `ThreadPane` directly against `LocalEnvironment` (no Hub or tmux needed), retaining `Ctrl+T` / `/threads` switcher modal so `penguins --no-tmux` (or auto-fallback when `tmux` is absent) remains fully functional.

### 5.3 Wave 2 Integration & Verification Gates (Coordinator)
1. Wire `src/main.rs` CLI flags (`--project`, `--resume`, `--no-tmux`, `-L <socket>`) and hidden pane entrypoints (`__hub`, `__sidebar`, `__thread`).
2. Remove obsolete normal-screen rendering code (`src/ui.rs`, `src/watch.rs`, `src/history.rs`) after confirming no live callers remain.
3. Add `tests/end_to_end.rs` spinning up an in-process mock T3 WebSocket server → real Hub Unix socket → Sidebar + ThreadPane clients + `FakeTmux` covering:
   - Startup & dir-aware focus;
   - Browsing swaps in-place, opening a Companion shell promotes to a dedicated Thread window;
   - Streaming turn → `Working` → `Blocked` → `Esc` defer → new request returns to `Blocked` → approve (ADR-0003 recheck) → `Done (unread)` → focus at bottom clears to `Idle`;
   - Subagent `Blocked` bubbles to collapsed parent and `b` auto-expands & jumps;
   - Archive/delete warns on running shell jobs and respects clean-worktree checkbox.
4. **Hard Gates before Wave 3 Final Review:**
   - `rg '#\[test\]|cfg\(test\)' src/` → **0 matches**
   - `cargo test` → **100% pass** (all migrated + new tests in `tests/`)
   - `cargo clippy --all-targets -- -D warnings` → **0 warnings**
   - `cargo fmt --check` → **clean**
   - Local live smoke check against running `t3` v0.1.14 and `tmux` 3.7c.

---

## 6. Wave 3: Sol & Neon Final Review Criteria

Both reviewers are launched in parallel via `delegate_task` only after Wave 2 gates pass:

- **Sol (`codex / gpt-6.2-sol`) — Correctness, Concurrency, Protocol & Security:**
  - Verify Hub Unix socket permissions (`0700` dir / `0600` socket), clean shutdown, no deadlocks/panics under disconnect/reconnect, and T3 bearer token revocation.
  - Verify ADR-0003 recheck-before-respond is preserved end-to-end with zero double-dispatch races.
  - Verify ADR-0005 compliance: zero global tmux `bind-key` mutations, safe shell quoting for local/SSH worktree paths, and safe worktree deletion (never silently deleting dirty worktrees or killing unnoticed jobs).
  - Audit all RPC payload handling and error propagation.
- **Neon (`antigravity / gemini-4-neon`) — Architecture, Deep Modules, Spec & Standards:**
  - Verify every module matches [CONTEXT.md](../../CONTEXT.md) terminology and ADRs 0001 & 0003–0008.
  - Verify deep-module seams (`Environment`, `HubClient`, `TmuxRunner`, `Triage`) have clean, minimal interfaces and no leaky pass-throughs.
  - Verify all Phase 1 settled behaviors (Q1–Q17) including `Space` peek, lazy Thread window promotion, mouse + OSC 52 `y` copy, fast-path `/new` pills, `--no-tmux` fallback, and 100% test separation in `tests/`.

---

## 7. Phase 2 & Phase 3 Blueprint (Keeping Phase 1 Extensible)

Phase 1 establishes the seams so Phases 2 and 3 add modules without refactoring core flows:

- **Phase 2 (Diffs, Git/PR & Ergonomics):**
  - `src/tui/diff_pane.rs` + `SourceControlRpc` on `Environment`: Turn / Branch / Unstaged diffs, file tree + hunk view, AI commit, push, PR create/view + CI check status, Checkpoint revert/fork (with diff preview + confirmation), and quick hotkey to launch `lazygit` in a Companion shell.
  - Responsive layout controller in `src/tmux/layout.rs` + `src/tui/`: `< 140` cols switches horizontal Diff splits to vertical/in-pane; `< 100` cols auto-hides docked Sidebar into an on-demand overlay + 1-line attention strip, with hysteresis and manual override.
  - `penguins tmux-config` snippet generator for opt-in session-guarded Herdr shortcuts (ADR-0005).
- **Phase 3 (Tier 4 & Remote Environments):**
  - `WorkflowRpc` + Sidebar Workflows section (auto-hidden when 0 active, participates in `Blocked` triage) + `src/tui/workflow_pane.rs`.
  - Path attachments (`/attach <path>` + single-existing-path paste guard) rendered as removable pills above the Composer.
  - Settings & MCP server modal (`settings:write` / `providers:manage`) + Linked Environments UI (`t3 environment` / handoff) + open-in-browser action for browser/HTML previews.
  - `src/env/remote.rs`: Direct WebSocket/HTTPS `Environment` adapter (Tailscale / LAN / T3 Connect), pairing CLI (`penguins env add`), secret-free `config.toml`, and OS keychain with `0600` file fallback on headless Linux/WSL.
