# ADR-0008: Security trust boundaries for repositories, filesystems, and terminals

## Status

Accepted.

## Context

`tasks` operates on local Git repositories and task files that may come from untrusted sources or be modified concurrently by other local processes. Unlike a pure CLI wrapper around `git`, `tasks` reads Git repository metadata and configuration directly via libgit2 and Go file I/O, invokes repository hooks and external signing tools, copies native buffers across cgo, and renders repository- and task-controlled strings to interactive terminals.

A single unguarded path—parsing `.git/config` before checking ownership, following a symlink swapped between `Lstat` and `Open`, passing raw escape sequences to a TTY, or truncating a 64-bit C length to a 32-bit `C.int`—can turn an untrusted checkout or ticket into arbitrary file reads, unintended command execution, terminal injection, or memory corruption.

## Decision

Enforce explicit, fail-closed trust boundaries across repository discovery, configuration parsing, filesystem access, native memory copies, and interactive terminal output. Treat these invariants as standing requirements for new code and as a baseline for periodic security sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)), complementing the open-source leak processes in [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md) and [ADR-0003](0003-monitor-public-repository-for-leaks.md).

### Validate repository ownership before untrusted reads

Before reading `<commondir>/config`, `HEAD`, or `commondir` during repository open, validate ownership of the discovered Git directory, working tree, `.git` marker, and resolved `commondir` target against the current user and the protected `safe.directory` policy. Do not rely solely on libgit2 running ownership checks later in the open path.

### Parse Git configuration fail-closed

When parsing repository or included Git configuration files:

- Mask all `[include]` and `[includeIf]` headers—including consecutive headers on the same line outside quotes and comments—before handing bytes to libgit2's config parser, and reject any resulting entry whose `include_depth != 0`.
- Enforce regular-file checks and explicit size bounds on configuration inputs, and redact parser diagnostics so untrusted repositories cannot surface contents of arbitrary files through error messages.
- Match Git's `core.hooksPath` semantics: treat an explicitly configured empty value as disabling hooks rather than resolving against the worktree root, and expand `~` paths through `git.ConfigurationPath` respecting the command environment's `HOME`.

### Eliminate `Lstat`-to-`Open` symlink and FIFO TOCTOU windows

Do not check `os.Lstat` and then open a path with a separate `os.ReadFile` or `os.OpenFile`. Use single-open regular-file helpers (`state.OpenRegular`, `state.ReadRegular`, `openRegularAppend`, and `git.openRegularFile`) that open with `O_NOFOLLOW | O_NONBLOCK` and verify `f.Stat().Mode().IsRegular()` on the opened descriptor before reading or appending. Symlinks, dangling symlinks, FIFOs, devices, and directories must be rejected without following links, modifying targets, or blocking.

### Sanitize interactive TTY output and reject control characters in metadata

Repository-controlled fields (paths, branch names, commit or session diagnostics, Markdown fallback text, error messages) must not inject terminal control sequences when stdout or stderr is an interactive TTY:

- Strip C0 and C1 control and escape sequences through `terminal.Plain` (handling `ESC ESC \`, BEL, C1 ST, and 8-bit C1 sequences) on interactive TTY output paths, while preserving raw or machine-readable bytes when output is piped or when `--raw` or `--json` is requested.
- Reject C0 and C1 control runes (`unicode.IsControl`) in task titles, stored artifact names, and parsed user configuration, and escape them when formatting normalized YAML output.

### Bounds-check all native-to-Go byte copies

Never pass 64-bit libgit2 lengths directly to `C.GoBytes` via a narrowing cast to 32-bit `C.int`. Route native buffer copies through bounds-checked helpers (`copyNativeBytes`) that check against `math.MaxInt` and copy via `unsafe.Slice`.

## Consequences

Hardening these boundaries closes entire classes of local privilege, symlink-race, config-include bypass, and terminal-injection bugs consistently across packages instead of patching individual callers.

The trade-offs are stricter input rejection on malformed or control-character-bearing metadata, extra care when adding new file readers or CLI output paths, and maintaining dedicated regular-file and config-masking primitives in `internal/state` and `internal/git`.
