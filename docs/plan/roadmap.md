# Penguins execution roadmap

These are proposed work packages. Check a box only with evidence from the candidate revision. Record the commit, T3 version, platform, test output and any manual observations in the release notes. Run Cargo formatting checks, Clippy across all targets and the full test suite for each candidate.

Two rounds of design review with a second Astra agent established the sequence below. CI can start during stabilization. Publishing waits for Phase 1. Linux and remote support have independent gates. Monitoring can start on local data after Phase 3.

## 1. Stabilization

[ADR 0011 — Separate pane focus from Thread identity](../adr/0011-navigation-state-ownership.md)

**Decision** — What must survive a Thread switch? Preserve the window layout, focus and per-Thread Drafts as described in [ADR 0009](../adr/0009-preserve-window-layout-when-switching-threads.md).

- [ ] Baseline the [navigation work](chat-navigation.md) with the chat_navigation, tmux_layout, sidebar, thread_pane and tree_search test targets. Record failures before modifying behavior.
- [ ] In tmux create two chat panes and a manual shell split. Type distinct Drafts, switch from the Sidebar, open a Side chat, resize through overlay mode and return. Compare pane IDs, shell process, focus and Drafts. Fix targeting in tmux/layout and Hub navigation before changing rendering.
- [ ] Verify the snowboarder on New chat and the traveling penguin during a Turn in wide, narrow and NO_COLOR sessions. Check that pending requests replace working status and compact badges stay aligned.
- [ ] With a pinned local T3 build, stream a reply, queue once, handle a question and approval, detach and resume, then interrupt. Repeat the chat flow with --no-tmux. Compare Transcript order and counts against T3. Reconcile README Draft lifetime with observed restart behavior.

**Exit** — Attach both smoke logs and passing regression results. Hold release for lost input, duplicated work or changed neighboring panes. Isolate rendering regressions by restoring the compact indicator independently.

## 2. Release engineering

[ADR 0012 — Stage both macOS archives before publication](../adr/0012-stage-release-pairs.md)

**Decision** — Which platforms can publish? Start with the two Darwin targets already recognized by the installer.

- [ ] Add a pull-request workflow using the pinned toolchain and locked dependencies. Run formatting, Clippy, tests and a release build. Keep publication credentials out of this workflow.
- [ ] On a matching version tag, build aarch64-apple-darwin and x86_64-apple-darwin. Stage each as penguins-<target>.tar.gz containing a root-level penguins executable and a matching .sha256 sidecar.
- [ ] In a temporary install directory exercise install, update, corrupt checksum, missing archive and uninstall against staged assets. Verify the previous executable still runs after failure. Check both installed versions on matching hardware.
- [ ] Require Phase 1 evidence and both artifact checks before releasing the draft. Verify the public installer against the published tag.

**Exit** — Save checksums, version output and installer logs. On failure keep the draft private or restore the previous release as latest and verify a clean install.

## 3. Reliability

[ADR 0010 — Reconcile uncertain Turn delivery before retrying](../adr/0010-reconcile-uncertain-turn-delivery.md)

**Decision** — What happens if receipt is unknown? Follow [proposed ADR 0010](../adr/0010-reconcile-uncertain-turn-delivery.md).

- [ ] Extend env_rpc and env_transport_errors fixtures to disconnect before write, after acceptance but before acknowledgement, and mid-stream. Count actual mutations at the fixture.
- [ ] In env/local and Hub dispatch distinguish a rejected send from an Unconfirmed send. Reconnect, refresh authoritative Thread state and correlate stable IDs. Preserve unresolved text and warn before explicit retry. Never infer receipt from matching text alone.
- [ ] Exercise two panes updating different Drafts while reconnecting. Restart the Hub and resolve a Pending request from another client. Recheck before responding and verify no stale approval is submitted.
- [ ] Replay recorded fixtures for the pinned and proposed T3 versions. Report incompatible responses visibly and keep the last verified version documented.

**Exit** — One mutation per original action, no duplicate Transcript entries, no overwritten Drafts and a visible outcome for every unresolved send. Disable automatic recovery if these invariants fail.

## 4. Expansion

[ADR 0013 — Qualify Linux and remote access independently](../adr/0013-independent-environment-rollout.md)

**Decision** — Does Linux require remote access? Test each independently against [ADR 0006](../adr/0006-environment-rpc-abstraction.md).

### Linux local

- [ ] Establish a Linux runner with tmux and a supported local T3 runtime. Audit clipboard, socket paths, permissions, shell commands and installer platform detection.
- [ ] Build and run the Phase 1 matrix on Linux. Add Linux packaging and checksum fixtures only for architectures tested end to end.

**Exit** — Require a working local Turn and installer lifecycle before advertising support. If T3 is unavailable, retain build-only CI and omit Linux release assets.

### Remote Environment

- [ ] After Phase 3, add an opt-in authenticated connection behind Environment. Keep credentials outside configuration and logs. Start with read-only Project and Thread browsing.
- [ ] Simulate identical Thread IDs on local and remote Environments, expired credentials and dropped connections. Scope selection, caches and Drafts by Environment. Verify local work remains available.
- [ ] Enable sends and approvals only after the Phase 3 failure matrix passes remotely. Show the destination before sending and reject writes on identity mismatch.

**Exit** — Demonstrate isolation and recovery with two Environments. Disable the remote entry on failure without changing local state.

## 5. Power-user features

[ADR 0014 — Derive monitoring from existing triage](../adr/0014-monitoring-from-triage.md)

**Decision** — Which actions belong in monitoring? Start with inspection and navigation. Keep approvals and interruption in the owning Thread.

- [ ] Build fixtures spanning two Projects, a blocked Side chat, a running Subagent and a Settled chat. Derive counts from triage and compare against Sidebar and tree results.
- [ ] Extend existing search and activity views to filter by Project, branch and Attention state. Open the owning Thread from a result, preserve the previous Draft and restore focus on dismissal.
- [ ] Bind navigation through configurable shortcuts. Test conflicts, narrow overlays, NO_COLOR and incoming events while typing. Compare redraw latency on the same large fixture before and after changes.
- [ ] Evaluate new controls separately only after inspection is reliable. Require explicit target identity, stale-state tests and an interruption recovery scenario for every new mutation.

**Exit** — Counts match fixtures without double-counting descendants. Inspection causes zero Turn mutations and no focus theft. Revert the new view independently if existing navigation regresses.
