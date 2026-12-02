# TASKS-211: Preallocate read buffers from info.Size() in state.ReadRegularInfo and git.readBoundedRegularFile

Status: active

## Description

Both `state.ReadRegularInfo` (`internal/state/regular.go:54-65`, backing every ticket read in `Scan`, `ScanSummaries`, `WorkingTopics`, `commitFiles`, and claim JSON reads) and `readBoundedRegularFile` (`internal/git/repository_format_safety.go:84-99`, called on `HEAD`, `commondir`, and `<commondir>/config` on every `git.Open`/`git.OpenCheckout`) already call `file.Stat()` on the opened descriptor before reading, but pass the file to `io.ReadAll`.

`io.ReadAll` ignores `info.Size()`, starting at 512 bytes and repeatedly reallocating and copying (512B -> 1KB -> 2KB -> 4KB -> ...) for every file larger than 512 bytes. By contrast, `readPreallocated` (`internal/git/sparse.go:506`) and `readConfigurationFile` (`internal/git/config_include_policy.go:138`) already preallocate `int(info.Size()) + 1`.

## Fix Approach

- In `state.ReadRegularInfo` (`internal/state/regular.go:54-65`), preallocate the read slice using `info.Size() + 1` (clamped safely against `math.MaxInt` and non-negative sizes) and read in a loop into the preallocated slice until `io.EOF` (growing only if the file grew concurrently), matching `readPreallocated`.
- Apply the same preallocation pattern in `readBoundedRegularFile` (`internal/git/repository_format_safety.go:84-99`), clamping the initial capacity hint against `maxBytes + 1` while preserving the exact `maxBytes` overflow rejection.
- Add unit tests in `internal/state/state_test.go` and `internal/git/repository_format_safety_test.go` covering empty files, files larger than 512 bytes, exact-limit files, and over-limit files.

## Verification

- Run `go test -race ./internal/state ./internal/git ./internal/store`.
- Run `bin/vet` and `bin/check-format`.
