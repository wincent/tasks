# TASKS-295: Remove dead TicketSnapshot.ReadForDisplay and ReadWorking in internal/store

Status: merged

## Description

Remove dead exported `TicketSnapshot` methods and simplify now-constant parameters on `(*TicketSnapshot).read`, identified in the dead-code audit (`TASKS-287`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

- `(*store.TicketSnapshot).ReadForDisplay` (`internal/store/task.go:848-850`) and `(*store.TicketSnapshot).ReadWorking` (`internal/store/task.go:854-856`) have zero production callers across the repository (`internal/store/archive_batch.go:55, 100` and `internal/store/rename.go:46` call unexported `snap.readWorking` directly; `internal/cli/command_cleanup.go:573` calls `TicketSnapshot.Read`).
- Each method is called only once in the parity test at `internal/store/task_test.go:1209` and `1215`.
- Without `ReadForDisplay`, the internal `(*TicketSnapshot).read(prefix, number, includeArchived, forDisplay)` helper (`internal/store/task.go:858`) is always invoked with constant `includeArchived = true` and `forDisplay = false`.

## Fix Approach

- Remove `(*TicketSnapshot).ReadForDisplay` and `(*TicketSnapshot).ReadWorking` from `internal/store/task.go`.
- Simplify the now-constant `includeArchived` and `forDisplay` parameters on `(*TicketSnapshot).read` (`internal/store/task.go:858`) and update its internal callers (`internal/store/archive.go:92, 177`, `internal/store/task.go:843, 890`, and `internal/store/archive_optimization_test.go:166, 201, 214, 503`).
- Update `internal/store/task_test.go:1208-1218` to remove the dead method calls while retaining parity coverage against `snap.readWorking` directly.

## Verification

- `go test -count=1 ./internal/store`
- `bin/test`, `bin/vet`, `bin/check-format`
