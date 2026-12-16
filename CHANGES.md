# Changes

## v0.14.0 — 2026-12-16

- feat: add `tasks stop` (`tasks stop NUMBER [NUMBER ...] [--no-wait]`) to gracefully stop one or more active task runs.

## v0.13.0 — 2026-12-15

- feat: add basic support for colocated [Jujutsu (`jj`)](https://github.com/wincent/tasks/blob/v0.13.0/docs/usage/jujutsu.md) repositories (`.jj/` alongside `.git/`).
- feat: format paths relative to the current working directory or abbreviated with `~` (when under `$HOME`) across human-facing CLI output.
- feat: allow an optional `README.md` at the root of the `tasks` branch without causing `tasks check` or store scans to treat it as an invalid ticket.
- feat: honor [`PI_CODING_AGENT_SESSION_DIR`](https://github.com/wincent/tasks/blob/v0.13.0/docs/usage/configuration.md#pi-session-storage) for isolated Pi transcript stores.

## v0.12.0 — 2026-12-11

- feat: add an optional `task_branch_prefix` setting (defaulting to `task/`) to [`.tasks.yml`](https://github.com/wincent/tasks/blob/v0.12.0/docs/usage/configuration.md#repository-configuration) so repositories can customize task branch prefixes (eg. `alice/` or `alice-`).
- feat: allow mutating and launching commands (`init`, `create`, `comment`, `close`, `edit`, `archive`, `unarchive`, `store`, `go`, `run`, `pi`, `merge`, and `cleanup --apply`) to run from the top-level project directory of a "bare repository + worktree" layout (as implemented by [`git wt`](https://github.com/wincent/wincent/blob/052fe0cdae910cfc543c19bf4fabb88c5d2aac89/aspects/dotfiles/files/.zsh/bin/git-wt)), while continuing to reject traditional bare repositories and `.git/` directories.

## v0.11.0 — 2026-12-08

- feat: port `tasks` from Go and `libgit2` to pure Rust and `gitoxide` (`gix`), shipping self-contained binaries with faster cold-start performance and no external `libgit2` runtime dependency (only standard OS system libraries). See [ADR-0013](https://github.com/wincent/tasks/blob/v0.11.0/docs/adrs/0013-rust-and-gitoxide-port.md) for details.
- feat: add support for Git repositories using the SHA-256 object format (`extensions.objectFormat = sha256`).

## v0.10.0 — 2026-12-04

- feat: ellipsize long task titles to fit the terminal width in `tasks status --watch` (and the foreground `tasks run --parallel` live view), leaving non-watch `tasks status` output unwrapped.
- feat: abbreviate home directory paths to `~` for `Checkout:` and `Session:` lines in `tasks status`, `tasks status --watch`, and the foreground `tasks run --parallel` live view (leaving `tasks status --json` paths unchanged).

## v0.9.0 — 2026-12-04

- feat: add `--parallel` to `tasks run` to run multiple tasks concurrently (eg. `tasks run 12 13 --parallel`). In the foreground, it shows a live view of just those tasks on interactive terminals and prints a per-task summary when they finish. Combine with `--no-merge` to keep the work for review.
- feat: add `--background` to `tasks run` and `tasks go` to detach from the terminal. Use `tasks run` with both `--parallel` and `--background` to run a batch concurrently in the background. Monitor progress with `tasks status --watch` or `tasks tail`; if you need to kill background runs, `tasks status` reports live worker PIDs, including in JSON output.
- feat: emit [OSC 7501 terminal program status](https://mitchellh.com/writing/program-status-osc7501) for the foreground parallel batch and from `tasks status --watch`, so tmux users can also see when watched background work finishes or needs attention. Both honor the existing [terminal status settings](https://github.com/wincent/tasks/blob/v0.9.0/docs/usage/configuration.md#terminal-status).

## v0.8.0 — 2026-12-02

- feat: allow forward slashes (`/`) in task titles by substituting `/` with `U+2215` (division slash) in task filenames; interactive `tasks edit` now also renames the task file when the heading title changes.
- feat: teach `tasks go` to accept `--prompt` (matching `tasks run` and `tasks pi`) to pass additional instructions to Pi without having to include them all in the task title itself.

## v0.7.0 — 2026-11-30

- feat: add a `--watch` option to `tasks status` (and its `tasks st` alias) to continuously monitor running merges, active and blocked tasks, latest Pi session activity, and cumulative execution time in an interactive terminal.

## v0.6.0 — 2026-11-29

- feat: teach `tasks run` to accept multiple task numbers (`tasks run NUMBER [NUMBER ...]`) and run them serially in order.
- feat: teach `tasks edit` to accept `--title`, `--body`, and `--body-file` (including `-` for stdin) for non-interactive title and description updates.

## v0.5.0 — 2026-11-28

- feat: emit [OSC 7501 terminal program status](https://mitchellh.com/writing/program-status-osc7501) (`working`, `done`, `error`, `clear`) via tmux passthrough during `tasks run` and `tasks go` invocations. [Program status reporting can be configured](https://github.com/wincent/tasks/blob/v0.5.0/docs/usage/configuration.md#terminal-status) via `terminal.status` in `$XDG_CONFIG_HOME/tasks/config.yml` and the `TASKS_TERMINAL_STATUS` environment variable.
- feat: improve readability of `tasks merge` conflict and success output.
- feat: tailor Pi launch prompts separately for interactive (`tasks pi`) and non-interactive (`tasks run`, `tasks go`) runs.

## v0.4.0 — 2026-11-26

- feat: teach `tasks tail` to infer the only active task (if there is one) when invoked without a task number.

## v0.3.0 — 2026-11-25

- feat!: move repository configuration (`.tasks.yml`) from `main` branch to `tasks` branch (users must perform this one-time manual move).
- feat: add an optional `default_target_branch` setting (defaulting to `main`) to `.tasks.yml` so repositories can target a default branch other than `main`.
- feat: teach `tasks run`, `tasks go`, and `tasks pi` to accept a `--model` option to override Pi's model (and thinking level) for that launch.
- feat: support user-defined model aliases under `models.aliases` in `$XDG_CONFIG_HOME/tasks/config.yml` (defaulting to `~/.config/tasks/config.yml`) for use with `--model`, including `:thinking` suffix overrides.
- feat: add `tasks config` command to display and validate the parsed user configuration.

## v0.2.0 — 2026-11-24

- feat: teach `tasks create` and `tasks go` to accept a `--topic` option to make subsequent commands operating on the created task target a local topic branch instead of the default (`main`) branch.
- feat: add `tasks archive` and `tasks unarchive` commands.
- feat: teach `tasks list` and `tasks search` to accept an `--include-archived` option.
- feat: add `-q`/`--query` option to `tasks list`, `tasks search`, and `tasks archive` that can be used to select tasks with a simple query language (eg. `(status:merged OR status:closed) AND updated: < 30 days ago`).
- feat: add `tasks sh` for running a command in a task worktree.
- feat: teach `tasks pi` and `tasks run` to accept a `--prompt` option, which can be used to pass additional instructions to the agent.
- feat: add `tasks st` as an alias for `tasks status`.
- feat: add `tasks version` as an alias for `tasks --version`.
- feat: handle misspelled commands automatically when it is safe to do so (eg. `tasks lsti` will autocorrect to `tasks list`).

## v0.1.0 — 2026-11-22

- Initial release.
