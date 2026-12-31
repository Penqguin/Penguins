<p align="center">
  <img src="docs/assets/mascot.svg" width="192" alt="Penguins snowboarding mascot" />
</p>

# Penguins

Penguins brings T3 Code chat to the terminal with a Codex-style TUI. The first version connects to T3 Code on the same Mac.

## Install on macOS

The installer downloads the [latest release](https://github.com/Penqguin/Penguins/releases/latest) for Apple silicon or Intel, verifies its SHA-256 checksum, and installs to `~/.local/bin`. Set `PENGUINS_INSTALL_DIR` to use a different absolute directory.

```sh
curl -fsSL https://penguins.penqguin.com/ | sh
```

Running the installer again updates the existing copy in the same directory. You can also update or uninstall explicitly:

```sh
curl -fsSL https://penguins.penqguin.com/update | sh
curl -fsSL https://penguins.penqguin.com/uninstall | sh
```

If you used a custom install directory, pass the same `PENGUINS_INSTALL_DIR` to `sh`. Uninstall removes the Penguins binary. Your T3 Code projects and threads stay available.

Start T3 Code and make sure `t3` is on your PATH. Run `penguins` from a registered workspace.

## Run the Rust build

With T3 Code running and its `t3` CLI on `PATH`, run `cargo run` from a registered workspace, or specify one with `cargo run -- --project /path/to/workspace`. Run `cargo install --path .` to use `penguins` from another directory. The project uses Rust 1.95 or later. Rustup selects the pinned toolchain in this checkout.

The TUI resumes threads, renders Markdown replies and tool activity directly into native terminal scrollback, and keeps a persistent Codex-style composer pinned at the bottom:

- **Send & compose**: `Enter` sends a message (or queues a follow-up while a turn is running). `Shift+Enter`, `Alt+Enter`, or `Ctrl+J` inserts a newline. `↑` / `↓` cycles through prompt history while preserving any unsent draft. `//` sends a literal leading slash.
- **Popups & mentions**: Type `/` for command suggestions (`Enter` runs zero-argument commands immediately, `Tab` completes). Type `$` to search skills from T3 Code and local skill directories (`~/.agents/skills`, `~/.codex/skills`, `~/.claude/skills`, and repo `.agents`/`.codex`/`.claude` folders) and insert `$skill`. Type `@` to fuzzy-search workspace files and insert `@path`. Press `Ctrl+P` to open command mode while keeping your draft.
- **Overlays & navigation**: `Ctrl+F` (or `/threads` / `/resume`) opens a searchable thread switcher. `/skills` opens a searchable skill browser to insert `$skill`. `/project` opens the project picker (and opens automatically from an unfamiliar directory, with an action to register the current folder). `/add-project [path]` (or `/project <path>`) validates and registers an existing directory—including paths with spaces, `~`, and relative paths—or the current directory when omitted, then refreshes the project list without switching the active pane. `Ctrl+O` (or `/activity`) opens the scrollable tool & command activity split; `/activity <filters>` opens `/tree` pre-filtered to inspect cross-project activity and open owning threads (or a Side chat beside its parent).
- **Models**: `/model` opens the model picker. Use `/model provider/model` to select directly. With no active thread, the choice applies to the next thread you start. The footer shows the selected model and the conversation's context usage when T3 Code reports it.
- **Local parity tools**: On the local Environment (never falling back from remote Environments), Penguins exposes scrollable views for `/usage [limits|tokens|cost]` (cached subscription limits, token totals, and API-equivalent cost estimate), `/projects [list|rename <id|title> <new-title>|remove <id|title> [--force]]` (`--force` starts unchecked by default and deletes threads only when explicitly toggled and confirmed), `/workflows [list|show <run>|questions|start <wf>|resume <run>|cancel <run>|signal <run> <wait> <choice-or-json>|withdraw <run> <wait> --asked-at <ts>]` (use `askedAt=<ts>` from `/workflows questions`; pressing `r` refreshes safe read-only views and never replays writes), `/git [branches|status|diff [staged|head] [--stat] [path]]` (live `branches` via RPC on local and remote; read-only local `status`/`diff` via Hub-resolved `LocalCliOperation::Git`), `/browser open <http(s)://url>`, `/settings` (read-only `t3 status --json`), and `/theme [show|set <id|file>|clear]`. All mutating actions show the full target in an explicit confirmation modal, execute once, keep tracking in the background if dismissed with `Esc` (reporting completion or uncertainty without stealing focus), and never auto-retry on unconfirmed outcomes. These tools are also available from `Ctrl+P` without disturbing your composer draft.
- **Thread review** — Press `Ctrl+R` or run `/review` to [inspect changes and send feedback](#thread-review) without disturbing your draft.
- **Turn & session control**: Press `Esc` (or `/stop`) while a turn is running to interrupt it. `Ctrl+L` (or `/clear`) clears the display and redraws the header card. `Ctrl+C` clears non-empty input or quits on double press; `Ctrl+D` exits on an empty composer. Type `/help` for the full command list or `/status` for session details.

Penguins streams replies and turn activity from T3 Code v0.1.13 over a local WebSocket. When a reply pauses for an approval or question, Penguins opens an inline decision/question card automatically when the composer is empty—or shows a banner above your draft so pressing `Enter` or `/requests` opens it without losing your text. Drafts stay with their Environment and Thread when you switch and are persisted across restarts in `~/.local/state/penguins/state.json` (or `$XDG_STATE_HOME/penguins/state.json` / `$PENGUINS_STATE_PATH`). If receipt is uncertain, Penguins rechecks receipt by message ID and leaves retry to you. In an existing chat, use `Alt+R` to restore the prompt into an empty composer or `Alt+D` to dismiss the warning. Check the transcript first. Sending again can duplicate work.

Closing Penguins leaves any active turn running in T3 Code; queued follow-ups held by `/stop` stay on hold until resumed in T3 Code.

## Terminal interface

- The terminal's normal scrollback holds the session header card (`Penguins`), user prompts (`›`), Markdown assistant replies (`•`), and completed tool/command/file-change activity cells.
- While a turn runs, the Thread header shows a compact spinner. The bottom bar shows current activity, elapsed time, and `esc to interrupt`, above a hairline-framed `›` composer and split contextual footer.
- The interface uses the terminal’s palette with cyan accents and amber request highlights. The startup snowboarder uses the logo’s colors and switches to monochrome with `NO_COLOR`.

## Thread review

Open a local Thread with `Ctrl+R`, `/review`, the Sidebar action or a completed Turn. Review opens beside the conversation in tmux and fullscreen with `--no-tmux`. Git access is read-only. A shared worktree may include edits from other Threads or people. When Turn attribution is unavailable, the view shows the Thread comparison.

Check the displayed baseline before reviewing. Use `b` to change it, or run `/review auto`, `/review branch <ref>`, `/review uncommitted` or `/review since-review`. The snapshot stays fixed until you refresh with `r`.

| Keys | Action |
| --- | --- |
| `j` / `k`, `gg` / `G`, `Ctrl+D` / `Ctrl+U` | Move by line, jump to the ends or scroll half a page |
| `n` / `p`, `]` / `[` | Next or previous hunk, next or previous file |
| `Tab`, `Ctrl+B` | Switch focus, toggle the file navigator |
| `Space`, `m` | Toggle viewed, mark viewed and advance |
| `P`, `f` | Pin the originating Thread, toggle tmux fullscreen |
| `/`, `?`, `Esc` | Search, show help, return |

Press `c` to comment on a file or line, or select a range with `v` first. Comments accumulate in a batch. Use `Alt+S` in the comment editor to preview a single comment. Stale comments stay out of the batch unless you explicitly include their original context. You can also reattach with `a` or discard with `D`.

- **Send feedback** (`s`) keeps the review open.
- **Request changes** (`R`) finishes when T3 accepts the message, including a queued follow-up.
- **Mark reviewed** (`M`) finishes locally without sending a message.

In the preview, check the originating Thread, use `Tab` to switch between comments and text, and press `Ctrl+S` to submit. Edited preview text is session-only until submission. If receipt is uncertain, `Ctrl+R` checks delivery without resending. `Alt+D` dismisses the warning only when T3 confirms the message was rejected. If the outcome is still unknown, the delivery stays pending.

Only a full review advances the Thread baseline to the snapshot you inspected. Narrow reviews preserve file progress separately. Use `X` or `/review cleanup` to trim history while keeping unfinished reviews and unresolved comments.

## Thread and navigation behavior

- Plain launch, including reattachment, opens a fresh **New chat**. Pass `--resume` to restore the previous workspace view.
- Startup, `/new`, and Sidebar `n` share a welcome screen with a focused Composer and selectors for Project, model, reasoning, branch, and worktree. Defaults are remembered per Project, unsent Drafts are kept separate, and a Thread is created only on first send.
- Each Penguins window owns one recoverable left **Sidebar** (`Ctrl+S` / `/sidebar`). Visibility and width are remembered per window. Switching Threads replaces only the focused (or last focused) chat pane so manual tmux splits and neighboring panes survive (see [ADR-0009](docs/adr/0009-preserve-window-layout-when-switching-threads.md)).
- **Running** groups live jobs by project, including work in a side chat or subagent. **Unsettled** lists other open chats and chats needing attention across projects. Expand **Settled** to browse history.
- Active **Workflows** appear below the thread sections when present. Press `Enter` on a Workflow row to open a snapshot inspector (disconnected or removed rows are labeled stale; press `Esc`, `Enter`, or `q` to close). When local workflow capabilities are available on a connected local row, press `d` (show), `c` (cancel), or `R` (resume) from either the docked Sidebar or narrow overlay (confirming mutations once); remote and stale rows remain strictly read-only. Use `penguins workflow ...` for direct CLI access.
- Press `/` in the sidebar or tree (or run `/activity <filters>`) to search titles, projects and branches. Combine text with filters such as `project:<name>`, `branch:<name>`, `is:running`, `is:blocked`, `is:unread`, `is:failed`, `is:deferred`, `is:side`, `is:subagent`, `is:unsettled` or `is:settled`. Press `Esc` to clear the search.
- The right **Side chat sidebar** (`Ctrl+G` / `/side`, `Alt+N` / `/side new`) keeps the parent Thread visible beside one selected native T3 Side chat with a compact sibling switcher, independent Composer, Transcript, activity, scroll position, and Draft. Unread and attention indicators remain visible even when collapsed, and incoming events never steal keyboard focus.
- `/tree` (`Ctrl+T`) opens a full-screen searchable, collapsible hierarchy across Projects with live Attention states and distinct `[Side chat]` and `[Subagent]` labels. Selecting a Side chat opens its parent alongside it.
- On narrow terminals, the left Sidebar and right Side chat sidebar render as temporary overlays (press `Esc` or `focus_left` to reveal the parent) and restore preferred widths and visibility when space returns.
- Enter sends a message to an idle thread or queues a follow-up during an active turn. Mark the follow-up as queued once T3 Code confirms receipt.
- When T3 Code needs an approval or an answer, show the request inline and focus its response card. Preserve any unsent draft and restore it after the request is resolved.
- Closing Penguins leaves the turn running in T3 Code. Reopening the thread in an interactive terminal recovers its transcript and run status and resumes live replies. Use `Esc` or `/stop` to interrupt a turn.

### Configurable shortcuts

Override any navigation shortcut under `[shortcuts]` in `~/.config/penguins/config.toml`:

```toml
[shortcuts]
sidebar = "Ctrl+S"       # /sidebar
side_chat = "Ctrl+G"     # /side
new_side_chat = "Alt+N"  # /side new
threads = "Ctrl+F"       # /threads
tree = "Ctrl+T"          # /tree
review = "Ctrl+R"        # /review
focus_left = "Alt+Left"
focus_right = "Alt+Right"
```

Wide startup New chat views show a pixel-art snowboarding penguin when there is room above the controls.

See the [five-phase execution roadmap](docs/plan/roadmap.md).

## Installed T3 Code CLI forwarding

Penguins forwards native `t3` subcommands (such as `penguins project`, `penguins thread`, `penguins workflow`, `penguins status`, and `penguins doctor`) directly to the installed `t3` binary on `PATH` instead of reimplementing version-sensitive commands. Use `penguins t3 [ARGS...]` as the explicit escape hatch for top-level `t3` flags (like `--help` or `--version`), bare `t3`, future subcommands, or colliding names; `-h`/`--help` and `-V`/`--version` remain Penguins flags. Forwarded commands run directly against your T3 Code installation with no confirmation wrappers.

See [installed T3 Code CLI access](docs/t3-cli.md) and [ADR-0015](docs/adr/0015-forward-installed-cli-and-inspect-workflow-snapshots.md).

## Verification before release

- Verify against a pinned T3 Code release that Penguins can authenticate, open an existing thread, and show a reply before the turn finishes.
- Queue a follow-up and confirm it runs after the active turn. Resolve an approval and a question and confirm the unsent draft survives both.
- Close and reopen Penguins during a running turn. Confirm it resumes the same thread without duplicating transcript entries and that `/stop` reaches T3 Code.
- Check startup from a registered project with and without existing threads and from an unfamiliar folder. Confirm the destination project and thread are visible before sending.

See the [glossary](CONTEXT.md) ([index](GLOSSARY.md)), the [live thread integration decision](docs/adr/0001-use-live-t3-thread-updates.md), and the [CLI forwarding and Workflow snapshot decision](docs/adr/0015-forward-installed-cli-and-inspect-workflow-snapshots.md).
