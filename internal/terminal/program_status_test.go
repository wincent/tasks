package terminal

import (
	"bytes"
	"context"
	"errors"
	"regexp"
	"slices"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

var (
	tmuxOSC7501Pattern = regexp.MustCompile(`\x1bPtmux;\x1b\x1b\]7501;([^\x1b]+)\x1b\x1b\\\x1b\\`)
	osc7501IDPattern   = regexp.MustCompile(`^tasks/[0-9a-f]{32}$`)
)

type osc7501Record struct {
	state string
	id    string
	app   string
}

func parseTmuxOSC7501(t *testing.T, raw string) []osc7501Record {
	t.Helper()
	matches := tmuxOSC7501Pattern.FindAllStringSubmatch(raw, -1)
	var records []osc7501Record
	for _, match := range matches {
		fields := map[string]string{}
		for _, pair := range strings.Split(match[1], ":") {
			k, v, ok := strings.Cut(pair, "=")
			if !ok {
				t.Fatalf("malformed OSC 7501 field %q in %q", pair, match[0])
			}
			fields[k] = v
		}
		if len(fields) != 3 {
			t.Fatalf("unexpected OSC 7501 fields %v in %q", fields, match[0])
		}
		rec := osc7501Record{
			state: fields["state"],
			id:    fields["id"],
			app:   fields["app"],
		}
		if !osc7501IDPattern.MatchString(rec.id) {
			t.Fatalf("unexpected OSC 7501 id %q in %q", rec.id, match[0])
		}
		if rec.app != "tasks" {
			t.Fatalf("unexpected OSC 7501 app %q in %q", rec.app, match[0])
		}
		records = append(records, rec)
	}
	return records
}

func assertOSC7501States(t *testing.T, raw string, want ...string) {
	t.Helper()
	records := parseTmuxOSC7501(t, raw)
	var got []string
	var id string
	for i, rec := range records {
		got = append(got, rec.state)
		if i == 0 {
			id = rec.id
		} else if rec.id != id {
			t.Fatalf("OSC 7501 id changed mid-run: %q -> %q (%+v)", id, rec.id, records)
		}
	}
	if !slices.Equal(got, want) {
		t.Fatalf("OSC 7501 states = %q, want %q\nraw output: %q", got, want, raw)
	}
	stripped := tmuxOSC7501Pattern.ReplaceAllString(raw, "")
	if strings.Contains(stripped, "7501;") {
		t.Fatalf("found unparsed OSC 7501 sequence in %q", stripped)
	}
}

type failingWriter struct{}

func (failingWriter) Write([]byte) (int, error) {
	return 0, errors.New("write failed")
}

func TestProgramStatusHelpers(t *testing.T) {
	t.Parallel()

	t.Run("deduplicates identical state writes", func(t *testing.T) {
		t.Parallel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.Working()
		s.Finish(context.Background(), nil)
		s.ClearIfActive() // no-op after Finish
		assertOSC7501States(t, buf.String(), "working", "done")
	})

	t.Run("ClearIfActive clears active working state", func(t *testing.T) {
		t.Parallel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.ClearIfActive()
		s.ClearIfActive() // second call is a no-op
		assertOSC7501States(t, buf.String(), "working", "clear")
	})

	t.Run("Finish emits error on non-cancellation error", func(t *testing.T) {
		t.Parallel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.Finish(context.Background(), errors.New("boom"))
		assertOSC7501States(t, buf.String(), "working", "error")
	})

	t.Run("Finish emits clear when context is cancelled", func(t *testing.T) {
		t.Parallel()
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.Finish(ctx, context.Canceled)
		assertOSC7501States(t, buf.String(), "working", "clear")
	})

	t.Run("write errors are ignored", func(t *testing.T) {
		t.Parallel()
		s := &ProgramStatus{out: failingWriter{}, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.Finish(context.Background(), errors.New("boom"))
		if s.last != "" {
			t.Fatalf("last = %q, want empty after failed writes", s.last)
		}
	})

	t.Run("nil receiver is safe", func(t *testing.T) {
		t.Parallel()
		var s *ProgramStatus
		s.Working()
		s.Finish(context.Background(), nil)
		s.ClearIfActive()
	})
}

func TestNewProgramStatusGating(t *testing.T) {
	t.Parallel()

	t.Run("disabled for non-terminal writer", func(t *testing.T) {
		t.Parallel()
		var buf bytes.Buffer
		s := NewProgramStatus(&buf, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s.Working()
		s.Finish(context.Background(), nil)
		if buf.Len() != 0 {
			t.Fatalf("expected no output for non-terminal writer, got %q", buf.String())
		}
	})

	t.Run("disabled without TMUX", func(t *testing.T) {
		t.Parallel()
		out, readOut := testutil.CapturePTY(t, 80)
		s := NewProgramStatus(out, "", "xterm-256color")
		s.Working()
		s.Finish(context.Background(), nil)
		assertOSC7501States(t, readOut())
	})

	t.Run("disabled for dumb TERM", func(t *testing.T) {
		t.Parallel()
		out, readOut := testutil.CapturePTY(t, 80)
		s := NewProgramStatus(out, "/tmp/tmux-1000/default,123,0", "dumb")
		s.Working()
		s.Finish(context.Background(), nil)
		assertOSC7501States(t, readOut())
	})

	t.Run("enabled on PTY inside tmux with distinct ids", func(t *testing.T) {
		t.Parallel()
		out1, readOut1 := testutil.CapturePTY(t, 80)
		s1 := NewProgramStatus(out1, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s1.Working()
		s1.Finish(context.Background(), nil)
		got1 := readOut1()
		assertOSC7501States(t, got1, "working", "done")

		out2, readOut2 := testutil.CapturePTY(t, 80)
		s2 := NewProgramStatus(out2, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s2.Working()
		s2.Finish(context.Background(), nil)
		got2 := readOut2()
		assertOSC7501States(t, got2, "working", "done")

		id1 := parseTmuxOSC7501(t, got1)[0].id
		id2 := parseTmuxOSC7501(t, got2)[0].id
		if id1 == id2 {
			t.Fatalf("expected distinct OSC 7501 ids, both were %q", id1)
		}
	})
}
