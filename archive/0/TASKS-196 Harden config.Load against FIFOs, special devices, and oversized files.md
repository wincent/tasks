# TASKS-196: Harden config.Load against FIFOs, special devices, and oversized files

Status: merged

## Description

`config.Load` (`internal/config/config.go:39-55`, called via `loadUserConfig` in `internal/cli/config.go:16-25`) reads `$XDG_CONFIG_HOME/tasks/config.yml` (or `~/.config/tasks/config.yml`) with plain `os.ReadFile(path)`. Without `O_NONBLOCK`, an `fstat` regular-file check, or a read size bound, a FIFO causes `tasks config`, `tasks run`, `tasks go`, and `tasks pi` to hang indefinitely, and a special device such as `/dev/zero` or an oversized file can exhaust memory.

Additionally, `docs/adrs/0007-two-tier-configuration-model.md` currently states that both `.tasks.yml` and `config.yml` reject symlinks, whereas `internal/config/config_test.go:582` intentionally asserts that a dotfile symlink to a valid `config.yml` loads cleanly (matching `internal/git`'s `openConfigurationFile(path, false)` semantics for XDG/global Git config).

## Fix Approach

- In `internal/config/config.go` (`Load`), open the target file once with `os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)` (preserving dotfile symlink resolution to a regular file, while handling `os.ErrNotExist` cleanly).
- Immediately call `file.Stat()` on the opened descriptor and reject non-regular files (FIFOs, directories, sockets, devices) with a clear error referencing the path.
- Read through `io.LimitReader(file, maxConfigBytes+1)` (for example, `maxConfigBytes = 1 << 20`, 1 MiB) and reject oversized files explicitly before YAML parsing.
- Update `docs/adrs/0007-two-tier-configuration-model.md` to clarify that `.tasks.yml` rejects symlinks while user-level XDG `config.yml` follows symlinks to regular files and rejects non-regular targets (FIFOs, directories, devices).
- Add unit tests in `internal/config/config_test.go` covering FIFOs, directories, oversized files, and keeping the existing valid-symlink test passing.

## Verification

- Run `go test -race ./internal/config ./internal/cli -run 'Test.*Config'`.
- Run `bin/vet` and `bin/check-format`.
