# ADR-0012: In-process libgit2, C-layer hot paths, and config caching

## Status

Superseded by [ADR-0013](../0013-rust-and-gitoxide-port.md). Kept for historical context on the former Go + cgo + libgit2 architecture.

## Context

`tasks` performs Git operations frequently: repository discovery, configuration evaluation, task history walks for `updated:` queries and ticket numbering, sparse-aware merges, worktree inspection, and atomic metadata commits. Shelling out to the `git` CLI on every operation would incur process-spawn latency, depend on host `git` version quirks, and force fragile text parsing.

Using shared libgit2 1.9.x in-process via cgo avoids those subprocess costs, but introduces its own bottlenecks and hazards: crossing the Go/cgo boundary inside per-entry loops allocates heavily and stalls on cgo overhead; rebuilding libgit2 configuration snapshots on every repository call dominates CPU profiles; and native C libraries can interact subtly with Go's runtime signals and concurrency model.

## Decision

Keep Git operations in-process via libgit2, isolate tight per-entry loops in single-crossing C helpers with packed data slabs, cache immutable configuration state with strict freshness witnesses, and enforce explicit cgo safety and platform workarounds.

### In-process libgit2 with Go orchestration and C hot paths

- Use shared libgit2 1.9.x as the core Git engine ([ADR-0005](../0005-minimize-dependency-footprint.md)), keeping command orchestration, policy checks, and error semantics in Go.
- When profiling shows an O(N) per-entry cgo loop is a material bottleneck, move the tight loop into a focused C helper that crosses cgo once and returns or accepts contiguous packed byte/struct slabs (for example, `task_write_tree` for tree construction, `task_history_paths` for raw-ODB tree diffing and subtree deduplication, `HistoryRecords` for batched tree lookups, and `task_sparse_walk` / `task_copy_index` for sparse-aware merge scans).
- Avoid speculative C rewrites: keep low-frequency and complex policy code in Go unless profiling shows a material, user-visible bottleneck (see also [ADR-0006](../0006-periodic-technical-debt-sweeps.md)), and preserve exact libgit2 error codes, merge precedence, and validation behavior. Do not add new C hot paths or custom binary parsers for single-digit millisecond wins, minor allocation reductions, or cold/fallback paths.

### Witness-validated configuration caching and pure-ODB fast paths

- Reuse a single opened `*git.Repository` across a CLI command's lifetime rather than reopening per helper.
- Represent effective Git configuration with immutable, refcounted native data (`task_config_data`) wrapped by lightweight overlay handles (`task_config_overlay`) for O(1) snapshots, packed across cgo in a single call.
- Cache parsed configuration files (`sharedConfigurationParses`) and the last applied `*C.git_config` keyed by canonical gitdir, branch, environment, discovered roots, and ordered file witnesses (resolved symlink identity, file stat identity, and exact bytes). Reuse the parse cache during pre-open repository format validation so repeated opens do not write temp files or double-parse `.git/config`.
- Skip configuration refresh (`callNative(..., false, ...)`) on pure ODB and commit-graph operations (`Tree`, `TreeAt`, `Entry`, `Blob`, `HistoryPathsUnsorted`, `IsAncestor`, `MergeBases`, `WriteBlob`, `WriteTree`, `WriteCommit`, `EditTree`, `CommitBuffer`, and signature helpers) whose behavior does not depend on refreshed Git config.

### cgo safety and platform isolation

- Bounds-check all native-to-Go byte copies via `copyNativeBytes` rather than `C.GoBytes` ([ADR-0008](../0008-security-trust-boundaries.md)), and verify cgo-boundary changes with both `-race` and `GOEXPERIMENT=cgocheck2`.
- Isolate platform-specific C library hazards cleanly behind OS-guarded C wrappers rather than weakening concurrency in Go. For example, on macOS (`__APPLE__`), serialize `iconv_open` and `iconv_close` behind a static `pthread_mutex_t` (leaving `iconv` and `iconvctl` unlocked) to avoid the macOS 14+ Citrus `libiconv` `pthread_rwlock_t` lost-wakeup deadlock triggered by Go's `SIGURG` async preemption and `SIGCHLD` signals during concurrent conversions.

## Consequences

Hot paths such as `tasks create`, `updated:` query evaluation, wide-history scans, and clean merges achieve order-of-magnitude reductions in allocations and CPU time while preserving per-operation config freshness and zero subprocess dependency on `git`.

The trade-offs are higher maintenance complexity in `internal/git` C helpers, requiring shared libgit2 1.9.x at build and runtime, and staying vigilant for cgo pointer rules and OS-specific native library bugs across Linux and macOS targets.
