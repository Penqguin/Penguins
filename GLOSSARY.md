# Glossary

[`CONTEXT.md`](./CONTEXT.md) is the canonical glossary for Penguins. Add and update domain terms there so definitions live in a single place.

## Key references

- Canonical domain glossary: [`CONTEXT.md`](./CONTEXT.md)
- Installed T3 Code CLI forwarding guide: [`docs/t3-cli.md`](./docs/t3-cli.md)
- Architecture decisions:
  - [`docs/adr/0006-environment-rpc-abstraction.md`](./docs/adr/0006-environment-rpc-abstraction.md) — `Environment` RPC boundary for interactive TUI operations (accepted/shipped)
  - [`docs/adr/0013-independent-environment-rollout.md`](./docs/adr/0013-independent-environment-rollout.md) — independent Linux and remote access qualification and write gating (proposed)
  - [`docs/adr/0014-monitoring-from-triage.md`](./docs/adr/0014-monitoring-from-triage.md) — deriving monitoring, Sidebar, and tree views from triage snapshots (accepted/shipped)
  - [`docs/adr/0015-forward-installed-cli-and-inspect-workflow-snapshots.md`](./docs/adr/0015-forward-installed-cli-and-inspect-workflow-snapshots.md) — installed CLI forwarding vs. interactive `Environment` RPC and read-only Workflow snapshot inspection (accepted/shipped; narrowly superseded by proposed ADR-0016 once implemented)
  - [`docs/adr/0016-capability-aware-local-cli-adapter.md`](./docs/adr/0016-capability-aware-local-cli-adapter.md) — Hub-owned, capability-aware local CLI adapter, skew probing, reconciliation, and gated remote TLS/writes (proposed)
