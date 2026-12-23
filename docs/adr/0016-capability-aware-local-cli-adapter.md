---
status: accepted
---

# Use a Hub-owned, capability-aware local CLI adapter alongside live RPC

Penguins separates live `Environment` RPC ([ADR-0006](./0006-environment-rpc-abstraction.md)), read-only triage snapshot inspection ([ADR-0014](./0014-monitoring-from-triage.md)), and direct `exec` CLI forwarding ([ADR-0015](./0015-forward-installed-cli-and-inspect-workflow-snapshots.md)). Local administrative operations need interactive access where pinned RPC lacks coverage. The installed CLI and running service can differ in version, so CLI availability alone does not guarantee server support.

## Decision

Narrowly supersede ADR-0015 items 2 and 3 to allow a typed, capability-aware background CLI adapter for **local administrative operations only**. Live `Environment` RPC, triage monitoring, and direct `exec` CLI forwarding remain unchanged.

1. **Ownership and trust boundary.** The Hub (`src/hub/server/dispatch/local_cli_ops.rs`) owns the typed CLI adapter and shares it in-process with `--no-tmux` standalone (`src/tui/standalone.rs`). This centralizes capability caching, bounded subprocess concurrency, per-client job ownership (`LocalCliJobOwners`), and remote-denial enforcement. Remote Environments never fall back to the local CLI and return `Unsupported` for local-only operations.
2. **Transport preference.** Keep live conversations, streaming, transcripts, pending requests, and triage snapshots on `Environment` RPC.
   - Prefer verified `projects.mutate` RPC for project `rename`/`remove` if supported. Currently, `projects.mutate` RPC is used only for `add_project` (`project.create`); `rename`/`remove` currently route through the local CLI adapter (`env_id == "local"` only) with confirmation and fresh reconciliation (`should_fallback_to_local_cli` preserves the RPC-first seam for future server verification). Workflow mutations stay on the local CLI adapter until Workflow RPC contracts stabilize.
3. **Lazy capability probing.** Do not assume installed CLI flags match the running service (`v0.1.18-nightly` CLI vs. `0.1.16` service). Probe subcommand/flag/server support lazily on first use, cache results by `(binary_id, base_dir, server_version)`, and degrade unsupported operations or older-server rejections to sticky `Unsupported` entries until invalidated.
4. **Structured output and mutation reconciliation.**
   - Verified locally: `t3 usage limits`, `t3 usage tokens`, and `t3 usage cost` emit JSON by default (do not pass `--json`).
   - Verified against isolated `t3 v0.1.18-nightly.20261222.6640` fixtures (`tests/fixtures/hybrid/workflow/README.md`):
     - `t3 workflow signal` has **no `--json` flag** (passing `--json` exits `1`); it prints plain text `Delivered.` or `Already delivered.`.
     - `t3 workflow list --limit N --json` returns a bare JSON array on stdout and prints the `--before <runId>` pagination hint on **stderr**.
     - `t3 workflow cancel`, `resume`, and `withdraw` exit `0` with stderr notices on no-op; `withdraw` and `resume` return pre-transition snapshots requiring follow-up `workflow show` reads.
     - `t3 project rename` and `t3 project remove` emit no JSON (`--json` unsupported).
   - Never parse human stdout/stderr for entity state. For mutating CLI commands without JSON output, treat exit code `0` as **acceptance only**, map non-zero exits to `EnvironmentError`, pass idempotency keys (`--id`/`--key`) where supported, never auto-retry ambiguous/unconfirmed mutations, and reconcile truth via fresh reads (`fetch_shell_for_reconcile()` / `reconcile_project_snapshot()`, `workflow show|questions --json`).
5. **Workflow safety, host blocker, and CLI question race.**
   - Workflow operations require server-side enablement. Fixture verification ran against an isolated temporary `--base-dir` server with `workflowsEnabled: true`.
   - Workflow `signal`/`withdraw` recheck fresh `show` + `questions` for matching `runId`, `waiting` status, `name`, `askedAt`, and listed `choice` (matching [ADR-0003](./0003-recheck-pending-requests-before-responding.md)) and **deny (`Unsupported`) unknown question schemas** rather than guessing payloads.
   - **Known limitation (CLI question race / TOCTOU):** The `t3` CLI has no atomic timestamp/precondition flag on `signal` or `withdraw`, so a question can still change or resolve between the final `show`/`questions` recheck and subprocess submission.
6. **Gated remote TLS and writes.** Add no TLS dependencies to `Cargo.toml` without explicit approval (candidate: `tungstenite`'s `rustls-tls-native-roots` for Tailscale and private LAN CAs). Lifting `ReadOnlyRemoteEnvironment` additionally requires explicit per-Environment opt-in (`allow_writes = true`, default `false`), visible destination confirmation, and passing [ADR-0010](./0010-reconcile-uncertain-turn-delivery.md) and [ADR-0013](./0013-independent-environment-rollout.md) reliability, credential-expiry, and identical-ID isolation tests over real `wss://`. Today, `src/env/remote.rs` keeps `REMOTE_TLS_COMPILED = false`, `REMOTE_TLS_DEFAULT_OPT_IN = false`, and `REMOTE_WRITES_DEFAULT_OPT_IN = false` with no `src/config.rs` opt-in fields added.
7. **Test safety.** Default tests use deterministic fake-`t3` and mock RPC fixtures. Live tests are opt-in: read-only against the running daemon (`/usage`), and mutating only against isolated temporary `--base-dir` fixtures. Linux+T3 and real-`wss://` checks remain release gates.

## Tradeoffs and Alternatives

- **Reimplement all admin features over pinned RPC (rejected):** Avoids subprocesses and works remotely, but duplicates evolving CLI behavior and blocks local parity where RPC is absent or unstable (usage, workflows).
- **Invoke `t3` directly from each TUI pane (rejected):** Simpler per-pane wiring, but fragments capability caches, risks unbounded subprocess storms, and weakens the single remote-denial boundary in the Hub.
- **Eager startup probing across all subcommands (rejected):** Detects skew upfront, but adds startup latency and churn against commands the user may never invoke; lazy `(binary_id, base_dir, server_version)` caching pays the cost only on first use.
- **Parse human CLI stdout/stderr for mutations (rejected):** Brittle across nightly CLI drift and can silently corrupt state; requiring exit-only acceptance plus fresh-state reconciliation trades an extra read round trip for correctness.
- **Guess unknown Workflow question schemas or auto-enable TLS/writes (rejected):** Guessing risks invalid mutations, and bypassing dependency or ADR-0013 gates weakens the remote trust boundary.

## Consequences

- Local users gain interactive access to `/usage`, confirmed project `rename`/`remove`, enriched Workflow inspection/actions, and desktop tools, including local TUI Git status and diff, without stalling the TUI render loop or duplicating CLI forwarding.
- Capability asymmetry is explicit: local-only CLI features report `Unsupported` on remote Environments and older servers rather than falling back silently.
- Workflow live verification against the host's main local server requires workflows to be enabled, and a residual CLI question race (TOCTOU) remains because the CLI lacks atomic precondition flags.
- Remote `wss://` TLS and writes remain disabled until dependency approval, `src/config.rs` opt-in wiring, visible confirmation, and ADR-0013 tests pass.
- Extra reconciliation reads and strict schema denial can surface temporary `Unconfirmed` or `Unsupported` states, trading optimism for safe recovery.
