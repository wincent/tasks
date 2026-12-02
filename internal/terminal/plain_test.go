package terminal

import (
	"strings"
	"testing"
	"unicode"
)

func TestPlain(t *testing.T) {
	t.Parallel()
	var allPrintableASCII strings.Builder
	for b := byte(0x20); b < 0x7f; b++ {
		allPrintableASCII.WriteByte(b)
	}
	allPrintableASCII.WriteString("\t\n")

	for _, tc := range []struct {
		name  string
		input string
		want  string
	}{
		{
			name:  "empty string",
			input: "",
			want:  "",
		},
		{
			name:  "all printable ascii plus tab and newline",
			input: allPrintableASCII.String(),
			want:  allPrintableASCII.String(),
		},
		{
			name:  "plain text preserves newlines and tabs",
			input: "hello\tworld\nsecond line",
			want:  "hello\tworld\nsecond line",
		},
		{
			name:  "valid utf8 preserved",
			input: "Implemented — café 日本語 ✓ 🚀\nsecond line",
			want:  "Implemented — café 日本語 ✓ 🚀\nsecond line",
		},
		{
			name:  "ascii prefix before ansi sequence",
			input: "prefix text \x1b[1;31merror\x1b[0m: plain",
			want:  "prefix text error: plain",
		},
		{
			name:  "ascii prefix before invalid utf8",
			input: "prefix text \xffsuffix",
			want:  "prefix text \ufffdsuffix",
		},
		{
			name:  "csi sgr",
			input: "\x1b[1;31merror\x1b[0m: plain",
			want:  "error: plain",
		},
		{
			name:  "osc terminated by bel",
			input: "before\x1b]52;c;ZGF0YQ==\x07after",
			want:  "beforeafter",
		},
		{
			name:  "osc terminated by st",
			input: "before\x1b]0;title\x1b\\after",
			want:  "beforeafter",
		},
		{
			name:  "osc terminated by esc esc backslash",
			input: "before\x1b]0;title\x1b\x1b\\after",
			want:  "beforeafter",
		},
		{
			name:  "osc terminated by triple esc backslash",
			input: "before\x1b]0;title\x1b\x1b\x1b\\after",
			want:  "beforeafter",
		},
		{
			name:  "dcs terminated by esc esc backslash",
			input: "before\x1bPpayload\x1b\x1b\\after",
			want:  "beforeafter",
		},
		{
			name:  "apc pm sos terminated by esc esc backslash",
			input: "a\x1b_apc\x1b\x1b\\b\x1b^pm\x1b\x1b\\c\x1bXsos\x1b\x1b\\d",
			want:  "abcd",
		},
		{
			name:  "osc esc followed by non-terminator continues string",
			input: "a\x1b]0;title\x1bxstill-osc\x1b\\b",
			want:  "ab",
		},
		{
			name:  "osc esc followed by bel terminates",
			input: "a\x1b]0;title\x1b\x07b",
			want:  "ab",
		},
		{
			name:  "tmux dcs passthrough with bel",
			input: "a\x1bPtmux;\x1b\x1b]52;c;ZGF0YQ==\x07\x1b\\b",
			want:  "ab",
		},
		{
			name:  "tmux dcs passthrough with doubled st",
			input: "a\x1bPtmux;\x1b\x1b]52;c;ZGF0YQ==\x1b\x1b\\\x1b\\b",
			want:  "ab",
		},
		{
			name:  "repeated esc before csi",
			input: "\x1b\x1b[31mred\x1b[0m",
			want:  "red",
		},
		{
			name:  "csi aborted by osc",
			input: "\x1b[31\x1b]0;evil\x07after",
			want:  "after",
		},
		{
			name:  "multiline osc spanning lines",
			input: "before\x1b]0;title\nstill-osc\x07after\nnext",
			want:  "beforeafter\nnext",
		},
		{
			name:  "multiline csi spanning lines",
			input: "before\x1b[31\n;1mred\x1b[0m\nnext",
			want:  "beforered\nnext",
		},
		{
			name:  "multiline c1 osc spanning lines",
			input: "before\u009d0;title\nstill-osc\u009cafter\nnext",
			want:  "beforeafter\nnext",
		},
		{
			name:  "multiline c1 csi spanning lines",
			input: "before\u009b31\n;1mred\u009b0m\nnext",
			want:  "beforered\nnext",
		},
		{
			name:  "esc before newline swallows newline",
			input: "before\x1b\nafter",
			want:  "beforeafter",
		},
		{
			name:  "c1 8-bit csi",
			input: "\u009b31mred\u009b0m",
			want:  "red",
		},
		{
			name:  "c1 8-bit osc terminated by c1 st",
			input: "a\u009d52;c;ZGF0YQ==\u009cb",
			want:  "ab",
		},
		{
			name:  "c1 8-bit osc terminated by 7-bit st",
			input: "a\u009d0;title\x1b\\b",
			want:  "ab",
		},
		{
			name:  "c1 8-bit osc terminated by esc esc backslash",
			input: "a\u009d0;title\x1b\x1b\\b",
			want:  "ab",
		},
		{
			name:  "c1 8-bit osc terminated by bel",
			input: "a\u009d0;title\x07b",
			want:  "ab",
		},
		{
			name:  "c1 8-bit dcs sos pm apc",
			input: "a\u0090dcs\u009cb\u0098sos\u009cc\u009epm\u009cd\u009fapc\u009ce",
			want:  "abcde",
		},
		{
			name:  "other c0 del and c1 controls stripped",
			input: "a\x00\x07\rb\x7fc\u0080\u0085\u009a\u009cd",
			want:  "abcd",
		},
		{
			name:  "unterminated sequences swallowed safely",
			input: "ok\x1b]0;unterminated",
			want:  "ok",
		},
		{
			name:  "invalid utf8 replaced safely",
			input: "a\x9b31mb",
			want:  "a\ufffd31mb",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got := Plain(tc.input)
			if got != tc.want {
				t.Fatalf("Plain(%q) = %q; want %q", tc.input, got, tc.want)
			}
			for _, r := range got {
				if r != '\n' && r != '\t' && unicode.IsControl(r) {
					t.Fatalf("Plain(%q) retained control rune %U in %q", tc.input, r, got)
				}
			}
		})
	}
}

func TestPlainSingleBytes(t *testing.T) {
	t.Parallel()
	for b := range 256 {
		in := string([]byte{byte(b)})
		got := Plain(in)
		var want string
		switch {
		case (b >= 0x20 && b < 0x7f) || b == '\n' || b == '\t':
			want = in
		case b >= 0x80:
			want = "\ufffd"
		default:
			want = ""
		}
		if got != want {
			t.Fatalf("Plain(0x%02x) = %q; want %q", b, got, want)
		}
	}
}

func TestPlainASCIIFastPathNoAllocs(t *testing.T) {
	inputs := []string{
		"",
		"TASKS-213 Add ASCII fast path to terminal.Plain",
		"hello\tworld\nsecond line\nthird line with ~!@#$%^&*()",
		strings.Repeat("pure printable ASCII line\n", 100),
	}
	for _, in := range inputs {
		if allocs := testing.AllocsPerRun(20, func() {
			if got := Plain(in); got != in {
				t.Fatalf("Plain(%q) = %q; want %q", in, got, in)
			}
		}); allocs != 0 {
			t.Fatalf("Plain(%q) allocs = %v, want 0", in, allocs)
		}
	}
}
