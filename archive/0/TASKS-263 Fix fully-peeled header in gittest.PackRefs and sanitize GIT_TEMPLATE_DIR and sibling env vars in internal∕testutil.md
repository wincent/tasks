# TASKS-263: Fix fully-peeled header in gittest.PackRefs and sanitize GIT_TEMPLATE_DIR and sibling env vars in internal/testutil

Status: merged

## Description

Follow-up from the final review of `6468cbf..82316d5` (`HEAD` `82316d54171a29d4f48d1d95fcf8a94a00b4ffa8`, Low severity).

Two latent edge cases exist in shared test helpers:

1. **`gittest.PackRefs` (`internal/gittest/gittest.go:387`)**: Unconditionally writes `# pack-refs with: peeled fully-peeled sorted\n` without peeling newly packed loose refs under `refs/heads/` or `refs/remotes/` and without checking whether pre-existing `packed-refs` entries were peeled. In Git's `packed-refs` format, `fully-peeled` guarantees every tag-pointing ref is followed by a `^<peeled>` line; if a future test packs an annotated-tag ref under `refs/remotes/`, Git or libgit2 may treat the missing `^` line as proof that the ref does not point to a tag.
2. **`sanitizedGitEnvKeys` (`internal/testutil/home.go:24-46`)**: Omits `GIT_TEMPLATE_DIR`, `GIT_ATTR_NOSYSTEM`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS`. Because `testutil.RunGit` only disables hooks and signing (`-c core.hooksPath=/dev/null -c commit.gpgsign=false`), an ambient `GIT_TEMPLATE_DIR` in a developer's shell can still copy personal template files (such as `info/exclude` or template `config`) into repositories created via `RunGit(..., "init")`.

## Fix Approach

- In `gittest.PackRefs` (`internal/gittest/gittest.go:387`), emit `# pack-refs with: sorted\n` unless all entries are known peeled (or peel any tag-pointing loose refs via the repository ODB when writing `packed-refs`), and add a test in `internal/gittest/gittest_test.go` covering a packed annotated-tag ref under `refs/remotes/`.
- In `internal/testutil/home.go:24-46`, add `GIT_TEMPLATE_DIR`, `GIT_ATTR_NOSYSTEM`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS` to `sanitizedGitEnvKeys`, and cover `GIT_TEMPLATE_DIR` in `internal/testutil/home_test.go`.

## Verification

- Run `go test -race -count=1 ./internal/gittest ./internal/testutil`.
- Verify `GIT_TEMPLATE_DIR=/tmp/nonexistent-template-dir go test -count=1 ./internal/testutil -run '^TestRunGitAndTryGit$'`.
- Run `bin/vet` and `bin/check-format`.
