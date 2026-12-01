# TASKS-143: Match Git WM_CASEFOLD for standalone uppercase bracket literals and descending ranges in sparseBracket

Status: blocked

## Description

Repurposed from TASKS-134 Finding 6 after empirical verification against `git 2.56.1` (`git check-ignore --no-index`, `git sparse-checkout --no-cone`, and `git config` with `includeIf "gitdir/i:..."`).

### Problem

`sparseBracket` (`internal/git/sparse_brackets.go:18-115`, called by `parseSparsePatterns` at `internal/git/sparse_patterns.go:92` when `core.ignoreCase = true` and `compileConfigurationWildmatch` at `internal/git/config_context.go:171` for `includeIf "gitdir/i:..."`) applies a blanket ASCII case-fold across the entire bracket set at output time (`lines 36-38`: `if fold && n >= 'a' && n <= 'z' { matched = matched || set[n-'a'+'A'] }`).

That already matches Git's `wildmatch.c` (`WM_CASEFOLD`) for ascending and mixed-case ranges (`[A-Z]`, `[D-D]`, `[A-c]`, `[Z-a]`, `[B-a]`, `[Z-y]`, `[A-_]`, `[D-a]`) and POSIX character classes (`[[:upper:]]`, `[[:lower:]]`, `[[:alpha:]]`), because Git keeps raw range endpoints and checks both `prev_ch <= tolower(t_ch) <= p_ch` and `prev_ch <= toupper(t_ch) <= p_ch` (and folds `[:upper:]`).

However, Git's `wildmatch.c` under `WM_CASEFOLD` lowercases the input byte `t_ch` once and compares standalone bracket literals directly (`t_ch == p_ch`) without folding `p_ch`. As a result, `sparseBracket` diverges from Git on standalone uppercase literals and descending ranges that start with an uppercase letter:

- `[D]`, `[\D]`, `[AD]`, and `[D-A]` match nothing in Git under `WM_CASEFOLD`, whereas `sparseBracket` matches `d` and `D`.
- `[!D]` matches all bytes except `/` (including `d` and `D`) in Git under `WM_CASEFOLD`, whereas `sparseBracket` excludes `d` and `D`.
- `[D-]` and `[-D]` match only `-` in Git under `WM_CASEFOLD`, whereas `sparseBracket` also matches `d` and `D`.
- `[Ad]` matches only `d`/`D` in Git under `WM_CASEFOLD`, whereas `sparseBracket` also matches `a`/`A`.
- Meanwhile, `[d-a]`, `[a-C]`, `[c-A]`, `[z-a]`, `[a-D]`, `[a-Z]` still match their lowercase start literal (`d`/`D`, `a`/`A`, `c`/`C`, `z`/`Z`) because `previous` is tested as a literal before the empty descending range, and `[D-D]` still matches `d`/`D` because it is a non-empty range `'D'..'D'`.

### Fix Approach

- In `sparseBracket` (`internal/git/sparse_brackets.go`), remove the blanket `if fold && n >= 'a' && n <= 'z' { matched = matched || set[n-'a'+'A'] }` fold at lines 36-38.
- Instead, when `fold` is true, fold uppercase `'A'..'Z'` onto `'a'..'z'` only where Git's `wildmatch.c` actually folds:
  1. Inside character range expansion (`case b == '-' ...`, lines 61-74): for each `n` in `previous..end`, set `set[n] = true`, and if `fold && n >= 'A' && n <= 'Z'`, also set `set[n-'A'+'a'] = true`. Keep raw range endpoints (do NOT lowercase `previous` or `end`).
  2. Inside POSIX class expansion (`case b == '[' && ...`, lines 75-110): when `fold && v >= 'A' && v <= 'Z' && match`, also set `set[v-'A'+'a'] = true` (which preserves `[[:upper:]]` matching lowercase/uppercase under `fold == true`).
- Leave standalone literal insertion (`case b == '\\'` and `default`) setting only `set[b] = true` without folding `'A'..'Z'` onto `'a'..'z'` (both callers `sparse_patterns.go` and `config_context.go` already ASCII-lowercase the input subject via `sparseFoldASCII` when `fold` is true).
- Add regression tests in `internal/git/sparse_test.go` (and `internal/git/config_context_test.go` if helpful) pinning Git's `WM_CASEFOLD` behavior across:
  - Standalone uppercase literals and descending ranges: `[D]`, `[!D]`, `[\D]`, `[AD]`, `[Ad]`, `[D-]`, `[-D]`, `[D-A]`, `[d-a]`, `[a-C]`, `[c-A]`, `[z-a]`, `[D-D]`.
  - Ascending/mixed ranges and POSIX classes: `[A-c]`, `[Z-a]`, `[B-a]`, `[Z-y]`, `[A-_]`, `[D-a]`, `[[:upper:]]`, `[![:upper:]]`.

### Verification

- `go test -race ./internal/git -run 'Test.*Sparse|Test.*Wildmatch|Test.*GitDir|Test.*ConfigContext'`
- `go test ./internal/git`
