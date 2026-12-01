# TASKS-151: Load sparsePolicy and refresh the index once per Repository.Checkout

Status: active

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 8).

### Problem

A single `Repository.Checkout(base, target)` call (`internal/git/merge.go:181-205`) invokes `validateCheckoutOperation` (`internal/git/operation_safety.go:181-225`) and then `checkoutPreservingSparse` (`internal/git/sparse.go:870-908`). Along that single locked call path:

- `readSparsePolicy(repo)` (`internal/git/sparse.go:392`) runs 4 separate times (`sparse.go:481`, `sparse.go:444`, `operation_safety.go:189`, `sparse.go:871`), re-reading `<gitdir>/info/sparse-checkout` from disk and recompiling every sparse regex via `parseSparsePatterns` each time when `core.sparseCheckout=true`.
- `git_index_read(index, 1)` runs up to 3 times (`sparse.go:493`, `sparse.go:453`, `sparse.go:880`).

### Fix Approach

- Read `sparsePolicy` and refresh the `*C.git_index` once at the top of `Repository.Checkout` (`internal/git/merge.go:181-205`) under the repository lock.
- Thread `(policy, current)` into `validateCheckoutOperation` (`internal/git/operation_safety.go`), `sparseCheckoutPaths`, `sparseOperationPaths`, and `checkoutPreservingSparse` (`internal/git/sparse.go`) so the policy and index are parsed/refreshed once per checkout while keeping standalone callers unchanged (or sharing small wrappers).

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Sparse|Test.*Checkout|Test.*Merge|Test.*OperationSafety'`
