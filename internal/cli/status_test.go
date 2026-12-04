package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/tail"
	"github.com/wincent/tasks/internal/testutil"
)

func TestHomeAbbreviator(t *testing.T) {
	t.Parallel()

	cases := []struct {
		name string
		home string
		path string
		want string
	}{
		{
			name: "subdirectory under home",
			home: "/Users/alice",
			path: "/Users/alice/code/tasks/.agent-worktrees/tasks-306",
			want: "~/code/tasks/.agent-worktrees/tasks-306",
		},
		{
			name: "session path under home",
			home: "/Users/alice",
			path: "/Users/alice/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
			want: "~/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
		},
		{
			name: "exact home directory",
			home: "/Users/alice",
			path: "/Users/alice",
			want: "~",
		},
		{
			name: "exact home directory with trailing slash",
			home: "/Users/alice",
			path: "/Users/alice/",
			want: "~",
		},
		{
			name: "home with trailing slash",
			home: "/Users/alice/",
			path: "/Users/alice/checkout",
			want: "~/checkout",
		},
		{
			name: "redundant slashes after home",
			home: "/Users/alice",
			path: "/Users/alice//checkout",
			want: "~/checkout",
		},
		{
			name: "sibling path sharing string prefix is untouched",
			home: "/Users/alice",
			path: "/Users/alice2/checkout",
			want: "/Users/alice2/checkout",
		},
		{
			name: "path outside home is untouched",
			home: "/Users/alice",
			path: "/tmp/checkout",
			want: "/tmp/checkout",
		},
		{
			name: "empty home leaves path untouched",
			home: "",
			path: "/Users/alice/checkout",
			want: "/Users/alice/checkout",
		},
		{
			name: "root home leaves paths untouched",
			home: "/",
			path: "/tmp/checkout",
			want: "/tmp/checkout",
		},
		{
			name: "root home with redundant slashes leaves root untouched",
			home: "///",
			path: "/",
			want: "/",
		},
		{
			name: "relative home leaves path untouched",
			home: "relative/home",
			path: "relative/home/checkout",
			want: "relative/home/checkout",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got := newHomeAbbreviatorForDir(tc.home).abbreviate(tc.path)
			if got != tc.want {
				t.Fatalf("abbreviate(%q) with home %q = %q; want %q", tc.path, tc.home, got, tc.want)
			}
		})
	}

	t.Run("symlinked home abbreviates both literal and resolved prefixes", func(t *testing.T) {
		t.Parallel()
		base := testutil.TempDir(t)
		realHome := filepath.Join(base, "real-home")
		if err := os.Mkdir(realHome, 0755); err != nil {
			t.Fatal(err)
		}
		linkHome := filepath.Join(base, "link-home")
		if err := os.Symlink(realHome, linkHome); err != nil {
			t.Fatal(err)
		}

		abbr := newHomeAbbreviatorForDir(linkHome)
		for _, tc := range []struct {
			path string
			want string
		}{
			{filepath.Join(linkHome, ".pi", "session.jsonl"), "~/.pi/session.jsonl"},
			{filepath.Join(realHome, "code", "wt"), "~/code/wt"},
			{linkHome, "~"},
			{realHome, "~"},
			{filepath.Join(base, "real-home-other", "wt"), filepath.Join(base, "real-home-other", "wt")},
		} {
			if got := abbr.abbreviate(tc.path); got != tc.want {
				t.Errorf("abbreviate(%q) = %q; want %q", tc.path, got, tc.want)
			}
		}
	})

	t.Run("symlinked home pointing to root is ignored", func(t *testing.T) {
		t.Parallel()
		link := filepath.Join(t.TempDir(), "root-link")
		if err := os.Symlink(string(filepath.Separator), link); err != nil {
			t.Fatal(err)
		}
		abbr := newHomeAbbreviatorForDir(link)
		if got := abbr.abbreviate("/tmp/checkout"); got != "/tmp/checkout" {
			t.Fatalf("abbreviate(/tmp/checkout) = %q; want /tmp/checkout", got)
		}
	})

	t.Run("unset HOME in IO.Env leaves paths untouched", func(t *testing.T) {
		t.Parallel()
		abbr := newHomeAbbreviator(IO{Env: []string{"TERM=xterm"}})
		if got := abbr.abbreviate("/Users/alice/checkout"); got != "/Users/alice/checkout" {
			t.Fatalf("abbreviate = %q; want /Users/alice/checkout", got)
		}
	})
}

func TestStatusAbbreviatesHomePath(t *testing.T) {
	t.Parallel()

	repo, root := fixture(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	dir := stateDirectory(paths)

	base := testutil.TempDir(t)
	realHome := filepath.Join(base, "home", "alice")
	if err := os.MkdirAll(realHome, 0755); err != nil {
		t.Fatal(err)
	}
	linkHome := filepath.Join(base, "home-link")
	if err := os.Symlink(realHome, linkHome); err != nil {
		t.Fatal(err)
	}

	// Task 1: worktree uses symlink-resolved home, session uses literal HOME symlink.
	path1 := strings.TrimSpace(run(t, root, "create", "Home paths", "--body", "details"))
	content1 := strings.Replace(run(t, root, "show", "1", "--raw"), "Status: open", "Status: blocked", 1)
	if err := os.WriteFile(path1, []byte(content1), 0600); err != nil {
		t.Fatal(err)
	}
	wt1 := filepath.Join(realHome, "code", "tasks", ".agent-worktrees", "wt-1")
	sess1 := filepath.Join(linkHome, ".pi", "agent", "sessions", "s1.jsonl")
	if err := writeTaskSession(dir, 1, taskSession{
		Worktree:    wt1,
		SessionFile: sess1,
		Reason:      "kept " + wt1,
	}); err != nil {
		t.Fatal(err)
	}

	// Task 2: sibling path sharing prefix with HOME and path outside HOME stay full.
	path2 := strings.TrimSpace(run(t, root, "create", "Outside home", "--body", "details"))
	content2 := strings.Replace(run(t, root, "show", "2", "--raw"), "Status: open", "Status: blocked", 1)
	if err := os.WriteFile(path2, []byte(content2), 0600); err != nil {
		t.Fatal(err)
	}
	wt2 := filepath.Join(base, "home", "alice2", "wt-2")
	sess2 := filepath.Join(base, "other", "s2.jsonl")
	if err := writeTaskSession(dir, 2, taskSession{
		Worktree:    wt2,
		SessionFile: sess2,
	}); err != nil {
		t.Fatal(err)
	}

	env := testutil.EnvWithOverrides(nil, "HOME="+linkHome, "TERM=dumb")
	wantPlain := "EXAMPLE-1  blocked  Home paths\n" +
		"  Checkout: ~/code/tasks/.agent-worktrees/wt-1\n" +
		"  Session: ~/.pi/agent/sessions/s1.jsonl\n" +
		"  kept " + wt1 + "\n" +
		"EXAMPLE-2  blocked  Outside home\n" +
		"  Checkout: " + wt2 + "\n" +
		"  Session: " + sess2 + "\n"

	for _, name := range []string{"status", "st"} {
		t.Run(name+" piped", func(t *testing.T) {
			t.Parallel()
			var out, diag bytes.Buffer
			if err := Run(context.Background(), root, []string{name}, IO{Out: &out, Err: &diag, Env: env}); err != nil {
				t.Fatalf("%s failed: %v (%s)", name, err, diag.String())
			}
			if out.String() != wantPlain {
				t.Fatalf("%s output =\n%q\nwant:\n%q", name, out.String(), wantPlain)
			}
		})

		t.Run(name+" tty", func(t *testing.T) {
			t.Parallel()
			got, diag, err := outputTerminalEnv(t, root, env, name)
			if err != nil || diag != "" {
				t.Fatalf("%s tty = %q, %q, %v", name, got, diag, err)
			}
			if got != wantPlain {
				t.Fatalf("%s tty output =\n%q\nwant:\n%q", name, got, wantPlain)
			}
		})
	}

	t.Run("status --json keeps full paths", func(t *testing.T) {
		t.Parallel()
		var out, diag bytes.Buffer
		if err := Run(context.Background(), root, []string{"status", "--json"}, IO{Out: &out, Err: &diag, Env: env}); err != nil {
			t.Fatalf("status --json failed: %v (%s)", err, diag.String())
		}
		var report struct {
			Tasks []taskActivity `json:"tasks"`
		}
		if err := json.Unmarshal(out.Bytes(), &report); err != nil {
			t.Fatalf("unmarshal status --json: %v\n%s", err, out.String())
		}
		if len(report.Tasks) != 2 {
			t.Fatalf("got %d tasks, want 2: %+v", len(report.Tasks), report.Tasks)
		}
		if report.Tasks[0].Worktree != wt1 || report.Tasks[0].Session != sess1 {
			t.Fatalf("task 1 json paths = (%q, %q); want (%q, %q)", report.Tasks[0].Worktree, report.Tasks[0].Session, wt1, sess1)
		}
		if report.Tasks[1].Worktree != wt2 || report.Tasks[1].Session != sess2 {
			t.Fatalf("task 2 json paths = (%q, %q); want (%q, %q)", report.Tasks[1].Worktree, report.Tasks[1].Session, wt2, sess2)
		}
	})

	t.Run("unset HOME prints full paths", func(t *testing.T) {
		t.Parallel()
		var out, diag bytes.Buffer
		noHomeEnv := testutil.EnvWithOverrides(nil, "HOME", "TERM=dumb")
		if err := Run(context.Background(), root, []string{"status"}, IO{Out: &out, Err: &diag, Env: noHomeEnv}); err != nil {
			t.Fatalf("status without HOME failed: %v (%s)", err, diag.String())
		}
		if !strings.Contains(out.String(), "  Checkout: "+wt1+"\n") || !strings.Contains(out.String(), "  Session: "+sess1+"\n") {
			t.Fatalf("status without HOME did not preserve full paths:\n%s", out.String())
		}
	})

	t.Run("tty sanitizes control characters after home abbreviation", func(t *testing.T) {
		t.Parallel()
		repo2, root2 := fixture(t)
		p := strings.TrimSpace(run(t, root2, "create", "Dirty under home", "--body", "details"))
		c := strings.Replace(run(t, root2, "show", "1", "--raw"), "Status: open", "Status: blocked", 1)
		if err := os.WriteFile(p, []byte(c), 0600); err != nil {
			t.Fatal(err)
		}
		paths2, err := repo2.Paths()
		if err != nil {
			t.Fatal(err)
		}
		dir2 := stateDirectory(paths2)
		if err := writeTaskSession(dir2, 1, taskSession{
			Worktree:    filepath.Join(realHome, "wt-\x1b]52;c;ZGF0YQ==\x07\u009b31m1\x1b[0m"),
			SessionFile: filepath.Join(linkHome, "sess-\x1b]0;title\x1b\x1b\\.jsonl"),
		}); err != nil {
			t.Fatal(err)
		}
		got, diag, err := outputTerminalEnv(t, root2, env, "status")
		if err != nil || diag != "" {
			t.Fatalf("status tty = %q, %q, %v", got, diag, err)
		}
		want := "EXAMPLE-1  blocked  Dirty under home\n" +
			"  Checkout: ~/wt-1\n" +
			"  Session: ~/sess-.jsonl\n"
		if got != want {
			t.Fatalf("status tty =\n%q\nwant:\n%q", got, want)
		}
	})

	t.Run("status --watch abbreviates home paths", func(t *testing.T) {
		t.Parallel()
		now := time.Date(2026, 4, 1, 10, 0, 10, 0, time.UTC)
		lines := renderWatchLines(
			presentation{interactive: true, styled: false},
			newHomeAbbreviatorForDir(linkHome),
			store.Prefix("EX"),
			len(wt1)+60,
			watchSnapshot{
				tasks: []watchedTask{
					{
						info: taskActivity{
							Number:   1,
							Title:    "Watched task",
							Status:   "active",
							Worktree: filepath.Join(realHome, "wt-\x1b]52;c;abc\x071"),
							Session:  filepath.Join(linkHome, ".pi", "sess.jsonl"),
							Reason:   "note " + wt1,
						},
						activity: tail.Activity{
							Description: "Reading " + wt1,
							At:          now.Add(-1500 * time.Millisecond),
						},
						hasActivity: true,
					},
					{
						info: taskActivity{
							Number:   2,
							Title:    "Outside home",
							Status:   "blocked",
							Worktree: wt2,
							Session:  sess2,
						},
					},
				},
			},
			now,
		)
		wantLines := []string{
			"EX-1  active  Watched task",
			"  Checkout: ~/wt-1",
			"  Session: ~/.pi/sess.jsonl",
			"  Last activity (1.5s): Reading " + wt1,
			"  note " + wt1,
			"EX-2  blocked  Outside home",
			"  Checkout: " + wt2,
			"  Session: " + sess2,
		}
		if strings.Join(lines, "\n") != strings.Join(wantLines, "\n") {
			t.Fatalf("renderWatchLines =\n%q\nwant:\n%q", lines, wantLines)
		}

		// Also verify watchStatus wires IO.Env HOME through to rendered frames.
		repoW, rootW := fixture(t)
		run(t, rootW, "create", "Live home task", "--body", "details")
		pathsW, err := repoW.Paths()
		if err != nil {
			t.Fatal(err)
		}
		dirW := stateDirectory(pathsW)
		if err := writeTaskSession(dirW, 1, taskSession{
			Worktree:    wt1,
			Branch:      "refs/heads/task/example-1-a",
			SessionFile: sess1,
		}); err != nil {
			t.Fatal(err)
		}
		lock, err := state.TryLock(runLockPath(dirW, 1))
		if err != nil {
			t.Fatal(err)
		}
		defer lock.Close()

		ctx, cancel := context.WithCancel(context.Background())
		var frames recordedWatchFrames
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(time.Duration) (<-chan time.Time, func()) {
				cancel()
				ch := make(chan time.Time)
				return ch, func() {}
			},
		}
		inspector := store.NewInspector(repoW)
		defer inspector.Close()
		err = watchStatus(ctx, dirW, inspector, store.Prefix("EXAMPLE"), IO{
			Out: &frames,
			Env: testutil.EnvWithOverrides(nil, "HOME="+linkHome, "TERM=xterm", "NO_COLOR=1"),
		}, clock, nil)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		output := strings.Join(frames.writes, "")
		if !strings.Contains(output, "  Checkout: ~/code/tasks/.agent-worktrees/wt-1") {
			t.Fatalf("watchStatus output missing abbreviated checkout:\n%q", output)
		}
		if !strings.Contains(output, "  Session: ~/.pi/agent/sessions/s1.jsonl") {
			t.Fatalf("watchStatus output missing abbreviated session:\n%q", output)
		}
	})
}
