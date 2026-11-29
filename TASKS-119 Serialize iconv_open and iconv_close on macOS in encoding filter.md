# TASKS-119: Serialize iconv_open and iconv_close on macOS in encoding filter

Status: active

## Description

On macOS 14+, the system Citrus `libiconv` guards `iconv_open` and `iconv_close` with a process-wide `pthread_rwlock_t` (`ci_lock`). Due to a macOS rwlock lost-wakeup bug when waiting threads receive signals (see https://github.com/libgit2/libgit2/issues/7403 and https://github.com/libgit2/libgit2/pull/7404), concurrent calls to `iconv_open` / `iconv_close` in a process handling signals (including Go's `SIGURG` async preemption and `SIGCHLD` during `go test ./...` with `t.Parallel()`) can deadlock permanently.

`internal/git/encoding.go` calls `iconv_open` and `iconv_close` directly in `task_encoding_convert` without a mutex.

## Proposed change

- Guard `iconv_open` and `iconv_close` in `internal/git/encoding.go` behind a `static pthread_mutex_t` (`PTHREAD_MUTEX_INITIALIZER`) under `#ifdef __APPLE__` via two small C helpers (`task_iconv_open` and `task_iconv_close`).
- Keep `iconv()` and `iconvctl()` outside the mutex, matching libgit2 PR #7404.
- Handle a non-zero return from `pthread_mutex_lock` defensively (e.g., return `(iconv_t)-1` / surface a filter error rather than proceeding unlocked).
- Leave non-Apple platforms calling `iconv_open` and `iconv_close` directly.
- Note: the recursive roundtrip call in `task_encoding_convert` happens after `iconv_close`, so a non-recursive mutex around open/close only cannot self-deadlock.
