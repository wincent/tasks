package cli

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/testutil"
)

func runGlowHelper() {
	data, err := io.ReadAll(os.Stdin)
	if err != nil {
		os.Exit(3)
	}
	if err := os.WriteFile(os.Getenv("TASK_TEST_GLOW_CAPTURE"), data, 0600); err != nil {
		os.Exit(4)
	}
	if os.Args[len(os.Args)-1] != "-" {
		os.Exit(5)
	}
	if os.Getenv("TASK_TEST_GLOW_MODE") == "create" {
		cwd, _ := os.Getwd()
		if err := Run(context.Background(), cwd, []string{"create", "Concurrent", "--body", "renderer was running"}, IO{In: strings.NewReader(""), Out: io.Discard, Err: os.Stderr}); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(6)
		}
	}
	if os.Getenv("TASK_TEST_GLOW_MODE") == "fail" {
		os.Exit(7)
	}
	if os.Getenv("TASK_TEST_GLOW_MODE") == "block" {
		if ready := os.Getenv("TASK_TEST_GLOW_READY"); ready != "" {
			if err := os.WriteFile(ready, []byte("ready\n"), 0600); err != nil {
				fmt.Fprintln(os.Stderr, err)
				os.Exit(8)
			}
		}
		time.Sleep(10 * time.Second)
		os.Exit(9)
	}
	fmt.Fprintln(os.Stdout, "rendered marker")
	os.Exit(0)
}

func TestRealGlowInvocationFallbackAndUnlockedMetadata(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"render", "latest", "create", "fail", "spawn-failure", "unavailable", "raw", "pipe", "missing"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			_, root := fixture(t)
			path := strings.TrimSpace(run(t, root, "create", "Rendering", "--body", "text"))
			content := "not a valid task status\n# Exact Markdown without a final newline"
			if err := os.WriteFile(path, []byte(content), 0600); err != nil {
				t.Fatal(err)
			}
			tools := t.TempDir()
			executable, err := os.Executable()
			if err != nil {
				t.Fatal(err)
			}
			capture := filepath.Join(t.TempDir(), "capture")
			env := testutil.EnvWithOverrides(nil,
				"TASK_TEST_GLOW_HELPER=1",
				"TASK_TEST_GLOW_CAPTURE="+capture,
				"TASK_TEST_GLOW_MODE="+mode,
				"PATH="+tools,
			)
			switch mode {
			case "spawn-failure":
				if err := os.WriteFile(filepath.Join(tools, "glow"), []byte("invalid executable without an interpreter\n"), 0700); err != nil {
					t.Fatal(err)
				}
			case "unavailable":
			default:
				if err := os.Symlink(executable, filepath.Join(tools, "glow")); err != nil {
					t.Fatal(err)
				}
			}
			args := []string{"show", "1"}
			if mode == "latest" {
				args = []string{"show"}
			}
			if mode == "raw" {
				args = append(args, "--raw")
			}
			if mode == "missing" {
				args[1] = "2"
			}
			var output, diagnostic string
			if mode == "pipe" {
				var out, diag bytes.Buffer
				err = Run(context.Background(), root, args, IO{In: strings.NewReader(""), Out: &out, Err: &diag, Env: env})
				output, diagnostic = out.String(), diag.String()
			} else {
				output, diagnostic, err = outputTerminalEnv(t, root, env, args...)
			}
			if mode == "missing" {
				if err == nil {
					t.Fatal("missing task accepted")
				}
			} else if err != nil {
				t.Fatalf("%v %s", err, diagnostic)
			}
			data, readErr := os.ReadFile(capture)
			invoked := mode == "render" || mode == "latest" || mode == "create" || mode == "fail"
			if invoked {
				if readErr != nil || string(data) != content {
					t.Fatalf("renderer input %q %v", data, readErr)
				}
			} else if !os.IsNotExist(readErr) {
				t.Fatal("renderer unexpectedly invoked", readErr)
			}
			if mode == "render" || mode == "latest" || mode == "create" {
				if output != "rendered marker\n" {
					t.Fatal(output)
				}
			} else if mode != "missing" && output != content {
				t.Fatalf("raw fallback changed content %q", output)
			}
			if mode == "fail" || mode == "spawn-failure" {
				if !strings.Contains(diagnostic, "glow failed") {
					t.Fatal(diagnostic)
				}
			}
			if data, err := os.ReadFile(path); err != nil || string(data) != content {
				t.Fatal("show modified task", err)
			}
		})
	}
}

func TestActualTerminalListOverviewAndJSONColorPolicy(t *testing.T) {
	t.Parallel()
	for _, policy := range []struct {
		term, noColor string
		color         bool
	}{{"xterm", "", true}, {"dumb", "", false}, {"xterm", "1", false}} {
		t.Run(policy.term+policy.noColor, func(t *testing.T) {
			t.Parallel()
			_, root := fixture(t)
			path := strings.TrimSpace(run(t, root, "create", "Edited", "--body", "details"))
			original, err := os.ReadFile(path)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(path, append(original, []byte("manual edit\n")...), 0600); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(filepath.Dir(path), "EXAMPLE-10 Manual.md"), []byte("# EXAMPLE-10: Manual\n\nStatus: merged\n"), 0600); err != nil {
				t.Fatal(err)
			}
			env := testutil.EnvWithOverrides(nil, "TERM="+policy.term, "NO_COLOR="+policy.noColor)
			for _, args := range [][]string{{"list", "all"}, {}, {"search", "edited"}} {
				output, diagnostic, err := outputTerminalEnv(t, root, env, args...)
				if err != nil {
					t.Fatalf("%v %s", err, diagnostic)
				}
				if strings.Contains(output, "\x1b[") != policy.color {
					t.Fatal("color policy", output)
				}
				edited := "EXAMPLE-1   open    Edited (M)\n"
				manual := "EXAMPLE-10  merged  Manual (?)\n"
				if policy.color {
					edited = "\x1b[4mEXAMPLE-1\x1b[0m   open    \x1b[3mEdited\x1b[0m (\x1b[31mM\x1b[0m)\n"
					manual = "\x1b[4mEXAMPLE-10\x1b[0m  \x1b[32mmerged\x1b[0m  \x1b[3mManual\x1b[0m (\x1b[34m?\x1b[0m)\n"
				}
				expectManual := len(args) == 0 || args[0] == "list"
				if !expectManual {
					edited = strings.Replace(edited, "   open    ", "  open  ", 1)
				}
				if !strings.Contains(output, edited) || strings.Contains(output, manual) != expectManual {
					t.Fatalf("unexpected listing %q", output)
				}
			}
			if piped := run(t, root, "list", "all"); piped != "EXAMPLE-1\topen\tEdited (M)\nEXAMPLE-10\tmerged\tManual (?)\n" {
				t.Fatalf("unexpected piped listing %q", piped)
			}
			output, diagnostic, err := outputTerminalEnv(t, root, env, "list", "all", "--json")
			if piped := run(t, root, "list", "all", "--json"); err != nil || output != piped {
				t.Fatalf("JSON terminal %v %q %q; want %q", err, output, diagnostic, piped)
			}
			if !strings.Contains(output, `"title": "Edited"`) || strings.Contains(output, `"change"`) {
				t.Fatal(output)
			}
		})
	}
}

func TestRenderMarkdownSanitizesTerminal(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Escape test", "--body", "text"))
	raw := "# Safe\n\n\x1b[31mred\x1b[0m \x1b]52;c;ZGF0YQ==\x07\x1bPtmux;\x1b\x1b]0;title\x1b\x1b\\\x1b\\\u009b32mgreen\u009b0m \u009d0;evil\u009c\rvisible\n"
	sanitized := "# Safe\n\nred green visible\n"
	if err := os.WriteFile(path, []byte(raw), 0600); err != nil {
		t.Fatal(err)
	}
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	newGlowEnv := func(t *testing.T, mode string) ([]string, string) {
		t.Helper()
		tools := t.TempDir()
		if err := os.Symlink(executable, filepath.Join(tools, "glow")); err != nil {
			t.Fatal(err)
		}
		capture := filepath.Join(t.TempDir(), "capture")
		return testutil.EnvWithOverrides(nil,
			"TASK_TEST_GLOW_HELPER=1",
			"TASK_TEST_GLOW_CAPTURE="+capture,
			"TASK_TEST_GLOW_MODE="+mode,
			"PATH="+tools,
		), capture
	}

	t.Run("tty with glow sanitizes stdin", func(t *testing.T) {
		t.Parallel()
		env, capture := newGlowEnv(t, "render")
		got, diagnostic, err := outputTerminalEnv(t, root, env, "show", "1")
		if err != nil || diagnostic != "" || got != "rendered marker\n" {
			t.Fatalf("show tty glow = %q, %q, %v; want %q", got, diagnostic, err, "rendered marker\n")
		}
		data, readErr := os.ReadFile(capture)
		if readErr != nil || string(data) != sanitized {
			t.Fatalf("glow stdin = %q, %v; want %q", data, readErr, sanitized)
		}
	})

	t.Run("tty without glow sanitizes", func(t *testing.T) {
		t.Parallel()
		env := testutil.EnvWithOverrides(nil, "PATH="+t.TempDir())
		got, diagnostic, err := outputTerminalEnv(t, root, env, "show", "1")
		if err != nil || diagnostic != "" || got != sanitized {
			t.Fatalf("show tty fallback = %q, %q, %v; want %q", got, diagnostic, err, sanitized)
		}
	})

	t.Run("tty when glow fails sanitizes", func(t *testing.T) {
		t.Parallel()
		env, capture := newGlowEnv(t, "fail")
		got, diagnostic, err := outputTerminalEnv(t, root, env, "show", "1")
		if err != nil || !strings.Contains(diagnostic, "glow failed") || got != sanitized {
			t.Fatalf("show tty glow-fail fallback = %q, %q, %v; want %q", got, diagnostic, err, sanitized)
		}
		data, readErr := os.ReadFile(capture)
		if readErr != nil || string(data) != sanitized {
			t.Fatalf("glow stdin on fail = %q, %v; want %q", data, readErr, sanitized)
		}
	})

	t.Run("tty raw preserves bytes", func(t *testing.T) {
		t.Parallel()
		env, capture := newGlowEnv(t, "render")
		got, diagnostic, err := outputTerminalEnv(t, root, env, "show", "1", "--raw")
		// PTY line discipline translates \n -> \r\n and outputTerminalEnv normalizes \r\n -> \n,
		// so assert the escape sequences themselves are preserved verbatim.
		if err != nil || diagnostic != "" || !strings.Contains(got, "\x1b[31mred\x1b[0m") || !strings.Contains(got, "\x1b]52;c;ZGF0YQ==\x07") || !strings.Contains(got, "\u009b32mgreen\u009b0m") {
			t.Fatalf("show --raw on tty = %q, %q, %v", got, diagnostic, err)
		}
		if _, statErr := os.Stat(capture); !os.IsNotExist(statErr) {
			t.Fatalf("glow unexpectedly invoked for --raw: %v", statErr)
		}
	})

	t.Run("piped preserves exact bytes", func(t *testing.T) {
		t.Parallel()
		env, capture := newGlowEnv(t, "render")
		var out, diag bytes.Buffer
		err := Run(context.Background(), root, []string{"show", "1"}, IO{In: strings.NewReader(""), Out: &out, Err: &diag, Env: env})
		if err != nil || diag.String() != "" || out.String() != raw {
			t.Fatalf("piped show = %q, %q, %v; want %q", out.String(), diag.String(), err, raw)
		}
		if _, statErr := os.Stat(capture); !os.IsNotExist(statErr) {
			t.Fatalf("glow unexpectedly invoked for piped output: %v", statErr)
		}
	})
}

func TestRenderMarkdownCanceled(t *testing.T) {
	t.Parallel()
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	const content = "# Example task\n\nBody text\n"

	t.Run("while glow is running", func(t *testing.T) {
		t.Parallel()
		tools := t.TempDir()
		if err := os.Symlink(executable, filepath.Join(tools, "glow")); err != nil {
			t.Fatal(err)
		}
		syncDir := t.TempDir()
		capture := filepath.Join(syncDir, "capture")
		ready := filepath.Join(syncDir, "ready")
		env := testutil.EnvWithOverrides(nil,
			"TASK_TEST_GLOW_HELPER=1",
			"TASK_TEST_GLOW_CAPTURE="+capture,
			"TASK_TEST_GLOW_READY="+ready,
			"TASK_TEST_GLOW_MODE=block",
			"PATH="+tools,
		)

		slave, readTTY := testutil.CapturePTY(t, 0)
		var diag bytes.Buffer
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		errCh := make(chan error, 1)
		go func() {
			errCh <- renderMarkdown(ctx, t.TempDir(), content, false, IO{Out: slave, Err: &diag, Env: env})
		}()

		deadline := time.NewTimer(5 * time.Second)
		defer deadline.Stop()
		ticker := time.NewTicker(5 * time.Millisecond)
		defer ticker.Stop()
	waitReady:
		for {
			select {
			case err := <-errCh:
				t.Fatalf("renderMarkdown returned before glow signaled ready: %v (stderr=%q)", err, diag.String())
			case <-deadline.C:
				t.Fatalf("timed out waiting for fake glow to start")
			case <-ticker.C:
				if _, err := os.Stat(ready); err == nil {
					break waitReady
				}
			}
		}

		cancel()

		var gotErr error
		select {
		case gotErr = <-errCh:
		case <-time.After(5 * time.Second):
			t.Fatal("timed out waiting for renderMarkdown to exit after cancel")
		}

		if !errors.Is(gotErr, context.Canceled) {
			t.Fatalf("renderMarkdown err = %v, want %v", gotErr, context.Canceled)
		}
		if gotOut := readTTY(); gotOut != "" {
			t.Fatalf("renderMarkdown wrote fallback output %q on cancel, want empty", gotOut)
		}
		if gotDiag := diag.String(); gotDiag != "" {
			t.Fatalf("renderMarkdown wrote diagnostic %q on cancel, want empty", gotDiag)
		}
		data, readErr := os.ReadFile(capture)
		if readErr != nil || string(data) != content {
			t.Fatalf("glow stdin = %q, %v; want %q", data, readErr, content)
		}
	})

	t.Run("already canceled", func(t *testing.T) {
		t.Parallel()
		tools := t.TempDir()
		if err := os.Symlink(executable, filepath.Join(tools, "glow")); err != nil {
			t.Fatal(err)
		}
		capture := filepath.Join(t.TempDir(), "capture")
		env := testutil.EnvWithOverrides(nil,
			"TASK_TEST_GLOW_HELPER=1",
			"TASK_TEST_GLOW_CAPTURE="+capture,
			"TASK_TEST_GLOW_MODE=render",
			"PATH="+tools,
		)

		slave, readTTY := testutil.CapturePTY(t, 0)
		var diag bytes.Buffer
		ctx, cancel := context.WithCancel(context.Background())
		cancel()

		gotErr := renderMarkdown(ctx, t.TempDir(), content, false, IO{Out: slave, Err: &diag, Env: env})
		if !errors.Is(gotErr, context.Canceled) {
			t.Fatalf("renderMarkdown err = %v, want %v", gotErr, context.Canceled)
		}
		if gotOut := readTTY(); gotOut != "" {
			t.Fatalf("renderMarkdown wrote fallback output %q on pre-canceled ctx, want empty", gotOut)
		}
		if gotDiag := diag.String(); gotDiag != "" {
			t.Fatalf("renderMarkdown wrote diagnostic %q on pre-canceled ctx, want empty", gotDiag)
		}
		if _, statErr := os.Stat(capture); !os.IsNotExist(statErr) {
			t.Fatalf("glow unexpectedly invoked for pre-canceled ctx: %v", statErr)
		}
	})
}
