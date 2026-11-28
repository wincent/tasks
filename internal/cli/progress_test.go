package cli

import (
	"bytes"
	"fmt"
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
