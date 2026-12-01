# TASKS-143: Fix sparseBracket case-folded character ranges to match Git WM_CASEFOLD

Status: blocked

## Description

Split from TASKS-134 (Correctness bugs audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 6).

### Problem

`sparseBracket` (`internal/git/sparse_brackets.go:18-76`, called by `parseSparsePatterns` at `internal/git/sparse_patterns.go:92` when `core.ignoreCase = true` and `buildConfigurationWildmatch` at `internal/git/config_context.go:171` for `includeIf "gitdir/i:..."`) expands character ranges `previous-end` using raw ASCII byte values (`for n := int(previous); n <= int(end); n++`, line 70) and only folds `'A'..'Z'` onto `'a'..'z'` afterward (lines 36-39).

In Git's `wildmatch.c` with `WM_CASEFOLD`, range endpoints are lowercased before range comparison. Under `fold == true`, a mixed-case range like `[A-c]` (ASCII 65..99) wrongly populates all ASCII letters plus `'['..'`'` instead of only `a-c`/`A-C`, and `[Z-a]` wrongly matches `z`, `'['..'`'`, and `a` instead of matching nothing (`[z-a]`). Existing tests (`internal/git/sparse_test.go:134-142`) only cover lowercase endpoints (`[a-c]`).

### Fix Approach

- In `sparseBracket` (`internal/git/sparse_brackets.go`), when `fold` is true, ASCII-lowercase `previous` and `end` before expanding character ranges (and ASCII-lowercase literal character members when adding to `set`).
- Add regression tests in `internal/git/sparse_test.go` (and `gitdir/i:` config-context tests if applicable) covering mixed-case ranges such as `[A-c]` and `[Z-a]` and verifying behavior matches Git's `WM_CASEFOLD`.

### Verification

- `go test -race ./internal/git -run 'Test.*Sparse|Test.*Wildmatch|Test.*GitDir'`
