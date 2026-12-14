# TASKS-550: Remove references to the old Go implementation from source code and docs

Status: open

## Description

### Problem

Dozens of comments, docstrings, test messages, identifiers, and documentation files across `src/`, `tests/`, and `docs/` still refer to the former Go/`libgit2`/cgo implementation — citing deleted Go paths and line numbers (such as `internal/cli/launch.go:328-338`), Go symbol names (`Store.ScanSummaries`, `legacySession`, `taskActivity`, `filterChangesByLiteralPaths`), LOC replacement notes (`replaces ~350 lines of Go...`), Go-named helpers/tests, and historical port narratives in ADRs.

A reader looking at the repository today should not need to know that `tasks` used to be implemented in Go. Comments and docs should state the concrete behavior and current architecture directly, not its history.

### Requirements

- Sweep `src/`, `tests/`, and `docs/` to remove all references to the former Go implementation, cgo, `libgit2`, and the Rust port. Search beyond literal `\bGo\b` and `\.go\b` — also catch indirect references such as `internal/(cli|git|store|state|process|adapters)/` paths, Go camelCase symbol names, `replaces ... LOC` / `Go-parity` phrasing, and Go-referencing identifier or test names.
- Whenever a comment currently relies on a Go reference to explain an important invariant, precedence rule, format, boundary, or error wording, rewrite the comment to specify the actual concrete behavior directly. Where the Go reference is pure clutter alongside an already-clear description, remove it.
- Rewrite affected documentation in `docs/` so it describes what `tasks` is and does right now rather than what it used to be or how it was ported.
- Keep all legitimate references to the `tasks go` subcommand (`cmd_go`, CLI/usage docs for `tasks go`, integration tests invoking `"go"`) and leave historical release entries in `CHANGES.md` untouched.
- Keep the change strictly non-behavioral (comments, docstrings, assertion messages, internal/test identifier renames, and docs only).

### Illustrative examples and recommended fixes

1. **Go file paths and line numbers in comments**
   - `src/cli/workflow/launch.rs:735`: `// Failure-reason precedence matches Go \`internal/cli/launch.go:328-338\`:` followed by `// 1. Signal interruption (\`ctx.Err() != nil\`)` ...
   - `src/cli/workflow/sessions.rs:76-117`: `matching Go \`internal/cli/worktrees.go:351-360\`` (and similar line references).
   - *Fix*: Preserve the concrete rule and drop the Go pointer and Go syntax — e.g., `// Failure-reason precedence:` with `// 1. Signal interruption` and the remaining numbered steps.

2. **"Matching Go `<symbol>`" and indirect Go package/symbol references**
   - `src/cli/workflow/status.rs:86`: `/// JSON schema matching Go \`taskActivity\` in \`internal/cli/status.go\`.`
   - `src/signing.rs:315`: `/// Strict merge signature verification matching \`internal/adapters/signing\`:`
   - `src/inspect.rs:1656`: `// Filter to exact literal paths when requested (matching \`filterChangesByLiteralPaths\`).`
   - `src/cli/workflow/watch.rs:796`: `// Match Go's defer LIFO order: clear OSC 7501 status first, then leave alt-screen.`
   - *Fix*: State the concrete behavior directly — e.g., `/// JSON schema for \`tasks status --json\` task entries.`, `/// Strict merge signature verification:`, `// Filter to exact literal paths when requested.`, `// Clear OSC 7501 status before leaving alt-screen so terminal status is reset cleanly.`

3. **Port/LOC replacement notes and `libgit2`/C references**
   - `src/transactions.rs:28,148-160,201,624,799,1016`: section headers and docstrings like `// 2. In-memory tree editing (replaces ~350 LOC of trie + treebuilder in \`index.go\`)` and `replaces ~350 lines of Go trie construction + C \`git_treebuilder\` calls!`.
   - `src/history.rs:61,257-258,512`: `Replaces 530 LOC of C (... in \`history.go\`)`, `Replaces \`HistoryRecord\`, \`HistoryRecords\`, and \`TreeTicketEntries\` (651 LOC of Go + C in \`history_lookup.go\`).`
   - `src/inspect.rs:489` and `src/sparse_merge.rs:867`: references to `libgit2` (`like \`gix-dir\` or \`libgit2\` status can do!`, `matching Git/libgit2`).
   - *Fix*: Describe the current implementation directly (`// 2. In-memory tree editing`, `like \`gix-dir\` status can do`, `matching Git`).

4. **Go stdlib shorthands and Go-named helpers/tests**
   - `src/query.rs:563`: `/// Format a \`SystemTime\` as UTC RFC3339Nano (matching Go's \`time.RFC3339Nano\`, omitting trailing fractional zeros and the decimal point when nanos == 0).`
   - `src/query.rs:742`: `// Exact Go time.Duration (i64::MAX nanoseconds) boundary per unit.`
   - `src/cli/workflow/sessions.rs:289,320,629,649`: `fn json_escape_ascii_go`, `fn sha256_and_legacy_session_pointer_match_go`, and `// Exact Go \`legacySession\` hash vectors ...`.
   - *Fix*: Specify the concrete format or limit without referencing Go — e.g., `/// Format a \`SystemTime\` as UTC RFC 3339 with optional fractional seconds (omitting trailing zeros and the decimal point when nanos == 0).`, `// Exact i64::MAX-nanosecond duration overflow boundary per unit.`, and rename `json_escape_ascii_go` -> `json_escape_ascii` (documenting its exact JSON-ASCII escaping rules) and `sha256_and_legacy_session_pointer_match_go` -> `sha256_and_legacy_session_pointer_vectors`.

5. **Test comments and assertion messages**
   - `tests/integration/cleanup.rs:1332`: `"expected Go preview output, got: {out}"`
   - `tests/integration/status.rs:274,1524,1535`: `"status --json must match Go taskActivity schema without extra id/activity fields: {json_out}"` and `// Human text output DOES abbreviate \`$HOME\` to \`~/\` and uses Go multi-line layout!`
   - `tests/integration/cli.rs:299,583`, `tests/integration/checkout_worktree_sh.rs:895`, `tests/integration/worktrees.rs:197`.
   - *Fix*: State the expected CLI output/behavior directly (e.g., `"expected cleanup preview output, got: {out}"`, `"status --json must not include extra id/activity fields: {json_out}"`).

6. **Documentation (`docs/`)**
   - `docs/adrs/superseded/0012-in-process-libgit2-and-c-hot-paths.md` (and `docs/adrs/superseded/README.md` once no superseded ADRs remain): remove this historical Go + cgo + libgit2 record.
   - `docs/adrs/0013-rust-and-gitoxide-port.md`: rewrite to describe the current Rust (`edition = "2024"`) and `gitoxide` (`gix`) architecture, self-contained binary distribution, practical minimal dependency policy, and fail-closed `gix` wrappers directly — without referencing Go, cgo, `libgit2`, or "porting" (if renamed, e.g. to `0013-rust-and-gitoxide-architecture.md`, update all intra-repo ADR links accordingly; `CHANGES.md` points at the tagged `v0.11.0` URL and remains valid).
   - `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` and `docs/adrs/0006-periodic-technical-debt-sweeps.md`: remove port-history phrasing ("Following the Rust and \`gitoxide\` port", "at port completion", "leftover port-era suffixes") so they speak purely in terms of the current codebase and standards.

### Verification

- Run targeted `rg` sweeps across `src/`, `tests/`, and `docs/` for `\bGo\b`, `\.go\b`, `internal/(cli|git|store|state|process|adapters)/`, `libgit2`, `\bcgo\b`, `_go\b`, `Go-parity`, and `replaces .*LOC` to confirm no Go-implementation references remain (only legitimate `tasks go` subcommand references).
- Run `bin/test`, `bin/vet`, and `bin/check-format` (using `bin/format` if formatting updates are needed).
