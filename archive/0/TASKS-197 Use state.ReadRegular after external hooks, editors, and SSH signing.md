# TASKS-197: Use state.ReadRegular after external hooks, editors, and SSH signing

Status: merged

## Description

Four call sites read files back with plain `os.ReadFile` immediately after invoking external processes, bypassing ADR-0008's single-open `O_NOFOLLOW | O_NONBLOCK` regular-file guarantee:

- `internal/cli/merge.go:436-447` (`buildMerge`) reads `MERGE_MSG` after `prepare-commit-msg` and `commit-msg` hooks while holding `merge.lock` and the task lock.
- `internal/cli/editor.go:149-155` (`editorBody`) and `internal/cli/editor.go:213-219` (`editTask`) read temporary draft files after the external editor exits.
- `internal/adapters/signing/signing.go:235-244` (`Adapter.Sign`) reads `path + ".sig"` after `ssh-keygen` runs.

If an external hook, editor, or concurrent local writer replaces one of these paths with a symlink or FIFO, `os.ReadFile` either embeds an arbitrary local file's contents into a commit message/task/signature or hangs indefinitely (while holding locks in `buildMerge`).

## Fix Approach

- Replace `os.ReadFile` with `state.ReadRegular` at `internal/cli/merge.go:447`, `internal/cli/editor.go:152`, `internal/cli/editor.go:216`, and `internal/adapters/signing/signing.go:241`.
- In `Adapter.Sign` (`internal/adapters/signing/signing.go`), ensure the signature read also fails cleanly on oversized or non-regular `.sig` files before parsing armor.
- Add targeted unit tests in `internal/cli/` and `internal/adapters/signing/` verifying that symlink or FIFO replacements at `MERGE_MSG`, editor draft files, and `.sig` outputs fail closed without blocking or following symlinks.

## Verification

- Run `go test -race ./internal/cli ./internal/adapters/signing ./internal/state`.
- Run `bin/vet` and `bin/check-format`.
