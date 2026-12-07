# TASKS-325: Align CLI arg parsing, usage exit code 2, --help/--version, autocorrect archive guard, and stdio parity with Go

Status: merged
Topic: rust

## Description

Fix all cross-cutting CLI argument parsing, exit code, help/version dispatch, autocorrect safety, and stdout/stderr I/O discrepancies in `src/cli/args.rs` and `src/cli/mod.rs` compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Finish scanning argv before acting on `-h`/`--help` (`src/cli/args.rs:854-945`)**: Record `parsed.help = true; i += 1; continue;` inside the option-parsing loop and return `Ok(parsed)` only after all options/flags are validated (before autocorrect-allow / positional / cross-option checks, matching Go `internal/cli/cli.go:106-156`). This fixes `tasks <cmd> --help --bogus` (and typo-corrected `lsti --help --bogus`, etc.) across all 25 commands.
- **Top-level `--version` trailing-arg guard (`src/cli/mod.rs:196`)**: Only dispatch `--version` when `argv.len() == 1 && first == "--version"` (Go `cmd/tasks/main.go:19-21`), so `tasks --version extra` / `--version --help` exits 2 with `tasks: unknown command: --version`.
- **Hidden command `--help` fallback (`src/cli/mod.rs:243-252`)**: When `spec.hidden` is true (e.g. `tasks __run-detached --help` / `-h`), emit `format_general_help()` instead of `format_command_help(spec)` (Go `internal/cli/help.go:34-47`).
- **Parse-time validation and usage exit code 2 (`src/cli/args.rs`, `src/cli/mod.rs`)**: Validate before autocorrect warnings and before `open_repo()`, returning exit code 2 (`CommandError::Usage` / `Exit { code: 2, .. }`):
  - Ticket number syntax (`0`, `-1`, `abc`, `01`, `+1`, overflow) for all numbered commands (`archive`, `unarchive`, `close`, `comment`, `edit`, `merge`, `pi`, `run`, `sh`, `show`, `store`, `tail`, `worktree`, `cleanup`).
  - `--query` syntax and validation for `list`, `search`, and `archive`.
  - Empty literal pattern `tasks search ""` -> exit 2 with `` `tasks search` requires a nonempty literal title pattern (PATTERN) ``.
  - Task-reference titles in `tasks go` (`13`, `TASK-13`, `013`, etc.) -> exit 2.
  - Empty command (`sh 1 ""`, `sh 1 -- ""`) and empty `--worktree` (`sh --worktree= 1 /bin/pwd`, `merge --worktree=`, `pi/run --worktree=`) -> exit 2.
  - `run` multi-task validation: reject `--no-merge` with >1 task (exit 2), reject `--worktree` with >1 task (exit 2), allow single-task `run 1 --parallel --worktree <p>`, and reject duplicate task numbers across all `run` modes (exit 2).
  - Wrong task prefix and duplicate task numbers across all numbered commands -> exit 2, with Go's prefix mismatch wording (`unexpected task prefix <OTHER>; use <PREFIX>-1 or 1`).
- **Empty `--status ""` / `list ""` normalization (`src/cli/args.rs:978-1029`)**: Treat empty `--status ""` (in `list`/`search`) and `tasks list ""` as omitted/default (matching Go `internal/cli/command_arguments.go:9-14`).
- **Autocorrected `archive NUMBER` confirmation guard (`src/cli/args.rs`, `src/cli/mod.rs:1086`)**: Propagate `corrected_from: Option<String>` onto `ParsedArgs`. When `archive` is invoked via typo autocorrect (`tasks arcihve 1`) with explicit numbers, require an interactive TTY (piped fails with exit 1 `confirmation requires a terminal; use \`tasks archive\` explicitly`) and prompt `Archive <ID>? Type yes to confirm: ` before locking/archiving (matching Go `internal/cli/command_archive.go:53-68`).
- **Remove undocumented `init` flags & align uninitialized-repo message (`src/cli/args.rs:394-397`, `src/cli/mod.rs:509-546`, `src/store/mod.rs:55-61, 99`)**: Remove `--prefix` and `--default-target-branch` from `tasks init`'s `CommandSpec` (and `cmd_init`) to match Go's local-history-only contract, and replace stale `run \`tasks init --prefix YOURPREFIX\` first` hints with Go's full manual fetch/orphan-branch setup guidance.
- **Stdout write error propagation & TTY-gated stderr sanitization (`src/cli/mod.rs:193-323, 693-766`)**: Propagate `io::Error` from stdout writes on `config`, `version`, `help`, `show`, etc. instead of discarding with `let _ = write!(...)` (matching Go's broken-pipe / `ENOSPC` reporting). Gate stderr `terminal::plain(...)` on `ctx.stderr_is_tty` so piped stderr preserves raw bytes while PTY stderr strips escape sequences (matching Go `internal/cli/cli.go:258-271`).

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering `--help --bogus`, `--version extra`, `__run-detached --help`, exit code 2 before repo discovery for invalid numbers/`--query`/`search ""`/`go 13`/`sh 1 ""`/prefix mismatches/duplicates, `arcihve 1` piped refusal & PTY confirmation, `init --prefix` rejection, piped vs PTY stderr sanitization, and stdout write error propagation.

## Merged (2026-12-07T10:21:54Z)

Merged into `rust` at `978ed3ad819533bf0ad471c621ad825716a5c1b0`.
