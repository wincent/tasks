# TASKS-541: Scrub host GITHUB_SERVER_URL, RELEASE_CHANGES_FILE, and GIT_* env vars in bin/test-release-*

Status: merged

## Description

## Problem

Four release test scripts leak host environment variables (ADR-0011 violation), causing reproducible failures when those variables are set in the developer or CI environment:

- `bin/test-release-notes:90, 142` and `bin/test-publish-release:86-91` do not unset `GITHUB_SERVER_URL` (read by `bin/render-release-notes:224`), failing when `GITHUB_SERVER_URL=https://ghes.example.invalid` is exported.
- `bin/test-release-tag:26-32` and `bin/test-package-release:26-32` scrub only a subset of `GIT_*` variables, omitting `GIT_CONFIG`, `GIT_ATTR_NOSYSTEM=1`, `GIT_DISCOVERY_ACROSS_FILESYSTEM`, `GIT_AUTHOR_DATE`, `GIT_COMMITTER_DATE`, `GIT_TEMPLATE_DIR`, `GIT_NAMESPACE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS` (compare `SCRUBBED_ENV_VARS` in `tests/fixtures/mod.rs:28-54`), aborting immediately when `GIT_CONFIG=/nonexistent/gitconfig` is exported.
- `bin/test-release-tag` does not unset `RELEASE_CHANGES_FILE` (read by `bin/check-release-tag:63`), failing 4 cases when `RELEASE_CHANGES_FILE=/nonexistent/CHANGES.md` is exported.

## Fix Approach

- Unset `GITHUB_SERVER_URL` at the top of `bin/test-release-notes` and `bin/test-publish-release`.
- Unset `RELEASE_CHANGES_FILE` at the top of `bin/test-release-tag`.
- Expand the `unset` and `export` isolation blocks in `bin/test-release-tag` and `bin/test-package-release` to match `SCRUBBED_ENV_VARS` in `tests/fixtures/mod.rs` (including `GIT_CONFIG` and `export GIT_ATTR_NOSYSTEM=1`).

## Verification

- `bin/test-release`
- `GITHUB_SERVER_URL=https://ghes.example.invalid GIT_CONFIG=/nonexistent/gitconfig RELEASE_CHANGES_FILE=/nonexistent/CHANGES.md bin/test-release`
- `bin/check-format`
