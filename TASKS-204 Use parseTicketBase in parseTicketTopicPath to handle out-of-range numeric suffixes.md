# TASKS-204: Use parseTicketBase in parseTicketTopicPath to handle out-of-range numeric suffixes

Status: active

## Description

`parseTicketTopicPath` (`internal/store/topics.go:14-26`, called by `CommittedTopics` and `WorkingTopics`) matches ticket-shaped filenames with `ticketName.FindStringSubmatch` and parses the numeric suffix via `strconv.Atoi`, propagating `strconv.ErrRange` as a fatal error. By contrast, `parseTicketBase` (`internal/store/task.go:554`) treats out-of-range numbers as non-tickets (`ok = false`), and `observedNumbers` (`internal/store/number.go:154`) ignores out-of-range numbers on non-current prefixes.

As a result, any file in `refs/heads/tasks` or `tasks/` matching `PREFIX-<digits> title.md` whose digits exceed `math.MaxInt` causes `RecordedTopics()` to fail with `strconv.ErrRange`, blocking `tasks cleanup` and post-merge checkout cleanup for all tasks. Using `parseTicketBase` here also eliminates the RE2 regex call in `parseTicketTopicPath` (deduplicating the `topics.go` overlap from `TASKS-191` finding #4).

## Fix Approach

- Replace `ticketName.FindStringSubmatch` + `strconv.Atoi` in `parseTicketTopicPath` (`internal/store/topics.go:14-26`) with `parseTicketBase(filepath.Base(name))`, returning `"", false, nil` when `parseTicketBase` reports `!ok` (including `strconv.ErrRange`) and checking `inTicketLocation(name, number)`.
- Add unit tests in `internal/store/topics_test.go` verifying that committed and working-tree files with out-of-range numeric suffixes (e.g. `NOTE-99999999999999999999999 summary.md`) are ignored by `CommittedTopics`, `WorkingTopics`, and `RecordedTopics`.

## Verification

- Run `go test -race ./internal/store -run 'Test.*Topic'`.
- Run `bin/vet` and `bin/check-format`.
