---
status: accepted
---

# Forward the installed T3 CLI and inspect Workflow snapshots read-only

> **Note:** When proposed [ADR-0016](./0016-capability-aware-local-cli-adapter.md) is accepted and implemented, it will narrowly supersede items 2 and 3 below to permit a Hub-owned, capability-aware background CLI adapter for local administrative operations only (never remote fallback). Direct `exec` CLI forwarding (item 1), live `Environment` RPC, and read-only triage snapshot inspection remain unchanged and shipped today.

Penguins keeps interactive TUI reads, live subscriptions, and mutations behind its `Environment` RPC abstraction (`docs/adr/0006-environment-rpc-abstraction.md`), which targets pinned T3 Code RPC schemas (v0.1.14 with v0.1.13 compatibility paths). Meanwhile, users invoke Penguins alongside newer installed `t3` binaries (for example `t3 v0.1.18-nightly.20261222.6640`, exposing 25 native subcommands) and expect CLI parity without breakage from protocol version drift.

## Decision

Backed by Neon's architectural review, split CLI forwarding, interactive `Environment` RPC, and Workflow inspection along three boundaries:

1. **Forward CLI commands directly to the installed `t3` binary.** Penguins routes native `t3` subcommands and the explicit `penguins t3 [ARGS...]` escape hatch directly to `t3` on `PATH` (see [docs/t3-cli.md](../t3-cli.md)), preserving raw arguments, standard streams, inherited file descriptors, exit/signal status, and Unix `exec` semantics. Recursion guards skip self-referencing `t3` binaries by canonical path and Unix `(device, inode)` and reject re-entry via `PENGUINS_T3_FORWARD_DEPTH=1`. Penguins retains only its own TUI flags (`-h`/`--help`, `-V`/`--version`, `-p`/`--project`, `--resume`, `--no-tmux`, `-L`, `--session`) and internal routes (`__hub`, `__sidebar`, `__thread`).
2. **Keep interactive TUI operations on `Environment` RPC.** Do not shell out to the `t3` CLI from the interactive TUI loop. Live reads, subscriptions, and mutations remain behind `Environment` and the Hub so remote Environments and non-blocking rendering keep working.
3. **Inspect Workflows read-only from the existing triage snapshot.** Pressing `Enter` on a Sidebar `Workflow` row opens a read-only inspector populated exclusively from the current `SidebarSnapshot` (ADR-0014), keyed by stable `(env_id, id)` identity, with zero network calls or mutations. Disconnected Environments and removed Workflows remain clearly labeled as stale rather than switching to a replacement row. Live Workflow operations stay on the forwarded `penguins workflow` CLI until Workflow RPC contracts are stable enough to integrate into `Environment`.

## Considered Options

- **Reimplement `t3` CLI subcommands over Penguins' pinned `Environment` RPC:** Rejected because it duplicates upstream command behavior and drifts whenever the installed T3 Code protocol or CLI flags change.
- **Shell out to `t3` inside the interactive TUI for Workflow details and actions:** Rejected because it violates ADR-0006's `Environment` abstraction (including remote Environments), introduces blocking subprocess latency during Sidebar navigation, and couples TUI inspection to CLI output drift.

## Consequences

- CLI commands immediately match the user's installed `t3` version, including future flags and subcommands via `penguins t3 ...`.
- Destructive or mutating forwarded commands (`uninstall`, `update`, `install`, `doctor --fix`, `up`, `service`, `connect`, `project remove`, `auth`, `pair`) run directly against the installed T3 Code installation with no Penguins confirmation wrappers.
- Interactive Workflow inspection can be stale when an Environment is offline or a Workflow disappears from the snapshot, and Workflow mutations intentionally remain outside the TUI until covered by `Environment` RPC.
