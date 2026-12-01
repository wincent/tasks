package cli

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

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

	t.Run("rejects escaped C0 and C1 controls in config file", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name    string
			content string
		}{
			{"escaped C1 CSI and OSC", "models:\n  aliases:\n    c1: \"provider/\\u009b31mmodel\\x9d0;title\\x9c\"\n"},
			{"escaped C0 ESC", "models:\n  aliases:\n    esc: \"provider/\\e[31mmodel\"\n"},
			{"escaped DEL", "models:\n  aliases:\n    del: \"provider/\\x7fmodel\"\n"},
			{"escaped key C1", "models:\n  aliases:\n    \"c1\\u009b\": provider/model\n"},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				xdg := t.TempDir()
				writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), tc.content)

				out, stderr, err := runConfig(outsideRepo, []string{"XDG_CONFIG_HOME=" + xdg}, "config")
				if err == nil || ExitCode(err) != 1 || out != "" || stderr != "" || !strings.Contains(err.Error(), "unsupported control character") {
					t.Fatalf("got out=%q stderr=%q err=%v (exit %d), want exit 1 unsupported control character error", out, stderr, err, ExitCode(err))
				}
			})
		}
	})
}

func TestResolveLaunchOptionsTerminalStatusPrecedence(t *testing.T) {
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

	cases := []struct {
		name       string
		configYAML string
		homeYAML   string
		env        []string
		modelFlag  string
		want       launchOptions
	}{
		{
			name: "default enabled when config and env unset",
			want: launchOptions{terminalStatus: true},
		},
		{
			name:       "config false without model",
			configYAML: "terminal:\n  status: false\n",
			want:       launchOptions{terminalStatus: false},
		},
		{
			name:       "config true without model",
			configYAML: "terminal:\n  status: true\n",
			want:       launchOptions{terminalStatus: true},
		},
		{
			name:       "empty env preserves config false",
			configYAML: "terminal:\n  status: false\n",
			env:        []string{"TASKS_TERMINAL_STATUS="},
			want:       launchOptions{terminalStatus: false},
		},
		{
			name:       "empty env preserves config true",
			configYAML: "terminal:\n  status: true\n",
			env:        []string{"TASKS_TERMINAL_STATUS="},
			want:       launchOptions{terminalStatus: true},
		},
		{
			name: "env 0 overrides default",
			env:  []string{"TASKS_TERMINAL_STATUS=0"},
			want: launchOptions{terminalStatus: false},
		},
		{
			name: "env false overrides default",
			env:  []string{"TASKS_TERMINAL_STATUS=false"},
			want: launchOptions{terminalStatus: false},
		},
		{
			name: "env off overrides default",
			env:  []string{"TASKS_TERMINAL_STATUS=off"},
			want: launchOptions{terminalStatus: false},
		},
		{
			name: "env 1 overrides default",
			env:  []string{"TASKS_TERMINAL_STATUS=1"},
			want: launchOptions{terminalStatus: true},
		},
		{
			name: "env true overrides default",
			env:  []string{"TASKS_TERMINAL_STATUS=true"},
			want: launchOptions{terminalStatus: true},
		},
		{
			name: "env on overrides default",
			env:  []string{"TASKS_TERMINAL_STATUS=on"},
			want: launchOptions{terminalStatus: true},
		},
		{
			name:       "env 0 overrides config true",
			configYAML: "terminal:\n  status: true\n",
			env:        []string{"TASKS_TERMINAL_STATUS=0"},
			want:       launchOptions{terminalStatus: false},
		},
		{
			name:       "env FALSE overrides config true",
			configYAML: "terminal:\n  status: true\n",
			env:        []string{"TASKS_TERMINAL_STATUS=FALSE"},
			want:       launchOptions{terminalStatus: false},
		},
		{
			name:       "env Off overrides config true",
			configYAML: "terminal:\n  status: true\n",
			env:        []string{"TASKS_TERMINAL_STATUS=Off"},
			want:       launchOptions{terminalStatus: false},
		},
		{
			name:       "env 1 overrides config false",
			configYAML: "terminal:\n  status: false\n",
			env:        []string{"TASKS_TERMINAL_STATUS=1"},
			want:       launchOptions{terminalStatus: true},
		},
		{
			name:       "env true overrides config false",
			configYAML: "terminal:\n  status: false\n",
			env:        []string{"TASKS_TERMINAL_STATUS=true"},
			want:       launchOptions{terminalStatus: true},
		},
		{
			name:       "env ON overrides config false",
			configYAML: "terminal:\n  status: false\n",
			env:        []string{"TASKS_TERMINAL_STATUS=ON"},
			want:       launchOptions{terminalStatus: true},
		},
		{
			name:       "env override combines with model alias expansion",
			configYAML: "models:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\nterminal:\n  status: false\n",
			env:        []string{"TASKS_TERMINAL_STATUS=1"},
			modelFlag:  "sol:high",
			want: launchOptions{
				model:          "openai-codex/gpt-6.2-sol:high",
				hasModel:       true,
				terminalStatus: true,
			},
		},
		{
			name:     "HOME config fallback when XDG_CONFIG_HOME unset",
			homeYAML: "terminal:\n  status: false\n",
			want:     launchOptions{terminalStatus: false},
		},
		{
			name:     "HOME config fallback when XDG_CONFIG_HOME relative",
			homeYAML: "terminal:\n  status: false\n",
			env:      []string{"XDG_CONFIG_HOME=relative/xdg"},
			want:     launchOptions{terminalStatus: false},
		},
		{
			name:       "XDG_CONFIG_HOME overrides HOME config",
			configYAML: "terminal:\n  status: false\n",
			homeYAML:   "terminal:\n  status: true\n",
			want:       launchOptions{terminalStatus: false},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			env := []string{}
			if tc.homeYAML != "" {
				home := t.TempDir()
				writeConfig(t, filepath.Join(home, ".config", "tasks", "config.yml"), tc.homeYAML)
				env = append(env, "HOME="+home)
			}
			if tc.configYAML != "" {
				xdg := t.TempDir()
				writeConfig(t, filepath.Join(xdg, "tasks", "config.yml"), tc.configYAML)
				env = append(env, "XDG_CONFIG_HOME="+xdg)
			}
			env = append(env, tc.env...)

			var args arguments
			if tc.modelFlag != "" {
				args.values = map[string][]string{"--model": {tc.modelFlag}}
			}

			got, err := resolveLaunchOptions(args, IO{Env: env})
			if err != nil {
				t.Fatalf("resolveLaunchOptions unexpected error: %v", err)
			}
			if got != tc.want {
				t.Fatalf("resolveLaunchOptions = %+v, want %+v", got, tc.want)
			}
		})
	}

	t.Run("invalid config returns error even with valid env", func(t *testing.T) {
		t.Parallel()
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")
		writeConfig(t, cfgPath, "terminal:\n  status: maybe\n")

		_, err := resolveLaunchOptions(arguments{}, IO{Env: []string{"XDG_CONFIG_HOME=" + xdg, "TASKS_TERMINAL_STATUS=1"}})
		if err == nil || !strings.Contains(err.Error(), "invalid config") || !strings.Contains(err.Error(), cfgPath) {
			t.Fatalf("resolveLaunchOptions error = %v, want invalid config referencing %s", err, cfgPath)
		}
	})
}

func TestResolveLaunchOptionsTerminalStatusError(t *testing.T) {
	t.Parallel()

	_, err := resolveLaunchOptions(arguments{}, IO{Env: []string{"TASKS_TERMINAL_STATUS=flase"}})
	want := `TASKS_TERMINAL_STATUS: invalid boolean value "flase" (expected true, 1, on, false, 0, or off)`
	if err == nil || err.Error() != want {
		t.Fatalf("resolveLaunchOptions error = %v, want %q", err, want)
	}
}
