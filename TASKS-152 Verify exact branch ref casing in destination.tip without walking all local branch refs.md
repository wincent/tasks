# TASKS-152: Verify exact branch ref casing in destination.tip without walking all local branch refs

Status: active

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 9).

### Problem

To reject case-insensitive filesystem mismatches on loose refs, `destination.tip` (`internal/cli/destination.go:58-79`) follows `repo.Reference(d.ref())` with `repo.References(d.ref())`. Whenever a branch name contains a slash (for example `feature/auth`), `referenceGlob` (`internal/git/inspect.go:130-156`) escapes the first character after `refs/heads/` (`refs/heads/\feature/auth*`), disabling libgit2's loose-ref subdirectory optimization and forcing a recursive walk of all of `refs/heads/` plus a scan of `packed-refs` on every `destination.tip` call (which runs uncached per item during `tasks cleanup --apply`).

### Fix Approach

- Add a focused exact-name ref-verification helper on `*git.Repository` (or `ReferenceExact(name string)`): resolve the reference via libgit2, and if a loose ref file exists under `<commondir>/<name>`, verify exact component-by-component directory entry spelling along `refs/heads/...` in O(path depth); if no loose ref exists (packed ref only), verify exact match without enumerating unrelated loose refs.
- Use the new helper in `destination.tip` (`internal/cli/destination.go:58-79`) while keeping `Repository.References` semantics unchanged for prefix-enumeration callers.
- Add regression tests in `internal/git/inspect_test.go` and `internal/cli/topic_test.go` covering exact-case matching, case-mismatch rejection on case-insensitive filesystems, packed refs, and slash-containing branch names.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Reference'`
- `go test -race ./internal/cli -run 'Test.*Topic|Test.*Cleanup|Test.*Destination'`
