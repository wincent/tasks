# TASKS-168: Codebase audit (round 2): security concerns

Status: closed

## Description

Read-only security audit of `HEAD` `f28492b94c5299685c3a235d61279297cedba175` across `cmd/`, `internal/`, `bin/`, and `.github/workflows/`, evaluated against `docs/adrs/0008-security-trust-boundaries.md` and `docs/adrs/0002-provenance-based-releases.md`. Contains 4 concrete, verified findings (0 High, 1 Medium, 3 Low) for review and splitting into subtasks.

### High

No High-severity findings were identified.

### Medium

#### 1. Directory opens without `O_NOFOLLOW | O_DIRECTORY | O_NONBLOCK` leave `Lstat`-to-`Open` symlink and FIFO TOCTOU windows

- Locations:
  - `internal/git/inspect.go:936` (`readableDirectories`)
  - `internal/git/inspect.go:982` (`checkDirectoryReadable`), `internal/git/inspect.go:999` (`readDirectoryChecked`), called from `internal/git/inspect.go:1075` (`readablePathDirectories`)
  - `internal/store/task.go:928` (`Store.readFilesystemEntriesInfo`)
  - `internal/cli/status.go:36` (`readActivityStateInfo`)
  - `internal/state/files.go:141` (`SyncDirectory`)
  - `internal/state/lock.go:27` (`openLock`)
- Rationale: ADR-0008 requires eliminating `Lstat`-to-`Open` symlink and FIFO TOCTOU windows against concurrent local processes by opening descriptors with `O_NOFOLLOW | O_NONBLOCK` and validating file type on the opened descriptor. Several directory-scanning and state paths still check directory type via `os.Lstat` or `ReadDir` and then issue a plain `os.Open`:
  - `readableDirectories` (`internal/git/inspect.go:936`) recurses on `entry.IsDir()` using `os.ReadDir(filepath.Join(root, relative))`, and `readablePathDirectories` (`internal/git/inspect.go:1147-1215`) calls `os.Lstat(full)` followed by `checkDirectoryReadable` / `readDirectoryChecked` (`os.Open(clean)`). These are invoked on every `Repository.Status`, `StatusAndIndexAudit`, `StatusPaths`, `StatusPathsAndFlaggedIndex`, and `StatusAndIndexFlags` call. If a concurrent local process swaps a worktree subdirectory with a FIFO between `Lstat`/`ReadDir` and `os.Open`, `tasks` blocks indefinitely; if swapped with a symlink, `tasks` follows it outside the worktree and recursively traverses the target directory.
  - `Store.readFilesystemEntriesInfo` (`internal/store/task.go:924-928`) validates `archive` / `archive/<bucket>` with `metadataParents` (`os.Lstat`) and then calls plain `os.Open(filepath.Join(store.Path, dir))`.
  - `readActivityStateInfo` (`internal/cli/status.go:36`, used by `tasks status` and `tasks status --watch`) opens `.git/tasks` with plain `os.Open(directory)`, and `SyncDirectory` (`internal/state/files.go:141`) opens `path` with plain `os.Open(path)` before `directory.Stat()` checks `info.IsDir()`, allowing a FIFO at `path` to block before the check runs.
  - `openLock` (`internal/state/lock.go:27`) passes `O_NOFOLLOW` (preventing symlink following) but omits `O_NONBLOCK`, unlike `openRegularInfo` (`internal/state/regular.go:23`) and `probeLock` (`internal/state/probe.go:58`).
- Recommended fix: Introduce a single-open directory helper using `os.OpenFile(path, os.O_RDONLY|syscall.O_DIRECTORY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)` (matching `dirHasExactEntry` at `internal/git/inspect.go:444`, plus `O_NOFOLLOW`) and use it for child worktree subdirectories in `readableDirectories`, `checkDirectoryReadable`, and `readDirectoryChecked`, for `readFilesystemEntriesInfo`, and for `readActivityStateInfo`. For top-level roots that may traverse symlinks in parent components (`root` in `readablePathDirectories`/`readableDirectories` and `SyncDirectory`), use `O_RDONLY | syscall.O_DIRECTORY | syscall.O_NONBLOCK` so FIFOs and non-directories still fail immediately without blocking. Add `syscall.O_NONBLOCK` to `openLock`.

### Low

#### 2. C1 control characters (`U+0080`-`U+009F`) are accepted in repository-controlled `Topic:` headers and `.tasks.yml` `default_target_branch`

- Locations: `internal/store/task.go:352` (`ValidTopic`), `internal/store/task.go:174` (`parseTopicHeader`), `internal/store/prefix.go:32` (`ValidTargetBranch`), `internal/store/prefix.go:48` (`parseConfig`), `internal/store/prefix.go:207` (`parseConfigDoubleQuoted`), `internal/git/head.go:10` (`ValidBranchName`)
- Rationale: `ValidTopic` relies on `git.ValidBranchName` (libgit2 `git_branch_name_is_valid`) for character validation. Direct verification against the linked libgit2 1.9 library confirms that `git_branch_name_is_valid` rejects ASCII C0 (`< 0x20`) and DEL (`0x7f`), but accepts UTF-8 C1 control characters (`U+0080`-`U+009F`, e.g. `U+009B` 8-bit CSI and `U+009D`/`U+009C` 8-bit OSC/ST). In `internal/store/prefix.go:48`, `parseConfig` checks `unicode.IsControl(r)` only on the raw input line before `parseConfigDoubleQuoted` decodes `\xNN`, `\uNNNN`, and `\UNNNNNNNN` escapes, so an untrusted repository's `.tasks.yml` can specify `default_target_branch: "main\u009b31m"` and pass both the raw-line check and `ValidTargetBranch`. In `internal/store/task.go:174`, `parseTopicHeader` performs no `unicode.IsControl` check at all, so a task file on an untrusted `refs/heads/tasks` branch can directly contain raw UTF-8 C1 control characters in `Topic:`. Although `tasks`'s own interactive TTY presentation paths strip C1 sequences via `terminal.Plain`, `launchDestination` (`internal/cli/destination.go:75-108`) creates a real local Git branch `refs/heads/<topic>` with those embedded C1 control bytes, which downstream `git` commands (`git branch`, `git status`, `git log`) and shell prompt integrations can emit raw to terminals that interpret 8-bit C1 controls.
- Recommended fix: Reject any rune where `unicode.IsControl(r)` is true inside `store.ValidTopic` (which automatically protects `parseTopicHeader`, `ValidTargetBranch`, and `validateTopicOption`), and also check decoded keys and values for `unicode.IsControl(r)` after unescaping in `parseConfig`. Add unit tests in `internal/store/prefix_test.go` and `internal/store/topics_test.go` covering both raw UTF-8 and `\u009b`/`\u009d` escaped C1 controls.

#### 3. Double-quoted YAML escapes bypass C0/C1 control-character validation in user configuration parsing

- Locations: `internal/config/config.go:240` (`Parse`), `internal/config/config.go:335-343` (`Parse`, `configSectionAliases` branch), `internal/config/config.go:388-404` (`validateAliasName`), `internal/config/config.go:570-628` (`parseDoubleQuoted`)
- Rationale: `Parse` checks `r != '\t' && unicode.IsControl(r)` on each raw input line (`internal/config/config.go:240`), then calls `parseMappingLine` -> `parseDoubleQuoted`, which decodes `\a`, `\b`, `\v`, `\f`, `\e` (`0x1b`), `\xNN`, `\uNNNN`, and `\UNNNNNNNN`. After decoding, `validateAliasName` only checks `unicode.IsSpace(r)`, `r == ':'`, and `r == 0`, while the value check at line 341 only checks `strings.ContainsAny(value, "\x00\n\r")`. Consequently, double-quoted alias names or values containing escaped C0 or C1 control characters (such as `"\e[31mfast": "provider/model\u009b31m"` or `"sol": "\e]0;title\a"`) are accepted by `Parse`, bypassing ADR-0008's invariant to reject `unicode.IsControl` in parsed user configuration and allowing control characters in resolved `--model` arguments passed to `pi` (`internal/cli/launch.go:220`). Severity is Low because `$XDG_CONFIG_HOME/tasks/config.yml` / `~/.config/tasks/config.yml` is typically user-owned and `Config.Format` escapes control characters when printing `tasks config`.
- Recommended fix: Check `unicode.IsControl(r)` on decoded alias keys in `validateAliasName` and on decoded alias values in `Parse` (after `parseMappingLine`), and add regression tests in `internal/config/config_test.go` for escaped `\e`, `\x1b`, `\u009b`, `\u009d`, `\a`, and `\x7f` in both keys and values.

#### 4. Privileged release workflow uses mutable action tags without verifying `.github/workflows/actions.lock`

- Locations: `.github/workflows/release.yml:27` (`actions/checkout@v7.0.1`), `.github/workflows/release.yml:52-55, 84, 89` (`build` job with `id-token: write` and `attestations: write`), `.github/workflows/release.yml:105, 115` (`publish` job with `contents: write`), `.github/workflows/ci.yml:17-22` (`actions/checkout@v7.0.1` executes before `gh actions-lock --verify`)
- Rationale: `.github/workflows/actions.lock` records pinned commit SHAs for all five actions used in `.github/workflows/release.yml`, and ADR-0002 states that release workflow actions are covered by lockfile verification. However, `gh actions-lock --verify` is only executed in `.github/workflows/ci.yml:22` (at the time `main` CI runs, and only after `actions/checkout@v7.0.1` has already run) and is never run in `.github/workflows/release.yml`. Because release tags can be pushed long after the `main` CI run completed, any upstream retargeting of those mutable tags between CI and release time would execute unverified action code inside jobs holding `id-token: write`, `attestations: write`, and `contents: write`.
- Recommended fix: Pin all `uses:` action references in `.github/workflows/release.yml` (and `.github/workflows/ci.yml`) directly to the full 40-character commit SHAs recorded in `.github/workflows/actions.lock` (keeping the version tag as an inline comment, e.g. `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1`), and also run `gh actions-lock --verify` in `release.yml`'s `verify-tag` job to enforce lockfile parity at release time.

## Closed (2026-12-01T15:16:34Z)

Split all approved findings from this audit into focused tasks:

- TASKS-171: Open worktree, store, and state directories with O_NOFOLLOW, O_DIRECTORY, and O_NONBLOCK (Finding 1)
- TASKS-172: Reject C0 and C1 control characters in topics, .tasks.yml escapes, and user config YAML escapes (Findings 2 and 3)
- TASKS-173: Verify actions.lock in the release workflow and pin action refs where compatible (Finding 4)

Deferred or rejected findings: none.
