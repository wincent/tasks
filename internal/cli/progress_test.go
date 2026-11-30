package cli

import (
	"bytes"
	"fmt"
	"io"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestPiProgressAttentionPresentation(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name, term, noColor string
		tty, styled         bool
	}{
		{"terminal", "xterm", "", true, true},
		{"redirected", "xterm", "", false, false},
		{"no color", "xterm", "1", true, false},
		{"dumb terminal", "dumb", "", true, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			var buffer bytes.Buffer
			progress := piProgress{out: &buffer, env: []string{"TERM=" + tc.term, "NO_COLOR=" + tc.noColor}}
			readOutput := buffer.String
			if tc.tty {
				progress.out, readOutput = testutil.CapturePTY(t, 0)
			}

			const ordinary = "Quoted Needs attention: in an ordinary summary."
			const attention = "Needs attention:\tA question.\n\nDetails."
			for _, summary := range []string{ordinary, attention} {
				if _, err := fmt.Fprintf(&progress, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":%q}]}}`+"\n", summary); err != nil {
					t.Fatal(err)
				}
				if progress.summary != summary {
					t.Fatalf("recorded summary = %q, want %q", progress.summary, summary)
				}
			}
			want := ordinary + "\n" + attention + "\n"
			if tc.styled {
				want = ordinary + "\n\x1b[1;4mNeeds attention:\x1b[0m\tA question.\n\nDetails.\n"
			}
			if got := readOutput(); got != want {
				t.Errorf("progress output = %q, want %q", got, want)
			}
		})
	}
}

func TestPiProgressSkipsUnmarshalingStreamingDeltas(t *testing.T) {
	t.Parallel()
	var out bytes.Buffer
	p := piProgress{out: &out}

	// Stream many message_update and tool_execution_update deltas, plus one of
	// each handled event type (including a false-positive substring inside a
	// delta payload that still unmarshals cleanly and is ignored).
	for range 50 {
		if _, err := fmt.Fprintln(&p, `{"type":"message_update","message":{"role":"assistant","content":[{"type":"text","text":"streaming delta payload"}]}}`); err != nil {
			t.Fatal(err)
		}
		if _, err := fmt.Fprintln(&p, `{"type":"tool_execution_update","toolName":"bash","partialResult":"running..."}`); err != nil {
			t.Fatal(err)
		}
	}
	if p.unmarshals != 0 {
		t.Fatalf("unmarshals for streaming deltas = %d, want 0", p.unmarshals)
	}

	// False positive in another field still decodes cleanly and produces no output.
	if _, err := fmt.Fprintln(&p, `{"type":"message_update","other":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"streaming"}]}}`); err != nil {
		t.Fatal(err)
	}
	if out.Len() != 0 || p.summary != "" {
		t.Fatalf("false positive delta produced output=%q summary=%q", out.String(), p.summary)
	}

	// Handled events still work across both single-chunk and split writes.
	if _, err := fmt.Fprintln(&p, `{"type":"tool_execution_start","toolName":"bash"}`); err != nil {
		t.Fatal(err)
	}
	if _, err := fmt.Fprintln(&p, `{"type":"tool_execution_end","toolName":"bash","isError":true}`); err != nil {
		t.Fatal(err)
	}
	final := `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"All done."}]}}` + "\n"
	if _, err := p.Write([]byte(final[:20])); err != nil {
		t.Fatal(err)
	}
	if _, err := p.Write([]byte(final[20:])); err != nil {
		t.Fatal(err)
	}
	want := "Running bash...\nbash reported an error (see `tasks tail`).\nAll done.\n"
	if out.String() != want {
		t.Fatalf("output = %q, want %q", out.String(), want)
	}
	if p.summary != "All done." {
		t.Fatalf("summary = %q, want %q", p.summary, "All done.")
	}
	// 1 false positive + 3 real events = 4 unmarshals out of 104 lines.
	if p.unmarshals != 4 {
		t.Fatalf("unmarshals = %d, want 4", p.unmarshals)
	}
}

func BenchmarkPiProgressStreamingDeltas(b *testing.B) {
	delta := []byte(`{"type":"message_update","message":{"role":"assistant","content":[{"type":"text","text":"` + strings.Repeat("token ", 500) + `"}]}}` + "\n")
	p := piProgress{out: io.Discard}
	b.ReportAllocs()
	b.ResetTimer()
	for b.Loop() {
		if _, err := p.Write(delta); err != nil {
			b.Fatal(err)
		}
	}
}
