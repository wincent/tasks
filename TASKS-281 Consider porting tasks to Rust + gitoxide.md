# TASKS-281: Consider porting tasks to Rust + gitoxide

Status: open

## Description

**Status note: This is not a committed plan.** This task captures the option of rewriting `tasks` in Rust using `gitoxide` (`gix`), records the concrete tradeoffs against the current Go + cgo + libgit2 codebase, and outlines a low-cost spike to run before making any go/no-go decision.

### Context

`internal/git` currently accounts for ~15.4k lines of production code and ~22.2k lines of tests (more than half of the ~28.8k non-test / ~56.4k test LOC repository), with 29 cgo files dynamically linked against shared libgit2 1.9.x. A Rust + `gitoxide` port directly targets this layer, but it also cuts against several existing project invariants.

### Potential benefits

- **Self-contained single-binary distribution:** Eliminates the runtime shared libgit2 1.9.x requirement (even for prebuilt GitHub release archives) as well as build-time C compiler, `pkg-config`, and libgit2 1.9.x header prerequisites, simplifying installation and cross-compilation.
- **Removing the cgo and C hot-path layer (`docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`):** Removes packed byte slabs across cgo (`task_write_tree`, `task_history_paths`, `task_sparse_walk`), manual `git_*_free` discipline, `copyNativeBytes` bounds guards, `GOEXPERIMENT=cgocheck2` checks, and Go-runtime-vs-C-library signal hazards such as serializing `iconv_open` on macOS to prevent Go's `SIGURG` async preemption from deadlocking Citrus `libiconv`. Tight ODB, tree, index, and revwalk loops become ordinary in-process Rust with no FFI boundary.
- **Native support for Git features libgit2 lacks or constrains:** Large portions of `internal/git` exist to work around libgit2 gaps — notably `working-tree-encoding` (`internal/git/encoding.go`, ~1,460 LOC), sparse checkout (`internal/git/sparse.go` and `sparse_*.go`, ~1,650 LOC), and config overlays (`internal/git/config_environment.go`, ~1,220 LOC). `gix` provides first-class crates for sparse checkout, `gix-filter` / `working-tree-encoding`, `gix-config` (with `gix-sec` trust levels), `gix-merge`, and modern Git formats such as SHA-256 (currently rejected in `internal/git/native.go`) and reftable.

### Tradeoffs and risks

- **Direct collision with `docs/adrs/0005-minimize-dependency-footprint.md`:** Today `go.mod` has 1 direct dependency (`github.com/rivo/uniseg`, zero transitives) plus system-packaged libgit2. Adopting `gix` pulls in 30+ `gix-*` workspace crates and typically 100+ transitive crates, plus extra crates for capabilities Go's standard library provides out of the box (CLI/JSON/time/Unicode/PTY). Pursuing this would require explicitly revisiting ADR-0005 and accepting ownership of auditing and updating a large statically linked crate graph.
- **Pre-1.0 `gix` churn and static-linking security maintenance:** `gix` ships frequent breaking 0.x releases across its sub-crates and has had real security advisories (e.g., worktree checkout symlink traversal, submodule validation, pack allocation DoS). With static linking, every upstream `gix` security fix requires absorbing breaking API changes and cutting a new `tasks` release, whereas libgit2 1.9.x has a stable ABI and receives out-of-band OS/Homebrew patches.
- **Security and policy wrappers do not disappear:** Much of `internal/git` is fail-closed policy from `docs/adrs/0008-security-trust-boundaries.md` rather than libgit2 boilerplate — pre-open repository ownership validation, config include masking and parser error redaction, merge-driver safety and ODB quarantine (`internal/git/merge_driver_safety.go`, `internal/git/operation_safety.go`), `O_NOFOLLOW | O_NONBLOCK` regular-file primitives, and external commit signing (`gpg`/`ssh-keygen`). Every one of those invariants would need to be re-audited against `gix` and re-wrapped where `gix` differs.
- **Rewrite cost and regression risk:** The codebase has ~85k LOC total with a 2:1 test-to-code ratio (~56.4k lines of tests) encoding hard-won edge cases across merge concurrency (`docs/adrs/0009-task-destinations-and-merge-concurrency.md`), crash durability (`docs/adrs/0010-crash-safety-and-batched-durability.md`), sparse transitions, PTY/terminal sanitization, and OS denial tests. Rewriting risks spending substantial effort merely regaining parity while introducing subtle regressions.
- **Build and iteration speed:** Clean builds and link times for a `gix`-backed Rust binary will be noticeably slower than Go (even with cgo).

### Decision criteria

- **Favors porting** if eliminating the libgit2 1.9.x runtime dependency for single-binary distribution or unlocking modern Git formats/features (SHA-256, reftable, native sparse checkout) becomes a top priority, and revising ADR-0005 to accept a large Cargo dependency tree and pre-1.0 `gix` churn is acceptable.
- **Favors staying on Go + libgit2** if the existing Git layer remains stable, preserving the tiny auditable dependency footprint of ADR-0005 stays a priority, and effort is better spent on `tasks` features than re-earning parity across ~56k lines of tests.

### Suggested first step if revisited

Do not commit to a full rewrite upfront. Run a bounded prototype porting only the three hardest `internal/git` slices — sparse-aware in-memory merge (`sparse_merge`), linked worktree creation/checkout (`worktrees`), and fail-closed repository/config discovery (`discovery_policy` + `config_environment`) — to `gix`, exercise them against the nastiest existing `internal/git/*_test.go` edge cases, and measure actual code reduction, `cargo tree` footprint, and compile/link times. Only after that spike decide whether to update ADRs (ADR-0005, ADR-0008, ADR-0012) and proceed with a full port or close this task.
