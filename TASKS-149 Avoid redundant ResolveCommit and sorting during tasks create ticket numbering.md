# TASKS-149: Avoid redundant ResolveCommit and sorting during tasks create ticket numbering

Status: active

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 5 — scoped to direct-ref peeling and unsorted numbering; persistent on-disk tip-OID cache intentionally deferred).

### Problem

On every `tasks create` (and `tasks go`), `Session.observedNumbers` (`internal/store/number.go:115-155`) performs avoidable work:

1. Lines 115-129 loop over `refs/heads/tasks` and every `refs/remotes/<remote>/tasks`, calling `s.Repository.Reference(name)` (triggering a full `configuration.apply` witness check), discarding `ref` (`_ = ref`), and immediately calling `s.Repository.ResolveCommit(name)` (triggering a second full `configuration.apply` witness check plus `git_revparse_single` and `git_object_peel`), even though direct refs already carry `ref.ID`.
2. `Repository.HistoryPaths` (`internal/git/history_paths.go:673-734`, line 732) sorts all returned paths (`sort.Strings(result)`, O(P log P)) even though `observedNumbers` only needs the observed ticket numbers and ignores path ordering.

### Fix Approach

- Add a pure-ODB helper on `*git.Repository` (using `callNative(..., false, ...)` per ADR-0012) to peel a direct `git.ID` to a commit OID, and use it in `Session.observedNumbers` whenever `ref.Symbolic == ""` (falling back to `ResolveCommit(name)` only for symbolic refs).
- Avoid unnecessary sorting in the ticket-numbering path (for example, add an unsorted `HistoryPathsUnsorted` / option or keep `HistoryPaths` sorted for callers/tests that expect sorted output while numbering iterates unsorted paths directly).
- Verify all numbering and remote-tracking ref tests in `internal/store` and `internal/git` still pass, including annotated tags/symbolic refs if applicable.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*HistoryPaths|Test.*Resolve|Test.*Peel'`
- `go test -race ./internal/store -run 'Test.*Number|Test.*Create|Test.*History'`
