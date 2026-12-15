# ADR-0008: Security trust boundaries for repositories, filesystems, and terminals

## Status

Accepted.

## Context

`tasks` operates on local Git repositories and task files that may come from untrusted sources or be modified concurrently by other local processes. Unlike a pure CLI wrapper around `git`, `tasks` reads Git repository metadata and configuration directly via `gix` ([ADR-0013](0013-rust-and-gitoxide-architecture.md)) and POSIX file I/O, invokes repository hooks and external signing tools, and renders repository- and task-controlled strings to interactive terminals.

A single unguarded path—parsing `.git/config` before checking ownership, following a symlink swapped between `lstat` and `open`, allowing `gix-config` to follow an unbounded or FIFO include, letting `gix-filter` ignore an unknown `working-tree-encoding`, or passing raw escape sequences to a TTY—can turn an untrusted checkout or ticket into arbitrary file reads, unintended command execution, or terminal injection.

## Decision

Enforce explicit, fail-closed trust boundaries across repository discovery, configuration parsing, filesystem access, directory and reference checks, and interactive terminal output. Treat these invariants as standing requirements for new code and as a baseline for periodic security sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)), complementing the open-source leak processes in [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md) and [ADR-0003](0003-monitor-public-repository-for-leaks.md).

### Threat model and non-goals

- **In scope**: untrusted repository contents (malicious Git configs, includes, attributes/excludes, static symlinks and FIFOs, external filters and merge drivers, foreign-owned repositories governed by `safe.directory` / `safe.bareRepository`, and terminal escape or control-character injection), plus ordinary concurrent `git` / `tasks` processes and crash-safety durability ([ADR-0009](0009-task-destinations-and-merge-concurrency.md), [ADR-0010](0010-crash-safety-and-batched-durability.md)) using single-open `O_NOFOLLOW` / `O_NONBLOCK` / `O_DIRECTORY` primitives.
- **Out of scope (non-goals)**: defending against an active same-UID local attacker racing individual syscalls or performing ABA swaps inside `$GIT_COMMON_DIR`, `.git/worktrees/`, or the user's own worktrees. A malicious same-UID process already has write access to `.git/hooks/`, `~/.gitconfig`, `$PATH`, and the `tasks` binary itself. Accordingly, `tasks` should not introduce OS-specific volfs/procfs descriptor-path indirection (`/.vol/<dev>/<ino>`, `/proc/self/fd/<fd>`), multi-level private staging directories for ordinary temp/lock files, or production thread-local syscall test seams to defend against a same-UID adversary.

### Validate repository ownership before untrusted reads

Before reading `<commondir>/config`, `HEAD`, or `commondir` during repository open, validate ownership of the discovered Git directory, working tree, `.git` marker (both link via `lstat` and resolved target), and resolved `commondir` target against the current user and the protected `safe.directory` and `safe.bareRepository` policies (`src/discovery.rs`). Do not rely on `gix::open` running `safe.directory` checks after parsing repository config, and verify post-open `(dev, ino)` identity against the pre-open validated directories.

### Parse Git configuration fail-closed

When parsing repository or included Git configuration files:

- Parse configuration bytes in memory using `gix_config::parse::Events::from_bytes` without letting `gix-config` touch disk or follow includes directly, reject NUL bytes, and walk `[include]` / `[includeIf]` through bounded regular-file reads with explicit depth and record-count caps.
- Enforce regular-file checks and explicit size bounds (8 MiB for configs, 64 KiB for `commondir`/`HEAD`) on configuration inputs, and redact parser diagnostics so untrusted repositories cannot surface contents of arbitrary files through error messages.
- Refuse configured external merge drivers (`merge.<name>.driver`, `merge.default`, and builtin-name shadowing) and external clean/smudge/process filters before running merge, checkout, or status, passing `drivers: Vec::new()` to `gix-merge` and `gix-filter` as defense-in-depth, and set `UnknownEncoding::Fail` on `gix-filter`.
- Match Git's `core.hooksPath` semantics: treat an explicitly configured empty value as disabling hooks rather than resolving against the worktree root, reject a valueless effective setting before publishing a fast-forward or launching Pi (including on resume), and expand `~` paths respecting the command environment's `HOME`.

### Eliminate `lstat`-to-`open` symlink and FIFO TOCTOU windows

Do not check `symlink_metadata` and then open a path with a separate `fs::read` or `File::open`. Use single-open regular-file helpers (`safe_fs::open_regular_file` and `safe_fs::read_bounded_regular_file`) that open with `O_RDONLY | O_NONBLOCK | O_CLOEXEC` (plus `O_NOFOLLOW` where required) and verify `metadata().file_type().is_file()` on the opened descriptor before reading. Symlinks, dangling symlinks, FIFOs, devices, and directories must be rejected without following links, modifying targets, or blocking.

### Sanitize interactive TTY output and reject control characters in metadata

Repository-controlled fields (paths, branch names, commit or session diagnostics, Markdown fallback text, error messages) must not inject terminal control sequences when stdout or stderr is an interactive TTY:

- Strip C0 and C1 control and escape sequences through `terminal::plain` (handling `ESC ESC \`, BEL, C1 ST, and 8-bit C1 sequences) on interactive TTY output paths, while preserving raw or machine-readable bytes when output is piped or when `--raw` or `--json` is requested.
- Reject C0 and C1 control characters (`char::is_control`) in task titles, stored artifact names, `.tasks.yml`, and parsed user configuration, and escape them when formatting normalized YAML output.

### Enforce fail-closed directory and reference checks

- Pre-walk worktree directories (`inspect::check_readable_directories`) with `O_DIRECTORY | O_NONBLOCK` (+ `O_NOFOLLOW`) so unreadable (`chmod 000`) directories never masquerade as clean checkouts.
- Verify exact-case loose and packed reference names (`inspect::reference_exact`) so case-insensitive filesystems (macOS APFS) cannot produce false ref matches.

## Consequences

Hardening these boundaries closes entire classes of local privilege, symlink-race, config-include bypass, external-driver execution, and terminal-injection bugs consistently across modules instead of patching individual callers.

The trade-offs are stricter input rejection on malformed or control-character-bearing metadata, extra care when adding new file readers or CLI output paths, and maintaining dedicated fail-closed wrappers in `src/safe_fs.rs`, `src/discovery.rs`, `src/inspect.rs`, and `src/sparse_merge.rs`.
