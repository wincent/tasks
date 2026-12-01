# TASKS-154: Cache fixture assets in test-publish-release and run release shell tests concurrently in CI

Status: merged

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Findings 2 and 13).

### Problem

The three mock-based release shell test scripts (`bin/test-publish-release`, `bin/test-release-notes`, `bin/test-release-tag`) take ~15-24s combined, rivaling or exceeding the entire 1,534-test Go suite:

1. In `bin/test-publish-release:82-109`, `setup_assets` (called 20 times across lines 129-227) deletes and recreates the same 4 dummy tarballs and spawns 4 `shasum`/`sha256sum` + 5 `jq` processes every time (~180 subprocesses, ~6.63s in isolation vs ~0.48s with a single cached template + `cp -R`). In addition, lines 152-186 re-test 4 `render-release-notes` error modes already exhaustively covered in `bin/test-release-notes:101-162`.
2. In `bin/ci:8-13` and `.github/workflows/ci.yml:36-41`, the three completely independent release test scripts run serially after `bin/test`.

### Fix Approach

- In `bin/test-publish-release`, build the 4 dummy tarballs and `BASE_DRAFT_ASSETS` JSON once into `$work/template` at startup, and have `setup_assets` reset `$work/assets` via `cp -R "$work/template" "$work/assets"` and reuse `$BASE_DRAFT_ASSETS`.
- Trim lines 152-186 in `bin/test-publish-release` to 1 representative changelog validation rejection confirming `publish-release` aborts before invoking `gh release create`, keeping the detailed changelog parser matrix in `bin/test-release-notes`.
- Run `bin/test-release-notes`, `bin/test-release-tag`, and `bin/test-publish-release` concurrently in `bin/ci` (and `.github/workflows/ci.yml` if applicable), capturing per-script output cleanly and failing if any script exits non-zero.

### Verification

- `bin/test-release-notes`
- `bin/test-publish-release`
- `bin/test-release-tag` (when `gpg-agent` is available) and `bin/check-format`
