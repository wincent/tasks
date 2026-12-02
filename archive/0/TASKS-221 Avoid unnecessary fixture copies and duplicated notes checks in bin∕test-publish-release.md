# TASKS-221: Avoid unnecessary fixture copies and duplicated notes checks in bin/test-publish-release

Status: merged

## Description

`bin/test-publish-release` (`bin/test-publish-release:113-250`, measured at `4.51s` wall time) calls `setup_assets` (`rm -rf` + `cp -R` + `cp`) on all 16 sequential test cases even though 7 rejection/verification cases never mutate `$work/assets` (tag move, attestation failure, existing release, missing draft ID, digest mismatch, state mismatch, and custom `GITHUB_SERVER_URL`).

Additionally, `bin/test-publish-release` duplicates exact full-body Markdown diffing and `GITHUB_SERVER_URL` trailing-slash stripping assertions already thoroughly covered by `bin/test-release-notes:33-63`.

## Fix Approach

- Split `reset_mock` (clearing only mock state/logs) from `setup_assets` in `bin/test-publish-release`, calling `reset_mock` instead of recopying `$work/template` on the 7 cases that leave `$work/assets` unmodified.
- Keep the release-notes check in `bin/test-publish-release` focused on verifying that `bin/publish-release` passes rendered notes to `gh release create` and cleans up its temporary notes file, removing assertions duplicated from `bin/test-release-notes`.

## Verification

- Run `bin/test-publish-release` and `bin/test-release-notes` (and `bin/test-release` where `gpg-agent` is permitted) and confirm wall time drops with all cases passing.
