# Penguins

Penguins brings T3 Code chat to the terminal. The first version connects to T3 Code on the same Mac.

## Run the Rust build

With T3 Code running and its `t3` CLI on `PATH`, run `cargo run` from a registered workspace, or specify one with `cargo run -- --project /path/to/workspace`. Run `cargo install --path .` to use `penguins` from another directory. The project uses Rust 1.95 or later. Rustup selects the pinned toolchain in this checkout.

The current build resumes threads, shows recent history, and lets you start, switch, and message threads. Enter sends and Alt+Enter inserts a new line. Type `/help` for commands.

Penguins streams replies from T3 Code v0.1.13 over a local WebSocket. In an interactive terminal the composer stays open, and the transcript adds complete lines and finished messages above the draft. Press Enter during a running turn to send a follow-up. Penguins shows `Queued in T3 Code.` when the server confirms it.

Handle approvals and questions in T3 Code. If Penguins can't open a live connection before sending, it uses the host CLI to display the completed reply.

## Terminal interface

The following sections describe the target interface, including inline requests and `/stop`.

- Use the terminal's normal scrollback for the transcript and show assistant replies as they arrive. Place a multiline composer beneath the conversation.
- Use a small `penguins` wordmark, the terminal's default text and background colors, and one teal accent for focus and live status. Use text labels for status and input requests so they remain clear without color.
- Keep the active project and thread visible in a compact status line. Summarize agent activity there and make the detailed activity available from one command. Show approvals, questions, and errors inline.

## Thread behavior

- From a registered project folder, resume the project's most recent thread. Provide explicit actions to switch threads or start a new one. In a project with no threads, open an empty composer for the first message.
- From an unfamiliar folder, open the registered project picker and offer an explicit action to add the current folder.
- Enter sends a message to an idle thread or queues a follow-up during an active turn. Mark the follow-up as queued once T3 Code confirms receipt.
- When T3 Code needs an approval or an answer, show the request inline and focus its response controls. Preserve any unsent draft and restore it after the request is resolved.
- Closing Penguins leaves the turn running in T3 Code. Reopening the thread recovers its transcript and run status. Use `/stop` to interrupt a turn.

## Verification before release

- Verify against a pinned T3 Code release that Penguins can authenticate, open an existing thread, and show a reply before the turn finishes.
- Queue a follow-up and confirm it runs after the active turn. Resolve an approval and a question and confirm the unsent draft survives both.
- Close and reopen Penguins during a running turn. Confirm it resumes the same thread without duplicating transcript entries and that `/stop` reaches T3 Code.
- Check startup from a registered project with and without existing threads and from an unfamiliar folder. Confirm the destination project and thread are visible before sending.

See the [glossary](CONTEXT.md) and the [live thread integration decision](docs/adr/0001-use-live-t3-thread-updates.md).
