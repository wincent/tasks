package cli

import (
	"bytes"
	"context"
	"maps"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"unicode"
)

func boolPtr(v bool) *bool { return &v }

func TestParseUserConfigValid(t *testing.T) {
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
			cfg, err := parseUserConfig([]byte(tc.input))
			if err != nil {
				t.Fatalf("parseUserConfig(%q) unexpected error: %v", tc.input, err)
			}
			if !maps.Equal(cfg.modelAliases, tc.want) {
				t.Fatalf("aliases = %#v, want %#v", cfg.modelAliases, tc.want)
			}
			if (cfg.terminalStatus == nil) != (tc.wantStatus == nil) || (cfg.terminalStatus != nil && *cfg.terminalStatus != *tc.wantStatus) {
				t.Fatalf("terminalStatus = %v, want %v", cfg.terminalStatus, tc.wantStatus)
			}
		})
	}
}

func TestParseUserConfigErrors(t *testing.T) {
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
					_, err := parseUserConfig(tc.input)
					if err == nil {
						t.Fatalf("parseUserConfig(%q): expected error containing %q and %q, got nil", tc.input, tc.wantLine, tc.wantMsg)
					}
					msg := err.Error()
					if !strings.Contains(msg, tc.wantLine) || !strings.Contains(msg, tc.wantMsg) {
						t.Fatalf("parseUserConfig(%q): error = %q, want both %q and %q", tc.input, msg, tc.wantLine, tc.wantMsg)
					}
				})
			}
		})
	}
}

func TestResolveModel(t *testing.T) {
	t.Parallel()
	cfg := userConfig{
		modelAliases: map[string]string{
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
		if got := cfg.resolveModel(tc.in); got != tc.want {
			t.Errorf("resolveModel(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestLoadUserConfigXDGAndErrors(t *testing.T) {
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

		cfg, err := loadUserConfig(IO{Env: []string{"HOME=" + home, "XDG_CONFIG_HOME=" + xdg}})
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.resolveModel("sol"); got != "from-xdg" {
			t.Fatalf("resolveModel(sol) = %q, want from-xdg", got)
		}
	})

	t.Run("absolute XDG_CONFIG_HOME missing does not fall back to HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		xdg := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")

		cfg, err := loadUserConfig(IO{Env: []string{"HOME=" + home, "XDG_CONFIG_HOME=" + xdg}})
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.resolveModel("sol"); got != "sol" {
			t.Fatalf("resolveModel(sol) = %q, want sol", got)
		}
	})

	t.Run("relative XDG_CONFIG_HOME ignored and falls back to HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")

		cfg, err := loadUserConfig(IO{Env: []string{"HOME=" + home, "XDG_CONFIG_HOME=relative/xdg"}})
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.resolveModel("sol"); got != "from-home" {
			t.Fatalf("resolveModel(sol) = %q, want from-home", got)
		}
	})

	t.Run("unset or empty XDG_CONFIG_HOME falls back to HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")

		for _, env := range [][]string{
			{"HOME=" + home},
			{"HOME=" + home, "XDG_CONFIG_HOME="},
		} {
			cfg, err := loadUserConfig(IO{Env: env})
			if err != nil {
				t.Fatalf("env %v: %v", env, err)
			}
			if got := cfg.resolveModel("sol"); got != "from-home" {
				t.Fatalf("env %v: resolveModel(sol) = %q, want from-home", env, got)
			}
		}
	})

	t.Run("missing config file treated as empty", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		cfg, err := loadUserConfig(IO{Env: []string{"HOME=" + home}})
		if err != nil {
			t.Fatal(err)
		}
		if len(cfg.modelAliases) != 0 {
			t.Fatalf("expected empty aliases, got %#v", cfg.modelAliases)
		}
	})

	t.Run("unset HOME and unset XDG_CONFIG_HOME treated as empty", func(t *testing.T) {
		t.Parallel()
		cfg, err := loadUserConfig(IO{Env: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		if len(cfg.modelAliases) != 0 {
			t.Fatalf("expected empty aliases, got %#v", cfg.modelAliases)
		}
	})

	t.Run("config path is a directory returns error", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		dirPath := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(dirPath, 0700); err != nil {
			t.Fatal(err)
		}

		_, err := loadUserConfig(IO{Env: []string{"XDG_CONFIG_HOME=" + xdg}})
		if err == nil || !strings.Contains(err.Error(), dirPath) {
			t.Fatalf("expected error referencing %s, got %v", dirPath, err)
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

		_, err := loadUserConfig(IO{Env: []string{"XDG_CONFIG_HOME=" + xdg}})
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

		cfg, err := loadUserConfig(IO{Env: []string{"XDG_CONFIG_HOME=" + xdg}})
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.resolveModel("sol"); got != "from-symlink" {
			t.Fatalf("resolveModel(sol) = %q, want from-symlink", got)
		}
	})
}

func TestResolveTerminalStatus(t *testing.T) {
	t.Parallel()

	t.Run("precedence and defaults", func(t *testing.T) {
		t.Parallel()
		cases := []struct {
			name string
			cfg  userConfig
			env  []string
			want bool
		}{
			{name: "default true when both unset", cfg: userConfig{}, env: []string{}, want: true},
			{name: "default true when env empty", cfg: userConfig{}, env: []string{"TASKS_TERMINAL_STATUS="}, want: true},
			{name: "config false with env unset", cfg: userConfig{terminalStatus: boolPtr(false)}, env: []string{}, want: false},
			{name: "config false with env empty", cfg: userConfig{terminalStatus: boolPtr(false)}, env: []string{"TASKS_TERMINAL_STATUS="}, want: false},
			{name: "config true with env unset", cfg: userConfig{terminalStatus: boolPtr(true)}, env: []string{}, want: true},
			{name: "config true with env empty", cfg: userConfig{terminalStatus: boolPtr(true)}, env: []string{"TASKS_TERMINAL_STATUS="}, want: true},
			{name: "env 1 overrides config false", cfg: userConfig{terminalStatus: boolPtr(false)}, env: []string{"TASKS_TERMINAL_STATUS=1"}, want: true},
			{name: "env true overrides config false", cfg: userConfig{terminalStatus: boolPtr(false)}, env: []string{"TASKS_TERMINAL_STATUS=true"}, want: true},
			{name: "env TRUE overrides config false", cfg: userConfig{terminalStatus: boolPtr(false)}, env: []string{"TASKS_TERMINAL_STATUS=TRUE"}, want: true},
			{name: "env On overrides config false", cfg: userConfig{terminalStatus: boolPtr(false)}, env: []string{"TASKS_TERMINAL_STATUS=On"}, want: true},
			{name: "env 0 overrides config true", cfg: userConfig{terminalStatus: boolPtr(true)}, env: []string{"TASKS_TERMINAL_STATUS=0"}, want: false},
			{name: "env false overrides config true", cfg: userConfig{terminalStatus: boolPtr(true)}, env: []string{"TASKS_TERMINAL_STATUS=false"}, want: false},
			{name: "env FALSE overrides config true", cfg: userConfig{terminalStatus: boolPtr(true)}, env: []string{"TASKS_TERMINAL_STATUS=FALSE"}, want: false},
			{name: "env Off overrides config true", cfg: userConfig{terminalStatus: boolPtr(true)}, env: []string{"TASKS_TERMINAL_STATUS=Off"}, want: false},
			{name: "env 0 overrides default", cfg: userConfig{}, env: []string{"TASKS_TERMINAL_STATUS=0"}, want: false},
			{name: "env off overrides default", cfg: userConfig{}, env: []string{"TASKS_TERMINAL_STATUS=off"}, want: false},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				got, err := resolveTerminalStatus(tc.cfg, IO{Env: tc.env})
				if err != nil {
					t.Fatalf("resolveTerminalStatus() unexpected error: %v", err)
				}
				if got != tc.want {
					t.Fatalf("resolveTerminalStatus() = %v, want %v", got, tc.want)
				}
			})
		}
	})

	t.Run("invalid nonempty env values return error", func(t *testing.T) {
		t.Parallel()
		for _, bad := range []string{" ", "yes", "no", "2", "flase", " true ", "false\n"} {
			t.Run(bad, func(t *testing.T) {
				t.Parallel()
				_, err := resolveTerminalStatus(userConfig{}, IO{Env: []string{"TASKS_TERMINAL_STATUS=" + bad}})
				if err == nil {
					t.Fatalf("TASKS_TERMINAL_STATUS=%q: expected error, got nil", bad)
				}
				msg := err.Error()
				if !strings.Contains(msg, "TASKS_TERMINAL_STATUS") || !strings.Contains(msg, "invalid boolean value") {
					t.Fatalf("TASKS_TERMINAL_STATUS=%q: unexpected error %q", bad, msg)
				}
			})
		}
	})
}

func TestFormatUserConfig(t *testing.T) {
	t.Parallel()

	t.Run("empty configs format as empty string", func(t *testing.T) {
		t.Parallel()
		for _, cfg := range []userConfig{
			{},
			{modelAliases: map[string]string{}},
		} {
			if got := formatUserConfig(cfg); got != "" {
				t.Fatalf("formatUserConfig(%#v) = %q, want empty", cfg, got)
			}
		}
	})

	t.Run("standard aliases are sorted and plain", func(t *testing.T) {
		t.Parallel()
		cfg := userConfig{
			modelAliases: map[string]string{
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
		got := formatUserConfig(cfg)
		if got != want {
			t.Fatalf("formatUserConfig() =\n%s\nwant:\n%s", got, want)
		}
		parsed, err := parseUserConfig([]byte(got))
		if err != nil {
			t.Fatalf("round-trip parse failed: %v", err)
		}
		if !maps.Equal(parsed.modelAliases, cfg.modelAliases) {
			t.Fatalf("round-trip aliases = %#v, want %#v", parsed.modelAliases, cfg.modelAliases)
		}
	})

	t.Run("special keys and values are quoted and round-trip cleanly", func(t *testing.T) {
		t.Parallel()
		cfg := userConfig{
			modelAliases: map[string]string{
				"#hash":     "provider/model # comment",
				"---":       "foo: bar",
				"...":       "foo:",
				"-":         "- item",
				"?":         "? key",
				"%pct":      ": val",
				"'quoted'":  " leading-and-trailing ",
				`"dq"`:      "tab\there",
				"esc":       "a\x1b\"b\\c\x01\x7f",
				"c1":        "a\u0080\u0085\u009b31m\u009d0;title\u009c\u009fz",
				"unicode":   "provider/modèl-é",
				"plain-ish": "it's:low",
			},
		}
		got := formatUserConfig(cfg)
		for _, r := range got {
			if r != '\n' && unicode.IsControl(r) {
				t.Fatalf("formatted config must not contain raw control rune %U: %q", r, got)
			}
		}
		if !strings.Contains(got, `c1: "a\x80\x85\x9b31m\x9d0;title\x9c\x9fz"`) {
			t.Fatalf("formatted config missing escaped C1 controls:\n%s", got)
		}
		parsed, err := parseUserConfig([]byte(got))
		if err != nil {
			t.Fatalf("round-trip parse failed for:\n%s\nerr: %v", got, err)
		}
		if !maps.Equal(parsed.modelAliases, cfg.modelAliases) {
			t.Fatalf("round-trip aliases = %#v, want %#v", parsed.modelAliases, cfg.modelAliases)
		}
	})

	t.Run("terminal status formats as normalized boolean and round-trips", func(t *testing.T) {
		t.Parallel()
		for _, value := range []bool{false, true} {
			cfg := userConfig{terminalStatus: boolPtr(value)}
			want := "terminal:\n  status: " + map[bool]string{false: "false", true: "true"}[value] + "\n"
			got := formatUserConfig(cfg)
			if got != want {
				t.Fatalf("formatUserConfig(%v) = %q, want %q", value, got, want)
			}
			parsed, err := parseUserConfig([]byte(got))
			if err != nil {
				t.Fatalf("round-trip parse failed: %v", err)
			}
			if parsed.terminalStatus == nil || *parsed.terminalStatus != value {
				t.Fatalf("round-trip terminalStatus = %v, want %v", parsed.terminalStatus, value)
			}
		}
	})

	t.Run("models aliases and terminal status format together and round-trip", func(t *testing.T) {
		t.Parallel()
		cfg := userConfig{
			modelAliases: map[string]string{
				"sol":  "openai-codex/gpt-6.2-sol",
				"fast": "anthropic/claude-haiku-4-5:low",
			},
			terminalStatus: boolPtr(false),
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
		got := formatUserConfig(cfg)
		if got != want {
			t.Fatalf("formatUserConfig() =\n%s\nwant:\n%s", got, want)
		}
		parsed, err := parseUserConfig([]byte(got))
		if err != nil {
			t.Fatalf("round-trip parse failed: %v", err)
		}
		if !maps.Equal(parsed.modelAliases, cfg.modelAliases) || parsed.terminalStatus == nil || *parsed.terminalStatus != false {
			t.Fatalf("round-trip config = %#v, want %#v", parsed, cfg)
		}
	})
}

func TestConfigCommand(t *testing.T) {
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

	runConfig := func(cwd string, env []string, args ...string) (string, string, error) {
		var out, stderr bytes.Buffer
		err := Run(context.Background(), cwd, args, IO{Out: &out, Err: &stderr, Env: env})
		return out.String(), stderr.String(), err
	}

	// Config does not require a Git repository or even an existing cwd.
	outsideRepo := filepath.Join(t.TempDir(), "missing")

	t.Run("missing config prints nothing", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		out, stderr, err := runConfig(outsideRepo, []string{"HOME=" + home}, "config")
		if err != nil || out != "" || stderr != "" {
			t.Fatalf("got out=%q stderr=%q err=%v, want empty and nil", out, stderr, err)
		}
	})

	t.Run("unset HOME and XDG_CONFIG_HOME prints nothing", func(t *testing.T) {
		t.Parallel()
		out, stderr, err := runConfig(outsideRepo, []string{}, "config")
		if err != nil || out != "" || stderr != "" {
			t.Fatalf("got out=%q stderr=%q err=%v, want empty and nil", out, stderr, err)
		}
	})

	t.Run("empty and comment-only configs print nothing", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name    string
			content string
		}{
			{"empty", ""},
			{"comments only", "# just a comment\n\n"},
			{"empty models", "models:\n"},
			{"empty aliases", "models:\n  aliases:\n"},
			{"empty terminal", "terminal:\n"},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				xdg := t.TempDir()
				writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), tc.content)
				out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, "config")
				if err != nil || out != "" || stderr != "" {
					t.Fatalf("got out=%q stderr=%q err=%v, want empty and nil", out, stderr, err)
				}
			})
		}
	})

	t.Run("prints normalized parsed config from HOME", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), strings.Join([]string{
			"# User config",
			"\"models\":",
			"   'aliases':",
			"        sol: openai-codex/gpt-6.2-sol # comment",
			"        fast: 'anthropic/claude-haiku-4-5:low'",
			"        hashed: 'provider/model # literal'",
		}, "\r\n"))

		out, stderr, err := runConfig(outsideRepo, []string{"HOME=" + home}, "config")
		want := strings.Join([]string{
			"models:",
			"  aliases:",
			"    fast: anthropic/claude-haiku-4-5:low",
			`    hashed: "provider/model # literal"`,
			"    sol: openai-codex/gpt-6.2-sol",
			"",
		}, "\n")
		if err != nil || out != want || stderr != "" {
			t.Fatalf("got out=%q stderr=%q err=%v, want out=%q", out, stderr, err, want)
		}
	})

	t.Run("respects XDG_CONFIG_HOME precedence and fallback", func(t *testing.T) {
		t.Parallel()
		home := t.TempDir()
		xdg := t.TempDir()
		emptyXDG := t.TempDir()
		writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-home\n")
		writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), "models:\n  aliases:\n    sol: from-xdg\n")

		out, stderr, err := runConfig(outsideRepo, []string{"HOME=" + home, "XDG_CONFIG_HOME=" + xdg}, "config")
		wantXDG := "models:\n  aliases:\n    sol: from-xdg\n"
		if err != nil || out != wantXDG || stderr != "" {
			t.Fatalf("xdg: got out=%q stderr=%q err=%v, want %q", out, stderr, err, wantXDG)
		}

		out, stderr, err = runConfig(outsideRepo, []string{"HOME=" + home, "XDG_CONFIG_HOME=" + emptyXDG}, "config")
		if err != nil || out != "" || stderr != "" {
			t.Fatalf("missing xdg: got out=%q stderr=%q err=%v, want empty", out, stderr, err)
		}

		out, stderr, err = runConfig(outsideRepo, []string{"HOME=" + home, "XDG_CONFIG_HOME=relative/xdg"}, "config")
		wantHome := "models:\n  aliases:\n    sol: from-home\n"
		if err != nil || out != wantHome || stderr != "" {
			t.Fatalf("relative xdg: got out=%q stderr=%q err=%v, want %q", out, stderr, err, wantHome)
		}
	})

	t.Run("invalid config returns error with no stdout", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")
		writeConfig(t, cfgPath, "models:\n  unknown: bad\n")

		out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, "config")
		if err == nil || ExitCode(err) != 1 || out != "" || stderr != "" {
			t.Fatalf("got out=%q stderr=%q err=%v (exit %d), want exit 1 error and no output", out, stderr, err, ExitCode(err))
		}
		if !strings.Contains(err.Error(), "invalid config") || !strings.Contains(err.Error(), cfgPath) || !strings.Contains(err.Error(), "line 2:") {
			t.Fatalf("unexpected error: %v", err)
		}
	})

	t.Run("unreadable config path returns error with no stdout", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		dirPath := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(dirPath, 0700); err != nil {
			t.Fatal(err)
		}

		out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, "config")
		if err == nil || ExitCode(err) != 1 || out != "" || stderr != "" || !strings.Contains(err.Error(), dirPath) {
			t.Fatalf("got out=%q stderr=%q err=%v, want read error referencing %s", out, stderr, err, dirPath)
		}
	})

	t.Run("rejects positional arguments and unknown options", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		for _, tc := range []struct {
			args []string
			want string
		}{
			{[]string{"config", "models"}, "`tasks config` expects 0 positional argument(s)"},
			{[]string{"config", "--json"}, "unrecognized argument: --json"},
		} {
			out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, tc.args...)
			if err == nil || ExitCode(err) != 2 || err.Error() != tc.want || out != "" || stderr != "" {
				t.Fatalf("%v: got out=%q stderr=%q err=%v (exit %d), want usage error %q", tc.args, out, stderr, err, ExitCode(err), tc.want)
			}
		}
	})

	t.Run("prints normalized terminal status and ignores env override", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")

		// Missing config still prints nothing even when TASKS_TERMINAL_STATUS is set.
		out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg, "TASKS_TERMINAL_STATUS=0"}, "config")
		if err != nil || out != "" || stderr != "" {
			t.Fatalf("missing config with env: got out=%q stderr=%q err=%v, want empty", out, stderr, err)
		}

		writeConfig(t, cfgPath, "terminal:\n  status: OFF\n")
		out, stderr, err = runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg, "TASKS_TERMINAL_STATUS=1"}, "config")
		wantFalse := "terminal:\n  status: false\n"
		if err != nil || out != wantFalse || stderr != "" {
			t.Fatalf("OFF config: got out=%q stderr=%q err=%v, want %q", out, stderr, err, wantFalse)
		}

		writeConfig(t, cfgPath, "terminal:\n  status: 1\nmodels:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\n")
		out, stderr, err = runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg, "TASKS_TERMINAL_STATUS=0"}, "config")
		wantBoth := "models:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\nterminal:\n  status: true\n"
		if err != nil || out != wantBoth || stderr != "" {
			t.Fatalf("combined config: got out=%q stderr=%q err=%v, want %q", out, stderr, err, wantBoth)
		}
	})

	t.Run("autocorrects typo outside repository", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), "models:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\n")

		out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, "cofnig")
		wantOut := "models:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\n"
		wantErr := "warning: subcommand `cofnig` does not exist; using `config` instead.\n"
		if err != nil || out != wantOut || stderr != wantErr {
			t.Fatalf("got out=%q stderr=%q err=%v, want out=%q stderr=%q", out, stderr, err, wantOut, wantErr)
		}
	})

	t.Run("escapes C1 controls in config output", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), "models:\n  aliases:\n    c1: \"provider/\\u009b31mmodel\\x9d0;title\\x9c\"\n")

		out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, "config")
		wantOut := "models:\n  aliases:\n    c1: \"provider/\\x9b31mmodel\\x9d0;title\\x9c\"\n"
		if err != nil || out != wantOut || stderr != "" {
			t.Fatalf("got out=%q stderr=%q err=%v, want %q", out, stderr, err, wantOut)
		}
	})
}
