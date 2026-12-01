package terminal

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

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
		testutil.AssertOSC7501States(t, buf.String(), "working", "done")
	})

	t.Run("ClearIfActive clears active working state", func(t *testing.T) {
		t.Parallel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.ClearIfActive()
		s.ClearIfActive() // second call is a no-op
		testutil.AssertOSC7501States(t, buf.String(), "working", "clear")
	})

	t.Run("Finish emits error on non-cancellation error", func(t *testing.T) {
		t.Parallel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.Finish(context.Background(), errors.New("boom"))
		testutil.AssertOSC7501States(t, buf.String(), "working", "error")
	})

	t.Run("Finish emits clear when context is cancelled", func(t *testing.T) {
		t.Parallel()
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		var buf bytes.Buffer
		s := &ProgramStatus{out: &buf, id: "tasks/0123456789abcdef0123456789abcdef", enabled: true}
		s.Working()
		s.Finish(ctx, context.Canceled)
		testutil.AssertOSC7501States(t, buf.String(), "working", "clear")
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

	t.Run("disabled for nil writer", func(t *testing.T) {
		t.Parallel()
		s := NewProgramStatus(nil, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s.Working()
		s.Finish(context.Background(), nil)
		s.ClearIfActive()
	})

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

	t.Run("disabled for non-terminal file descriptor", func(t *testing.T) {
		t.Parallel()
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = r.Close() })
		s := NewProgramStatus(w, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s.Working()
		s.Finish(context.Background(), nil)
		if err := w.Close(); err != nil {
			t.Fatal(err)
		}
		got, err := io.ReadAll(r)
		if err != nil {
			t.Fatal(err)
		}
		if len(got) != 0 {
			t.Fatalf("expected no output for non-terminal pipe fd, got %q", string(got))
		}
	})

	t.Run("disabled without TMUX", func(t *testing.T) {
		t.Parallel()
		out, readOut := testutil.CapturePTY(t, 80)
		s := NewProgramStatus(out, "", "xterm-256color")
		s.Working()
		s.Finish(context.Background(), nil)
		testutil.AssertOSC7501States(t, readOut())
	})

	t.Run("disabled for dumb TERM", func(t *testing.T) {
		t.Parallel()
		out, readOut := testutil.CapturePTY(t, 80)
		s := NewProgramStatus(out, "/tmp/tmux-1000/default,123,0", "dumb")
		s.Working()
		s.Finish(context.Background(), nil)
		testutil.AssertOSC7501States(t, readOut())
	})

	t.Run("enabled with empty TERM inside tmux", func(t *testing.T) {
		t.Parallel()
		out, readOut := testutil.CapturePTY(t, 80)
		s := NewProgramStatus(out, "/tmp/tmux-1000/default,123,0", "")
		s.Working()
		s.Finish(context.Background(), nil)
		testutil.AssertOSC7501States(t, readOut(), "working", "done")
	})

	t.Run("enabled on PTY inside tmux with distinct ids", func(t *testing.T) {
		t.Parallel()
		out1, readOut1 := testutil.CapturePTY(t, 80)
		s1 := NewProgramStatus(out1, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s1.Working()
		s1.Finish(context.Background(), nil)
		got1 := readOut1()
		testutil.AssertOSC7501States(t, got1, "working", "done")

		out2, readOut2 := testutil.CapturePTY(t, 80)
		s2 := NewProgramStatus(out2, "/tmp/tmux-1000/default,123,0", "tmux-256color")
		s2.Working()
		s2.Finish(context.Background(), nil)
		got2 := readOut2()
		testutil.AssertOSC7501States(t, got2, "working", "done")

		id1 := testutil.ParseTmuxOSC7501(t, got1)[0].ID
		id2 := testutil.ParseTmuxOSC7501(t, got2)[0].ID
		if id1 == id2 {
			t.Fatalf("expected distinct OSC 7501 ids, both were %q", id1)
		}
	})
}
