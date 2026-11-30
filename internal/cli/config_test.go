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

func TestResolveLaunchOptionsTerminalStatusError(t *testing.T) {
	t.Parallel()

	_, err := resolveLaunchOptions(arguments{}, IO{Env: []string{"TASKS_TERMINAL_STATUS=flase"}})
	want := `TASKS_TERMINAL_STATUS: invalid boolean value "flase" (expected true, 1, on, false, 0, or off)`
	if err == nil || err.Error() != want {
		t.Fatalf("resolveLaunchOptions error = %v, want %q", err, want)
	}
}
