package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/rivo/uniseg"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/tail"
	"github.com/wincent/tasks/internal/terminal"
	"github.com/wincent/tasks/internal/testutil"
)

func TestFormatActivityDurationAndStep(t *testing.T) {
	t.Parallel()
	cases := []struct {
		d               time.Duration
		wantActivity    string
		wantActStep     time.Duration
		wantElapsed     string
		wantElapsedStep time.Duration
	}{
		{-2 * time.Minute, "0.0s", 100 * time.Millisecond, "0s", time.Second},
		{-500 * time.Millisecond, "0.0s", 100 * time.Millisecond, "0s", time.Second},
		{0, "0.0s", 100 * time.Millisecond, "0s", time.Second},
		{50 * time.Millisecond, "0.0s", 50 * time.Millisecond, "0s", 950 * time.Millisecond},
		{99 * time.Millisecond, "0.0s", 1 * time.Millisecond, "0s", 901 * time.Millisecond},
		{100 * time.Millisecond, "0.1s", 100 * time.Millisecond, "0s", 900 * time.Millisecond},
		{1400 * time.Millisecond, "1.4s", 100 * time.Millisecond, "1s", 600 * time.Millisecond},
		{1500 * time.Millisecond, "1.5s", 100 * time.Millisecond, "1s", 500 * time.Millisecond},
		{1540 * time.Millisecond, "1.5s", 60 * time.Millisecond, "1s", 460 * time.Millisecond},
		{29900 * time.Millisecond, "29.9s", 100 * time.Millisecond, "29s", 100 * time.Millisecond},
		{29999 * time.Millisecond, "29.9s", 1 * time.Millisecond, "29s", 1 * time.Millisecond},
		{30 * time.Second, "30s", time.Second, "30s", time.Second},
		{30250 * time.Millisecond, "30s", 750 * time.Millisecond, "30s", 750 * time.Millisecond},
		{30999 * time.Millisecond, "30s", 1 * time.Millisecond, "30s", 1 * time.Millisecond},
		{31 * time.Second, "31s", time.Second, "31s", time.Second},
		{35 * time.Second, "35s", time.Second, "35s", time.Second},
		{115 * time.Second, "115s", time.Second, "115s", time.Second},
		{119 * time.Second, "119s", time.Second, "119s", time.Second},
		{119999 * time.Millisecond, "119s", 1 * time.Millisecond, "119s", 1 * time.Millisecond},
		{120 * time.Second, "2m0s", time.Second, "2m0s", time.Second},
		{125400 * time.Millisecond, "2m5s", 600 * time.Millisecond, "2m5s", 600 * time.Millisecond},
		{130 * time.Second, "2m10s", time.Second, "2m10s", time.Second},
		{59*time.Minute + 30*time.Second, "59m30s", time.Second, "59m30s", time.Second},
		{time.Hour, "1h0m0s", time.Second, "1h0m0s", time.Second},
		{time.Hour + 5*time.Minute + 15*time.Second, "1h5m15s", time.Second, "1h5m15s", time.Second},
	}
	for _, tc := range cases {
		if got := formatActivityDuration(tc.d); got != tc.wantActivity {
			t.Errorf("formatActivityDuration(%v) = %q, want %q", tc.d, got, tc.wantActivity)
		}
		if got := nextActivityStep(tc.d); got != tc.wantActStep {
			t.Errorf("nextActivityStep(%v) = %v, want %v", tc.d, got, tc.wantActStep)
		}
		if got := formatElapsedDuration(tc.d); got != tc.wantElapsed {
			t.Errorf("formatElapsedDuration(%v) = %q, want %q", tc.d, got, tc.wantElapsed)
		}
		if got := nextElapsedStep(tc.d); got != tc.wantElapsedStep {
			t.Errorf("nextElapsedStep(%v) = %v, want %v", tc.d, got, tc.wantElapsedStep)
		}
	}
}

func TestNextWatchWaitCumulativeTimerAlignment(t *testing.T) {
	t.Parallel()
	now := time.Date(2026, 4, 1, 10, 5, 0, 0, time.UTC)

	cases := []struct {
		name           string
		snapshot       watchSnapshot
		wantWait       time.Duration
		wantPollOnWake bool
	}{
		{
			name: "active-no-activity-aligns-to-1s-boundary",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:       taskActivity{Number: 1, Status: "active"},
					elapsed:    0,
					startedAt:  now.Add(-1900 * time.Millisecond),
					hasElapsed: true,
					ticking:    true,
				}},
			},
			wantWait:       100 * time.Millisecond,
			wantPollOnWake: false,
		},
		{
			name: "active-no-activity-does-not-schedule-10hz",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:       taskActivity{Number: 1, Status: "active"},
					elapsed:    0,
					startedAt:  now.Add(-1500 * time.Millisecond),
					hasElapsed: true,
					ticking:    true,
				}},
			},
			wantWait:       watchPollInterval,
			wantPollOnWake: true,
		},
		{
			name: "active-no-activity-equal-to-poll-interval-keeps-poll",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:       taskActivity{Number: 1, Status: "active"},
					elapsed:    0,
					startedAt:  now.Add(-1750 * time.Millisecond),
					hasElapsed: true,
					ticking:    true,
				}},
			},
			wantWait:       watchPollInterval,
			wantPollOnWake: true,
		},
		{
			name: "active-resumed-with-prior-elapsed-ms-aligns",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:       taskActivity{Number: 1, Status: "active"},
					elapsed:    90500 * time.Millisecond,
					startedAt:  now.Add(-350 * time.Millisecond),
					hasElapsed: true,
					ticking:    true,
				}},
			},
			wantWait:       150 * time.Millisecond,
			wantPollOnWake: false,
		},
		{
			name: "active-with-slow-activity-uses-earlier-elapsed-boundary",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:        taskActivity{Number: 1, Status: "active"},
					activity:    tail.Activity{Description: "Running bash...", At: now.Add(-45200 * time.Millisecond)},
					hasActivity: true,
					elapsed:     120 * time.Second,
					startedAt:   now.Add(-900 * time.Millisecond),
					hasElapsed:  true,
					ticking:     true,
				}},
			},
			wantWait:       100 * time.Millisecond,
			wantPollOnWake: false,
		},
		{
			name: "active-with-slow-activity-uses-earlier-activity-boundary",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:        taskActivity{Number: 1, Status: "active"},
					activity:    tail.Activity{Description: "Running bash...", At: now.Add(-45950 * time.Millisecond)},
					hasActivity: true,
					elapsed:     120 * time.Second,
					startedAt:   now.Add(-900 * time.Millisecond),
					hasElapsed:  true,
					ticking:     true,
				}},
			},
			wantWait:       50 * time.Millisecond,
			wantPollOnWake: false,
		},
		{
			name: "active-clock-skew-negative-delta-clamps",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:       taskActivity{Number: 1, Status: "active"},
					elapsed:    0,
					startedAt:  now.Add(500 * time.Millisecond),
					hasElapsed: true,
					ticking:    true,
				}},
			},
			wantWait:       watchPollInterval,
			wantPollOnWake: true,
		},
		{
			name: "blocked-frozen-does-not-trigger-timer-wakeup",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:       taskActivity{Number: 1, Status: "blocked"},
					elapsed:    1900 * time.Millisecond,
					hasElapsed: true,
					ticking:    false,
				}},
			},
			wantWait:       watchPollInterval,
			wantPollOnWake: true,
		},
		{
			name: "blocked-frozen-with-slow-activity-ignores-elapsed-boundary",
			snapshot: watchSnapshot{
				tasks: []watchedTask{{
					info:        taskActivity{Number: 1, Status: "blocked"},
					activity:    tail.Activity{Description: "Finished bash.", At: now.Add(-45200 * time.Millisecond)},
					hasActivity: true,
					elapsed:     252900 * time.Millisecond,
					hasElapsed:  true,
					ticking:     false,
				}},
			},
			wantWait:       watchPollInterval,
			wantPollOnWake: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wait, poll := nextWatchWait(tc.snapshot, now)
			if wait != tc.wantWait || poll != tc.wantPollOnWake {
				t.Fatalf("nextWatchWait() = (%v, %v), want (%v, %v)", wait, poll, tc.wantWait, tc.wantPollOnWake)
			}
		})
	}
}

func TestStatusWatchRequiresInteractiveTerminalAndValidation(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)

	for _, name := range []string{"status", "st"} {
		t.Run(name+"-json-watch-conflict", func(t *testing.T) {
			t.Parallel()
			out, diag, err := invoke(root, "", name, "--json", "--watch")
			if err == nil || ExitCode(err) != 2 || out != "" || diag != "" || !strings.Contains(err.Error(), "--json and --watch are mutually exclusive") {
				t.Fatalf("%s --json --watch: out=%q diag=%q err=%v (code %d)", name, out, diag, err, ExitCode(err))
			}
		})

		t.Run(name+"-piped", func(t *testing.T) {
			t.Parallel()
			out, diag, err := invoke(root, "", name, "--watch")
			if err == nil || ExitCode(err) != 1 || out != "" || diag != "" || !strings.Contains(err.Error(), "requires an interactive terminal") {
				t.Fatalf("%s --watch piped: out=%q diag=%q err=%v (code %d)", name, out, diag, err, ExitCode(err))
			}
		})
	}

	t.Run("stdin-not-tty", func(t *testing.T) {
		t.Parallel()
		slave, readTTY := testutil.CapturePTY(t, 80)
		var diag bytes.Buffer
		err := Run(context.Background(), root, []string{"status", "--watch"}, IO{
			In:  strings.NewReader(""),
			Out: slave,
			Err: &diag,
			Env: testutil.EnvWithOverrides(nil, "TERM=xterm"),
		})
		got := readTTY()
		if err == nil || ExitCode(err) != 1 || got != "" || diag.Len() != 0 || !strings.Contains(err.Error(), "requires an interactive terminal") {
			t.Fatalf("stdin-not-tty: out=%q diag=%q err=%v (code %d)", got, diag.String(), err, ExitCode(err))
		}
	})

	t.Run("stdout-not-tty", func(t *testing.T) {
		t.Parallel()
		slave, readTTY := testutil.CapturePTY(t, 80)
		var out, diag bytes.Buffer
		err := Run(context.Background(), root, []string{"status", "--watch"}, IO{
			In:  slave,
			Out: &out,
			Err: &diag,
			Env: testutil.EnvWithOverrides(nil, "TERM=xterm"),
		})
		_ = readTTY()
		if err == nil || ExitCode(err) != 1 || out.Len() != 0 || diag.Len() != 0 || !strings.Contains(err.Error(), "requires an interactive terminal") {
			t.Fatalf("stdout-not-tty: out=%q diag=%q err=%v (code %d)", out.String(), diag.String(), err, ExitCode(err))
		}
	})

	t.Run("dumb-terminal", func(t *testing.T) {
		t.Parallel()
		got, diag, err := captureTerminalEnv(t, root, true, testutil.EnvWithOverrides(nil, "TERM=dumb"), "status", "--watch")
		if err == nil || ExitCode(err) != 1 || got != "" || diag != "" || !strings.Contains(err.Error(), "requires an interactive terminal") {
			t.Fatalf("dumb-terminal: out=%q diag=%q err=%v (code %d)", got, diag, err, ExitCode(err))
		}
	})

	t.Run("help", func(t *testing.T) {
		t.Parallel()
		for _, name := range []string{"status", "st"} {
			help := run(t, root, name, "--help")
			if !strings.Contains(help, "--watch") {
				t.Fatalf("%s --help missing --watch:\n%s", name, help)
			}
		}
	})
}

type recordedWatchFrames struct {
	mu     sync.Mutex
	writes []string
}

func (r *recordedWatchFrames) Write(p []byte) (int, error) {
	r.mu.Lock()
	r.writes = append(r.writes, string(p))
	r.mu.Unlock()
	return len(p), nil
}

func appendWatchSessionEntry(t *testing.T, sessionFile, entry string) {
	t.Helper()
	f, err := os.OpenFile(sessionFile, os.O_WRONLY|os.O_APPEND, 0600)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if _, err := f.WriteString(entry + "\n"); err != nil {
		t.Fatal(err)
	}
}

func TestWatchStatusUpdateCadenceAndTransitions(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "First parallel task", "--body", "requirements")
	run(t, root, "create", "Second parallel task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	sess1 := writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"go test"}}]}}`,
	)
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

	var lock2 *state.Lock
	var mergeLock *state.Lock
	defer func() {
		if lock2 != nil {
			lock2.Close()
		}
		if mergeLock != nil {
			mergeLock.Close()
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// Scripted virtual clock that advances through sub-30s (0.1s), >=30s (1s),
	// new session activity, parallel tasks, merge lock, and idle state.
	now := t0.Add(1400 * time.Millisecond)
	step := 0
	var waits []time.Duration
	var frames recordedWatchFrames

	clock := watchClock{
		now: func() time.Time { return now },
		after: func(d time.Duration) (<-chan time.Time, func()) {
			waits = append(waits, d)
			step++
			switch step {
			case 1:
				// Advance by requested 0.1s step: 1.4s -> 1.5s.
				now = now.Add(d)
			case 2:
				// Jump to 29.9s (still under 30s).
				now = t0.Add(29900 * time.Millisecond)
			case 3:
				// Advance by requested 0.1s step: 29.9s -> 30.0s.
				now = now.Add(d)
			case 4, 5, 6:
				// Advance 250ms polls across 30.25s, 30.50s, 30.75s: no redraws expected.
				now = now.Add(d)
			case 7:
				// Advance to 31.0s: redraws with "31s".
				now = now.Add(d)
			case 8:
				// Tool error + start second task in parallel.
				errAt := now
				appendWatchSessionEntry(t, sess1, `{"type":"message","timestamp":"`+errAt.Format(time.RFC3339Nano)+`","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","isError":true,"content":"failed"}}`)
				writeSessionFixture(t, directory, 2, root, "refs/heads/task/example-2-b", errAt,
					`{"type":"message","timestamp":"`+errAt.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c2","name":"codemode","arguments":{}}]}}`,
				)
				var err error
				lock2, err = state.TryLock(runLockPath(directory, 2))
				if err != nil {
					t.Fatal(err)
				}
				now = now.Add(200 * time.Millisecond)
			case 9:
				// Task 1 reports final summary; merge lock starts.
				doneAt := now
				appendWatchSessionEntry(t, sess1, `{"type":"message","timestamp":"`+doneAt.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"text","text":"Implemented EXAMPLE-1 on branch `+"`task/example-1-a`"+` in commit `+"`deadbeef`"+`.\n\nChecks passed."}]}}`)
				var err error
				mergeLock, err = state.TryLock(filepath.Join(directory, "merge.lock"))
				if err != nil {
					t.Fatal(err)
				}
				now = now.Add(300 * time.Millisecond)
			case 10:
				// Both runs and merge finish -> empty state.
				lock1.Close()
				lock2.Close()
				lock2 = nil
				mergeLock.Close()
				mergeLock = nil
				now = now.Add(500 * time.Millisecond)
			case 11:
				cancel()
			}
			ch := make(chan time.Time, 1)
			ch <- now
			return ch, func() {}
		},
	}

	inspector := store.NewInspector(repo)
	defer inspector.Close()
	err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, clock, nil)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("watchStatus err = %v, want context.Canceled", err)
	}

	if len(frames.writes) < 2 {
		t.Fatalf("too few writes: %v", frames.writes)
	}
	if frames.writes[0] != watchEnter {
		t.Fatalf("first write = %q, want watchEnter", frames.writes[0])
	}
	if frames.writes[len(frames.writes)-1] != watchLeave {
		t.Fatalf("last write = %q, want watchLeave", frames.writes[len(frames.writes)-1])
	}

	// Verify exact wait cadence:
	// step 1 (1.4s): 100ms, step 2 (1.5s): 100ms, step 3 (29.9s): 100ms,
	// steps 4-7 (30.0s..30.75s): 250ms each.
	wantWaits := []time.Duration{
		100 * time.Millisecond,
		100 * time.Millisecond,
		100 * time.Millisecond,
		250 * time.Millisecond,
		250 * time.Millisecond,
		250 * time.Millisecond,
		250 * time.Millisecond,
	}
	for i, want := range wantWaits {
		if waits[i] != want {
			t.Errorf("wait[%d] = %v, want %v (all waits: %v)", i, waits[i], want, waits)
		}
	}
	if lastWait := waits[len(waits)-1]; lastWait != watchIdlePollInterval {
		t.Errorf("idle wait = %v, want %v (all waits: %v)", lastWait, watchIdlePollInterval, waits)
	}

	rendered := frames.writes[1 : len(frames.writes)-1]
	// Because 30.25s, 30.50s, and 30.75s produce the same "30s" frame, there must
	// be exactly 8 distinct rendered frames:
	// 0: 1.4s Running bash...
	// 1: 1.5s Running bash...
	// 2: 29.9s Running bash...
	// 3: 30s Running bash...
	// 4: 31s Running bash...
	// 5: task 1 error (0.2s) + task 2 Running codemode... (0.2s)
	// 6: merging + task 1 Implemented EXAMPLE-1... (0.3s) + task 2 Running codemode... (0.5s)
	// 7: No active runs, merges or blocked tasks.
	if len(rendered) != 8 {
		t.Fatalf("got %d rendered frames, want 8:\n%q", len(rendered), rendered)
	}

	expectations := []struct {
		index    int
		contains []string
	}{
		{0, []string{"EXAMPLE-1  active  First parallel task", "  Checkout: " + root, "  Session: " + sess1, "  Last activity (1.4s): Running bash..."}},
		{1, []string{"  Last activity (1.5s): Running bash..."}},
		{2, []string{"  Last activity (29.9s): Running bash..."}},
		{3, []string{"  Last activity (30s): Running bash..."}},
		{4, []string{"  Last activity (31s): Running bash..."}},
		{5, []string{
			"EXAMPLE-1  active  First parallel task",
			"  Last activity (0.2s): bash reported an error (see `tasks tail`).",
			"EXAMPLE-2  active  Second parallel task",
			"  Last activity (0.2s): Running codemode...",
		}},
		{6, []string{
			"A local merge operation is in progress.",
			"  Last activity (0.3s): Implemented EXAMPLE-1 on branch `task/example-1-a` in commit `deadbeef`.",
			"  Last activity (0.5s): Running codemode...",
		}},
		{7, []string{"No active runs, merges or blocked tasks."}},
	}
	for _, exp := range expectations {
		for _, want := range exp.contains {
			if !strings.Contains(rendered[exp.index], want) {
				t.Errorf("frame[%d] missing %q:\n%q", exp.index, want, rendered[exp.index])
			}
		}
	}
}

func TestRenderWatchLinesWidthAndSanitization(t *testing.T) {
	t.Parallel()
	now := time.Date(2026, 4, 1, 10, 0, 10, 0, time.UTC)
	snapshot := watchSnapshot{
		tasks: []watchedTask{
			{
				info: taskActivity{
					Number:   100,
					Title:    "Title\x1b[31m",
					Status:   "active",
					Worktree: "/tmp/wt-\x1b]52;c;abc\x07",
					Session:  "/tmp/sess.jsonl",
				},
				activity: tail.Activity{
					Description: "Implemented EX-100 on branch `task/ex-100-492215883` in commit `deadbeef` with extra trailing words.",
					At:          now.Add(-1500 * time.Millisecond),
				},
				hasActivity: true,
			},
		},
	}
	p := presentation{interactive: true, styled: false}
	lines := renderWatchLines(p, homeAbbreviator{}, store.Prefix("EX"), 60, snapshot, now)
	if len(lines) != 4 {
		t.Fatalf("lines = %q", lines)
	}
	if lines[0] != "EX-100  active  Title" {
		t.Errorf("headline = %q", lines[0])
	}
	if lines[1] != "  Checkout: /tmp/wt-" {
		t.Errorf("checkout = %q", lines[1])
	}
	if lines[2] != "  Session: /tmp/sess.jsonl" {
		t.Errorf("session = %q", lines[2])
	}
	if !strings.HasPrefix(lines[3], "  Last activity (1.5s): Implemented EX-100") || !strings.HasSuffix(lines[3], "…") || len([]rune(lines[3])) > 60 {
		t.Errorf("activity line = %q (len %d)", lines[3], len([]rune(lines[3])))
	}
}

func TestStatusWatchInteractivePTY(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Live watched task", "--body", "requirements")
	run(t, root, "create", "Symlink session task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	started := time.Now().Add(-1500 * time.Millisecond)
	sess1 := writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", started,
		`{"type":"message","timestamp":"`+started.UTC().Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"main.go"}}]}}`,
	)
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { lock1.Close() })

	// Task 2 points to a symlinked session file; watch must reject it fail-closed
	// and omit Last activity without crashing.
	symlinkPath := filepath.Join(t.TempDir(), "link.jsonl")
	if err := os.Symlink(sess1, symlinkPath); err != nil {
		t.Fatal(err)
	}
	if err := writeTaskSession(directory, 2, taskSession{
		Worktree:    root,
		Branch:      "refs/heads/task/example-2-b",
		SessionFile: symlinkPath,
	}); err != nil {
		t.Fatal(err)
	}
	lock2, err := state.TryLock(runLockPath(directory, 2))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { lock2.Close() })

	for _, tc := range []struct {
		name    string
		cmd     string
		noColor string
		styled  bool
	}{
		{"styled", "status", "", true},
		{"alias-no-color", "st", "1", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			slave, readTTY := testutil.CapturePTYWithObserver(t, 120, func(output string) {
				if strings.Count(output, "\x1b[?2026h\x1b[H") >= 2 {
					cancel()
				}
			})
			var diag bytes.Buffer
			err := Run(ctx, root, []string{tc.cmd, "--watch"}, IO{
				In:  slave,
				Out: slave,
				Err: &diag,
				Env: testutil.EnvWithOverrides(nil, "XDG_CONFIG_HOME="+t.TempDir(), "TERM=xterm", "NO_COLOR="+tc.noColor, "TMUX", "TASKS_TERMINAL_STATUS"),
			})
			got := readTTY()
			if !errors.Is(err, context.Canceled) {
				t.Fatalf("Run err = %v, want Canceled (stderr=%q)", err, diag.String())
			}
			if diag.Len() != 0 {
				t.Fatalf("unexpected stderr: %q", diag.String())
			}
			if !strings.HasPrefix(got, watchEnter) || !strings.HasSuffix(got, watchLeave) {
				t.Fatalf("missing alt-screen framing in PTY output: %q", got)
			}
			if !strings.Contains(got, "Running read...") {
				t.Fatalf("missing task 1 activity in PTY output: %q", got)
			}
			if !strings.Contains(got, "Symlink session task") {
				t.Fatalf("missing task 2 in PTY output: %q", got)
			}
			// Verify at least 2 frames were rendered and task 2 never displays
			// task 1's activity via the symlinked session path.
			frameParts := strings.Split(got, "\x1b[?2026h\x1b[H")
			if len(frameParts)-1 < 2 {
				t.Fatalf("expected >= 2 watch frames, got %d:\n%q", len(frameParts)-1, got)
			}
			for i, frame := range frameParts[1:] {
				if count := strings.Count(frame, "Last activity ("); count != 1 {
					t.Fatalf("frame %d had %d Last activity lines (symlink leaked?):\n%q", i, count, frame)
				}
			}
			hasStyle := strings.Contains(got, "\x1b[36mactive\x1b[0m")
			if hasStyle != tc.styled {
				t.Fatalf("styled=%v, want %v in output:\n%q", hasStyle, tc.styled, got)
			}
		})
	}
}

func TestSessionActivityCacheRecoveryAndSafety(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	worktree := t.TempDir()
	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	t1 := t0.Add(5 * time.Second)
	t2 := t0.Add(10 * time.Second)

	sessPath := writeSessionFixture(t, dir, 1, worktree, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"edit"}]}}`,
	)
	record, err := readTaskSession(dir, 1)
	if err != nil || record == nil {
		t.Fatalf("readTaskSession: %v %+v", err, record)
	}

	cache := newSessionActivityCache()
	defer cache.close()

	act, ok := cache.poll(1, record, t0)
	if !ok || act.Description != "Running edit..." {
		t.Fatalf("initial poll = (%+v, %v)", act, ok)
	}

	// Atomically replace session file with a new valid session file.
	replacement := sessPath + ".new"
	header, _ := json.Marshal(map[string]any{
		"type":      "session",
		"version":   3,
		"id":        *record.SessionID,
		"cwd":       worktree,
		"timestamp": t0.Format(time.RFC3339Nano),
	})
	body := string(header) + "\n" + `{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"assistant","content":[{"type":"toolCall","id":"c2","name":"write"}]}}` + "\n"
	testutil.WriteFile(t, replacement, []byte(body))
	if err := os.Rename(replacement, sessPath); err != nil {
		t.Fatal(err)
	}

	act, ok = cache.poll(1, record, t1)
	if !ok || act.Description != "Running write..." || !act.At.Equal(t1) {
		t.Fatalf("replaced poll = (%+v, %v)", act, ok)
	}

	// Swap session file with a symlink -> must fail closed and drop activity.
	realTarget := filepath.Join(t.TempDir(), "target.jsonl")
	testutil.WriteFile(t, realTarget, []byte(body))
	if err := os.Remove(sessPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(realTarget, sessPath); err != nil {
		t.Fatal(err)
	}
	if act, ok := cache.poll(1, record, t2); ok {
		t.Fatalf("symlink swap unexpectedly returned activity %+v", act)
	}
}

func TestWatchStateCacheReuseAndInvalidation(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Cached watched task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"}]}}`,
	)

	inspector := store.NewInspector(repo)
	defer inspector.Close()
	tasks, err := inspector.Inspect(store.Prefix("EXAMPLE"))
	if err != nil {
		t.Fatal(err)
	}

	cache := newWatchStateCache(directory)
	cache.now = func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) }
	defer cache.close()

	// Initial idle collect reads directory and claim-1.json once.
	snap := cache.collect(tasks, nil, t0)
	if snap.err != nil || snap.merging || len(snap.tasks) != 0 {
		t.Fatalf("initial idle snapshot = %+v", snap)
	}
	if cache.dirReads != 1 || cache.claimReads != 1 {
		t.Fatalf("initial counts: dirReads=%d claimReads=%d, want 1/1", cache.dirReads, cache.claimReads)
	}

	// Repeated idle collects perform zero directory or claim reads.
	for range 5 {
		snap = cache.collect(tasks, nil, t0.Add(time.Second))
		if snap.err != nil || snap.merging || len(snap.tasks) != 0 {
			t.Fatalf("steady idle snapshot = %+v", snap)
		}
	}
	if cache.dirReads != 1 || cache.claimReads != 1 {
		t.Fatalf("steady idle counts: dirReads=%d claimReads=%d, want 1/1", cache.dirReads, cache.claimReads)
	}

	// Acquiring a run lock creates run-1.lock (1 dir read, 0 claim reads) and
	// surfaces task 1 as active.
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()
	snap = cache.collect(tasks, nil, t0.Add(2*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Status != "active" || !snap.tasks[0].hasActivity {
		t.Fatalf("active snapshot = %+v", snap)
	}
	if cache.dirReads != 2 || cache.claimReads != 1 {
		t.Fatalf("after lock create: dirReads=%d claimReads=%d, want 2/1", cache.dirReads, cache.claimReads)
	}

	// Releasing and reacquiring the permanent lock inode requires zero dir or
	// claim reads.
	if err := lock1.Close(); err != nil {
		t.Fatal(err)
	}
	snap = cache.collect(tasks, nil, t0.Add(3*time.Second))
	if snap.err != nil || len(snap.tasks) != 0 {
		t.Fatalf("released snapshot = %+v", snap)
	}
	if cache.dirReads != 2 || cache.claimReads != 1 {
		t.Fatalf("after lock release: dirReads=%d claimReads=%d, want 2/1", cache.dirReads, cache.claimReads)
	}

	// Updating claim-1.json invalidates only that claim cache entry.
	claimPath := taskSessionPath(directory, 1)
	if err := writeTaskSession(directory, 1, taskSession{
		Worktree: root,
		Branch:   "refs/heads/task/example-1-a",
		Reason:   "waiting for input",
	}); err != nil {
		t.Fatal(err)
	}
	lock2, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock2.Close()
	snap = cache.collect(tasks, nil, t0.Add(4*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "waiting for input" {
		t.Fatalf("updated claim snapshot = %+v", snap)
	}
	if cache.claimReads != 2 {
		t.Fatalf("after claim update: claimReads=%d, want 2", cache.claimReads)
	}

	// Swapping claim-1.json for a symlink must fail closed.
	target := filepath.Join(t.TempDir(), "claim-target.json")
	testutil.WriteFile(t, target, []byte(`{"worktree":"`+root+`"}`))
	if err := os.Remove(claimPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, claimPath); err != nil {
		t.Fatal(err)
	}
	snap = cache.collect(tasks, nil, t0.Add(5*time.Second))
	if snap.err == nil {
		t.Fatalf("expected symlink claim error, got %+v", snap)
	}
}

func TestWatchStateCacheRacyStatGuard(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Racy watched task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"}]}}`,
	)

	inspector := store.NewInspector(repo)
	defer inspector.Close()
	tasks, err := inspector.Inspect(store.Prefix("EXAMPLE"))
	if err != nil {
		t.Fatal(err)
	}

	dirInfo, err := os.Lstat(directory)
	if err != nil {
		t.Fatal(err)
	}
	now := dirInfo.ModTime()
	cache := newWatchStateCache(directory)
	cache.now = func() time.Time { return now }
	defer cache.close()

	// Freshly modified directory inside the racy window must not retain dirInfo.
	snap := cache.collect(tasks, nil, t0)
	if snap.err != nil || snap.merging || len(snap.tasks) != 0 {
		t.Fatalf("racy initial snapshot = %+v", snap)
	}
	if cache.dirReads != 1 || cache.claimReads != 1 || cache.dirInfo != nil {
		t.Fatalf("after racy initial collect: dirReads=%d claimReads=%d dirInfo=%v, want 1/1/nil", cache.dirReads, cache.claimReads, cache.dirInfo)
	}

	// At the exact boundary (age == RacyStatMargin): still must re-read
	// directory and unsettled claim-1.json.
	now = dirInfo.ModTime().Add(state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(time.Second))
	if snap.err != nil || len(snap.tasks) != 0 {
		t.Fatalf("boundary snapshot = %+v", snap)
	}
	if cache.dirReads != 2 || cache.claimReads != 2 || cache.dirInfo != nil {
		t.Fatalf("after boundary collect: dirReads=%d claimReads=%d dirInfo=%v, want 2/2/nil", cache.dirReads, cache.claimReads, cache.dirInfo)
	}

	// Backdating mtime via os.Chtimes leaves ctime fresh; must still refuse to cache.
	beforeChtimes := time.Now()
	past := dirInfo.ModTime().Add(-time.Hour)
	if err := os.Chtimes(directory, past, past); err != nil {
		t.Fatal(err)
	}
	now = beforeChtimes
	snap = cache.collect(tasks, nil, t0.Add(2*time.Second))
	if snap.err != nil || len(snap.tasks) != 0 {
		t.Fatalf("chtimed snapshot = %+v", snap)
	}
	if cache.dirReads != 3 || cache.dirInfo != nil {
		t.Fatalf("after backdated mtime with fresh ctime: dirReads=%d dirInfo=%v, want 3/nil", cache.dirReads, cache.dirInfo)
	}

	// Once strictly outside the racy window, one poll caches dirInfo and
	// subsequent steady-state polls perform zero directory reads.
	chtimedInfo, err := os.Lstat(directory)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(3*time.Second))
	if snap.err != nil || len(snap.tasks) != 0 {
		t.Fatalf("settling snapshot = %+v", snap)
	}
	if cache.dirReads != 4 || cache.dirInfo == nil || len(cache.claims) != 1 {
		t.Fatalf("after settling collect: dirReads=%d dirInfo=%v cachedClaims=%d, want 4/non-nil/1", cache.dirReads, cache.dirInfo, len(cache.claims))
	}
	settledClaimReads := cache.claimReads
	for range 5 {
		snap = cache.collect(tasks, nil, t0.Add(4*time.Second))
		if snap.err != nil || len(snap.tasks) != 0 {
			t.Fatalf("steady idle snapshot = %+v", snap)
		}
	}
	if cache.dirReads != 4 || cache.claimReads != settledClaimReads {
		t.Fatalf("steady-state counts: dirReads=%d claimReads=%d, want 4/%d", cache.dirReads, cache.claimReads, settledClaimReads)
	}

	// Stepping clock back into the racy window fails closed and re-reads.
	now = beforeChtimes
	snap = cache.collect(tasks, nil, t0.Add(5*time.Second))
	if snap.err != nil || len(snap.tasks) != 0 {
		t.Fatalf("backward clock snapshot = %+v", snap)
	}
	if cache.dirReads != 5 || cache.dirInfo != nil {
		t.Fatalf("after backward clock: dirReads=%d dirInfo=%v, want 5/nil", cache.dirReads, cache.dirInfo)
	}

	// Re-settle, then create run-1.lock and poll within its racy window:
	// cache invalidates, surfaces the active task, refuses to cache while fresh,
	// then settles into zero-readdir caching once past RacyStatMargin.
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	_ = cache.collect(tasks, nil, t0.Add(6*time.Second))
	if cache.dirReads != 6 || cache.dirInfo == nil {
		t.Fatalf("after re-settling: dirReads=%d dirInfo=%v, want 6/non-nil", cache.dirReads, cache.dirInfo)
	}
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()
	afterLockInfo, err := os.Lstat(directory)
	if err != nil {
		t.Fatal(err)
	}
	now = afterLockInfo.ModTime().Add(state.RacyStatMargin / 2)
	snap = cache.collect(tasks, nil, t0.Add(7*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Status != "active" {
		t.Fatalf("active racy snapshot = %+v", snap)
	}
	if cache.dirReads != 7 || cache.dirInfo != nil {
		t.Fatalf("after lock create (racy): dirReads=%d dirInfo=%v, want 7/nil", cache.dirReads, cache.dirInfo)
	}
	snap = cache.collect(tasks, nil, t0.Add(8*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 {
		t.Fatalf("second racy collect after lock = %+v", snap)
	}
	if cache.dirReads != 8 || cache.dirInfo != nil {
		t.Fatalf("second racy collect: dirReads=%d dirInfo=%v, want 8/nil", cache.dirReads, cache.dirInfo)
	}
	now = testutil.SettledAfter(afterLockInfo, state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(9*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 {
		t.Fatalf("settled collect after lock = %+v", snap)
	}
	if cache.dirReads != 9 || cache.dirInfo == nil {
		t.Fatalf("settled collect after lock: dirReads=%d dirInfo=%v, want 9/non-nil", cache.dirReads, cache.dirInfo)
	}
	for range 4 {
		snap = cache.collect(tasks, nil, t0.Add(10*time.Second))
		if snap.err != nil || len(snap.tasks) != 1 {
			t.Fatalf("post-lock steady snapshot = %+v", snap)
		}
	}
	if cache.dirReads != 9 {
		t.Fatalf("post-lock steady dirReads=%d, want 9", cache.dirReads)
	}

	// Symlinked state directory must never be cached even with settled timestamps.
	symlinkDir := filepath.Join(t.TempDir(), "state-link")
	if err := os.Symlink(directory, symlinkDir); err != nil {
		t.Fatal(err)
	}
	symlinkCache := newWatchStateCache(symlinkDir)
	symlinkCache.now = func() time.Time { return time.Now().Add(state.RacyStatMargin + time.Hour) }
	defer symlinkCache.close()
	_ = symlinkCache.readActivity()
	_ = symlinkCache.readActivity()
	if symlinkCache.dirReads != 2 || symlinkCache.dirInfo != nil {
		t.Fatalf("symlink state dir cached: dirReads=%d dirInfo=%v, want 2/nil", symlinkCache.dirReads, symlinkCache.dirInfo)
	}
}

func TestWatchStateCacheClaimRacyStatGuard(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Racy claim task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	claimPath := taskSessionPath(directory, 1)
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

	reasonOne := []byte(`{"worktree":"` + root + `","branch":"refs/heads/task/example-1-a","reason":"step-1"}` + "\n")
	reasonTwo := []byte(`{"worktree":"` + root + `","branch":"refs/heads/task/example-1-a","reason":"step-2"}` + "\n")
	if len(reasonOne) != len(reasonTwo) {
		t.Fatalf("test fixture length mismatch: %d vs %d", len(reasonOne), len(reasonTwo))
	}
	testutil.WriteFile(t, claimPath, reasonOne)

	inspector := store.NewInspector(repo)
	defer inspector.Close()
	tasks, err := inspector.Inspect(store.Prefix("EXAMPLE"))
	if err != nil {
		t.Fatal(err)
	}

	claimInfo, err := os.Lstat(claimPath)
	if err != nil {
		t.Fatal(err)
	}
	now := claimInfo.ModTime()
	cache := newWatchStateCache(directory)
	cache.now = func() time.Time { return now }
	defer cache.close()

	// Initial collect inside the racy window reads claim-1.json without caching it.
	snap := cache.collect(tasks, nil, t0)
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-1" {
		t.Fatalf("racy initial snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 1 || cached {
		t.Fatalf("after racy initial collect: claimReads=%d cached=%v, want 1/false", cache.claimReads, cached)
	}

	// At the exact boundary (age == RacyStatMargin): still must re-read claim-1.json.
	now = claimInfo.ModTime().Add(state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-1" {
		t.Fatalf("boundary snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 2 || cached {
		t.Fatalf("after boundary collect: claimReads=%d cached=%v, want 2/false", cache.claimReads, cached)
	}

	// Same-inode, same-size in-place edit while unsettled is observed immediately
	// and remains uncached until settled.
	if err := os.WriteFile(claimPath, reasonTwo, 0600); err != nil {
		t.Fatal(err)
	}
	editedInfo, err := os.Lstat(claimPath)
	if err != nil {
		t.Fatal(err)
	}
	if !os.SameFile(claimInfo, editedInfo) || claimInfo.Size() != editedInfo.Size() {
		t.Fatalf("expected same-inode same-size edit: before=%v(%d) after=%v(%d)", claimInfo, claimInfo.Size(), editedInfo, editedInfo.Size())
	}
	now = editedInfo.ModTime().Add(state.RacyStatMargin / 2)
	snap = cache.collect(tasks, nil, t0.Add(2*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-2" {
		t.Fatalf("racy post-edit snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 3 || cached {
		t.Fatalf("after racy post-edit collect: claimReads=%d cached=%v, want 3/false", cache.claimReads, cached)
	}

	// Backdating mtime via os.Chtimes leaves ctime fresh; ctime must block caching.
	beforeChtimes := time.Now()
	past := editedInfo.ModTime().Add(-time.Hour)
	if err := os.Chtimes(claimPath, past, past); err != nil {
		t.Fatal(err)
	}
	now = beforeChtimes
	snap = cache.collect(tasks, nil, t0.Add(3*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-2" {
		t.Fatalf("chtimed snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 4 || cached {
		t.Fatalf("after backdated mtime with fresh ctime: claimReads=%d cached=%v, want 4/false", cache.claimReads, cached)
	}

	// Once strictly outside the racy window, one poll caches claim-1.json and
	// subsequent steady-state polls perform zero claim reads.
	chtimedInfo, err := os.Lstat(claimPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(4*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-2" {
		t.Fatalf("settling snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 5 || !cached {
		t.Fatalf("after settling collect: claimReads=%d cached=%v, want 5/true", cache.claimReads, cached)
	}
	for range 4 {
		snap = cache.collect(tasks, nil, t0.Add(5*time.Second))
		if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-2" {
			t.Fatalf("steady snapshot = %+v", snap)
		}
	}
	if cache.claimReads != 5 {
		t.Fatalf("steady-state claimReads=%d, want 5", cache.claimReads)
	}

	// Stepping clock back into the racy window refuses cached reuse even though
	// SameVersion matches, re-reads, and evicts the cached entry.
	now = beforeChtimes
	snap = cache.collect(tasks, nil, t0.Add(6*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-2" {
		t.Fatalf("backward clock snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 6 || cached {
		t.Fatalf("after backward clock: claimReads=%d cached=%v, want 6/false", cache.claimReads, cached)
	}

	// Re-settle, apply another same-size in-place edit within the racy window,
	// verify immediate eviction and observation, then re-settle into caching.
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(7*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-2" {
		t.Fatalf("re-settling snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 7 || !cached {
		t.Fatalf("after re-settling: claimReads=%d cached=%v, want 7/true", cache.claimReads, cached)
	}
	if err := os.WriteFile(claimPath, reasonOne, 0600); err != nil {
		t.Fatal(err)
	}
	revertedInfo, err := os.Lstat(claimPath)
	if err != nil {
		t.Fatal(err)
	}
	now = revertedInfo.ModTime().Add(state.RacyStatMargin / 2)
	snap = cache.collect(tasks, nil, t0.Add(8*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-1" {
		t.Fatalf("racy post-revert snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 8 || cached {
		t.Fatalf("after racy post-revert: claimReads=%d cached=%v, want 8/false", cache.claimReads, cached)
	}
	snap = cache.collect(tasks, nil, t0.Add(9*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-1" {
		t.Fatalf("second racy post-revert snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 9 || cached {
		t.Fatalf("after second racy post-revert: claimReads=%d cached=%v, want 9/false", cache.claimReads, cached)
	}
	now = testutil.SettledAfter(revertedInfo, state.RacyStatMargin)
	snap = cache.collect(tasks, nil, t0.Add(10*time.Second))
	if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-1" {
		t.Fatalf("settled post-revert snapshot = %+v", snap)
	}
	if _, cached := cache.claims[1]; cache.claimReads != 10 || !cached {
		t.Fatalf("after settled post-revert: claimReads=%d cached=%v, want 10/true", cache.claimReads, cached)
	}
	for range 3 {
		snap = cache.collect(tasks, nil, t0.Add(11*time.Second))
		if snap.err != nil || len(snap.tasks) != 1 || snap.tasks[0].info.Reason != "step-1" {
			t.Fatalf("post-revert steady snapshot = %+v", snap)
		}
	}
	if cache.claimReads != 10 {
		t.Fatalf("post-revert steady claimReads=%d, want 10", cache.claimReads)
	}
}

func TestWatchStatusDecouplesDisplayTicksFromStatePolls(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Fast timer task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	sess1 := writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"}]}}`,
	)
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// Advance 100ms at a time: 1.4s -> 1.5s -> 1.6s -> 1.7s.
	// Append a new session entry right after the 1.4s initial poll:
	// - 1.5s (+100ms) and 1.6s (+200ms) are display-only ticks (must still
	//   redraw 1.5s and 1.6s without polling the filesystem).
	// - 1.7s (+300ms >= 250ms) triggers a state poll and picks up the new entry.
	now := t0.Add(1400 * time.Millisecond)
	step := 0
	var frames recordedWatchFrames
	clock := watchClock{
		now: func() time.Time { return now },
		after: func(d time.Duration) (<-chan time.Time, func()) {
			step++
			switch step {
			case 1:
				appendWatchSessionEntry(t, sess1, `{"type":"message","timestamp":"`+t0.Add(1450*time.Millisecond).Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c2","name":"edit"}]}}`)
				now = now.Add(d) // 1.5s
			case 2:
				now = now.Add(d) // 1.6s
			case 3:
				now = now.Add(d) // 1.7s
			case 4:
				cancel()
			}
			ch := make(chan time.Time, 1)
			ch <- now
			return ch, func() {}
		},
	}

	inspector := store.NewInspector(repo)
	defer inspector.Close()
	err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, clock, nil)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("watchStatus err = %v, want context.Canceled", err)
	}
	rendered := frames.writes[1 : len(frames.writes)-1]
	if len(rendered) != 4 {
		t.Fatalf("got %d rendered frames, want 4:\n%q", len(rendered), rendered)
	}
	wantSubstrings := []string{
		"Last activity (1.4s): Running read...",
		"Last activity (1.5s): Running read...",
		"Last activity (1.6s): Running read...",
		"Last activity (0.2s): Running edit...",
	}
	for i, want := range wantSubstrings {
		if !strings.Contains(rendered[i], want) {
			t.Errorf("frame[%d] missing %q:\n%q", i, want, rendered[i])
		}
	}
}

func TestRenderWatchLinesCumulativeDurationStyling(t *testing.T) {
	t.Parallel()
	now := time.Date(2026, 4, 1, 10, 5, 0, 0, time.UTC)
	snapshot := watchSnapshot{
		tasks: []watchedTask{
			{
				info:       taskActivity{Number: 1, Title: "Active task", Status: "active"},
				elapsed:    4 * time.Minute,
				startedAt:  now.Add(-12900 * time.Millisecond),
				hasElapsed: true,
				ticking:    true,
			},
			{
				info:       taskActivity{Number: 2, Title: "Blocked task", Status: "blocked"},
				elapsed:    4*time.Minute + 12*time.Second,
				hasElapsed: true,
				ticking:    false,
			},
			{
				info:       taskActivity{Number: 3, Title: "Legacy task", Status: "active"},
				hasElapsed: false,
			},
		},
	}

	plain := renderWatchLines(presentation{interactive: true, styled: false}, homeAbbreviator{}, store.Prefix("EXAMPLE"), 80, snapshot, now)
	wantPlain := []string{
		"EXAMPLE-1  active (4m12s)  Active task",
		"EXAMPLE-2  blocked (4m12s)  Blocked task",
		"EXAMPLE-3  active  Legacy task",
	}
	if len(plain) != len(wantPlain) {
		t.Fatalf("plain lines = %q, want %q", plain, wantPlain)
	}
	for i := range wantPlain {
		if plain[i] != wantPlain[i] {
			t.Errorf("plain[%d] = %q, want %q", i, plain[i], wantPlain[i])
		}
	}

	styled := renderWatchLines(presentation{interactive: true, styled: true}, homeAbbreviator{}, store.Prefix("EXAMPLE"), 80, snapshot, now)
	if !strings.Contains(styled[0], "\x1b[36mactive\x1b[0m (4m12s)") {
		t.Errorf("styled active line = %q", styled[0])
	}
	if !strings.Contains(styled[1], "\x1b[33mblocked\x1b[0m (4m12s)") {
		t.Errorf("styled blocked line = %q", styled[1])
	}
	if strings.Contains(styled[2], "(") {
		t.Errorf("styled legacy line unexpectedly has duration: %q", styled[2])
	}
}

func TestWatchStatusCumulativeExecutionTimeAndCrashCapping(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Ticking active task", "--body", "requirements")
	run(t, root, "create", "Frozen blocked task", "--body", "requirements")
	run(t, root, "create", "Crashed with activity", "--body", "requirements")
	run(t, root, "create", "Crashed without activity", "--body", "requirements")
	run(t, root, "create", "Legacy active task", "--body", "requirements")

	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)
	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)

	// Task 1: active, prior elapsed 118.5s, started_at t0, old activity (>30s ago)
	// so cumulative timer drives the 1s boundary wakeup.
	writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", t0.Add(-40*time.Second),
		`{"type":"message","timestamp":"`+t0.Add(-40*time.Second).Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash"}]}}`,
	)
	rec1, err := readTaskSession(directory, 1)
	if err != nil || rec1 == nil {
		t.Fatalf("readTaskSession(1): %v %+v", err, rec1)
	}
	rec1.setElapsedDuration(118500 * time.Millisecond)
	rec1.startRun(t0)
	if err := writeTaskSession(directory, 1, *rec1); err != nil {
		t.Fatal(err)
	}
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

	// Task 2: blocked with frozen 4m12s elapsed and fresh activity at t0.
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 2, "blocked", ""); err != nil {
		t.Fatal(err)
	}
	writeSessionFixture(t, directory, 2, root, "refs/heads/task/example-2-b", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"toolResult","toolCallId":"c2","toolName":"bash","content":"ok"}}`,
	)
	rec2, err := readTaskSession(directory, 2)
	if err != nil || rec2 == nil {
		t.Fatalf("readTaskSession(2): %v %+v", err, rec2)
	}
	rec2.setElapsedDuration(4*time.Minute + 12*time.Second)
	rec2.Reason = "waiting for input"
	if err := writeTaskSession(directory, 2, *rec2); err != nil {
		t.Fatal(err)
	}

	// Task 3: hard-crashed (status=active in git, no run lock, started_at left set).
	// Prior elapsed 60s, crashed run started 10m ago, last activity 45s after start -> capped at 105s.
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 3, "active", ""); err != nil {
		t.Fatal(err)
	}
	crashStart3 := t0.Add(-10 * time.Minute)
	writeSessionFixture(t, directory, 3, root, "refs/heads/task/example-3-c", crashStart3,
		`{"type":"message","timestamp":"`+crashStart3.Add(45*time.Second).Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c3","name":"read"}]}}`,
	)
	rec3, err := readTaskSession(directory, 3)
	if err != nil || rec3 == nil {
		t.Fatalf("readTaskSession(3): %v %+v", err, rec3)
	}
	rec3.setElapsedDuration(60 * time.Second)
	rec3.startRun(crashStart3)
	if err := writeTaskSession(directory, 3, *rec3); err != nil {
		t.Fatal(err)
	}

	// Task 4: hard-crashed without activity after started_at (activity precedes started_at).
	// Prior elapsed 30s -> capped at 30s (0s added).
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 4, "active", ""); err != nil {
		t.Fatal(err)
	}
	crashStart4 := t0.Add(-5 * time.Minute)
	writeSessionFixture(t, directory, 4, root, "refs/heads/task/example-4-d", crashStart4.Add(-2*time.Minute),
		`{"type":"message","timestamp":"`+crashStart4.Add(-time.Minute).Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"text","text":"Old run output."}]}}`,
	)
	rec4, err := readTaskSession(directory, 4)
	if err != nil || rec4 == nil {
		t.Fatalf("readTaskSession(4): %v %+v", err, rec4)
	}
	rec4.setElapsedDuration(30 * time.Second)
	rec4.startRun(crashStart4)
	if err := writeTaskSession(directory, 4, *rec4); err != nil {
		t.Fatal(err)
	}

	// Task 5: legacy active claim with neither elapsed_ms nor started_at -> omitted.
	writeSessionFixture(t, directory, 5, root, "refs/heads/task/example-5-e", t0.Add(-40*time.Second),
		`{"type":"message","timestamp":"`+t0.Add(-40*time.Second).Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c5","name":"edit"}]}}`,
	)
	lock5, err := state.TryLock(runLockPath(directory, 5))
	if err != nil {
		t.Fatal(err)
	}
	defer lock5.Close()

	// Also verify watchStateCache steady-state efficiency (no extra claim reads across ticks).
	inspector := store.NewInspector(repo)
	defer inspector.Close()
	tasks, err := inspector.Inspect(store.Prefix("EXAMPLE"))
	if err != nil {
		t.Fatal(err)
	}
	cache := newWatchStateCache(directory)
	cache.now = func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) }
	defer cache.close()
	snap := cache.collect(tasks, nil, t0.Add(400*time.Millisecond))
	if snap.err != nil || len(snap.tasks) != 5 {
		t.Fatalf("snapshot = %+v", snap)
	}
	initialClaimReads := cache.claimReads
	for i := 1; i <= 4; i++ {
		_ = cache.collect(tasks, nil, t0.Add(time.Duration(400+i*100)*time.Millisecond))
	}
	if cache.claimReads != initialClaimReads {
		t.Fatalf("steady-state ticks performed extra claim reads: %d -> %d", initialClaimReads, cache.claimReads)
	}

	// Drive watchStatus across 118.9s -> 119.0s -> 120.0s (2m0s).
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	now := t0.Add(400 * time.Millisecond)
	step := 0
	var frames recordedWatchFrames
	clock := watchClock{
		now: func() time.Time { return now },
		after: func(d time.Duration) (<-chan time.Time, func()) {
			step++
			switch step {
			case 1:
				// Advance to t0 + 500ms (task 1 elapsed = 119.0s).
				now = t0.Add(500 * time.Millisecond)
			case 2:
				// Jump to t0 + 1500ms (task 1 elapsed = 120.0s = 2m0s).
				now = t0.Add(1500 * time.Millisecond)
			case 3:
				cancel()
			}
			ch := make(chan time.Time, 1)
			ch <- now
			return ch, func() {}
		},
	}

	err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, clock, nil)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("watchStatus err = %v, want context.Canceled", err)
	}
	rendered := frames.writes[1 : len(frames.writes)-1]
	if len(rendered) != 3 {
		t.Fatalf("got %d rendered frames, want 3:\n%q", len(rendered), rendered)
	}

	pid := os.Getpid()
	frameChecks := []struct {
		index    int
		contains []string
	}{
		{0, []string{
			fmt.Sprintf("EXAMPLE-1  active (118s, pid %d)  Ticking active task", pid),
			"EXAMPLE-2  blocked (4m12s)  Frozen blocked task",
			"  Last activity (0.4s): Finished bash.",
			"EXAMPLE-3  blocked (105s)  Crashed with activity",
			"EXAMPLE-4  blocked (30s)  Crashed without activity",
			"EXAMPLE-5  active  Legacy active task",
		}},
		{1, []string{
			fmt.Sprintf("EXAMPLE-1  active (119s, pid %d)  Ticking active task", pid),
			"EXAMPLE-2  blocked (4m12s)  Frozen blocked task",
			"  Last activity (0.5s): Finished bash.",
			"EXAMPLE-3  blocked (105s)  Crashed with activity",
			"EXAMPLE-4  blocked (30s)  Crashed without activity",
			"EXAMPLE-5  active  Legacy active task",
		}},
		{2, []string{
			fmt.Sprintf("EXAMPLE-1  active (2m0s, pid %d)  Ticking active task", pid),
			"EXAMPLE-2  blocked (4m12s)  Frozen blocked task",
			"  Last activity (1.5s): Finished bash.",
			"EXAMPLE-3  blocked (105s)  Crashed with activity",
			"EXAMPLE-4  blocked (30s)  Crashed without activity",
			"EXAMPLE-5  active  Legacy active task",
		}},
	}
	for _, check := range frameChecks {
		for _, want := range check.contains {
			if !strings.Contains(rendered[check.index], want) {
				t.Errorf("frame[%d] missing %q:\n%q", check.index, want, rendered[check.index])
			}
		}
	}
}

type funcStatusInspector func(store.Prefix) (*store.Store, error)

func (f funcStatusInspector) Inspect(prefix store.Prefix) (*store.Store, error) {
	return f(prefix)
}

type watchWriteFunc func([]byte) (int, error)

func (f watchWriteFunc) Write(p []byte) (int, error) {
	return f(p)
}

func TestWatchStatusClosesInspectedStores(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Watched handle task", "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	t.Run("unadopted-closed-after-each-poll", func(t *testing.T) {
		t.Parallel()
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		var opened []*store.Store
		inspectCalls := 0
		inspector := funcStatusInspector(func(prefix store.Prefix) (*store.Store, error) {
			inspectCalls++
			if inspectCalls == 2 {
				return nil, errors.New("transient inspect failure")
			}
			st, err := store.Inspect(repo, prefix)
			if err != nil {
				return nil, err
			}
			opened = append(opened, st)
			return st, nil
		})

		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		var frames recordedWatchFrames
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				// Every previously opened un-adopted store must already be closed
				// before waiting for the next tick.
				for i, st := range opened {
					if _, headErr := st.Repository.Head(); !errors.Is(headErr, git.ErrClosed) {
						t.Errorf("step %d: opened[%d] Head err = %v, want git.ErrClosed", step, i, headErr)
					}
				}
				step++
				switch step {
				case 1, 2:
					now = now.Add(d)
				case 3:
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		err := watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, clock, nil)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if inspectCalls != 3 || len(opened) != 2 {
			t.Fatalf("inspectCalls=%d opened=%d, want 3/2", inspectCalls, len(opened))
		}
		for i, st := range opened {
			if _, headErr := st.Repository.Head(); !errors.Is(headErr, git.ErrClosed) {
				t.Errorf("after return: opened[%d] Head err = %v, want git.ErrClosed", i, headErr)
			}
		}
	})

	for _, tc := range []struct {
		name     string
		writeErr error
		wantErr  error
	}{
		{"early-return-watchEnter-error", errors.New("terminal write failed"), errors.New("terminal write failed")},
		{"early-return-watchEnter-epipe", syscall.EPIPE, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			var opened *store.Store
			inspector := funcStatusInspector(func(prefix store.Prefix) (*store.Store, error) {
				st, err := store.Inspect(repo, prefix)
				if err != nil {
					return nil, err
				}
				opened = st
				return st, nil
			})
			out := watchWriteFunc(func([]byte) (int, error) {
				return 0, tc.writeErr
			})
			err := watchStatus(context.Background(), directory, inspector, store.Prefix("EXAMPLE"), IO{Out: out, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, systemWatchClock(), nil)
			if tc.wantErr == nil {
				if err != nil {
					t.Fatalf("watchStatus err = %v, want nil", err)
				}
			} else if err == nil || err.Error() != tc.wantErr.Error() {
				t.Fatalf("watchStatus err = %v, want %v", err, tc.wantErr)
			}
			if opened == nil {
				t.Fatal("expected initial Inspect call")
			}
			if _, headErr := opened.Repository.Head(); !errors.Is(headErr, git.ErrClosed) {
				t.Fatalf("initial store Head err = %v, want git.ErrClosed", headErr)
			}
		})
	}

	t.Run("early-return-canceled-before-first-collect", func(t *testing.T) {
		t.Parallel()
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		var opened *store.Store
		inspector := funcStatusInspector(func(prefix store.Prefix) (*store.Store, error) {
			st, err := store.Inspect(repo, prefix)
			if err != nil {
				return nil, err
			}
			opened = st
			return st, nil
		})
		var writes []string
		out := watchWriteFunc(func(p []byte) (int, error) {
			s := string(p)
			writes = append(writes, s)
			if s == watchEnter {
				cancel()
			}
			return len(p), nil
		})
		err := watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: out, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, systemWatchClock(), nil)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if opened == nil {
			t.Fatal("expected initial Inspect call")
		}
		if _, headErr := opened.Repository.Head(); !errors.Is(headErr, git.ErrClosed) {
			t.Fatalf("initial store Head err = %v, want git.ErrClosed", headErr)
		}
		if len(writes) != 2 || writes[0] != watchEnter || writes[1] != watchLeave {
			t.Fatalf("writes = %q, want [watchEnter watchLeave]", writes)
		}
	})

	t.Run("borrowed-stays-open-until-inspector-close", func(t *testing.T) {
		t.Parallel()
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		realInspector := store.NewInspector(repo)
		defer realInspector.Close()

		var borrowed []*store.Store
		inspector := funcStatusInspector(func(prefix store.Prefix) (*store.Store, error) {
			st, err := realInspector.Inspect(prefix)
			if err != nil {
				return nil, err
			}
			borrowed = append(borrowed, st)
			return st, nil
		})

		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		var frames recordedWatchFrames
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				for i, st := range borrowed {
					if _, headErr := st.Repository.Head(); headErr != nil {
						t.Errorf("step %d: borrowed[%d] Head err = %v, want nil", step, i, headErr)
					}
				}
				step++
				if step == 1 {
					now = now.Add(d)
				} else {
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		err := watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1")}, clock, nil)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if len(borrowed) != 2 {
			t.Fatalf("len(borrowed) = %d, want 2", len(borrowed))
		}
		for i, st := range borrowed {
			if _, headErr := st.Repository.Head(); headErr != nil {
				t.Errorf("before inspector.Close: borrowed[%d] Head err = %v, want nil", i, headErr)
			}
		}
		realInspector.Close()
		for i, st := range borrowed {
			if _, headErr := st.Repository.Head(); !errors.Is(headErr, git.ErrClosed) {
				t.Errorf("after inspector.Close: borrowed[%d] Head err = %v, want git.ErrClosed", i, headErr)
			}
		}
	})
}

func TestWatchedTaskElapsedAtClamping(t *testing.T) {
	t.Parallel()
	int64Ptr := func(v int64) *int64 { return &v }
	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
	maxMSDur := time.Duration(maxElapsedMS) * time.Millisecond
	maxDur := time.Duration(math.MaxInt64)

	cases := []struct {
		name    string
		task    watchedTask
		now     time.Time
		want    time.Duration
		wantFmt string
	}{
		{
			name: "max-minus-1ms-plus-1ms-exact",
			task: watchedTask{
				elapsed:   (&taskSession{ElapsedMS: int64Ptr(maxElapsedMS - 1)}).elapsedDuration(),
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(time.Millisecond),
			want:    maxMSDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "exact-max-ms-plus-sub-overflow-delta",
			task: watchedTask{
				elapsed:   (&taskSession{ElapsedMS: int64Ptr(maxElapsedMS)}).elapsedDuration(),
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(500 * time.Microsecond),
			want:    maxMSDur + 500*time.Microsecond,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "exact-max-ms-plus-1ms-saturates",
			task: watchedTask{
				elapsed:   (&taskSession{ElapsedMS: int64Ptr(maxElapsedMS)}).elapsedDuration(),
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(time.Millisecond),
			want:    maxDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "max-plus-1-ms-plus-5s-saturates",
			task: watchedTask{
				elapsed:   (&taskSession{ElapsedMS: int64Ptr(maxElapsedMS + 1)}).elapsedDuration(),
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(5 * time.Second),
			want:    maxDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "max-int64-ms-plus-5s-saturates",
			task: watchedTask{
				elapsed:   (&taskSession{ElapsedMS: int64Ptr(math.MaxInt64)}).elapsedDuration(),
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(5 * time.Second),
			want:    maxDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "max-duration-plus-1ns-saturates",
			task: watchedTask{
				elapsed:   maxDur,
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(time.Nanosecond),
			want:    maxDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "exact-max-ms-plus-400y-saturates",
			task: watchedTask{
				elapsed:   maxMSDur,
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.AddDate(400, 0, 0),
			want:    maxDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "exact-max-ms-backwards-clock-preserves",
			task: watchedTask{
				elapsed:   maxMSDur,
				startedAt: t0,
				ticking:   true,
			},
			now:     t0.Add(-5 * time.Second),
			want:    maxMSDur,
			wantFmt: "2562047h47m16s",
		},
		{
			name: "frozen-max-int64-ms",
			task: watchedTask{
				elapsed:   (&taskSession{ElapsedMS: int64Ptr(math.MaxInt64)}).elapsedDuration(),
				startedAt: t0,
				ticking:   false,
			},
			now:     t0.Add(5 * time.Second),
			want:    maxMSDur,
			wantFmt: "2562047h47m16s",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got := tc.task.elapsedAt(tc.now)
			if got != tc.want {
				t.Fatalf("elapsedAt() = %v, want %v", got, tc.want)
			}
			if gotFmt := formatElapsedDuration(got); gotFmt != tc.wantFmt {
				t.Fatalf("formatElapsedDuration(%v) = %q, want %q", got, gotFmt, tc.wantFmt)
			}
			if step := nextElapsedStep(got); step <= 0 || step > time.Second {
				t.Fatalf("nextElapsedStep(%v) = %v, want (0, 1s]", got, step)
			}
		})
	}
}

func TestReadActivityStateRejectsFIFOAndSymlinks(t *testing.T) {
	t.Parallel()
	root := t.TempDir()

	realDir := filepath.Join(root, "real")
	if err := os.Mkdir(realDir, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(realDir, "claim-1.json"), []byte(`{}`))
	testutil.WriteFile(t, filepath.Join(realDir, "run-1.lock"), []byte(""))

	activity, info := readActivityStateInfo(realDir)
	if info == nil || !info.IsDir() {
		t.Fatalf("readActivityStateInfo(realDir) info = %v, want dir", info)
	}
	if !activity.has("claim-1.json") || !activity.has("run-1.lock") || activity.has("merge.lock") {
		t.Fatalf("readActivityStateInfo(realDir) present = %+v", activity.present)
	}

	missing, missingInfo := readActivityStateInfo(filepath.Join(root, "missing"))
	if missingInfo != nil || missing.present == nil || missing.has("claim-1.json") {
		t.Fatalf("readActivityStateInfo(missing) = (%+v, %v), want empty present set", missing, missingInfo)
	}

	fifo := filepath.Join(root, "tasks.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	linkDir := filepath.Join(root, "tasks-link")
	if err := os.Symlink(realDir, linkDir); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(root, "tasks-dangling")
	if err := os.Symlink(filepath.Join(root, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	regular := filepath.Join(root, "tasks.file")
	testutil.WriteFile(t, regular, []byte("not a directory"))

	for _, tc := range []struct {
		name string
		path string
	}{
		{"fifo", fifo},
		{"symlink-dir", linkDir},
		{"symlink-dir-slash", linkDir + string(filepath.Separator)},
		{"dangling-symlink", dangling},
		{"regular-file", regular},
	} {
		got, gotInfo := readActivityStateInfo(tc.path)
		if gotInfo != nil {
			t.Fatalf("readActivityStateInfo(%s) info = %v, want nil", tc.name, gotInfo)
		}
		if got.present != nil {
			t.Fatalf("readActivityStateInfo(%s) present = %+v, want nil (fail-closed)", tc.name, got.present)
		}
		if !got.has("merge.lock") {
			t.Fatalf("readActivityStateInfo(%s) fail-closed state must report has=true", tc.name)
		}
	}
}

func TestWatchStateCacheMergingActiveTask(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Merging active task", "--body", "requirements")
	run(t, root, "create", "Crashed active task", "--body", "requirements")
	run(t, root, "create", "Merging done task", "--body", "requirements")

	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, "active", ""); err != nil {
		t.Fatal(err)
	}
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 2, "active", ""); err != nil {
		t.Fatal(err)
	}
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 3, "done", ""); err != nil {
		t.Fatal(err)
	}

	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)
	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)

	// Task 1: active with post-finishRun claim (ElapsedMS set, StartedAt/PID cleared),
	// run-1.lock released, task-lifetime lock (example-1.lock) still held during mergeWork.
	writeSessionFixture(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"text","text":"Ready to merge."}]}}`,
	)
	rec1, err := readTaskSession(directory, 1)
	if err != nil || rec1 == nil {
		t.Fatalf("readTaskSession(1): %v %+v", err, rec1)
	}
	rec1.setElapsedDuration(90 * time.Second)
	if err := writeTaskSession(directory, 1, *rec1); err != nil {
		t.Fatal(err)
	}
	runLock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	if err := runLock1.Release(); err != nil {
		t.Fatal(err)
	}
	taskLock1Path := taskLockPath(directory, store.Prefix("EXAMPLE"), 1)
	taskLock1, err := state.TryLock(taskLock1Path)
	if err != nil {
		t.Fatal(err)
	}
	defer taskLock1.Close()

	// Task 2: active with both run-2.lock and example-2.lock released (crashed).
	writeSessionFixture(t, directory, 2, root, "refs/heads/task/example-2-b", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"text","text":"Stopped."}]}}`,
	)
	rec2, err := readTaskSession(directory, 2)
	if err != nil || rec2 == nil {
		t.Fatalf("readTaskSession(2): %v %+v", err, rec2)
	}
	rec2.setElapsedDuration(45 * time.Second)
	if err := writeTaskSession(directory, 2, *rec2); err != nil {
		t.Fatal(err)
	}
	runLock2, err := state.TryLock(runLockPath(directory, 2))
	if err != nil {
		t.Fatal(err)
	}
	if err := runLock2.Release(); err != nil {
		t.Fatal(err)
	}
	taskLock2, err := state.TryLock(taskLockPath(directory, store.Prefix("EXAMPLE"), 2))
	if err != nil {
		t.Fatal(err)
	}
	if err := taskLock2.Release(); err != nil {
		t.Fatal(err)
	}

	// Task 3: done task holding task-lifetime lock during `tasks merge`.
	writeSessionFixture(t, directory, 3, root, "refs/heads/task/example-3-c", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}`,
	)
	taskLock3, err := state.TryLock(taskLockPath(directory, store.Prefix("EXAMPLE"), 3))
	if err != nil {
		t.Fatal(err)
	}
	defer taskLock3.Close()

	cache := newWatchStateCache(directory)
	cache.now = func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) }
	defer cache.close()

	// Direct describeActivity check: task 1 stays active with live=false and
	// records taskLock1Path in seenLocks so LockProbeCache retains the descriptor.
	activity := cache.readActivity()
	seenClaims := map[int]struct{}{}
	seenLocks := map[string]struct{}{}
	info1, _, live1, err := cache.describeActivity(activity, store.Prefix("EXAMPLE"), store.Task{Number: 1, Title: "Merging active task", Status: "active"}, seenClaims, seenLocks)
	if err != nil {
		t.Fatalf("describeActivity(1): %v", err)
	}
	if live1 || info1.Status != "active" || info1.Reason != "" || info1.PID != 0 {
		t.Fatalf("describeActivity(1) = (%+v, live=%v), want active/no-reason/pid=0/live=false", info1, live1)
	}
	if _, ok := seenLocks[taskLock1Path]; !ok {
		t.Fatalf("seenLocks missing task lock %q: %+v", taskLock1Path, seenLocks)
	}

	// Full collect check: task 1 is active (non-ticking, frozen elapsed), task 2
	// is blocked with stopped-run reason, and done task 3 is excluded.
	inspector := store.NewInspector(repo)
	defer inspector.Close()
	tasks, err := inspector.Inspect(store.Prefix("EXAMPLE"))
	if err != nil {
		t.Fatal(err)
	}
	snap := cache.collect(tasks, nil, t0.Add(10*time.Second))
	if snap.err != nil {
		t.Fatalf("collect err = %v", snap.err)
	}
	if len(snap.tasks) != 2 {
		t.Fatalf("len(snap.tasks) = %d, want 2: %+v", len(snap.tasks), snap.tasks)
	}
	got1, got2 := snap.tasks[0], snap.tasks[1]
	if got1.info.Number != 1 || got1.info.Status != "active" || got1.info.Reason != "" || got1.info.PID != 0 || got1.ticking || !got1.hasElapsed || got1.elapsed != 90*time.Second {
		t.Fatalf("merging task 1 = %+v", got1)
	}
	const wantStopped = "previous run stopped; run this task again to continue"
	if got2.info.Number != 2 || got2.info.Status != "blocked" || got2.info.Reason != wantStopped || got2.ticking {
		t.Fatalf("crashed task 2 = %+v", got2)
	}

	rendered := strings.Join(renderWatchLines(presentation{interactive: true, styled: false}, homeAbbreviator{}, store.Prefix("EXAMPLE"), 80, snap, t0.Add(10*time.Second)), "\n")
	if !strings.Contains(rendered, "EXAMPLE-1  active (90s)  Merging active task") {
		t.Fatalf("rendered missing merging active task:\n%s", rendered)
	}
	if strings.Contains(rendered, "EXAMPLE-1  blocked") {
		t.Fatalf("rendered unexpectedly reported merging task 1 as blocked:\n%s", rendered)
	}
	if !strings.Contains(rendered, "EXAMPLE-2  blocked (45s)  Crashed active task") {
		t.Fatalf("rendered missing crashed task 2:\n%s", rendered)
	}

	// Once taskLock1 is released while still active in git, next collect marks
	// task 1 as blocked with the stopped-run reason.
	if err := taskLock1.Release(); err != nil {
		t.Fatal(err)
	}
	snap = cache.collect(tasks, nil, t0.Add(20*time.Second))
	if snap.err != nil || len(snap.tasks) != 2 {
		t.Fatalf("post-release collect = %+v", snap)
	}
	if snap.tasks[0].info.Status != "blocked" || snap.tasks[0].info.Reason != wantStopped {
		t.Fatalf("task 1 after task lock release = %+v, want blocked (%q)", snap.tasks[0].info, wantStopped)
	}
}

func TestWatchStatusProgramStatusTransitions(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	t.Run("idle startup emits nothing including with pre-existing blocked tasks", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Pre-existing blocked task", "--body", "requirements")
		if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, "blocked", "needs attention"); err != nil {
			t.Fatal(err)
		}
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				step++
				if step == 1 {
					now = now.Add(d)
				} else {
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		inspector := store.NewInspector(repo)
		defer inspector.Close()
		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if !strings.HasPrefix(got, watchEnter) || !strings.HasSuffix(got, watchLeave) {
			t.Fatalf("missing alt-screen framing: %q", got)
		}
		testutil.AssertOSC7501States(t, got)
	})

	t.Run("active run finishes cleanly emits working done clear", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Clean task", "--body", "requirements")
		run(t, root, "create", "Pre-existing blocked task", "--body", "requirements")
		if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 2, "blocked", "already blocked"); err != nil {
			t.Fatal(err)
		}
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		lock1, err := state.TryLock(runLockPath(directory, 1))
		if err != nil {
			t.Fatal(err)
		}
		defer func() {
			if lock1 != nil {
				lock1.Close()
			}
		}()

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				step++
				switch step {
				case 1:
					// Steady-state busy poll should not emit duplicate working.
					now = now.Add(d)
				case 2:
					lock1.Close()
					lock1 = nil
					now = now.Add(d)
				case 3:
					// Steady-state idle poll should not emit duplicate done.
					now = now.Add(d)
				case 4:
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		inspector := store.NewInspector(repo)
		defer inspector.Close()
		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if !strings.HasPrefix(got, watchEnter) || !strings.HasSuffix(got, watchLeave) {
			t.Fatalf("missing alt-screen framing: %q", got)
		}
		testutil.AssertOSC7501States(t, got, "working", "done", "clear")
	})

	t.Run("active merge finishes cleanly emits working done clear", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		mergeLock, err := state.TryLock(filepath.Join(directory, "merge.lock"))
		if err != nil {
			t.Fatal(err)
		}
		defer func() {
			if mergeLock != nil {
				mergeLock.Close()
			}
		}()

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				step++
				switch step {
				case 1:
					mergeLock.Close()
					mergeLock = nil
					now = now.Add(d)
				case 2:
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		inspector := store.NewInspector(repo)
		defer inspector.Close()
		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		testutil.AssertOSC7501States(t, got, "working", "done", "clear")
	})

	t.Run("active run transitions to blocked emits working error clear", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Failing task", "--body", "requirements")
		if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, "active", ""); err != nil {
			t.Fatal(err)
		}
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		lock1, err := state.TryLock(runLockPath(directory, 1))
		if err != nil {
			t.Fatal(err)
		}
		defer func() {
			if lock1 != nil {
				lock1.Close()
			}
		}()

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				step++
				switch step {
				case 1:
					lock1.Close()
					lock1 = nil
					if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, "blocked", "needs attention"); err != nil {
						t.Fatal(err)
					}
					now = now.Add(d)
				case 2:
					now = now.Add(d)
				case 3:
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		inspector := store.NewInspector(repo)
		defer inspector.Close()
		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		testutil.AssertOSC7501States(t, got, "working", "error", "clear")
	})

	t.Run("polling error while busy emits working error clear", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Inspect error task", "--body", "requirements")
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		lock1, err := state.TryLock(runLockPath(directory, 1))
		if err != nil {
			t.Fatal(err)
		}
		defer lock1.Close()

		realInspector := store.NewInspector(repo)
		defer realInspector.Close()
		calls := 0
		inspector := funcStatusInspector(func(prefix store.Prefix) (*store.Store, error) {
			calls++
			if calls >= 2 {
				return nil, errors.New("poll failed")
			}
			return realInspector.Inspect(prefix)
		})

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				step++
				switch step {
				case 1, 2:
					now = now.Add(d)
				case 3:
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		testutil.AssertOSC7501States(t, got, "working", "error", "clear")
	})

	t.Run("multiple concurrent active runs stay working until last finishes", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name       string
			blockFirst bool
			wantStates []string
		}{
			{
				name:       "all finish cleanly",
				blockFirst: false,
				wantStates: []string{"working", "done", "clear"},
			},
			{
				name:       "first becomes blocked while second still running",
				blockFirst: true,
				wantStates: []string{"working", "error", "clear"},
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t)
				run(t, root, "create", "Parallel task 1", "--body", "requirements")
				run(t, root, "create", "Parallel task 2", "--body", "requirements")
				paths, err := repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				directory := stateDirectory(paths)
				if err := os.MkdirAll(directory, 0700); err != nil {
					t.Fatal(err)
				}
				lock1, err := state.TryLock(runLockPath(directory, 1))
				if err != nil {
					t.Fatal(err)
				}
				defer func() {
					if lock1 != nil {
						lock1.Close()
					}
				}()
				lock2, err := state.TryLock(runLockPath(directory, 2))
				if err != nil {
					t.Fatal(err)
				}
				defer func() {
					if lock2 != nil {
						lock2.Close()
					}
				}()

				out, readOut := testutil.CapturePTY(t, 120)
				ctx, cancel := context.WithCancel(context.Background())
				defer cancel()
				now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
				step := 0
				clock := watchClock{
					now: func() time.Time { return now },
					after: func(d time.Duration) (<-chan time.Time, func()) {
						step++
						switch step {
						case 1:
							// Task 1 stops while task 2 is still running: must stay working.
							lock1.Close()
							lock1 = nil
							if tc.blockFirst {
								if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, "blocked", "task 1 failed"); err != nil {
									t.Fatal(err)
								}
							}
							now = now.Add(d)
						case 2:
							// Task 2 finishes: busy -> idle transition occurs now.
							lock2.Close()
							lock2 = nil
							now = now.Add(d)
						case 3:
							cancel()
						}
						ch := make(chan time.Time, 1)
						ch <- now
						return ch, func() {}
					},
				}

				inspector := store.NewInspector(repo)
				defer inspector.Close()
				ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
				err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
					Out: out,
					Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
				}, clock, ps)
				got := readOut()
				if !errors.Is(err, context.Canceled) {
					t.Fatalf("watchStatus err = %v, want context.Canceled", err)
				}
				testutil.AssertOSC7501States(t, got, tc.wantStates...)
			})
		}
	})

	t.Run("repeated busy cycles emit working done working error clear on one id", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Cycle 1 task", "--body", "requirements")
		run(t, root, "create", "Cycle 2 task", "--body", "requirements")
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}

		var lock1, lock2 *state.Lock
		defer func() {
			if lock1 != nil {
				lock1.Close()
			}
			if lock2 != nil {
				lock2.Close()
			}
		}()

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		step := 0
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				step++
				switch step {
				case 1:
					// Cycle 1 starts (after idle startup).
					var err error
					lock1, err = state.TryLock(runLockPath(directory, 1))
					if err != nil {
						t.Fatal(err)
					}
					now = now.Add(d)
				case 2:
					// Cycle 1 still active (steady-state poll).
					now = now.Add(d)
				case 3:
					// Cycle 1 finishes cleanly -> done.
					lock1.Close()
					lock1 = nil
					now = now.Add(d)
				case 4:
					// Cycle 2 starts -> working with same ID.
					var err error
					lock2, err = state.TryLock(runLockPath(directory, 2))
					if err != nil {
						t.Fatal(err)
					}
					now = now.Add(d)
				case 5:
					// Cycle 2 transitions to blocked -> error.
					lock2.Close()
					lock2 = nil
					if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 2, "blocked", "cycle 2 failed"); err != nil {
						t.Fatal(err)
					}
					now = now.Add(d)
				case 6:
					cancel()
				}
				ch := make(chan time.Time, 1)
				ch <- now
				return ch, func() {}
			},
		}

		inspector := store.NewInspector(repo)
		defer inspector.Close()
		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if !strings.HasPrefix(got, watchEnter) || !strings.HasSuffix(got, watchLeave) {
			t.Fatalf("missing alt-screen framing: %q", got)
		}
		testutil.AssertOSC7501States(t, got, "working", "done", "working", "error", "clear")
		records := testutil.ParseTmuxOSC7501(t, got)
		if len(records) != 5 {
			t.Fatalf("got %d OSC 7501 records, want 5: %+v", len(records), records)
		}
	})

	t.Run("working to clear on context cancellation", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Cancelled watch task", "--body", "requirements")
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		lock1, err := state.TryLock(runLockPath(directory, 1))
		if err != nil {
			t.Fatal(err)
		}
		defer lock1.Close()

		out, readOut := testutil.CapturePTY(t, 120)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(d time.Duration) (<-chan time.Time, func()) {
				cancel()
				ch := make(chan time.Time, 1)
				return ch, func() {}
			},
		}

		inspector := store.NewInspector(repo)
		defer inspector.Close()
		ps := terminal.NewProgramStatus(out, tmuxEnv, "tmux-256color")
		err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
			Out: out,
			Env: testutil.EnvWithOverrides(nil, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1"),
		}, clock, ps)
		got := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatus err = %v, want context.Canceled", err)
		}
		if !strings.HasPrefix(got, watchEnter) || !strings.HasSuffix(got, watchLeave) {
			t.Fatalf("missing alt-screen framing: %q", got)
		}
		testutil.AssertOSC7501States(t, got, "working", "clear")
	})
}

func TestStatusWatchProgramStatusGating(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	setupActiveFixture := func(t *testing.T) string {
		t.Helper()
		repo, root := fixture(t)
		run(t, root, "create", "Gated watch task", "--body", "requirements")
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		lock1, err := state.TryLock(runLockPath(directory, 1))
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { lock1.Close() })
		return root
	}

	writeConfig := func(t *testing.T, content string) string {
		t.Helper()
		xdg := t.TempDir()
		cfgPath := filepath.Join(xdg, "tasks", "config.yml")
		if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, cfgPath, []byte(content))
		return xdg
	}

	cases := []struct {
		name       string
		configYAML string
		env        []string
		wantStates []string
	}{
		{
			name:       "enabled by default inside tmux",
			env:        []string{"TMUX=" + tmuxEnv, "TERM=tmux-256color"},
			wantStates: []string{"working", "clear"},
		},
		{
			name:       "disabled without TMUX",
			env:        []string{"TERM=xterm-256color"},
			wantStates: nil,
		},
		{
			name:       "disabled via config terminal.status false",
			configYAML: "terminal:\n  status: false\n",
			env:        []string{"TMUX=" + tmuxEnv, "TERM=tmux-256color"},
			wantStates: nil,
		},
		{
			name:       "disabled via TASKS_TERMINAL_STATUS=0",
			env:        []string{"TMUX=" + tmuxEnv, "TERM=tmux-256color", "TASKS_TERMINAL_STATUS=0"},
			wantStates: nil,
		},
		{
			name:       "re-enabled via TASKS_TERMINAL_STATUS=1 overriding config false",
			configYAML: "terminal:\n  status: false\n",
			env:        []string{"TMUX=" + tmuxEnv, "TERM=tmux-256color", "TASKS_TERMINAL_STATUS=1"},
			wantStates: []string{"working", "clear"},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			root := setupActiveFixture(t)
			xdg := t.TempDir()
			if tc.configYAML != "" {
				xdg = writeConfig(t, tc.configYAML)
			}
			env := testutil.EnvWithOverrides(nil, append([]string{"XDG_CONFIG_HOME=" + xdg, "NO_COLOR=1", "TMUX", "TASKS_TERMINAL_STATUS"}, tc.env...)...)

			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			slave, readTTY := testutil.CapturePTYWithObserver(t, 120, func(output string) {
				if strings.Contains(output, "Gated watch task") {
					cancel()
				}
			})
			var diag bytes.Buffer
			err := Run(ctx, root, []string{"status", "--watch"}, IO{
				In:  slave,
				Out: slave,
				Err: &diag,
				Env: env,
			})
			got := readTTY()
			if !errors.Is(err, context.Canceled) {
				t.Fatalf("Run err = %v, want context.Canceled (stderr=%q)", err, diag.String())
			}
			if diag.Len() != 0 {
				t.Fatalf("unexpected stderr: %q", diag.String())
			}
			if !strings.HasPrefix(got, watchEnter) || !strings.HasSuffix(got, watchLeave) {
				t.Fatalf("missing alt-screen framing: %q", got)
			}
			testutil.AssertOSC7501States(t, got, tc.wantStates...)
		})
	}

	t.Run("invalid env and config fail fast before alt-screen while plain status stays unaffected", func(t *testing.T) {
		t.Parallel()
		_, root := fixture(t)

		t.Run("invalid TASKS_TERMINAL_STATUS", func(t *testing.T) {
			t.Parallel()
			env := testutil.EnvWithOverrides(nil, "XDG_CONFIG_HOME="+t.TempDir(), "TMUX="+tmuxEnv, "TERM=tmux-256color", "TASKS_TERMINAL_STATUS=invalid")
			slave, readTTY := testutil.CapturePTY(t, 120)
			var diag bytes.Buffer
			err := Run(context.Background(), root, []string{"status", "--watch"}, IO{
				In:  slave,
				Out: slave,
				Err: &diag,
				Env: env,
			})
			got := readTTY()
			if err == nil || ExitCode(err) != 1 || !strings.Contains(err.Error(), "TASKS_TERMINAL_STATUS:") {
				t.Fatalf("status --watch err = %v (exit %d), want TASKS_TERMINAL_STATUS error", err, ExitCode(err))
			}
			if got != "" || diag.Len() != 0 {
				t.Fatalf("status --watch wrote before failing: out=%q diag=%q", got, diag.String())
			}

			// Plain `tasks status` and `tasks status --json` must remain unaffected.
			for _, args := range [][]string{{"status"}, {"status", "--json"}} {
				var out, plainDiag bytes.Buffer
				if err := Run(context.Background(), root, args, IO{Out: &out, Err: &plainDiag, Env: env}); err != nil {
					t.Fatalf("%v unexpectedly failed with invalid TASKS_TERMINAL_STATUS: %v", args, err)
				}
			}
		})

		t.Run("invalid config.yml", func(t *testing.T) {
			t.Parallel()
			xdg := writeConfig(t, "terminal:\n  status: maybe\n")
			env := testutil.EnvWithOverrides(nil, "XDG_CONFIG_HOME="+xdg, "TMUX="+tmuxEnv, "TERM=tmux-256color", "TASKS_TERMINAL_STATUS")
			slave, readTTY := testutil.CapturePTY(t, 120)
			var diag bytes.Buffer
			err := Run(context.Background(), root, []string{"status", "--watch"}, IO{
				In:  slave,
				Out: slave,
				Err: &diag,
				Env: env,
			})
			got := readTTY()
			if err == nil || ExitCode(err) != 1 || !strings.Contains(err.Error(), "invalid config") {
				t.Fatalf("status --watch err = %v (exit %d), want invalid config error", err, ExitCode(err))
			}
			if got != "" || diag.Len() != 0 {
				t.Fatalf("status --watch wrote before failing: out=%q diag=%q", got, diag.String())
			}

			// Plain `tasks status` and `tasks status --json` must remain unaffected.
			for _, args := range [][]string{{"status"}, {"status", "--json"}} {
				var out, plainDiag bytes.Buffer
				if err := Run(context.Background(), root, args, IO{Out: &out, Err: &plainDiag, Env: env}); err != nil {
					t.Fatalf("%v unexpectedly failed with invalid config.yml: %v", args, err)
				}
			}
		})
	})
}

func TestRenderWatchLinesTitleEllipsis(t *testing.T) {
	t.Parallel()
	now := time.Date(2026, 4, 1, 10, 5, 0, 0, time.UTC)

	t.Run("widths-boundaries-styling-and-unicode", func(t *testing.T) {
		t.Parallel()
		cases := []struct {
			name    string
			styled  bool
			columns int
			task    watchedTask
			want    string
		}{
			{
				name:    "unknown-width-does-not-ellipsize",
				styled:  false,
				columns: 0,
				task: watchedTask{
					info: taskActivity{Number: 1, Title: "A very long task title that should not be truncated when width is unknown", Status: "active"},
				},
				want: "EX-1  active  A very long task title that should not be truncated when width is unknown",
			},
			{
				name:    "exact-fit-not-ellipsized",
				styled:  false,
				columns: 25,
				task: watchedTask{
					// "EX-1  active  Active task" is 25 columns.
					info: taskActivity{Number: 1, Title: "Active task", Status: "active"},
				},
				want: "EX-1  active  Active task",
			},
			{
				name:    "overflow-by-one-ellipsized-plain",
				styled:  false,
				columns: 24,
				task: watchedTask{
					info: taskActivity{Number: 1, Title: "Active task", Status: "active"},
				},
				want: "EX-1  active  Active ta…",
			},
			{
				name:    "overflow-styled-ignores-ansi-width",
				styled:  true,
				columns: 24,
				task: watchedTask{
					info: taskActivity{Number: 1, Title: "Active task", Status: "active"},
				},
				want: "\x1b[4mEX-1\x1b[0m  \x1b[36mactive\x1b[0m  \x1b[3mActive ta…\x1b[0m",
			},
			{
				name:    "accounts-for-elapsed-and-pid-metadata",
				styled:  true,
				columns: 45,
				task: watchedTask{
					// Plain prefix: "EX-12  active (2m5s, pid 12345)  " = 33 cols -> 12 cols left.
					info:       taskActivity{Number: 12, Title: "Ellipsize long task titles cleanly", Status: "active", PID: 12345},
					elapsed:    2*time.Minute + 5*time.Second,
					hasElapsed: true,
				},
				want: "\x1b[4mEX-12\x1b[0m  \x1b[36mactive\x1b[0m (2m5s, pid 12345)  \x1b[3mEllipsize l…\x1b[0m",
			},
			{
				name:    "sanitizes-controls-before-measuring-and-ellipsizing",
				styled:  false,
				columns: 26,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 12 cols left.
					// Sanitized title: "Long red title here" -> "Long red ti…" (12 cols).
					info: taskActivity{Number: 1, Title: "Long \x1b[31mred\x1b[0m title\r\n here", Status: "active"},
				},
				want: "EX-1  active  Long red ti…",
			},
			{
				name:    "wide-cjk-characters-respect-display-columns",
				styled:  false,
				columns: 19,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 5 cols left -> "界界…" (2+2+1 = 5 cols).
					info: taskActivity{Number: 1, Title: "界界界 Review the feature", Status: "active"},
				},
				want: "EX-1  active  界界…",
			},
			{
				name:    "emoji-zwj-grapheme-not-split",
				styled:  false,
				columns: 17,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 3 cols left -> "👩‍💻…" (2+1 = 3 cols).
					info: taskActivity{Number: 1, Title: "👩‍💻 Implement watch resize", Status: "active"},
				},
				want: "EX-1  active  👩‍💻…",
			},
			{
				name:    "emoji-zwj-too-narrow-falls-back-to-ellipsis",
				styled:  false,
				columns: 16,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 2 cols left; emoji is 2 cols leaving no room for ellipsis -> "…".
					info: taskActivity{Number: 1, Title: "👩‍💻 Implement watch resize", Status: "active"},
				},
				want: "EX-1  active  …",
			},
			{
				name:    "combining-mark-cluster-not-split",
				styled:  false,
				columns: 16,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 2 cols left -> "e\u0301…" (1+1 = 2 cols).
					info: taskActivity{Number: 1, Title: "e\u0301 test long title", Status: "active"},
				},
				want: "EX-1  active  e\u0301…",
			},
			{
				name:    "one-column-left-for-title-renders-ellipsis",
				styled:  true,
				columns: 15,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 1 col left.
					info: taskActivity{Number: 1, Title: "Long title", Status: "active"},
				},
				want: "\x1b[4mEX-1\x1b[0m  \x1b[36mactive\x1b[0m  \x1b[3m…\x1b[0m",
			},
			{
				name:    "zero-columns-left-omits-separator-and-title",
				styled:  false,
				columns: 14,
				task: watchedTask{
					// Plain prefix: "EX-1  active  " = 14 cols -> 0 cols left.
					info: taskActivity{Number: 1, Title: "Long title", Status: "active"},
				},
				want: "EX-1  active",
			},
			{
				name:    "negative-columns-left-omits-separator-and-title",
				styled:  true,
				columns: 10,
				task: watchedTask{
					info: taskActivity{Number: 1, Title: "Long title", Status: "active"},
				},
				want: "\x1b[4mEX-1\x1b[0m  \x1b[36mactive\x1b[0m",
			},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				p := presentation{interactive: true, styled: tc.styled}
				lines := renderWatchLines(p, homeAbbreviator{}, store.Prefix("EX"), tc.columns, watchSnapshot{tasks: []watchedTask{tc.task}}, now)
				if len(lines) != 1 {
					t.Fatalf("got %d lines %q, want 1", len(lines), lines)
				}
				if lines[0] != tc.want {
					t.Fatalf("headline = %q, want %q", lines[0], tc.want)
				}
				if tc.columns > 0 && tc.columns >= len("EX-1  active") {
					if width := uniseg.StringWidth(terminal.Plain(lines[0])); width > tc.columns {
						t.Fatalf("visible width = %d > columns %d for %q", width, tc.columns, lines[0])
					}
				}
			})
		}
	})
}

func TestWatchStatusLiveTerminalResize(t *testing.T) {
	t.Parallel()
	const longTitle = "Ellipsize long task titles dynamically based on live terminal width"
	repo, root := fixture(t)
	run(t, root, "create", longTitle, "--body", "requirements")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}
	lock, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { lock.Close() })

	// Non-watch `tasks status` on a narrow PTY must NOT ellipsize long titles.
	t.Run("non-watch-status-preserves-full-title-on-narrow-pty", func(t *testing.T) {
		t.Parallel()
		slave, readTTY := testutil.CapturePTY(t, 45)
		var diag bytes.Buffer
		err := Run(context.Background(), root, []string{"status"}, IO{
			In:  slave,
			Out: slave,
			Err: &diag,
			Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=1"),
		})
		got := readTTY()
		if err != nil || diag.Len() != 0 {
			t.Fatalf("status err=%v diag=%q", err, diag.String())
		}
		if !strings.Contains(got, "EXAMPLE-1  active  "+longTitle) {
			t.Fatalf("non-watch status unexpectedly ellipsized title:\n%q", got)
		}
	})

	// Watch mode wakes immediately on resize signals without polling state,
	// re-reads terminal.Columns live, and forces a redraw even if the frame is
	// unchanged.
	t.Run("watch-redraws-immediately-on-resize-signal", func(t *testing.T) {
		t.Parallel()
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()

		framesSeen := make(chan int, 16)
		var lastCount int
		slave, readTTY := testutil.CapturePTYWithObserver(t, 45, func(output string) {
			if c := strings.Count(output, "\x1b[?2026h\x1b[H"); c > lastCount {
				lastCount = c
				select {
				case framesSeen <- c:
				default:
				}
			}
		})

		var inspectCalls int
		inspector := funcStatusInspector(func(prefix store.Prefix) (*store.Store, error) {
			inspectCalls++
			return store.Inspect(repo, prefix)
		})

		resized := make(chan os.Signal, 1)
		// Block timer ticks forever so every subsequent frame proves resize-driven wakeup.
		now := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)
		clock := watchClock{
			now: func() time.Time { return now },
			after: func(time.Duration) (<-chan time.Time, func()) {
				return make(chan time.Time), func() {}
			},
		}

		done := make(chan error, 1)
		go func() {
			done <- watchStatusWithOptions(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{
				In:  slave,
				Out: slave,
				Env: testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR="),
			}, clock, nil, watchOptions{resized: resized})
		}()

		waitForFrame := func(want int) {
			t.Helper()
			for {
				select {
				case n := <-framesSeen:
					if n >= want {
						return
					}
				case <-ctx.Done():
					t.Fatalf("timed out waiting for watch frame %d", want)
				}
			}
		}

		// Frame 1 at 45 columns (narrow).
		waitForFrame(1)

		// Widen to 120 columns and signal resize -> Frame 2 (full title).
		if err := testutil.SetPTYColumns(slave, 120); err != nil {
			t.Fatal(err)
		}
		resized <- syscall.SIGWINCH
		waitForFrame(2)

		// Narrow to 35 columns and signal resize -> Frame 3 (tighter ellipsis).
		if err := testutil.SetPTYColumns(slave, 35); err != nil {
			t.Fatal(err)
		}
		resized <- syscall.SIGWINCH
		waitForFrame(3)

		// Same width (35 columns) + resize signal -> Frame 4 (forced redraw).
		resized <- syscall.SIGWINCH
		waitForFrame(4)

		cancel()
		err := <-done
		got := readTTY()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("watchStatusWithOptions err = %v, want context.Canceled", err)
		}
		if inspectCalls != 1 {
			t.Fatalf("inspectCalls = %d, want 1 (resize should not force extra state polls)", inspectCalls)
		}

		parts := strings.Split(got, "\x1b[?2026h\x1b[H")
		if len(parts)-1 != 4 {
			t.Fatalf("got %d frames, want 4:\n%q", len(parts)-1, got)
		}
		firstLine := func(frame string) string {
			line := strings.SplitN(frame, "\x1b[K", 2)[0]
			return terminal.Plain(line)
		}

		line1 := firstLine(parts[1])
		if !strings.HasSuffix(line1, "…") || uniseg.StringWidth(line1) > 45 {
			t.Errorf("frame 1 (45 cols) = %q (width %d)", line1, uniseg.StringWidth(line1))
		}
		if !strings.Contains(parts[1], "\x1b[3mEllipsize") || !strings.Contains(parts[1], "…\x1b[0m") {
			t.Errorf("frame 1 missing styled ellipsized title:\n%q", parts[1])
		}

		line2 := firstLine(parts[2])
		if line2 != "EXAMPLE-1  active  "+longTitle {
			t.Errorf("frame 2 (120 cols) = %q, want full title", line2)
		}

		line3 := firstLine(parts[3])
		if !strings.HasSuffix(line3, "…") || uniseg.StringWidth(line3) > 35 {
			t.Errorf("frame 3 (35 cols) = %q (width %d)", line3, uniseg.StringWidth(line3))
		}
		if uniseg.StringWidth(line3) >= uniseg.StringWidth(line1) {
			t.Errorf("frame 3 (%q) was not narrower than frame 1 (%q)", line3, line1)
		}

		line4 := firstLine(parts[4])
		if line4 != line3 {
			t.Errorf("frame 4 (same width redraw) = %q, want %q", line4, line3)
		}
	})
}
