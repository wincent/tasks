package cli

import (
	"bytes"
	"errors"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestValueOptionsDoNotConsumeHelp(t *testing.T) {
	t.Parallel()
	for name, spec := range commands {
		for option, kind := range spec.options {
			if kind != valueOption {
				continue
			}
			t.Run(name+"/"+option, func(t *testing.T) {
				_, err := parse([]string{name, option, "--help"})
				if err == nil || err.Error() != option+" requires a value" {
					t.Fatalf("expected missing value error, got %v", err)
				}
			})
		}
	}
}

func TestMissingOptionValue(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		args   []string
		option string
	}{
		{[]string{"run", "1", "--prompt"}, "--prompt"},
		{[]string{"run", "1", "--prompt", "--"}, "--prompt"},
		{[]string{"run", "1", "--prompt", "--unknown=with spaces"}, "--prompt"},
		{[]string{"list", "-q", "-v"}, "--query"},
		{[]string{"go", "Title", "--topic", "-name"}, "--topic"},
	} {
		_, err := parse(tc.args)
		if err == nil || err.Error() != tc.option+" requires a value" {
			t.Errorf("parse(%q): expected missing value error for %s, got %v", tc.args, tc.option, err)
		}
	}
}

func TestPromptValuesDoNotConsumeNoMerge(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		option []string
		want   string
	}{
		{[]string{"--prompt=--no-merge"}, "--no-merge"},
		{[]string{"--prompt", "-"}, "-"},
		{[]string{"--prompt", "-1"}, "-1"},
		{[]string{"--prompt", "- Run tests.\n- Check lint."}, "- Run tests.\n- Check lint."},
	} {
		args := append([]string{"run", "1"}, tc.option...)
		args = append(args, "--no-merge")
		a, err := parse(args)
		if err != nil || a.value("--prompt") != tc.want || !a.flags["--no-merge"] {
			t.Errorf("parse(%q): prompt = %q, no-merge = %v, error = %v", args, a.value("--prompt"), a.flags["--no-merge"], err)
		}
	}
}

func TestParseRunMultipleTaskNumbers(t *testing.T) {
	t.Parallel()
	a, err := parse([]string{"run", "3", "EXAMPLE-1", "2", "--model", "sol:high", "--prompt", "Focus on tests."})
	if err != nil {
		t.Fatalf("parse failed: %v", err)
	}
	if got := a.numbers(); len(got) != 3 || got[0] != 3 || got[1] != 1 || got[2] != 2 {
		t.Fatalf("numbers = %v, want [3 1 2]", got)
	}
	if a.value("--model") != "sol:high" || a.value("--prompt") != "Focus on tests." {
		t.Fatalf("model=%q prompt=%q", a.value("--model"), a.value("--prompt"))
	}

	// --prompt=--no-merge is allowed with multiple tasks because --no-merge is not set as a flag.
	a, err = parse([]string{"run", "1", "2", "--prompt=--no-merge"})
	if err != nil || a.flags["--no-merge"] || a.value("--prompt") != "--no-merge" {
		t.Fatalf("parse prompt=--no-merge: flags=%v prompt=%q err=%v", a.flags, a.value("--prompt"), err)
	}

	for _, tc := range []struct {
		args []string
		want string
	}{
		{[]string{"run"}, "`tasks run` expects at least 1 positional argument(s)"},
		{[]string{"run", "1", "abc"}, "expected a positive ticket number"},
		{[]string{"run", "1", "2", "--no-merge"}, "--no-merge"},
		{[]string{"run", "--no-merge", "1", "2"}, "--no-merge"},
		{[]string{"run", "1", "--no-merge", "2"}, "--no-merge"},
		{[]string{"run", "1", "2", "--worktree", "/tmp/wt"}, "--worktree"},
		{[]string{"run", "1", "2", "--worktree=/tmp/wt"}, "--worktree"},
		{[]string{"run", "1", "2", "--worktree", ""}, "--worktree"},
	} {
		_, err := parse(tc.args)
		if err == nil || !strings.Contains(err.Error(), tc.want) {
			t.Errorf("parse(%q): got %v, want error containing %q", tc.args, err, tc.want)
		}
	}
}

func TestWriteError(t *testing.T) {
	t.Parallel()
	reported := &reportedError{err: errors.New("already shown")}
	for _, tc := range []struct {
		name string
		err  error
		want string
	}{
		{"nil", nil, ""},
		{"plain", errors.New("boom"), "tasks: boom\n"},
		{"joined plain", errors.Join(errors.New("one"), errors.New("two")), "tasks: one\ntwo\n"},
		{"reported", reported, ""},
		{"reported joined with nil", errors.Join(errors.Join(reported, nil), nil), ""},
		{"reported joined with extra", errors.Join(reported, errors.New("save failed")), "tasks: save failed\n"},
		{"non-terminal preserves raw bytes", errors.New("bad \x1b]52;c;ZGF0YQ==\x07\u009b31mpath\x1b[0m"), "tasks: bad \x1b]52;c;ZGF0YQ==\x07\u009b31mpath\x1b[0m\n"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			var buf bytes.Buffer
			WriteError(&buf, tc.err)
			if buf.String() != tc.want {
				t.Errorf("WriteError(%v) = %q; want %q", tc.err, buf.String(), tc.want)
			}
		})
	}
}

func TestWriteErrorSanitizesTerminalOutput(t *testing.T) {
	t.Parallel()
	reported := &reportedError{err: errors.New("already shown")}
	for _, tc := range []struct {
		name string
		err  error
		want string
	}{
		{
			name: "strips ansi osc dcs c1 and cr",
			err:  errors.New("bad \x1b[31m\x1b]52;c;ZGF0YQ==\x07\x1bPtmux;\x1b\x1b]0;t\x07\x1b\\\u009b31m\u009d0;x\u009c\rpath\x1b[0m"),
			want: "tasks: bad path\n",
		},
		{
			name: "preserves newlines in joined errors",
			err:  errors.Join(errors.New("line \x1b[31mone\x1b[0m"), errors.New("line \u009b32mtwo\u009b0m")),
			want: "tasks: line one\nline two\n",
		},
		{
			name: "unterminated escape keeps trailing newline",
			err:  errors.New("bad \x1b]0;unterminated"),
			want: "tasks: bad \n",
		},
		{
			name: "reported joined with unreported sanitizes unreported",
			err:  errors.Join(reported, errors.New("save \x1b]0;title\x1b\x1b\\failed")),
			want: "tasks: save failed\n",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			tty, readTTY := testutil.CapturePTY(t, 120)
			WriteError(tty, tc.err)
			if got := readTTY(); got != tc.want {
				t.Errorf("WriteError(tty, %v) = %q; want %q", tc.err, got, tc.want)
			}
		})
	}
}
