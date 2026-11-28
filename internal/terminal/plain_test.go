package terminal

import (
	"testing"
	"unicode"
)

func TestPlain(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name  string
		input string
		want  string
	}{
		{
			name:  "plain text preserves newlines and tabs",
			input: "hello\tworld\nsecond line",
			want:  "hello\tworld\nsecond line",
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
