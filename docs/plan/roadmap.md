# Penguins execution roadmap

These are proposed work packages. Check a box only with evidence from the candidate revision. Record the commit, T3 version, platform, test output and any manual observations in the release notes. Run Cargo formatting checks, Clippy across all targets and the full test suite for each candidate.

Two rounds of design review with a second Astra agent established the sequence below. CI can start during stabilization. Publishing waits for Phase 1. Linux and remote support have independent gates. Monitoring can start on local data after Phase 3.

> **Verification snapshot (2026-12-20, local milestones through `a39405d`, Darwin 27.2.0 arm64, `rustc 1.95.0`, `tmux 3.8a`, local `t3 v0.1.16` installed while docs pin `v0.1.13`/`v0.1.14`):**
> Local checks used isolated fixtures. Live T3, hosted release, Linux qualification and remote access still need evidence. No release was published.

## 1. Stabilization

[ADR 0011 — Separate pane focus from Thread identity](../adr/0011-navigation-state-ownership.md)

**Decision** — What must survive a Thread switch? Preserve the window layout, focus and per-Thread Drafts as described in [ADR 0009](../adr/0009-preserve-window-layout-when-switching-threads.md).

- [x] Baseline the [navigation work](chat-navigation.md) with the chat_navigation, tmux_layout, sidebar, thread_pane and tree_search test targets. Record failures before modifying behavior. *(Baseline: all 5 targets passed — chat_navigation 4/4, sidebar 5/5, thread_pane 8/8, tmux_layout 8/8, tree_search 1/1.)*
- [ ] In tmux create two chat panes and a manual shell split. Type distinct Drafts, switch from the Sidebar, open a Side chat, resize through overlay mode and return. Compare pane IDs, shell process, focus and Drafts. Fix targeting in tmux/layout and Hub navigation before changing rendering. *(Fixed `target_chat_pane` in `src/hub/server/navigation.rs` to validate `last_focused_pane_by_window` against live tmux `role == "thread"` membership and fall back to a surviving chat pane rather than a vanished pane/shell/Sidebar. Verified via `tests/stabilization_adr0011.rs` and isolated `tmux -L penguins-smoke-*` test: `PASS tmux-smoke win=@0 sidebar=%0->%4 chat2=%2 shell=%3 pid=80385`.)*
- [x] Verify the snowboarder on New chat and the traveling penguin during a Turn in wide, narrow and NO_COLOR sessions. Check that pending requests replace working status and compact badges stay aligned. *(Hardened `render_header` in `src/tui/thread_pane/transcript.rs` so non-empty `pending_requests` always render `[BLOCKED]` over `working]`. Verified via `src/tui/mascot.rs` unit tests and `tests/stabilization_adr0011.rs` at 100x28, 52x20, 110x30, 56x22, 120x32 with `color: false`.)*
- [ ] With a pinned local T3 build, stream a reply, queue once, handle a question and approval, detach and resume, then interrupt. Repeat the chat flow with --no-tmux. Compare Transcript order and counts against T3. Reconcile README Draft lifetime with observed restart behavior. *(README Draft lifetime reconciled with `src/state.rs` disk persistence in `~/.local/state/penguins/state.json`. **External gate:** interactive live T3 smoke test on pinned `v0.1.13`/`v0.1.14` vs installed `t3 v0.1.16` not run in order to avoid interfering with user sessions.)*

**Exit** — Attach both smoke logs and passing regression results. Hold release for lost input, duplicated work or changed neighboring panes. Isolate rendering regressions by restoring the compact indicator independently. *(Blocked on live interactive T3 smoke logs.)*

## 2. Release engineering

[ADR 0012 — Stage both macOS archives before publication](../adr/0012-stage-release-pairs.md)

**Decision** — Which platforms can publish? Start with the two Darwin targets already recognized by the installer.

- [x] Add a pull-request workflow using the pinned toolchain and locked dependencies. Run formatting, Clippy, tests and a release build. Keep publication credentials out of this workflow. *(Added `.github/workflows/ci.yml` with `permissions: contents: read`, Rust `1.95.0`, `--locked` fmt/clippy/test/release build.)*
- [ ] On a matching version tag, build aarch64-apple-darwin and x86_64-apple-darwin. Stage each as penguins-<target>.tar.gz containing a root-level penguins executable and a matching .sha256 sidecar. *(Added `.github/workflows/release.yml`: tag vs `Cargo.toml` version check, dual-arch matrix build, archive + `.sha256` staging, and draft-only release assembly job with `contents: write` that refuses to overwrite existing tags.)*
- [x] In a temporary install directory exercise install, update, corrupt checksum, missing archive and uninstall against staged assets. Verify the previous executable still runs after failure. *(Hardened `install/install.sh` to verify staged binary `--version` before atomic rename. Verified lifecycle + corrupt checksum + missing archive + malformed archive + mismatched binary version + already-up-to-date + uninstall via `tests/installer_fixtures.rs` on `aarch64-apple-darwin`. **External gate:** Intel `x86_64-apple-darwin` hardware verification pending CI runner.)*
- [ ] Check both installed versions on matching hardware. Require Phase 1 evidence and both artifact checks before releasing the draft. Verify the public installer against the published tag. *(**External gate:** no publish/push performed; requires Phase 1 live T3 evidence and both macOS runners on a release tag.)*

**Exit** — Save checksums, version output and installer logs. On failure keep the draft private or restore the previous release as latest and verify a clean install.

## 3. Reliability

[ADR 0010 — Reconcile uncertain Turn delivery before retrying](../adr/0010-reconcile-uncertain-turn-delivery.md)

**Decision** — What happens if receipt is unknown? Follow [proposed ADR 0010](../adr/0010-reconcile-uncertain-turn-delivery.md).

- [x] Extend env_rpc and env_transport_errors fixtures to disconnect before write, after acceptance but before acknowledgement, and mid-stream. Count actual mutations at the fixture. *(Verified in `tests/env_rpc.rs`, `tests/env_transport_errors.rs`, and `tests/reliability_adr0010.rs`: pre-write probe disconnect -> `Unavailable` with 0 mutations; drop after acceptance -> `Unconfirmed` with 1 mutation and 0 automatic retries.)*
- [x] In env/local and Hub dispatch distinguish a rejected send from an Unconfirmed send. Reconnect, refresh authoritative Thread state and correlate stable IDs. Preserve unresolved text and warn before explicit retry. Never infer receipt from matching text alone. *(Added `SendDispatchResult`, `HubRequest::ReconcileSend`, `Environment::send_message_with_id`, `correlate_sent_message`, and `src/hub/server/reliability.rs`. Pre-write `thread_is_busy` probe disconnects now return `Unavailable` ("never sent"); `Unconfirmed` warns without overwriting newer composer edits; equal prompt text with a different ID stays `Unconfirmed`.)*
- [ ] Exercise two panes updating different Drafts while reconnecting. Restart the Hub and resolve a Pending request from another client. Recheck before responding and verify no stale approval is submitted. *(Verified in `tests/reliability_adr0010.rs`: concurrent locked `WorkspaceState` Draft saves preserve both Drafts; externally resolved `req-1` returns `AlreadyResolved` without invoking `respond_request`.)*
- [ ] Replay recorded fixtures for the pinned and proposed T3 versions. Report incompatible responses visibly and keep the last verified version documented. *(Verified unknown future `Exit` tag is reported as `EnvironmentError::Unconfirmed` in `tests/reliability_adr0010.rs`. Last pinned schema in code comments is `v0.1.14`; installed host CLI is `t3 v0.1.16` — live replay against `v0.1.16` remains an external gate.)*

**Exit** — One mutation per original action, no duplicate Transcript entries, no overwritten Drafts and a visible outcome for every unresolved send. Disable automatic recovery if these invariants fail.

## 4. Expansion

[ADR 0013 — Qualify Linux and remote access independently](../adr/0013-independent-environment-rollout.md)

**Decision** — Does Linux require remote access? Test each independently against [ADR 0006](../adr/0006-environment-rpc-abstraction.md).

### Linux local

- [ ] Establish a Linux runner with tmux and a supported local T3 runtime. Audit clipboard, socket paths, permissions, shell commands and installer platform detection. *(Code audit completed: `src/clipboard.rs` has OSC 52 + `wl-copy`/`xclip`/`clip.exe` fallbacks, `src/hub/server/lifecycle.rs` uses POSIX `0600` Unix sockets + UID ownership, `install/install.sh` keeps macOS-only target selection. Added `linux-build-only` job on `ubuntu-24.04` in `.github/workflows/ci.yml` with `tmux`. **External gate:** Linux runner with local T3 runtime has not run yet.)*
- [ ] Build and run the Phase 1 matrix on Linux. Add Linux packaging and checksum fixtures only for architectures tested end to end. *(**External gate:** deferred until Linux runner with T3 completes Phase 1 end to end; no Linux release assets added.)*

**Exit** — Require a working local Turn and installer lifecycle before advertising support. If T3 is unavailable, retain build-only CI and omit Linux release assets.

### Remote Environment

- [ ] After Phase 3, add an opt-in authenticated connection behind Environment. Keep credentials outside configuration and logs. Start with read-only Project and Thread browsing. *(Added `src/env/remote.rs`: `SecretToken` with redacted `Debug`, `load_credential_file` enforcing Unix `0600`, `sanitize_diagnostic`, and `ReadOnlyRemoteEnvironment` enforcing a read-only allowlist directly at the `Environment` boundary with zero local fallback.)*
- [ ] Simulate identical Thread IDs on local and remote Environments, expired credentials and dropped connections. Scope selection, caches and Drafts by Environment. Verify local work remains available. *(In-process fixtures in the working tree cover expiry. A real dropped connection remains open. Evidence from `tests/expansion_adr0013.rs` includes identical `p1`/`t1` isolated across Drafts, `TriageEngine`, and Hub subscriptions; `0644` credential rejected; expired credentials return `[REDACTED]` auth error, close active subscriptions, and leave `local` uninterrupted; removing `remote` preserves `local`.)*
- [ ] Enable sends and approvals only after the Phase 3 failure matrix passes remotely. Show the destination before sending and reject writes on identity mismatch. *(**External gate:** remote writes intentionally remain disabled in `ReadOnlyRemoteEnvironment`; no remote HTTPS/WSS server fixture tested against real TLS yet.)*

**Exit** — Demonstrate isolation and recovery with two Environments. Disable the remote entry on failure without changing local state.

## 5. Power-user features

[ADR 0014 — Derive monitoring from existing triage](../adr/0014-monitoring-from-triage.md)

**Decision** — Which actions belong in monitoring? Start with inspection and navigation. Keep approvals and interruption in the owning Thread.

- [x] Build fixtures spanning two Projects, a blocked Side chat, a running Subagent and a Settled chat. Derive counts from triage and compare against Sidebar and tree results. *(Added `MonitoringSummary` in `src/tui/thread_search.rs` derived directly from `SidebarProjectNode`/`SidebarThreadNode` with `(env_id, thread_id)` deduplication. Verified in `tests/monitoring_adr0014.rs`: `running_jobs=1`, `blocked=1` with `bubbled_blocked` parent NOT double-counted, duplicate updates keep identical counts.)*
- [ ] Extend existing search and activity views to filter by Project, branch and Attention state. Open the owning Thread from a result, preserve the previous Draft and restore focus on dismissal. *(The activity inspector still needs filtering. Extended `SearchQuery` with `project:`, `branch:`, `is:deferred`, and `is:subagent`; surfaced compact non-zero `MonitoringSummary` strip in `/tree` title in `src/tui/tree.rs`; verified Side chat opens with parent and inspection issues zero Turn mutations.)*
- [x] Bind navigation through configurable shortcuts. Test conflicts, narrow overlays, NO_COLOR and incoming events while typing. Compare redraw latency on the same large fixture before and after changes. *(Verified custom shortcut override compilation via `Config::compiled_shortcuts`, narrow 60x16 `NO_COLOR` overlay rendering, and live selection removal. With 200 Threads at 120×40, the median of five alternating 20-frame debug runs was 1.728 ms per frame before monitoring at `c9e024d` and 1.746 ms after caching counts at `6014cee`. This measures redraw only, excluding snapshot updates.)*
- [ ] Evaluate new controls separately only after inspection is reliable. Require explicit target identity, stale-state tests and an interruption recovery scenario for every new mutation. *(Intentionally out of scope until inspection-only monitoring is verified in live sessions.)*

**Exit** — Counts match fixtures without double-counting descendants. Inspection causes zero Turn mutations and no focus theft. Revert the new view independently if existing navigation regresses.
