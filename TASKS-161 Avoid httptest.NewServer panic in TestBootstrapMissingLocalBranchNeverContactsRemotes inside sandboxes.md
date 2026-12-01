# TASKS-161: Avoid httptest.NewServer panic in TestBootstrapMissingLocalBranchNeverContactsRemotes inside sandboxes

Status: merged

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 12).

### Problem

`TestBootstrapMissingLocalBranchNeverContactsRemotes` (`internal/store/bootstrap_test.go:165-171`) is the only test in the repository that binds a TCP loopback socket via `httptest.NewServer`. Inside network-restricted sandboxes that deny `bind()` (such as `nono`, which ADR-0011 explicitly targets for `tasks run` and periodic sweeps), `httptest.NewServer` panics with `listen tcp6 [::1]:0: bind: operation not permitted`, aborting the entire `internal/store` test binary before other parallel tests can finish.

### Fix Approach

- Probe `net.Listen("tcp", "127.0.0.1:0")` before constructing `httptest.NewUnstartedServer` in `TestBootstrapMissingLocalBranchNeverContactsRemotes` (`internal/store/bootstrap_test.go:165-171`).
- When `os.Getenv("CI") == ""` and `net.Listen` fails with `syscall.EPERM` or `syscall.EACCES`, skip only the HTTP-URL subcases while still running the `nil`, `/missing/repository.git`, and SSH-alias subcases. Keep failing hard if `CI` is set or if `net.Listen` fails with any other error.

### Verification

- `go test -race ./internal/store -run 'TestBootstrapMissingLocalBranchNeverContactsRemotes'`
- `go test -race ./internal/store`
