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
- **Overlays & navigation**: `Ctrl+T` (or `/threads` / `/resume`) opens a searchable thread switcher. `/skills` opens a searchable skill browser to insert `$skill`. `/project` opens the project picker (and opens automatically from an unfamiliar directory, with an action to register the current folder). `Ctrl+O` (or `/activity`) opens a full-screen scrollable tool & command activity inspector.
- **Models**: `/model` opens the model picker. Use `/model provider/model` to select directly. With no active thread, the choice applies to the next thread you start. The footer shows the selected model and the conversation's context usage when T3 Code reports it.
- **Turn & session control**: Press `Esc` (or `/stop`) while a turn is running to interrupt it. `Ctrl+L` (or `/clear`) clears the display and redraws the header card. `Ctrl+C` clears non-empty input or quits on double press; `Ctrl+D` exits on an empty composer. Type `/help` for the full command list or `/status` for session details.

Penguins streams replies and turn activity from T3 Code v0.1.13 over a local WebSocket. When a reply pauses for an approval or question, Penguins opens an inline decision/question card automatically when the composer is empty—or shows a banner above your draft so pressing `Enter` or `/requests` opens it without losing your text. Drafts stay with their threads when you switch and last until you exit Penguins. If Penguins can't open a live connection before sending, it uses the host CLI to display the completed reply.

Closing Penguins leaves any active turn running in T3 Code; queued follow-ups held by `/stop` stay on hold until resumed in T3 Code.

## Terminal interface

- The terminal's normal scrollback holds the session header card (`🐧 Penguins`), user prompts (`›`), Markdown assistant replies (`•`), and completed tool/command/file-change activity cells.
- While a turn runs, a dynamic bottom-pane bar shows a spinner, shimmering current activity, elapsed timer, and `esc to interrupt`, above a hairline-framed `›` composer and split contextual footer.
- All color styling uses the terminal's palette with a cyan accent and amber request highlights, and degrades cleanly to plain text with `NO_COLOR`.

## Thread behavior

- From a registered project folder, resume the project's most recent thread. Provide explicit actions to switch threads (`Ctrl+T`, `/threads`, `/resume`, `/thread <n>`) or start a new one (`/new`). In a project with no threads, open an empty composer for the first message.
- From an unfamiliar folder, open the interactive project picker and offer an explicit action to add the current folder.
- Enter sends a message to an idle thread or queues a follow-up during an active turn. Mark the follow-up as queued once T3 Code confirms receipt.
- When T3 Code needs an approval or an answer, show the request inline and focus its response card. Preserve any unsent draft and restore it after the request is resolved.
- Closing Penguins leaves the turn running in T3 Code. Reopening the thread in an interactive terminal recovers its transcript and run status and resumes live replies. Use `Esc` or `/stop` to interrupt a turn.

## Verification before release

- Verify against a pinned T3 Code release that Penguins can authenticate, open an existing thread, and show a reply before the turn finishes.
- Queue a follow-up and confirm it runs after the active turn. Resolve an approval and a question and confirm the unsent draft survives both.
- Close and reopen Penguins during a running turn. Confirm it resumes the same thread without duplicating transcript entries and that `/stop` reaches T3 Code.
- Check startup from a registered project with and without existing threads and from an unfamiliar folder. Confirm the destination project and thread are visible before sending.

See the [glossary](CONTEXT.md) and the [live thread integration decision](docs/adr/0001-use-live-t3-thread-updates.md).
