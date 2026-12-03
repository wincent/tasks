# TASKS-276: Parallelize independent test cases in release test scripts

Status: active

## Description

Split from `TASKS-269` (Finding 1).

## Problem

Although `bin/test-release` runs the three release test scripts in parallel, each individual script executes its independent cases serially, leaving `bin/test-release-tag` (13.54s solo) as the wall-time bottleneck:

- `bin/test-release-tag:91-141`: GPG key generation takes only ~1.16s, while the remaining ~12s runs `bin/check-release-tag` 19 times sequentially (including the 6-iteration `CI_RUNS` loop at lines 131-136).
- `bin/test-release-notes:12-24`: runs `check-changelog` 24 times and `render-release-notes` 20 times sequentially against shared `$work/CHANGES.md` and `$work/log`.
- `bin/test-publish-release:110-135`: runs 15 sequential `reject` cases overwriting shared `$work/log` and `$MOCK_LOG`, 9 of which read immutable `$work/assets`.

## Approach

- Parallelize independent test cases in `bin/test-release-tag`, `bin/test-release-notes`, and `bin/test-publish-release` using background subshells, per-case temp/log files under `$work`, and the same `pids`/`logs`/`wait` pattern already used in `bin/test-release` (zero new dependencies, preserving every assertion and failure diagnostic).
- In `bin/test-release-tag`, keep the shared fixture repository strictly read-only during the parallel batch by running the single `v1.0.5` detached-checkout mutation either after the parallel batch or inside its own detached worktree.
- In `bin/test-publish-release`, keep the read-only `$work/assets` reject cases parallel with isolated per-case `$MOCK_LOG` and log files, and isolate any cases that mutate temporary asset directories into their own subdirectories under `$work`.

## Verification

- `bin/test-release` (and confirm measurable wall-time reduction vs the ~13.5s baseline)
- `bin/test-release-tag`
- `bin/test-release-notes`
- `bin/test-publish-release`
