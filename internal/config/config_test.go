package config

import (
	"bytes"
	"errors"
	"fmt"
	"maps"
	"math"
	"net"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"unicode"
)

func boolPtr(v bool) *bool { return &v }

type errReader struct {
	data []byte
	err  error
}

func (r *errReader) Read(p []byte) (int, error) {
	n := copy(p, r.data)
	r.data = r.data[n:]
	return n, r.err
}

func TestParseValid(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name       string
		input      string
		want       map[string]string
		wantStatus *bool
	}{
		{
			name:  "empty file",
			input: "",
			want:  nil,
		},
		{
			name:  "blank and comments only",
			input: "\n  # top comment\n   \t  \n# another\n",
			want:  nil,
		},
		{
			name:  "empty models section",
			input: "models:\n",
			want:  nil,
		},
		{
			name:  "empty models section with comments",
			input: "models: # section comment\n  # nothing yet\n",
			want:  nil,
		},
		{
			name:  "empty aliases section",
			input: "models:\n  aliases:\n",
			want:  nil,
		},
		{
			name:  "empty aliases section with comments",
			input: "models:\n  aliases: # comment\n    # empty\n",
			want:  nil,
		},
		{
			name:  "empty terminal section",
			input: "terminal:\n",
			want:  nil,
		},
		{
			name:  "empty terminal section with comments",
			input: "terminal: # section comment\n  # nothing yet\n",
			want:  nil,
		},
		{
			name:       "terminal status false",
			input:      "terminal:\n  status: false\n",
			wantStatus: boolPtr(false),
		},
		{
			name:       "terminal status true with comment",
			input:      "terminal:\n  status: true # inline comment\n",
			wantStatus: boolPtr(true),
		},
		{
			name:       "terminal status truthy variants",
			input:      "terminal:\n  status: ON\n",
			wantStatus: boolPtr(true),
		},
		{
			name:       "terminal status numeric 1",
			input:      "terminal:\n  status: 1\n",
			wantStatus: boolPtr(true),
		},
		{
			name:       "terminal status numeric 0",
			input:      "terminal:\n  status: 0\n",
			wantStatus: boolPtr(false),
		},
		{
			name:       "terminal status mixed case off",
			input:      "terminal:\n  status: Off\n",
			wantStatus: boolPtr(false),
		},
		{
			name:       "terminal status mixed case true",
			input:      "terminal:\n  status: TrUe\n",
			wantStatus: boolPtr(true),
		},
		{
			name:       "terminal status quoted keys and value",
			input:      "\"terminal\":\n  'status': \"FALSE\" # disable\n",
			wantStatus: boolPtr(false),
		},
		{
			name: "models followed by terminal",
			input: strings.Join([]string{
				"models:",
				"  aliases:",
				"    sol: openai-codex/gpt-6.2-sol",
				"terminal:",
				"  status: false",
				"",
			}, "\n"),
			want: map[string]string{
				"sol": "openai-codex/gpt-6.2-sol",
			},
			wantStatus: boolPtr(false),
		},
		{
			name: "terminal followed by models with distinct indentation",
			input: strings.Join([]string{
				"terminal:",
				"    status: on",
				"models:",
				"  aliases:",
				"    fast: anthropic/claude-haiku-4-5:low",
				"",
			}, "\n"),
			want: map[string]string{
				"fast": "anthropic/claude-haiku-4-5:low",
			},
			wantStatus: boolPtr(true),
		},
		{
			name:       "empty models followed by terminal",
			input:      "models:\nterminal:\n  status: 0\n",
			wantStatus: boolPtr(false),
		},
		{
			name:       "empty aliases followed by terminal",
			input:      "models:\n  aliases:\nterminal:\n  status: 1\n",
			wantStatus: boolPtr(true),
		},
		{
			name:  "empty terminal followed by models",
			input: "terminal:\nmodels:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\n",
			want: map[string]string{
				"sol": "openai-codex/gpt-6.2-sol",
			},
		},
		{
			name: "plain aliases with colons and comments",
			input: strings.Join([]string{
				"# Model aliases",
				"models:",
				"  aliases:",
				"    sol: openai-codex/gpt-6.2-sol",
				"    fast: anthropic/claude-haiku-4-5:low # inline comment",
				"    local: ollama/llama3:8b   ",
				"    tagged: provider/model#v2 # hash without space is preserved",
				"",
			}, "\n"),
			want: map[string]string{
				"sol":    "openai-codex/gpt-6.2-sol",
				"fast":   "anthropic/claude-haiku-4-5:low",
				"local":  "ollama/llama3:8b",
				"tagged": "provider/model#v2",
			},
		},
		{
			name: "quoted keys and values preserving hashes and escapes",
			input: strings.Join([]string{
				`"models":`,
				`  'aliases':`,
				`    'single': 'openai-codex/gpt-6.2-sol # keep hash' # real comment`,
				`    "double": "provider/model:high # also keep" # real comment`,
				`    escaped-sq: 'it''s:low'`,
				`    escaped-dq: "a\"b\\c\/d\u003ahigh"`,
				`    spaced-colon :  openai-codex/gpt-6.2-sol:medium`,
			}, "\n"),
			want: map[string]string{
				"single":       "openai-codex/gpt-6.2-sol # keep hash",
				"double":       "provider/model:high # also keep",
				"escaped-sq":   "it's:low",
				"escaped-dq":   `a"b\c/d:high`,
				"spaced-colon": "openai-codex/gpt-6.2-sol:medium",
			},
		},
		{
			name:  "CRLF line endings without trailing newline",
			input: "models:\r\n  aliases:\r\n    sol: openai-codex/gpt-6.2-sol\r\n    fast: anthropic/claude-haiku-4-5:low\r\nterminal:\r\n  status: off",
			want: map[string]string{
				"sol":  "openai-codex/gpt-6.2-sol",
				"fast": "anthropic/claude-haiku-4-5:low",
			},
			wantStatus: boolPtr(false),
		},
		{
			name:  "non-2-space consistent indentation",
			input: "models:\n   aliases:\n        sol: openai-codex/gpt-6.2-sol\n        fast: anthropic/claude-haiku-4-5:low\n",
			want: map[string]string{
				"sol":  "openai-codex/gpt-6.2-sol",
				"fast": "anthropic/claude-haiku-4-5:low",
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			cfg, err := Parse([]byte(tc.input))
			if err != nil {
				t.Fatalf("Parse(%q) unexpected error: %v", tc.input, err)
			}
			if !maps.Equal(cfg.ModelAliases, tc.want) {
				t.Fatalf("aliases = %#v, want %#v", cfg.ModelAliases, tc.want)
			}
			if (cfg.TerminalStatus == nil) != (tc.wantStatus == nil) || (cfg.TerminalStatus != nil && *cfg.TerminalStatus != *tc.wantStatus) {
				t.Fatalf("TerminalStatus = %v, want %v", cfg.TerminalStatus, tc.wantStatus)
			}
		})
	}
}

func TestParseErrors(t *testing.T) {
	t.Parallel()
	type errorCase struct {
		name     string
		input    []byte
		wantLine string
		wantMsg  string
	}
	groups := []struct {
		name  string
		cases []errorCase
	}{
		{
			name: "encoding and controls",
			cases: []errorCase{
				{"invalid UTF-8 on line 1", []byte{0xff, 0xfe}, "line 1:", "invalid UTF-8"},
				{"invalid UTF-8 on line 3", []byte("models:\n  aliases:\n    sol: \xff\n"), "line 3:", "invalid UTF-8"},
				{"bare CR", []byte("models:\r  aliases:\n"), "line 1:", "control character"},
				{"NUL byte", []byte("models:\n  aliases:\n    sol: foo\x00bar\n"), "line 3:", "control character"},
				{"C1 CSI control", []byte("models:\n  aliases:\n    sol: foo\u009b31mbar\n"), "line 3:", "control character"},
				{"C1 OSC control", []byte("models:\n  aliases:\n    sol: foo\u009d0;title\u009cbar\n"), "line 3:", "control character"},
				{"C1 NEL control", []byte("models:\n  aliases:\n    sol: foo\u0085bar\n"), "line 3:", "control character"},
				{"alias key raw C1 CSI", []byte("models:\n  aliases:\n    sol\u009b31m: foo\n"), "line 3:", "control character"},
				{"alias key escaped NUL", []byte("models:\n  aliases:\n    \"sol\\0\": foo\n"), "line 3:", "unsupported control character 0x00"},
				{"alias key escaped BEL", []byte("models:\n  aliases:\n    \"sol\\a\": foo\n"), "line 3:", "unsupported control character 0x07"},
				{"alias key escaped BS", []byte("models:\n  aliases:\n    \"sol\\b\": foo\n"), "line 3:", "unsupported control character 0x08"},
				{"alias key escaped VT", []byte("models:\n  aliases:\n    \"sol\\v\": foo\n"), "line 3:", "must not contain whitespace"},
				{"alias key escaped FF", []byte("models:\n  aliases:\n    \"sol\\f\": foo\n"), "line 3:", "must not contain whitespace"},
				{"alias key escaped ESC", []byte("models:\n  aliases:\n    \"sol\\e\": foo\n"), "line 3:", "unsupported control character 0x1b"},
				{"alias key escaped hex ESC", []byte("models:\n  aliases:\n    \"sol\\x1b\": foo\n"), "line 3:", "unsupported control character 0x1b"},
				{"alias key escaped hex DEL", []byte("models:\n  aliases:\n    \"sol\\x7f\": foo\n"), "line 3:", "unsupported control character 0x7f"},
				{"alias key escaped hex C1 CSI", []byte("models:\n  aliases:\n    \"sol\\x9b31m\": foo\n"), "line 3:", "unsupported control character 0x9b"},
				{"alias key escaped u009b", []byte("models:\n  aliases:\n    \"sol\\u009b31m\": foo\n"), "line 3:", "unsupported control character 0x9b"},
				{"alias key escaped u009d", []byte("models:\n  aliases:\n    \"sol\\u009d0;title\\u009c\": foo\n"), "line 3:", "unsupported control character 0x9d"},
				{"alias key escaped U0000009b", []byte("models:\n  aliases:\n    \"sol\\U0000009b31m\": foo\n"), "line 3:", "unsupported control character 0x9b"},
				{"alias value escaped NUL", []byte("models:\n  aliases:\n    sol: \"foo\\0bar\"\n"), "line 3:", "unsupported control character 0x00"},
				{"alias value escaped BEL", []byte("models:\n  aliases:\n    sol: \"foo\\abar\"\n"), "line 3:", "unsupported control character 0x07"},
				{"alias value escaped BS", []byte("models:\n  aliases:\n    sol: \"foo\\bbar\"\n"), "line 3:", "unsupported control character 0x08"},
				{"alias value escaped TAB", []byte("models:\n  aliases:\n    sol: \"foo\\tbar\"\n"), "line 3:", "unsupported control character 0x09"},
				{"alias value raw TAB in double quotes", []byte("models:\n  aliases:\n    sol: \"foo\tbar\"\n"), "line 3:", "unsupported control character 0x09"},
				{"alias value raw TAB in single quotes", []byte("models:\n  aliases:\n    sol: 'foo\tbar'\n"), "line 3:", "unsupported control character 0x09"},
				{"alias value escaped VT", []byte("models:\n  aliases:\n    sol: \"foo\\vbar\"\n"), "line 3:", "unsupported control character 0x0b"},
				{"alias value escaped FF", []byte("models:\n  aliases:\n    sol: \"foo\\fbar\"\n"), "line 3:", "unsupported control character 0x0c"},
				{"alias value escaped ESC", []byte("models:\n  aliases:\n    sol: \"foo\\e[31mbar\"\n"), "line 3:", "unsupported control character 0x1b"},
				{"alias value escaped hex ESC", []byte("models:\n  aliases:\n    sol: \"foo\\x1b[31mbar\"\n"), "line 3:", "unsupported control character 0x1b"},
				{"alias value escaped hex DEL", []byte("models:\n  aliases:\n    sol: \"foo\\x7fbar\"\n"), "line 3:", "unsupported control character 0x7f"},
				{"alias value escaped hex C1 CSI", []byte("models:\n  aliases:\n    sol: \"foo\\x9b31mbar\"\n"), "line 3:", "unsupported control character 0x9b"},
				{"alias value escaped u009b", []byte("models:\n  aliases:\n    sol: \"foo\\u009b31mbar\"\n"), "line 3:", "unsupported control character 0x9b"},
				{"alias value escaped u009d", []byte("models:\n  aliases:\n    sol: \"foo\\u009d0;title\\u009cbar\"\n"), "line 3:", "unsupported control character 0x9d"},
				{"alias value escaped U0000009b", []byte("models:\n  aliases:\n    sol: \"foo\\U0000009b31mbar\"\n"), "line 3:", "unsupported control character 0x9b"},
			},
		},
		{
			name: "unknown and duplicate keys",
			cases: []errorCase{
				{"unknown top-level key", []byte("other:\n"), "line 1:", `unknown top-level key "other"`},
				{"unknown key under models", []byte("models:\n  default: sol\n"), "line 2:", `unknown key "default" under models`},
				{"unknown key under models after empty aliases", []byte("models:\n  aliases:\n  extra: foo\n"), "line 3:", `unknown key "extra" under models`},
				{"duplicate top-level models", []byte("models:\nmodels:\n"), "line 2:", `duplicate key "models"`},
				{"duplicate top-level models quoted", []byte("models:\n  aliases:\n    sol: a\n\"models\":\n"), "line 4:", `duplicate key "models"`},
				{"duplicate aliases under models", []byte("models:\n  aliases:\n    sol: a\n  aliases:\n"), "line 4:", `duplicate key "aliases" under models`},
				{"duplicate alias name plain", []byte("models:\n  aliases:\n    sol: a\n    sol: b\n"), "line 4:", `duplicate model alias "sol"`},
				{"duplicate alias name quoted", []byte("models:\n  aliases:\n    sol: a\n    'sol': b\n"), "line 4:", `duplicate model alias "sol"`},
				{"unknown key under terminal", []byte("terminal:\n  bell: false\n"), "line 2:", `unknown key "bell" under terminal`},
				{"duplicate top-level terminal", []byte("terminal:\nterminal:\n"), "line 2:", `duplicate key "terminal"`},
				{"duplicate top-level terminal quoted", []byte("terminal:\n  status: false\n\"terminal\":\n"), "line 3:", `duplicate key "terminal"`},
				{"duplicate status under terminal", []byte("terminal:\n  status: true\n  status: false\n"), "line 3:", `duplicate key "status" under terminal`},
				{"duplicate status under terminal quoted", []byte("terminal:\n  status: true\n  'status': false\n"), "line 3:", `duplicate key "status" under terminal`},
			},
		},
		{
			name: "models and aliases",
			cases: []errorCase{
				{"scalar value for models", []byte("models: sol\n"), "line 1:", `"models" must be a mapping`},
				{"scalar value for aliases", []byte("models:\n  aliases: sol\n"), "line 2:", `"aliases" must be a mapping`},
				{"empty alias name quoted", []byte("models:\n  aliases:\n    \"\": openai-codex/gpt-6.2-sol\n"), "line 3:", "must not be empty"},
				{"whitespace-only alias name", []byte("models:\n  aliases:\n    '   ': openai-codex/gpt-6.2-sol\n"), "line 3:", "must not be empty"},
				{"empty alias name before colon", []byte("models:\n  aliases:\n    : openai-codex/gpt-6.2-sol\n"), "line 3:", "must not be empty"},
				{"alias name with space unquoted", []byte("models:\n  aliases:\n    my sol: openai-codex/gpt-6.2-sol\n"), "line 3:", "must not contain whitespace"},
				{"alias name with tab quoted", []byte("models:\n  aliases:\n    \"my\\tsol\": openai-codex/gpt-6.2-sol\n"), "line 3:", "must not contain whitespace"},
				{"alias name with colon unquoted", []byte("models:\n  aliases:\n    sol:high: openai-codex/gpt-6.2-sol:high\n"), "line 3:", "must not contain ':'"},
				{"alias name with colon quoted", []byte("models:\n  aliases:\n    \"sol:high\": openai-codex/gpt-6.2-sol:high\n"), "line 3:", "must not contain ':'"},
				{"missing alias target value", []byte("models:\n  aliases:\n    sol:\n"), "line 3:", "requires a nonempty value"},
				{"comment-only alias target value", []byte("models:\n  aliases:\n    sol: # comment\n"), "line 3:", "requires a nonempty value"},
				{"empty quoted alias target value", []byte("models:\n  aliases:\n    sol: \"\"\n"), "line 3:", "requires a nonempty value"},
				{"whitespace-only quoted alias target value", []byte("models:\n  aliases:\n    sol: '   '\n"), "line 3:", "requires a nonempty value"},
				{"escaped newline in alias target value", []byte("models:\n  aliases:\n    sol: \"a\\nb\"\n"), "line 3:", "must be a single line"},
			},
		},
		{
			name: "terminal status",
			cases: []errorCase{
				{"scalar value for terminal", []byte("terminal: false\n"), "line 1:", `"terminal" must be a mapping`},
				{"missing terminal status value", []byte("terminal:\n  status:\n"), "line 2:", "terminal.status requires a boolean value"},
				{"comment-only terminal status value", []byte("terminal:\n  status: # comment\n"), "line 2:", "terminal.status requires a boolean value"},
				{"empty quoted terminal status value", []byte("terminal:\n  status: \"\"\n"), "line 2:", "terminal.status requires a boolean value"},
				{"whitespace-only quoted terminal status value", []byte("terminal:\n  status: '   '\n"), "line 2:", "terminal.status requires a boolean value"},
				{"unrecognized terminal status value yes", []byte("terminal:\n  status: yes\n"), "line 2:", `terminal.status: invalid boolean value "yes"`},
				{"unrecognized terminal status value 2", []byte("terminal:\n  status: 2\n"), "line 2:", `terminal.status: invalid boolean value "2"`},
				{"quoted terminal status value with spaces", []byte("terminal:\n  status: \" true \"\n"), "line 2:", `terminal.status: invalid boolean value " true "`},
				{"escaped newline in terminal status value", []byte("terminal:\n  status: \"false\\n\"\n"), "line 2:", `terminal.status: invalid boolean value "false\n"`},
			},
		},
		{
			name: "indentation",
			cases: []errorCase{
				{"tab indentation on aliases", []byte("models:\n\taliases:\n"), "line 2:", "tabs are not allowed"},
				{"mixed space and tab indentation", []byte("models:\n  aliases:\n  \tsol: foo\n"), "line 3:", "tabs are not allowed"},
				{"leading indentation at root", []byte("  models:\n"), "line 1:", "unexpected indentation"},
				{"inconsistent indentation under aliases (fewer spaces)", []byte("models:\n  aliases:\n    sol: a\n   fast: b\n"), "line 4:", "inconsistent indentation"},
				{"inconsistent indentation under aliases (more spaces)", []byte("models:\n  aliases:\n    sol: a\n      fast: b\n"), "line 4:", "inconsistent indentation"},
				{"inconsistent dedent below modelsIndent", []byte("models:\n    aliases:\n  other: x\n"), "line 3:", "inconsistent indentation"},
				{"tab indentation under terminal", []byte("terminal:\n\tstatus: false\n"), "line 2:", "tabs are not allowed"},
				{"inconsistent indentation under terminal", []byte("terminal:\n  status: false\n    nested: true\n"), "line 3:", "inconsistent indentation"},
			},
		},
		{
			name: "unsupported YAML syntax",
			cases: []errorCase{
				{"flow mapping on models", []byte("models: {}\n"), "line 1:", "flow collections are not supported"},
				{"flow sequence on aliases", []byte("models:\n  aliases: []\n"), "line 2:", "flow collections are not supported"},
				{"flow mapping at root", []byte("{models: {}}\n"), "line 1:", "flow collections are not supported"},
				{"flow sequence as alias value", []byte("models:\n  aliases:\n    sol: [a, b]\n"), "line 3:", "flow collections are not supported"},
				{"flow mapping on terminal", []byte("terminal: {}\n"), "line 1:", "flow collections are not supported"},
				{"flow sequence on terminal status", []byte("terminal:\n  status: []\n"), "line 2:", "flow collections are not supported"},
				{"sequence under aliases", []byte("models:\n  aliases:\n    - sol: a\n"), "line 3:", "sequences are not supported"},
				{"sequence under terminal", []byte("terminal:\n  - status: false\n"), "line 2:", "sequences are not supported"},
				{"block scalar literal", []byte("models:\n  aliases:\n    sol: |\n      openai-codex/gpt-6.2-sol\n"), "line 3:", "multiline scalars are not supported"},
				{"block scalar folded", []byte("models:\n  aliases:\n    sol: >-\n      openai-codex/gpt-6.2-sol\n"), "line 3:", "multiline scalars are not supported"},
				{"multiline double-quoted scalar", []byte("models:\n  aliases:\n    sol: \"openai-codex/\n      gpt-6.2-sol\"\n"), "line 3:", "unterminated double-quoted scalar"},
				{"multiline single-quoted scalar", []byte("models:\n  aliases:\n    sol: 'openai-codex/\n      gpt-6.2-sol'\n"), "line 3:", "unterminated single-quoted scalar"},
				{"multiline plain continuation", []byte("models:\n  aliases:\n    sol: openai-codex/\n      gpt-6.2-sol\n"), "line 4:", "expected mapping entry"},
				{"anchor on value", []byte("models:\n  aliases:\n    sol: &base openai-codex/gpt-6.2-sol\n"), "line 3:", "anchors and aliases are not supported"},
				{"alias reference on value", []byte("models:\n  aliases:\n    fast: *base\n"), "line 3:", "anchors and aliases are not supported"},
				{"tag on value", []byte("models:\n  aliases:\n    sol: !!str openai-codex/gpt-6.2-sol\n"), "line 3:", "tags are not supported"},
				{"document marker", []byte("---\nmodels:\n"), "line 1:", "document markers are not supported"},
				{"YAML directive", []byte("%YAML 1.2\nmodels:\n"), "line 1:", "YAML directives are not supported"},
				{"explicit mapping key", []byte("? models\n"), "line 1:", "explicit mapping keys are not supported"},
				{"trailing characters after quoted scalar", []byte("models:\n  aliases:\n    sol: \"foo\"bar\n"), "line 3:", "unexpected trailing characters"},
				{"hash without whitespace after quoted scalar", []byte("models:\n  aliases:\n    sol: 'foo'#comment\n"), "line 3:", "unexpected trailing characters"},
				{"inline mapping colon in plain value", []byte("models:\n  aliases:\n    sol: foo: bar\n"), "line 3:", "unexpected ':'"},
				{"trailing colon in plain value", []byte("models:\n  aliases:\n    sol: foo:\n"), "line 3:", "unexpected ':'"},
				{"missing whitespace after colon", []byte("models:#comment\n"), "line 1:", "expected mapping entry"},
				{"unsupported double-quoted escape", []byte("models:\n  aliases:\n    sol: \"foo\\qbar\"\n"), "line 3:", "unsupported escape sequence"},
			},
		},
	}

	for _, group := range groups {
		t.Run(group.name, func(t *testing.T) {
			t.Parallel()
			for _, tc := range group.cases {
				t.Run(tc.name, func(t *testing.T) {
					t.Parallel()
					_, err := Parse(tc.input)
					if err == nil {
						t.Fatalf("Parse(%q): expected error containing %q and %q, got nil", tc.input, tc.wantLine, tc.wantMsg)
					}
					msg := err.Error()
					if !strings.Contains(msg, tc.wantLine) || !strings.Contains(msg, tc.wantMsg) {
						t.Fatalf("Parse(%q): error = %q, want both %q and %q", tc.input, msg, tc.wantLine, tc.wantMsg)
					}
				})
			}
		})
	}
}

func TestResolveModel(t *testing.T) {
	t.Parallel()
	cfg := Config{
		ModelAliases: map[string]string{
			"sol":          "openai-codex/gpt-6.2-sol",
			"fast":         "anthropic/claude-haiku-4-5:low",
			"local":        "ollama/llama3:8b",
			"local-low":    "ollama/llama3:8b:low",
			"chain":        "sol",
			"level-off":    "p/m:off",
			"level-min":    "p/m:minimal",
			"level-low":    "p/m:low",
			"level-med":    "p/m:medium",
			"level-high":   "p/m:high",
			"level-xhigh":  "p/m:xhigh",
			"level-max":    "p/m:max",
			"custom-colon": "p/m:custom",
		},
	}

	cases := []struct {
		in   string
		want string
	}{
		// Exact matches
		{"sol", "openai-codex/gpt-6.2-sol"},
		{"fast", "anthropic/claude-haiku-4-5:low"},
		{"local", "ollama/llama3:8b"},
		// Single-step non-chaining
		{"chain", "sol"},
		{"chain:high", "sol:high"},
		// Append thinking level
		{"sol:high", "openai-codex/gpt-6.2-sol:high"},
		{"local:high", "ollama/llama3:8b:high"},
		{"custom-colon:high", "p/m:custom:high"},
		// Override existing Pi thinking-level suffixes
		{"fast:high", "anthropic/claude-haiku-4-5:high"},
		{"local-low:high", "ollama/llama3:8b:high"},
		{"level-off:high", "p/m:high"},
		{"level-min:high", "p/m:high"},
		{"level-low:high", "p/m:high"},
		{"level-med:high", "p/m:high"},
		{"level-high:off", "p/m:off"},
		{"level-xhigh:low", "p/m:low"},
		{"level-max:minimal", "p/m:minimal"},
		// Unmatched passthrough and edge cases
		{"openai-codex/gpt-6.2-sol:high", "openai-codex/gpt-6.2-sol:high"},
		{"unknown", "unknown"},
		{"unknown:high", "unknown:high"},
		{"sol:", "sol:"},
		{":high", ":high"},
		{"sol:a:b", "sol:a:b"},
		{"", ""},
	}

	for _, tc := range cases {
		if got := cfg.ResolveModel(tc.in); got != tc.want {
			t.Errorf("ResolveModel(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestLoadXDGAndErrors(t *testing.T) {
	t.Parallel()

	writeConfig := func(t *testing.T, path, content string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
	}

	t.Run("absolute XDG_CONFIG_HOME takes precedence over HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		xdg := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")
		writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-xdg\n")

		cfg, err := Load(xdg, home)
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.ResolveModel("sol"); got != "from-xdg" {
			t.Fatalf("ResolveModel(sol) = %q, want from-xdg", got)
		}
	})

	t.Run("absolute XDG_CONFIG_HOME missing does not fall back to HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		xdg := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")

		cfg, err := Load(xdg, home)
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.ResolveModel("sol"); got != "sol" {
			t.Fatalf("ResolveModel(sol) = %q, want sol", got)
		}
	})

	t.Run("relative XDG_CONFIG_HOME ignored and falls back to HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")

		cfg, err := Load("relative/xdg", home)
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.ResolveModel("sol"); got != "from-home" {
			t.Fatalf("ResolveModel(sol) = %q, want from-home", got)
		}
	})

	t.Run("empty XDG_CONFIG_HOME falls back to HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")

		cfg, err := Load("", home)
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.ResolveModel("sol"); got != "from-home" {
			t.Fatalf("ResolveModel(sol) = %q, want from-home", got)
		}
	})

	t.Run("missing config file treated as empty", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		cfg, err := Load("", home)
		if err != nil {
			t.Fatal(err)
		}
		if len(cfg.ModelAliases) != 0 {
			t.Fatalf("expected empty aliases, got %#v", cfg.ModelAliases)
		}
	})

	t.Run("unset HOME and unset XDG_CONFIG_HOME treated as empty", func(t *testing.T) {
		t.Parallel()
		cfg, err := Load("", "")
		if err != nil {
			t.Fatal(err)
		}
		if len(cfg.ModelAliases) != 0 {
			t.Fatalf("expected empty aliases, got %#v", cfg.ModelAliases)
		}
	})

	t.Run("config path is a directory returns error", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		dirPath := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(dirPath, 0700); err != nil {
			t.Fatal(err)
		}

		_, err := Load(xdg, "")
		if err == nil || !errors.Is(err, errNotRegularFile) || !strings.Contains(err.Error(), dirPath) {
			t.Fatalf("expected non-regular-file error referencing %s, got %v", dirPath, err)
		}
	})

	t.Run("config path is a FIFO returns error without blocking", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		fifoPath := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(fifoPath), 0700); err != nil {
			t.Fatal(err)
		}
		if err := syscall.Mkfifo(fifoPath, 0600); err != nil {
			t.Fatal(err)
		}

		_, err := Load(xdg, "")
		if err == nil || !errors.Is(err, errNotRegularFile) || !strings.Contains(err.Error(), fifoPath) {
			t.Fatalf("expected non-regular-file error referencing %s, got %v", fifoPath, err)
		}
	})

	t.Run("symlink to FIFO returns error without blocking", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		fifoTarget := filepath.Join(t.TempDir(), "config.fifo")
		if err := syscall.Mkfifo(fifoTarget, 0600); err != nil {
			t.Fatal(err)
		}
		link := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(link), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(fifoTarget, link); err != nil {
			t.Fatal(err)
		}

		_, err := Load(xdg, "")
		if err == nil || !errors.Is(err, errNotRegularFile) || !strings.Contains(err.Error(), link) {
			t.Fatalf("expected non-regular-file error referencing %s, got %v", link, err)
		}
	})

	t.Run("symlink to directory returns error", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		dirTarget := t.TempDir()
		link := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(link), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(dirTarget, link); err != nil {
			t.Fatal(err)
		}

		_, err := Load(xdg, "")
		if err == nil || !errors.Is(err, errNotRegularFile) || !strings.Contains(err.Error(), link) {
			t.Fatalf("expected non-regular-file error referencing %s, got %v", link, err)
		}
	})

	t.Run("symlink to special device returns error", func(t *testing.T) {
		t.Parallel()
		if _, err := os.Stat("/dev/zero"); err != nil {
			t.Skipf("/dev/zero unavailable: %v", err)
		}
		xdg := t.TempDir()
		link := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(link), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink("/dev/zero", link); err != nil {
			t.Fatal(err)
		}

		_, err := Load(xdg, "")
		if err == nil || !errors.Is(err, errNotRegularFile) || !strings.Contains(err.Error(), link) {
			t.Fatalf("expected non-regular-file error referencing %s, got %v", link, err)
		}
	})

	t.Run("symlink to Unix socket returns error", func(t *testing.T) {
		t.Parallel()
		sockDir, err := os.MkdirTemp("", "tasks-cfg-sock")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.RemoveAll(sockDir) })
		sockPath := filepath.Join(sockDir, "s")
		ln, err := net.Listen("unix", sockPath)
		if err != nil {
			t.Skipf("unix socket unavailable: %v", err)
		}
		t.Cleanup(func() { _ = ln.Close() })

		xdg := t.TempDir()
		link := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(link), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(sockPath, link); err != nil {
			t.Fatal(err)
		}

		_, err = Load(xdg, "")
		if err == nil || !errors.Is(err, errNotRegularFile) || !strings.Contains(err.Error(), link) {
			t.Fatalf("expected non-regular-file error referencing %s, got %v", link, err)
		}
	})

	t.Run("oversized config file returns error before parsing", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
			t.Fatal(err)
		}
		f, err := os.Create(cfgPath)
		if err != nil {
			t.Fatal(err)
		}
		if err := f.Truncate(maxConfigBytes + 1); err != nil {
			f.Close()
			t.Fatal(err)
		}
		if err := f.Close(); err != nil {
			t.Fatal(err)
		}

		_, err = Load(xdg, "")
		if err == nil || !errors.Is(err, errFileTooLarge) || !strings.Contains(err.Error(), cfgPath) {
			t.Fatalf("expected oversized error referencing %s, got %v", cfgPath, err)
		}
	})

	t.Run("config file at exact max size loads cleanly", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")
		prefix := "models:\n  aliases:\n    sol: from-max\n# "
		content := prefix + strings.Repeat("x", maxConfigBytes-len(prefix))
		writeConfig(t, cfgPath, content)

		cfg, err := Load(xdg, "")
		if err != nil {
			t.Fatalf("Load at exact maxConfigBytes failed: %v", err)
		}
		if got := cfg.ResolveModel("sol"); got != "from-max" {
			t.Fatalf("ResolveModel(sol) = %q, want from-max", got)
		}
	})

	t.Run("readBounded preallocates and rejects streams exceeding limit without reading past limit+1", func(t *testing.T) {
		t.Parallel()
		const limit = 16
		got, err := readBounded(bytes.NewReader(bytes.Repeat([]byte("a"), limit)), limit, limit)
		if err != nil || len(got) != limit || cap(got) != limit+1 {
			t.Fatalf("readBounded(exact) = (%d bytes cap %d, %v), want (%d cap %d, nil)", len(got), cap(got), err, limit, limit+1)
		}

		r := bytes.NewReader(bytes.Repeat([]byte("a"), limit*4))
		_, err = readBounded(r, limit, limit)
		if !errors.Is(err, errFileTooLarge) {
			t.Fatalf("readBounded(oversized) = %v, want errFileTooLarge", err)
		}
		if consumed := int64(limit*4) - int64(r.Len()); consumed != limit+1 {
			t.Fatalf("readBounded consumed %d bytes, want %d", consumed, limit+1)
		}
	})

	t.Run("readConfigFile preallocates from file size and readBounded handles concurrent growth and edge cases", func(t *testing.T) {
		t.Parallel()
		dir := t.TempDir()

		for _, tc := range []struct {
			name string
			size int
		}{
			{name: "empty", size: 0},
			{name: "small", size: 32},
			{name: "over-512", size: 513},
			{name: "large-4k", size: 4096},
			{name: "exact-max", size: maxConfigBytes},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				content := bytes.Repeat([]byte("#"), tc.size)
				path := filepath.Join(dir, tc.name+".yml")
				if err := os.WriteFile(path, content, 0600); err != nil {
					t.Fatal(err)
				}
				got, err := readConfigFile(path)
				if err != nil {
					t.Fatalf("readConfigFile(%s): %v", tc.name, err)
				}
				if !bytes.Equal(got, content) || cap(got) != tc.size+1 {
					t.Fatalf("readConfigFile(%s): len=%d cap=%d, want len=%d cap=%d", tc.name, len(got), cap(got), tc.size, tc.size+1)
				}
			})
		}

		// Concurrent growth after fstat: succeeds up to exact limit, rejects over limit.
		initial := bytes.Repeat([]byte("a"), 128)
		grownExact := append(append([]byte(nil), initial...), bytes.Repeat([]byte("b"), 1920)...) // 2048 bytes
		growingExact := filepath.Join(dir, "growing-exact.yml")
		if err := os.WriteFile(growingExact, initial, 0600); err != nil {
			t.Fatal(err)
		}
		fExact, err := os.OpenFile(growingExact, os.O_RDONLY|syscall.O_NONBLOCK, 0)
		if err != nil {
			t.Fatal(err)
		}
		defer fExact.Close()
		staleExact, err := fExact.Stat()
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(growingExact, grownExact, 0600); err != nil {
			t.Fatal(err)
		}
		got, err := readBounded(fExact, staleExact.Size(), int64(len(grownExact)))
		if err != nil {
			t.Fatalf("readBounded(concurrent growth exact): %v", err)
		}
		if !bytes.Equal(got, grownExact) {
			t.Fatalf("readBounded(concurrent growth exact): got len=%d, want %d", len(got), len(grownExact))
		}

		growingOver := filepath.Join(dir, "growing-over.yml")
		if err := os.WriteFile(growingOver, initial, 0600); err != nil {
			t.Fatal(err)
		}
		fOver, err := os.OpenFile(growingOver, os.O_RDONLY|syscall.O_NONBLOCK, 0)
		if err != nil {
			t.Fatal(err)
		}
		defer fOver.Close()
		staleOver, err := fOver.Stat()
		if err != nil {
			t.Fatal(err)
		}
		grownOver := append(append([]byte(nil), grownExact...), 'c') // 2049 bytes
		if err := os.WriteFile(growingOver, grownOver, 0600); err != nil {
			t.Fatal(err)
		}
		if _, err := readBounded(fOver, staleOver.Size(), int64(len(grownExact))); !errors.Is(err, errFileTooLarge) {
			t.Fatalf("readBounded(concurrent growth over) = %v, want errFileTooLarge", err)
		}

		// Capacity clamping and overflow guards.
		for _, tc := range []struct {
			name     string
			content  []byte
			sizeHint int64
			limit    int64
			wantCap  int
			wantErr  error
		}{
			{name: "empty-zero-limit", content: nil, sizeHint: 0, limit: 0, wantCap: 1},
			{name: "grew-past-zero-limit", content: []byte("x"), sizeHint: 0, limit: 0, wantErr: errFileTooLarge},
			{name: "hint-clamped-to-limit", content: bytes.Repeat([]byte("k"), 64), sizeHint: 10000, limit: 64, wantCap: 65},
			{name: "negative-hint-clamped-to-limit", content: []byte("0123456789"), sizeHint: -1, limit: 16, wantCap: 17},
			{name: "negative-hint-large-limit", content: []byte("0123456789"), sizeHint: -1, limit: 4096, wantCap: 512},
			{name: "max-int-hint-max-int64-limit", content: []byte("overflow-guard"), sizeHint: math.MaxInt, limit: math.MaxInt64, wantCap: 512},
			{name: "max-int-hint-small-limit", content: []byte("overflow-guard"), sizeHint: math.MaxInt, limit: 16, wantCap: 17},
			{name: "negative-limit", content: nil, sizeHint: 0, limit: -1, wantErr: errFileTooLarge},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				got, err := readBounded(bytes.NewReader(tc.content), tc.sizeHint, tc.limit)
				if tc.wantErr != nil {
					if !errors.Is(err, tc.wantErr) {
						t.Fatalf("readBounded(%s) = %v, want %v", tc.name, err, tc.wantErr)
					}
					return
				}
				if err != nil {
					t.Fatalf("readBounded(%s): %v", tc.name, err)
				}
				if !bytes.Equal(got, tc.content) {
					t.Fatalf("readBounded(%s): got %d bytes, want %d bytes", tc.name, len(got), len(tc.content))
				}
				if tc.wantCap > 0 && cap(got) != tc.wantCap {
					t.Fatalf("readBounded(%s): cap=%d, want %d", tc.name, cap(got), tc.wantCap)
				}
			})
		}

		readErr := errors.New("synthetic read error")
		if _, err := readBounded(&errReader{data: []byte("partial"), err: readErr}, 16, 16); !errors.Is(err, readErr) {
			t.Fatalf("readBounded(error) = %v, want %v", err, readErr)
		}
	})

	t.Run("unreadable config file returns error", func(t *testing.T) {
		t.Parallel()
		if os.Geteuid() == 0 {
			t.Skip("root can read 0000 files")
		}
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")
		writeConfig(t, cfgPath, "models:\n  aliases:\n    sol: foo\n")
		if err := os.Chmod(cfgPath, 0000); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.Chmod(cfgPath, 0600) })

		_, err := Load(xdg, "")
		if err == nil || !strings.Contains(err.Error(), cfgPath) {
			t.Fatalf("expected permission error referencing %s, got %v", cfgPath, err)
		}
	})

	t.Run("symlink to valid config file loads cleanly", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		target := filepath.Join(t.TempDir(), "dotfiles-config.yml")
		writeConfig(t, target, "models:\n  aliases:\n    sol: from-symlink\n")
		link := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(link), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(target, link); err != nil {
			t.Fatal(err)
		}

		cfg, err := Load(xdg, "")
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.ResolveModel("sol"); got != "from-symlink" {
			t.Fatalf("ResolveModel(sol) = %q, want from-symlink", got)
		}
	})
}

func TestResolveTerminalStatus(t *testing.T) {
	t.Parallel()

	t.Run("precedence and defaults", func(t *testing.T) {
		t.Parallel()
		cases := []struct {
			name string
			cfg  Config
			env  string
			want bool
		}{
			{name: "default true when both unset", cfg: Config{}, env: "", want: true},
			{name: "config false with env empty", cfg: Config{TerminalStatus: boolPtr(false)}, env: "", want: false},
			{name: "config true with env empty", cfg: Config{TerminalStatus: boolPtr(true)}, env: "", want: true},
			{name: "env 1 overrides config false", cfg: Config{TerminalStatus: boolPtr(false)}, env: "1", want: true},
			{name: "env true overrides config false", cfg: Config{TerminalStatus: boolPtr(false)}, env: "true", want: true},
			{name: "env TRUE overrides config false", cfg: Config{TerminalStatus: boolPtr(false)}, env: "TRUE", want: true},
			{name: "env On overrides config false", cfg: Config{TerminalStatus: boolPtr(false)}, env: "On", want: true},
			{name: "env 0 overrides config true", cfg: Config{TerminalStatus: boolPtr(true)}, env: "0", want: false},
			{name: "env false overrides config true", cfg: Config{TerminalStatus: boolPtr(true)}, env: "false", want: false},
			{name: "env FALSE overrides config true", cfg: Config{TerminalStatus: boolPtr(true)}, env: "FALSE", want: false},
			{name: "env Off overrides config true", cfg: Config{TerminalStatus: boolPtr(true)}, env: "Off", want: false},
			{name: "env 0 overrides default", cfg: Config{}, env: "0", want: false},
			{name: "env off overrides default", cfg: Config{}, env: "off", want: false},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				got, err := tc.cfg.ResolveTerminalStatus(tc.env)
				if err != nil {
					t.Fatalf("ResolveTerminalStatus(%q) unexpected error: %v", tc.env, err)
				}
				if got != tc.want {
					t.Fatalf("ResolveTerminalStatus(%q) = %v, want %v", tc.env, got, tc.want)
				}
			})
		}
	})

	t.Run("invalid nonempty override values return error", func(t *testing.T) {
		t.Parallel()
		for _, bad := range []string{" ", "yes", "no", "2", "flase", " true ", "false\n"} {
			t.Run(bad, func(t *testing.T) {
				t.Parallel()
				_, err := (Config{}).ResolveTerminalStatus(bad)
				if err == nil {
					t.Fatalf("ResolveTerminalStatus(%q): expected error, got nil", bad)
				}
				want := fmt.Sprintf("invalid boolean value %q (expected true, 1, on, false, 0, or off)", bad)
				if err.Error() != want {
					t.Fatalf("ResolveTerminalStatus(%q): error = %q, want %q", bad, err.Error(), want)
				}
			})
		}
	})
}

func TestFormat(t *testing.T) {
	t.Parallel()

	t.Run("empty configs format as empty string", func(t *testing.T) {
		t.Parallel()
		for _, cfg := range []Config{
			{},
			{ModelAliases: map[string]string{}},
		} {
			if got := cfg.Format(); got != "" {
				t.Fatalf("Format(%#v) = %q, want empty", cfg, got)
			}
		}
	})

	t.Run("standard aliases are sorted and plain", func(t *testing.T) {
		t.Parallel()
		cfg := Config{
			ModelAliases: map[string]string{
				"sol":    "openai-codex/gpt-6.2-sol",
				"fast":   "anthropic/claude-haiku-4-5:low",
				"local":  "ollama/llama3:8b",
				"tagged": "provider/model#v2",
			},
		}
		want := strings.Join([]string{
			"models:",
			"  aliases:",
			"    fast: anthropic/claude-haiku-4-5:low",
			"    local: ollama/llama3:8b",
			"    sol: openai-codex/gpt-6.2-sol",
			"    tagged: provider/model#v2",
			"",
		}, "\n")
		got := cfg.Format()
		if got != want {
			t.Fatalf("Format() =\n%s\nwant:\n%s", got, want)
		}
		parsed, err := Parse([]byte(got))
		if err != nil {
			t.Fatalf("round-trip parse failed: %v", err)
		}
		if !maps.Equal(parsed.ModelAliases, cfg.ModelAliases) {
			t.Fatalf("round-trip aliases = %#v, want %#v", parsed.ModelAliases, cfg.ModelAliases)
		}
	})

	t.Run("special keys and values are quoted and round-trip cleanly", func(t *testing.T) {
		t.Parallel()
		cfg := Config{
			ModelAliases: map[string]string{
				"#hash":     "provider/model # comment",
				"---":       "foo: bar",
				"...":       "foo:",
				"-":         "- item",
				"?":         "? key",
				"%pct":      ": val",
				"'quoted'":  " leading-and-trailing ",
				`"dq"`:      `a"b\c`,
				"unicode":   "provider/modèl-é",
				"plain-ish": "it's:low",
			},
		}
		got := cfg.Format()
		for _, r := range got {
			if r != '\n' && unicode.IsControl(r) {
				t.Fatalf("formatted config must not contain raw control rune %U: %q", r, got)
			}
		}
		parsed, err := Parse([]byte(got))
		if err != nil {
			t.Fatalf("round-trip parse failed for:\n%s\nerr: %v", got, err)
		}
		if !maps.Equal(parsed.ModelAliases, cfg.ModelAliases) {
			t.Fatalf("round-trip aliases = %#v, want %#v", parsed.ModelAliases, cfg.ModelAliases)
		}
	})

	t.Run("defensively escapes control characters in formatted output", func(t *testing.T) {
		t.Parallel()
		cfg := Config{
			ModelAliases: map[string]string{
				"tab": "tab\there",
				"esc": "a\x1b\"b\\c\x01\x7f",
				"c1":  "a\u0080\u0085\u009b31m\u009d0;title\u009c\u009fz",
			},
		}
		got := cfg.Format()
		for _, r := range got {
			if r != '\n' && unicode.IsControl(r) {
				t.Fatalf("formatted config must not contain raw control rune %U: %q", r, got)
			}
		}
		for _, wantLine := range []string{
			`    tab: "tab\there"`,
			`    esc: "a\e\"b\\c\x01\x7f"`,
			`    c1: "a\x80\x85\x9b31m\x9d0;title\x9c\x9fz"`,
		} {
			if !strings.Contains(got, wantLine+"\n") {
				t.Fatalf("formatted config missing %q:\n%s", wantLine, got)
			}
		}
		if _, err := Parse([]byte(got)); err == nil || !strings.Contains(err.Error(), "unsupported control character") {
			t.Fatalf("Parse(formatted control config) = %v; want unsupported control character error", err)
		}
	})

	t.Run("terminal status formats as normalized boolean and round-trips", func(t *testing.T) {
		t.Parallel()
		for _, value := range []bool{false, true} {
			cfg := Config{TerminalStatus: boolPtr(value)}
			want := "terminal:\n  status: " + map[bool]string{false: "false", true: "true"}[value] + "\n"
			got := cfg.Format()
			if got != want {
				t.Fatalf("Format(%v) = %q, want %q", value, got, want)
			}
			parsed, err := Parse([]byte(got))
			if err != nil {
				t.Fatalf("round-trip parse failed: %v", err)
			}
			if parsed.TerminalStatus == nil || *parsed.TerminalStatus != value {
				t.Fatalf("round-trip TerminalStatus = %v, want %v", parsed.TerminalStatus, value)
			}
		}
	})

	t.Run("models aliases and terminal status format together and round-trip", func(t *testing.T) {
		t.Parallel()
		cfg := Config{
			ModelAliases: map[string]string{
				"sol":  "openai-codex/gpt-6.2-sol",
				"fast": "anthropic/claude-haiku-4-5:low",
			},
			TerminalStatus: boolPtr(false),
		}
		want := strings.Join([]string{
			"models:",
			"  aliases:",
			"    fast: anthropic/claude-haiku-4-5:low",
			"    sol: openai-codex/gpt-6.2-sol",
			"terminal:",
			"  status: false",
			"",
		}, "\n")
		got := cfg.Format()
		if got != want {
			t.Fatalf("Format() =\n%s\nwant:\n%s", got, want)
		}
		parsed, err := Parse([]byte(got))
		if err != nil {
			t.Fatalf("round-trip parse failed: %v", err)
		}
		if !maps.Equal(parsed.ModelAliases, cfg.ModelAliases) || parsed.TerminalStatus == nil || *parsed.TerminalStatus != false {
			t.Fatalf("round-trip config = %#v, want %#v", parsed, cfg)
		}
	})
}
