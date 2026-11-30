# TASKS-123: Consider splitting larger directories

Status: active

## Description

`internal/git` (67 files) and `internal/cli` (82 files) have grown large enough that it was worth checking whether they should be subdivided into smaller subdirectories (for example, grouping `internal/git/config_*`, `internal/cli/command_*`, `internal/cli/cleanup_*`, or `internal/store/archive*` wherever 3 or more files share a prefix).

### Why the prefix-based splitting approach will not be used

In Go, directories are packages (compilation, visibility, and import-DAG boundaries), not organizational folders. Splitting along file-name prefixes runs directly into Go's package constraints and risks drawing architectural boundaries in the wrong places in ways that make future changes harder:

- Methods on `*git.Repository`, `*store.Store`, and `*store.Session` must remain in the package declaring those types, packages cannot form import cycles, and cgo `C` types (`*C.git_repository`, `*C.git_config`, `*C.git_index`, `C.git_oid`) cannot cross package boundaries without `unsafe.Pointer` casts.
- `internal/git/config_*`: `config_environment.go` and `config_entries.go` are cgo-heavy libgit2 overlay implementations with `*Repository` methods, and all 8 `config_*_test.go` files open a `git.Repository` (6 also inspect unexported `environmentConfiguration`). Extracting only the 5 pure-Go config helpers would leave the cgo files and almost all tests in `internal/git` while forcing ~15-20 internal types to be exported and threading parser/home callbacks across the seam.
- `internal/cli/command_*`: `internal/cli` currently has a minimal 4-symbol exported API (`IO`, `Run`, `WriteError`, `ExitCode`). Each `command_*.go` file registers via `init()` into `commands` (consumed by `cli.go`) while referencing ~70 unexported helpers and types across `internal/cli`. Moving commands into a subpackage creates an import cycle unless `internal/cli` is inverted into a wide exported runtime layer and shared test fixtures are extracted.
- `internal/cli/cleanup_*`: `cleanup_branches.go` is tightly coupled to `cleanupPass` and helpers in `command_cleanup.go` rather than being an independent subsystem.
- `internal/store/archive*`: `archive.go` and `archive_batch.go` define methods on `*Store` and `*Session` and share unexported layout helpers with the rest of `internal/store`, which at 35 files is already a cohesive package.

### Scope: what we will do

Only perform the two clean, high-value leaf package extractions where a natural, low-coupling boundary already exists:

1. **Extract `internal/config`** from `internal/cli/config.go` and `internal/cli/config_test.go`: move user configuration loading, YAML parsing/formatting, model alias resolution, and terminal-status setting resolution (plus their unit tests) into `internal/config`, accepting explicit inputs instead of `cli.IO` / `arguments`. Keep only the thin CLI bridge (`launchOptions` / `resolveLaunchOptions`) and the `tasks config` CLI integration test (`TestConfigCommand`) in `internal/cli`.
2. **Move terminal program status into `internal/terminal`** from `internal/cli/program_status.go`: move the OSC 7501 + tmux DCS passthrough emitter and its direct helper unit tests into `internal/terminal` (taking an `io.Writer` and the relevant environment inputs instead of `cli.IO`), keeping the `tasks run` / `tasks go` integration tests in `internal/cli/program_status_test.go`.

### Explicitly out of scope

- Keep `internal/cli/progress.go` in `internal/cli`: `internal/tail` renders persisted Pi activity, whereas `piProgress` and `shortResult` are live `tasks run` CLI stream/presentation and result-extraction adapters.
- Do not split `internal/git`, `internal/store`, `internal/cli/command_*`, `internal/cli/cleanup_*`, or `internal/cli/status_watch.go` into new packages, and do not do speculative file consolidation.
