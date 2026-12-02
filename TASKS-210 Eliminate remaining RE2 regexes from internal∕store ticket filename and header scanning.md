# TASKS-210: Eliminate remaining RE2 regexes from internal/store ticket filename and header scanning

Status: active

## Description

Hot scanning, numbering, archive, and history paths in `internal/store` still invoke RE2 regexes even though a zero-regex parser (`parseTicketBase`, `internal/store/task.go:562-605`, parity-tested at `internal/store/task_test.go:887-905`) and `strings.SplitSeq` header scanners (`parseTitleHeader`, `parseTopicHeader`) already exist:

- `matchTicket` (`internal/store/task.go:48-54`), `(*Session).observedNumbers` (`internal/store/number.go:147`), `indexTicketPaths` (`internal/store/archive.go:163`), and `(*TaskHistory).ticketNumber` (`internal/store/history.go:554`) still call `ticketName.FindStringSubmatch` (note: `parseTicketTopicPath` in `internal/store/topics.go` is handled separately).
- `parseStatusHeader` (`internal/store/task.go:200`) calls `statusLine.FindAllStringSubmatch(header, -1)` (allocating `[][]string` on every scanned ticket), and `parseTaskRecordHeader` (`internal/store/task.go:180-220`) traverses `header` three separate times.

## Fix Approach

- Route `matchTicket`, `indexTicketPaths`, `(*TaskHistory).ticketNumber`, and `(*Session).observedNumbers` through `parseTicketBase` (adding a small raw-digits helper where `observedNumbers` must distinguish `strconv.ErrRange` on the active prefix from retired prefixes).
- Replace `statusLine.FindAllStringSubmatch` in `parseStatusHeader` with an allocation-free `strings.SplitSeq(header, "\n")` scan matching `Status: `, and consolidate `parseTaskRecordHeader` into a single pass over `header` lines extracting title, status, and topic together.
- Verify existing regex parity tests in `internal/store/task_test.go` and numbering overflow tests in `internal/store/` continue to pass unchanged; remove unused compiled regexes if no production callers remain (keeping parity test references in `*_test.go` as needed).

## Verification

- Run `go test -race ./internal/store`.
- Run `bin/vet` and `bin/check-format`.
