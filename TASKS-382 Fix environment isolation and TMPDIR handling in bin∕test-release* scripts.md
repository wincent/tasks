# TASKS-382: Fix environment isolation and TMPDIR handling in bin/test-release* scripts

Status: active

## Description

Split from `TASKS-361` (#2 `bin/test-release-tag` portion, and #7) (Test suite audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `bin/test-release:5`
- `bin/test-release-notes:9`
- `bin/test-publish-release:5`
- `bin/test-release-tag:5-6`, `bin/test-release-tag:26`
- `docs/adrs/0011-test-suite-architecture-and-isolation.md`

## Problem

1. `bin/test-release-tag:26` exports `GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1` but does not `unset GIT_DIR GIT_WORK_TREE GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT`, allowing ambient Git environment variables from the caller's shell or parent Git hook to leak into the test script.
2. `bin/test-release:5`, `bin/test-release-notes:9`, and `bin/test-publish-release:5` hardcode `mktemp -d /tmp/tasks-...XXXXXX` instead of honoring `${TMPDIR:-/tmp}` per ADR-0011. (Note: `bin/test-release-tag:5-6` intentionally keeps `SOCKET_TMPDIR:-/tmp` so GPG agent Unix domain socket paths stay under macOS's 104-byte `sun_path` limit and should not be changed.)

## Fix Approach

- Add `unset GIT_DIR GIT_WORK_TREE GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT` in `bin/test-release-tag` alongside its existing Git env setup.
- Update `bin/test-release:5`, `bin/test-release-notes:9`, and `bin/test-publish-release:5` to use `mktemp -d "${TMPDIR:-/tmp}/tasks-...XXXXXX"`.

## Verification

- `bin/test-release`
- `GIT_CONFIG_PARAMETERS="'commit.gpgsign=true' 'gpg.program=/nonexistent-gpg'" bin/test-release-tag`
- `TMPDIR="$(mktemp -d)" bin/test-release-notes` and `TMPDIR="$(mktemp -d)" bin/test-publish-release`
