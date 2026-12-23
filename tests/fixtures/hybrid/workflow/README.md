# L4 Workflow Compatibility Fixtures

Captured from `t3 v0.1.18-nightly.20261222.6640` against an isolated temporary `T3CODE_HOME` with:
- `--host 127.0.0.1 --port <ephemeral> --no-browser --base-dir <temp>`
- `userdata/settings.json`: `{ "workflowsEnabled": true }`
- Two inert local workflow definitions (`inert-approval@1`, `inert-pause@1`) with zero external jobs, network calls, or providers
- Temporary server stopped and temp home deleted after capture

All random `runId` values and ISO-8601 timestamps have been deterministically sanitized (`...a1`, `...b2`, `...c3`, `...d4`, `2026-01-01T00:MM:SS.000Z`). No paths, tokens, ports, or hostnames remain.

## Files

- `list_empty.json`, `list_waiting.json`, `list_paused.json`, `list_page1.json`, `list_page2.json`, `list_mixed.json` — `t3 workflow list --json`
- `questions_empty.json`, `questions_waiting.json` — `t3 workflow questions --json` (with `kind` set)
- `questions_waiting_no_kind.json` — `t3 workflow questions --json` when `ask` omits `kind` (`kind` omitted at both top level and `request`)
- `show_waiting.json`, `show_paused.json`, `show_completed.json`, `show_stopped.json`, `show_cancelled.json` — `t3 workflow show <run> --json`
- `action_start.json` — `t3 workflow start --key <key> --input <json> --json <workflow>`
- `action_resume.json` — `t3 workflow resume <run> --json`
- `action_cancel.json` — `t3 workflow cancel <run> --reason <text> --json`
- `action_withdraw_immediate.json` — `t3 workflow withdraw --run <run> --wait <wait> --reason <text> --json`
- `cli_contracts.json` — exact `argv`, `exit_code`, `stdout`, and `stderr` for pagination stderr, plain-text `signal`, idempotent duplicate `signal`, no-op exit-0 warnings, and error responses

## Contract Quirks Observed

1. `workflow signal` has **no `--json` flag**: passing `--json` exits `1` with `Unrecognized flag: --json`. It prints plain text `Delivered.` (or `Already delivered.` on duplicate `--id`).
2. `workflow list --limit N` returns a bare JSON array (no pagination envelope) and prints `More runs follow: pass --before <runId> for the next page.` on **stderr**.
3. `workflow cancel`, `resume`, and `withdraw` return **exit code `0`** with JSON stdout when there is nothing to do, writing a notice to **stderr** (e.g., `Run <id> is cancelled; nothing to cancel.`).
4. `workflow withdraw` and `workflow resume` return the pre-transition snapshot immediately (`waiting` / `running`); final state (`stopped` / `completed`) settles asynchronously and requires a follow-up `workflow show`.
5. When `withdraw` runs via CLI, the server records `"by": "t3 thread cli"` inside `step.result.withdrawn` and `step.detail`.
6. `workflow questions` duplicates `kind` at both top-level `item.kind` and `item.request.kind` when set, and omits both when unset.
7. `workflow()` definitions do not accept a `tags` option key in this build (accepted keys: `version`, `payload`, `returns`, `resumeAfter`, `triggers`, `asks`, `concurrency`, `onEnd`), so `--tag` filtering was not exercised in these fixtures.
