# TASKS-92: Fix merge.ff, core.filemode, cleanup merge config allowlist, and UTF-16BE-BOM symmetry

Status: merged

## Description

Split from TASKS-84.

Four localized Git-config and encoding correctness bugs:

- **`merge.ff=""` fast-forwards instead of behaving as `false`** (`internal/cli/merge.go:256-275`): In Git, an explicit empty `merge.ff = ""` (`entry.HasValue == true && entry.Value == ""`) parses as boolean `false` (no fast-forward), while a valueless `[merge] ff` (`entry.HasValue == false`) parses as `true`. `publishMerge()` matches `case "":` without checking `entry.HasValue` and leaves fast-forward enabled.
- **`sparseCheckClean` compares `core.filemode` against literal `"false"`** (`internal/git/sparse.go:257-263`): Reads `core.filemode` via `configuredCommand` (`git_config_get_string`) and checks `filemode != "false"`, misclassifying `0`, `no`, `off`, `False`, and `""` as `true` (falsely failing clean sparse merges with `checkout would overwrite dirty mode`) and erroring on valueless `[core] filemode`.
- **`checkCleanupMergeConfig` rejects benign non-merge-policy `merge.*` settings** (`internal/git/merge_integration.go:170-176`): Rejects common `~/.gitconfig` keys that do not affect three-way merge content policy (`merge.tool`, `merge.guitool`, `merge.summary`, `merge.verbosity`, `merge.suppressdest`; also review likely typo `"merge.gitsign"` in the allowlist), causing `tasks cleanup` to refuse squash-merged/rebased branches with `unsupported cleanup merge policy: merge.tool`.
- **Asymmetric `UTF-16BE-BOM` support in `working-tree-encoding`** (`internal/git/encoding.go:224-229`): `task_encoding_convert` supports `UTF-16BE-BOM` on smudge (`to`) but only maps `UTF-16LE-BOM` on clean (`from`), so checking out a `UTF-16BE-BOM` file succeeds while subsequent status/clean/commit fails `iconv_open("UTF-8", "UTF-16BE-BOM")`.

## Steps

1. In `publishMerge()` (`internal/cli/merge.go:256-275`), handle `entry.HasValue && entry.Value == "only"` explicitly and delegate all other cases (including valueless and explicit empty values) to `git.ConfigurationBool(entry)`.
2. In `sparseCheckClean()` (`internal/git/sparse.go:257-263`), parse `core.filemode` as a Git boolean via `git_config_get_bool` (defaulting to `true` on `GIT_ENOTFOUND`).
3. In `checkCleanupMergeConfig()` (`internal/git/merge_integration.go:170-176`), allowlist benign non-content-policy `merge.*` keys (`merge.tool`, `merge.guitool`, `merge.summary`, `merge.verbosity`, `merge.suppressdest`) and review/correct `"merge.gitsign"`.
4. In `task_encoding_convert` (`internal/git/encoding.go:224-229`), make `UTF-16BE-BOM` handling symmetric between smudge and clean (matching upstream Git's behavior, or mapping `UTF-16BE-BOM` on clean as well — verify upstream Git semantics and existing encoding tests).
5. Add targeted regression tests for all four fixes.
6. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
