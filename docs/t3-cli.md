# Installed T3 Code CLI Access

Penguins forwards T3 Code CLI commands directly to the installed `t3` binary on
`PATH`. It does **not** reimplement or wrap `t3` subcommands: raw arguments
(including non-UTF-8 OS arguments on Unix), standard streams (`stdin`, `stdout`,
`stderr`), inherited file descriptors (such as `--bootstrap-fd`), and exit or
signal status are preserved verbatim.

On Unix, forwarding uses `exec`, replacing the `penguins` process directly with
`t3` so TTY ownership, signals, and long-running commands behave identically to
running `t3`.

## Penguins vs. `t3`

| Invocation | Target | Notes |
| --- | --- | --- |
| `penguins` | Penguins TUI | Launches the tmux-backed workspace (or standalone TUI with `--no-tmux`). Bare `t3` is **not** run; use `penguins t3` instead. |
| `penguins -h` / `penguins --help` | Penguins help | Shows Penguins flags, forwarded `t3` subcommands, and the `penguins t3` escape. |
| `penguins -V` / `penguins --version` | Penguins version | Prints the Penguins version. |
| `penguins -p <PATH>`, `--resume`, `--no-tmux`, `-L <NAME>`, `--session <NAME>` | Penguins options | Existing Penguins flags keep priority when they appear first. Values matching `t3` names (for example `penguins -p status`) stay Penguins values. |
| `penguins __hub ...`, `__sidebar ...`, `__thread ...` | Penguins internal routes | Reserved for the session-scoped Hub daemon and tmux panes. |
| `penguins <T3_SUBCOMMAND> [ARGS...]` | Installed `t3` | Forwards all arguments unchanged to `t3`, including trailing flags such as `--help`, `--version`, or `-p`. |
| `penguins t3 [ARGS...]` | Installed `t3` | Explicit escape hatch that strips only the leading `t3` and forwards everything else verbatim. |

## When to use `penguins t3 ...`

Use the explicit escape whenever an invocation would otherwise hit Penguins or
is not in the forwarded subcommand list:

- Top-level `t3` flags: `penguins t3 --help`, `penguins t3 --version`,
  `penguins t3 --port 4000 --no-browser`, `penguins t3 --completions zsh`
- Bare `t3` or a positional `<cwd>` argument: `penguins t3`, `penguins t3 /path/to/repo`
- Future or unlisted `t3` subcommands added in newer T3 Code releases
- Literal collision names: `penguins t3 t3 ...`, `penguins t3 __hub ...`

Note that `penguins help [ARGS...]` is a native `t3` subcommand and forwards to
`t3 help [ARGS...]`; use `penguins --help` or `penguins -h` for Penguins help.

## Forwarded native `t3` subcommands

Captured from `t3 --help` (`t3 v0.1.18-nightly.20261222.6640`):

- **Help & diagnostics:** `help`, `status`, `doctor`, `trace`, `policy`, `triage`, `usage`, `feedback`
- **Server, app & access:** `serve`, `app`, `pair`, `auth`, `environment`, `mcp`, `browser`, `up`, `service`, `connect`
- **Workspace operations:** `project`, `thread`, `workflow`, `theme`
- **Installation lifecycle:** `install`, `update`, `uninstall`

Only the first argument is matched against this list.

## Destructive and mutating commands

Forwarded commands run directly against your installed T3 Code binary,
background service, and data directory — **not** against Penguins' own config or
tmux session. Penguins adds no confirmation prompts or dry-run wrappers.

Pay particular attention to:

- `uninstall` (for example `penguins uninstall --yes` / `penguins t3 uninstall --yes`):
  removes the `t3` background service, launcher, and downloaded versions.
  According to `t3 uninstall --help`, projects and threads are kept.
- `update` / `install`: downloads/switches the installed `t3` version and may
  restart the background service (stopping active turns when restarted).
- `doctor --fix`: applies repairs to the T3 Code data directory and pauses or
  restarts the background service as needed. Use `penguins doctor --dry-run`
  first to inspect proposed changes.
- `up` / `service` / `connect`: modifies remote access, background service, or
  T3 Connect state. Without a terminal, `t3 up` restarts without prompting and
  stops running agent turns.
- `project remove` and `auth` / `pair`: mutate registered projects, pairing
  tokens, bearer sessions, or linked devices.

Run `penguins <subcommand> --help` or `penguins t3 <subcommand> --help` to check
the installed `t3` version's exact flags and behavior before running mutating
commands.

## Recursion protection

Penguins refuses to recurse into itself in two ways:

1. **Self-referencing `t3` on `PATH`:** When searching `PATH` for `t3`, Penguins
   skips any executable whose canonical path or Unix `(device, inode)` matches
   the running `penguins` binary, and continues past candidates whose `exec`
   fails with permission denied (`EACCES`), looking for a runnable `t3` later on
   `PATH`. If every `t3` on `PATH` resolves to `penguins`, it exits with an
   error instead of looping. If no runnable `t3` is found and a candidate failed
   with `EACCES`, that permission error is reported.
2. **Wrapper scripts calling back into `penguins`:** Forwarding sets
   `PENGUINS_T3_FORWARD_GUARD=v2:<pid>` for non-script binaries or
   `PENGUINS_T3_FORWARD_GUARD=v2:<pid>:wrapper` for `#!` wrapper scripts (or
   `.cmd`/`.bat` scripts on Windows), and clears the legacy
   `PENGUINS_T3_FORWARD_DEPTH` marker. No invocation or argument signature
   history is carried in the environment.
   - An `exec`-based `t3` wrapper keeps the same PID, so Penguins rejects it
     immediately on the first re-entry.
   - A non-`exec` wrapper script calling back into `penguins` directly (even
     with changing or alternating arguments) has `parent_pid == guard_pid`. On
     Unix, Penguins checks whether `guard_pid` is still a shell script
     interpreter (`/proc/<pid>/comm` and `/proc/<pid>/exe` on Linux, or
     `/bin/ps -p <pid> -o comm=` on macOS/other Unix):
     - If it is still a shell script interpreter, Penguins rejects it
       immediately on the first re-entry.
     - If the launcher script already `exec`ed a real backend binary (so the
       parent is no longer a shell script interpreter), the call is allowed —
       even with identical arguments.
     - If parent process inspection fails, Penguins fails safely and refuses to
       recurse.
   - Descendants whose immediate parent is not `guard_pid` and real non-script
     `t3` binaries (`v2:<pid>`) are allowed without any arbitrary hop depth cap
     or parent process probe.
   - Legacy `PENGUINS_T3_FORWARD_GUARD=<pid>:<hops>` values from older Penguins
     releases still reject same-PID re-entry but drop the old hop cap for
     different-PID descendants. Malformed guard values (including unexpected
     `v2:<pid>:<...>` suffixes) are rejected before executing `t3`.

`PATH` is used directly (rather than overriding it with `T3CODE_CLI_PATH`) so
isolated environments and test harnesses can supply their own `t3` executable.
An explicitly empty `PATH` (`""`) or empty `PATH` segment searches the current
working directory (`.`), matching POSIX semantics; an unset `PATH` does not.
