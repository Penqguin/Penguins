# Capability-Aware Hybrid T3 Parity — Execution Plan & Status

This plan records the capability-aware local CLI design and its implemented boundaries. See [ADR-0016](../adr/0016-capability-aware-local-cli-adapter.md) for the durable decision.

## 1. Architectural Decisions (Neon Rounds 1 & 2)

1. **Narrowly supersede [ADR-0015](../adr/0015-forward-installed-cli-and-inspect-workflow-snapshots.md)** with [ADR-0016](../adr/0016-capability-aware-local-cli-adapter.md) (`docs/adr/0016-capability-aware-local-cli-adapter.md`).
   - **Keep:** Direct CLI forwarding (`src/t3_cli.rs`) for `penguins <cmd>` / `penguins t3 ...`, live `Environment` WebSocket RPC (ADR-0006), and triage snapshot monitoring (ADR-0014).
   - **Amend:** Narrowly lift ADR-0015 items 2–3 *only* for a **Hub-owned typed background local CLI adapter** (shared in-process with `--no-tmux` standalone) used where pinned RPC lacks coverage or mismatches the installed CLI.
2. **Typed background local CLI adapter — zero remote fallback:**
   - Strictly gated to `EnvironmentKind::Local` (`env_id == "local"`). Requests targeting any remote `env_id` return `LocalCliError::Unsupported` / `EnvironmentError::Unsupported` immediately—**never** invoke local `t3` or local `git`.
   - Mutating invocations never auto-retry on timeout/ambiguous exit (`LocalCliError::Unconfirmed` / `EnvironmentError::Unconfirmed`, ADR-0003/ADR-0010).
3. **Neon Round 2 decisions (final `grill-with-docs` round):**
   1. **Project/workflow transport:** Prefer `projects.mutate` RPC (`src/env/local.rs`) for project `rename`/`remove` if verified on `0.1.16+`; otherwise use local typed CLI (`env_id == "local"` only). Keep workflow mutations on local CLI until RPC stabilizes.
   2. **Non-JSON mutating CLI commands:** Never parse human stdout/stderr for entity state. Treat exit `0` as acceptance only, map non-zero exits to `EnvironmentError`, pass idempotency keys (`--id`/`--key`) where supported, and reconcile truth via fresh reads.
   3. **Service `0.1.16` vs. CLI nightly skew:** Use lazy capability probes cached by `(binary_id, base_dir, server_version)`, degrading unsupported flags/older-server rejections to `Unsupported`.
   4. **Adapter ownership:** Hub-owned in `src/hub/server/dispatch/local_cli_ops.rs`, shared in-process by `--no-tmux` standalone (`src/tui/standalone.rs`).
   5. **Workflow questions & staleness:** Pin real `workflow show|questions --json` fixtures first, enforce ADR-0003-style pre-dispatch rechecks by `(run_id, wait/question_id)`, and deny (`Unsupported`) unknown question schemas.
   6. **Remote TLS & writes:** No new dependencies in `Cargo.toml` unless authorized (deferred candidate: `tungstenite`'s `rustls-tls-native-roots`). Require explicit per-Environment `allow_writes = true` (default `false`), visible confirmation, and passing ADR-0013 isolation/expiry tests over real `wss://` before lifting `src/env/remote.rs` read-only guards.
   7. **Live test safety:** Default tests stay deterministic with fake-`t3`/mock RPC fixtures. Live tests are opt-in read-only against the running daemon, and mutating only against isolated temp `--base-dir` fixtures; Linux+T3 and real-`wss://` remain release gates.
   - **Order:** (1) ADR-0016 + Hub/standalone adapter + probe cache -> (2) `/usage` -> (3) project `rename`/`remove` -> (4) workflow enrichment/actions -> (5) local desktop tools + skew matrix -> (6) gated remote TLS/`allow_writes` + safe live smoke.
4. **Guardrails:** Preserve existing work, avoid new dependencies without approval, and respect the source limits in `tests/source_limits.rs`.

## 2. Implementation Map

| Area | Ownership |
| --- | --- |
| Contracts and capabilities | `src/env/capabilities.rs`, `src/protocol.rs`, `src/commands.rs` |
| Local adapter | `src/env/local_cli.rs`, `src/env/local_cli/{probe,runner,integration}.rs` |
| Usage and projects | `src/env/local_cli/{usage,projects}.rs`, `src/tui/modals/{usage,project_ops}.rs` |
| Workflows | `src/env/local_cli/workflows.rs`, `src/tui/modals/workflow.rs`, `src/tui/sidebar/workflow_actions.rs`, `tests/fixtures/hybrid/workflow/` |
| Desktop tools | `src/env/local_cli/desktop.rs`, `src/env/local_cli/desktop/git.rs`, `src/tui/thread_pane/actions/parity_desktop.rs` |
| Remote gates | `src/env/remote.rs`, `src/env/local/transport.rs` |
| Integration | `src/hub/server/dispatch/local_cli_ops.rs`, `src/tui/standalone.rs`, `src/tui/thread_pane/actions/local_cli_jobs.rs` |

## 3. Actual Behavior vs. Original Plan by Area

### A. Version & Capability Detection (`src/env/capabilities.rs`, `src/env/local_cli/probe.rs`)
- Lazily probes `t3 --version`, `t3 status --json`, and `--help` output for `usage`, `project`, `workflow`, `browser`, `theme`, and top-level `status`/`settings` slots.
- Caches per `(env_id, binary_id, base_dir, server_version)`. Authoritative `server_version` updates from RPC (`record_server_version`) invalidate stale entries; runtime `Unsupported` errors stick until invalidated.
- Local Git queries use the trusted project root directly. `desktop.git_read` is not in `ALL_PROBE_SLOTS` and remains `Unknown`.

### B. Typed Background Local CLI Adapter (`src/env/local_cli.rs`, `runner.rs`, `integration.rs`, `local_cli_ops.rs`)
- Bounded worker pool (`max_concurrent_jobs = 2`, `max_pending_jobs = 16`), 15s default timeout with kill + wait, bounded stdout/stderr readers (2 MiB default), direct argv execution (no shell), `--base-dir` forwarding when `T3CODE_HOME` is non-empty, `PENGUINS_T3_FORWARD_GUARD` (v2) validation with legacy `PENGUINS_T3_FORWARD_DEPTH` stripped, and `sanitize_diagnostic` from `src/env/remote.rs`.
- Hub owns the adapter and tracks submitting client ownership (`LocalCliJobOwners`) so one pane cannot poll or receive another pane's job results; `--no-tmux` standalone shares `LocalCliAdapter` in-process.
- Strictly rejects non-local targets (`env_kind != Local || env_id != "local"`) with zero subprocess spawns.

### C. `/usage` — Limits, Tokens, Cost (`src/env/local_cli/usage.rs`, `src/tui/modals/usage.rs`)
- `/usage [limits|tokens|cost] [--since YYYY-MM-DD] [--until YYYY-MM-DD]` (default `limits`, valid without an open project).
- **Verified live contract:** `t3 usage limits`, `t3 usage tokens`, and `t3 usage cost` emit JSON by default and must **not** be passed `--json`.
- Real calendar date validation (`since <= until`) runs before spawn; modal displays cached-limits and API-equivalent-cost labels.

### D. `/projects` — Rename & Remove (`src/env/local_cli/projects.rs`, `src/tui/modals/project_ops.rs`)
- `/projects [list|rename|remove]` preserves `/project` and `/add-project [path]`.
- `add_project` continues to use `projects.mutate` RPC (`src/env/local.rs`). `rename` and `remove` currently execute via `LocalCliAdapter` only (neither supports `--json`; exit `0` = acceptance only; confirmation modal keeps `--force` unchecked by default). `should_fallback_to_local_cli` helper exists if RPC `rename`/`remove` is added later.
- Hub (`local_cli_ops.rs`) and Standalone (`standalone.rs` via `integration::reconcile_project_to_status`) run `fetch_shell_for_reconcile()` + `reconcile_project_snapshot()` so `archivedThreads` and missing/invalid project titles fail closed to `Unconfirmed`. (The optional `ctx.project_shell_fetcher` branch in `runner.rs` calls `projects::execute_project_operation`.)

### E. `/workflows` — List, Show, Questions, Actions (`src/env/local_cli/workflows.rs`, `workflows/{decode,display}.rs`)
- `/workflows [list|show|questions|start|resume|cancel|signal|withdraw]` plus `WorkflowInspector` triggers (`d` show, `c` cancel, `R` resume; disabled by default and ignored on remote/stale rows).
- **Verified quirks** from isolated temp `T3CODE_HOME` fixtures (`tests/fixtures/hybrid/workflow/README.md`, `t3 v0.1.18-nightly.20261222.6640`, `workflowsEnabled: true`):
  - `workflow signal` has **no `--json` flag** (passing `--json` exits `1`); emits plain text `Delivered.` / `Already delivered.`.
  - `workflow list --limit N --json` returns a bare JSON array on stdout and prints `More runs follow: pass --before <runId>...` on **stderr**.
  - `workflow cancel`, `resume`, and `withdraw` exit `0` with stderr notices on no-op; `withdraw` and `resume` return pre-transition snapshots requiring follow-up `workflow show` reads.
  - `workflow()` definitions in this build do not accept a `tags` option key, so `--tag` filtering was not exercised in captured fixtures.
- `signal`/`withdraw` recheck fresh `show` + `questions` for matching `runId`, `waiting` status, `name`, `askedAt`, and listed `choice`, failing closed on unknown question schemas (`Unsupported`).

### F. Desktop Tools — Git, Browser, Settings, Theme (`src/env/local_cli/desktop.rs`, `desktop/git.rs`, `parity_desktop.rs`)
- `/browser open <url>`: local-only, `http://`/`https://` only, confirmed; `browser setup` intentionally excluded.
- `/settings`: read-only `t3 status --json` (allowlisted and sanitized). Installed `t3` has no `settings` subcommand; mutations are rejected via `DesktopOperation::reject_settings_mutation()`.
- `/theme [show|set <id|file>|clear]`: `show` read-only; `set`/`clear` require confirmation.
- `t3 app` launcher is **not implemented**.
- **Git:** Backend implements local read-only `git status|diff|branches` (`src/env/local_cli/desktop/git.rs`, `LocalCliOperation::Git`) against a Hub-resolved `TrustedProjectRoot` with pager/ext-diff/textconv/fsmonitor/hooks/color disabled (not RPC `git.status`/`git.diff`). In the TUI (`src/tui/thread_pane/actions/parity_desktop.rs`), `/git branches` currently uses `HubRequest::ListBranches` RPC, while `/git status` and `/git diff` submit tracked `LocalCliOperation::Git` jobs for local projects. Remote status and diff are unsupported.

### G. Remote TLS & Write Opt-In Gating (`src/env/remote.rs`, `src/env/local/transport.rs`)
- `Cargo.toml` and `Cargo.lock` are unchanged (zero new TLS dependency).
- `src/env/remote.rs` defines fail-closed constants (`REMOTE_TLS_COMPILED = false`, `REMOTE_TLS_DEFAULT_OPT_IN = false`, `REMOTE_WRITES_DEFAULT_OPT_IN = false`) and gate functions (`check_remote_tls_gate`, `check_remote_writes_gate`); `src/env/local/transport.rs` refuses non-loopback plaintext `http://`/`ws://` (`Auth`) and `https://`/`wss://` (`Unsupported`, no plaintext downgrade).
- `src/config.rs` was **not** modified; persisted `allow_remote_tls` / `allow_writes` config options are deferred until a TLS backend is approved and ADR-0013 Phase 3 qualification passes.

## 4. Compatibility Matrix (Actual Implementation)

| Capability | Pinned RPC (`v0.1.13`/`v0.1.14`) | Local Host (`0.1.16` service / `v0.1.18-nightly` CLI) | Remote Environment |
| --- | --- | --- | --- |
| Threads / messages / approvals / queues | RPC | RPC | Read-only RPC (writes disabled) |
| Sidebar Workflow snapshot | RPC snapshot | RPC snapshot | Read-only RPC snapshot |
| Project `add` (`/add-project`) | RPC (`projects.mutate`) | RPC (`projects.mutate`) | Disabled (`ReadOnly`) |
| Project `rename` / `remove` (`/projects`) | Local CLI (if present) / Unsupported | Local CLI (confirmed, `fetch_shell_for_reconcile()`) | Disabled (`Unsupported`) |
| `/usage` (`limits`, `tokens`, `cost`) | Unsupported | Local CLI (JSON by default; JSON output) | Disabled (`Unsupported`) |
| `/workflows` (`list`, `show`, `questions`) | Unsupported | Local CLI (`--json`); requires workflows enabled | Disabled (`Unsupported`) |
| `/workflows` (`start`, `resume`, `cancel`, `signal`, `withdraw`) | Unsupported | Local CLI (`signal` plain text; no auto-retry; TOCTOU race) | Disabled (`Unsupported`) |
| `/git branches` (TUI) | RPC (`ListBranches`) | RPC (`ListBranches`) | Read-only RPC |
| `/git status` / `/git diff` | Local CLI adapter when available | Local `git` via `TrustedProjectRoot`, wired to TUI | Disabled (`Unsupported`) |
| `/browser open` | Unsupported | Local CLI (`http`/`https` only, confirmed) | Disabled (`Unsupported`) |
| `/settings` (`status --json`) / `/theme` | Local CLI (if present) | Local CLI (`settings` writes unsupported) | Disabled (`Unsupported`) |
| `t3 app` | Not implemented | Not implemented (use forwarded `penguins app`) | Disabled (`Unsupported`) |
| `https://` / `wss://` TLS & remote writes | Blocked (no TLS dep) | Blocked (no TLS dep) | Gated off (`Unsupported`, no `config.rs` fields) |

*Note:* CLI/server version mismatches (`v0.1.18-nightly.20261222.6640` vs `0.1.16`) set `EnvironmentCapabilities::version_mismatch`; runtime rejections override `--help` detection.

## 5. Known Limitations

1. **CLI question race (TOCTOU):** Pre-dispatch `show`/`questions` rechecks verify `(runId, status, name, askedAt, choice)`, but the `t3` CLI lacks an atomic timestamp precondition flag on `signal`/`withdraw`, so a question can still change between the final check and submission.
2. **Workflow availability:** Workflow contracts were captured against an isolated temporary `--base-dir` server with `workflowsEnabled: true`. A server with workflows disabled cannot provide live workflow actions.
3. **Remote TLS and writes unsupported:** No TLS backend is compiled in, no `src/config.rs` opt-in fields exist, and `ReadOnlyRemoteEnvironment` blocks all remote writes with zero local CLI fallback.
4. **Unimplemented or limited surfaces:** `t3 app` is not implemented; installed `t3` has no `settings` subcommand; `projects.mutate` RPC is used only for `add_project`; `desktop.git_read` is not probed by `ALL_PROBE_SLOTS`; `workflow --tag` was not exercised in captured fixtures.

## 6. Verification

- Run `cargo fmt --check`, `git diff --check`, `cargo clippy --all-targets --locked -- -D warnings`, and `cargo test --locked --no-fail-fast` for changes to these contracts.
- Regression coverage includes capability skew, adapter ownership and reconciliation, Git project targeting, workflow question rechecks, TUI actions, and remote denial.
- Usage smoke is read-only. Workflow mutation fixtures require an isolated temporary `--base-dir` with workflows enabled. Linux+T3 and real `wss://` remote qualification remain external gates.
