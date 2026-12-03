package terminal

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"io"
	"strings"
)

type programStatusState string

const (
	programStatusWorking programStatusState = "working"
	programStatusDone    programStatusState = "done"
	programStatusError   programStatusState = "error"
	programStatusClear   programStatusState = "clear"
)

// ProgramStatus emits OSC 7501 program status escape sequences wrapped in tmux
// DCS passthrough when running on an interactive terminal inside tmux.
type ProgramStatus struct {
	out     io.Writer
	id      string
	enabled bool
	active  bool
	last    string
}

// NewProgramStatus returns an emitter for out when out is an interactive
// terminal running inside tmux with a non-dumb TERM. Otherwise it returns a
// disabled emitter whose methods are no-ops.
func NewProgramStatus(out io.Writer, tmux, term string) *ProgramStatus {
	if !IsTerminal(out) || tmux == "" || term == "dumb" {
		return &ProgramStatus{}
	}
	var token [16]byte
	_, _ = rand.Read(token[:])
	return &ProgramStatus{
		out:     out,
		id:      "tasks/" + hex.EncodeToString(token[:]),
		enabled: true,
	}
}

// Working marks the operation as in progress.
func (s *ProgramStatus) Working() {
	if s == nil || !s.enabled {
		return
	}
	s.active = true
	s.write(programStatusWorking)
}

// Done marks the operation as completed successfully.
func (s *ProgramStatus) Done() {
	if s == nil || !s.enabled {
		return
	}
	s.active = false
	s.write(programStatusDone)
}

// Error marks the operation as failed.
func (s *ProgramStatus) Error() {
	if s == nil || !s.enabled {
		return
	}
	s.active = false
	s.write(programStatusError)
}

// Clear removes any previously emitted status record. It is a no-op if no
// status has been emitted yet or if the record is already cleared.
func (s *ProgramStatus) Clear() {
	if s == nil || !s.enabled {
		return
	}
	s.active = false
	if s.last == "" {
		return
	}
	s.write(programStatusClear)
}

// Finish transitions an active status to done, clear (when ctx is cancelled),
// or error depending on err and ctx.
func (s *ProgramStatus) Finish(ctx context.Context, err error) {
	if s == nil || !s.active {
		return
	}
	s.active = false
	switch {
	case err == nil:
		s.write(programStatusDone)
	case ctx.Err() != nil:
		s.write(programStatusClear)
	default:
		s.write(programStatusError)
	}
}

// ClearIfActive removes an in-flight working record if unwinding unexpectedly
// before Finish runs.
func (s *ProgramStatus) ClearIfActive() {
	if s == nil || !s.active {
		return
	}
	s.active = false
	s.write(programStatusClear)
}

func (s *ProgramStatus) write(state programStatusState) {
	if s == nil || !s.enabled {
		return
	}
	report := "\x1b]7501;state=" + string(state) + ":id=" + s.id + ":app=tasks\x1b\\"
	if report == s.last {
		return
	}
	sequence := "\x1bPtmux;" + strings.ReplaceAll(report, "\x1b", "\x1b\x1b") + "\x1b\\"
	if _, err := io.WriteString(s.out, sequence); err == nil {
		s.last = report
	}
}
