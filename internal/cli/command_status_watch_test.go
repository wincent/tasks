package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/tail"
	"github.com/wincent/tasks/internal/testutil"
)

func TestFormatActivityDurationAndStep(t *testing.T) {
	t.Parallel()
	cases := []struct {
		d        time.Duration
		wantText string
		wantStep time.Duration
	}{
		{-500 * time.Millisecond, "0.0s", 100 * time.Millisecond},
		{0, "0.0s", 100 * time.Millisecond},
		{50 * time.Millisecond, "0.0s", 50 * time.Millisecond},
		{99 * time.Millisecond, "0.0s", 1 * time.Millisecond},
		{100 * time.Millisecond, "0.1s", 100 * time.Millisecond},
		{1500 * time.Millisecond, "1.5s", 100 * time.Millisecond},
		{1540 * time.Millisecond, "1.5s", 60 * time.Millisecond},
		{29900 * time.Millisecond, "29.9s", 100 * time.Millisecond},
		{29999 * time.Millisecond, "29.9s", 1 * time.Millisecond},
		{30 * time.Second, "30s", time.Second},
		{30250 * time.Millisecond, "30s", 750 * time.Millisecond},
		{30999 * time.Millisecond, "30s", 1 * time.Millisecond},
		{31 * time.Second, "31s", time.Second},
		{125400 * time.Millisecond, "125s", 600 * time.Millisecond},
	}
	for _, tc := range cases {
		if got := formatActivityDuration(tc.d); got != tc.wantText {
			t.Errorf("formatActivityDuration(%v) = %q, want %q", tc.d, got, tc.wantText)
		}
		if got := nextActivityStep(tc.d); got != tc.wantStep {
			t.Errorf("nextActivityStep(%v) = %v, want %v", tc.d, got, tc.wantStep)
		}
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
			Env: withEnv(nil, "TERM=xterm"),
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
			Env: withEnv(nil, "TERM=xterm"),
		})
		_ = readTTY()
		if err == nil || ExitCode(err) != 1 || out.Len() != 0 || diag.Len() != 0 || !strings.Contains(err.Error(), "requires an interactive terminal") {
			t.Fatalf("stdout-not-tty: out=%q diag=%q err=%v (code %d)", out.String(), diag.String(), err, ExitCode(err))
		}
	})

	t.Run("dumb-terminal", func(t *testing.T) {
		t.Parallel()
		got, diag, err := captureTerminalEnv(t, root, true, withEnv(nil, "TERM=dumb"), "status", "--watch")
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

func writeWatchSessionFile(t *testing.T, directory string, n int, worktree, branch string, headerTime time.Time, entries ...string) string {
	t.Helper()
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}
	sessionID := fmt.Sprintf("22222222-3333-4444-a555-%012d", n)
	sessionFile := filepath.Join(t.TempDir(), sessionID+".jsonl")
	header, err := json.Marshal(map[string]any{
		"type":      "session",
		"version":   3,
		"id":        sessionID,
		"cwd":       worktree,
		"timestamp": headerTime.UTC().Format(time.RFC3339Nano),
	})
	if err != nil {
		t.Fatal(err)
	}
	var body strings.Builder
	body.Write(header)
	body.WriteByte('\n')
	for _, entry := range entries {
		body.WriteString(entry)
		body.WriteByte('\n')
	}
	writeSafetyFile(t, sessionFile, body.String())
	if err := writeTaskSession(directory, n, taskSession{
		Worktree:    worktree,
		Branch:      branch,
		SessionID:   &sessionID,
		SessionFile: sessionFile,
	}); err != nil {
		t.Fatal(err)
	}
	return sessionFile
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
	sess1 := writeWatchSessionFile(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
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
				writeWatchSessionFile(t, directory, 2, root, "refs/heads/task/example-2-b", errAt,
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
	err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: withEnv(nil, "TERM=xterm", "NO_COLOR=1")}, clock)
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
	lines := renderWatchLines(p, store.Prefix("EX"), 60, snapshot, now)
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
	sess1 := writeWatchSessionFile(t, directory, 1, root, "refs/heads/task/example-1-a", started,
		`{"type":"message","timestamp":"`+started.UTC().Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"main.go"}}]}}`,
	)
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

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
	defer lock2.Close()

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
			slave, readTTY := testutil.CapturePTY(t, 120)
			ctx, cancel := context.WithTimeout(context.Background(), 220*time.Millisecond)
			defer cancel()
			var diag bytes.Buffer
			err := Run(ctx, root, []string{tc.cmd, "--watch"}, IO{
				In:  slave,
				Out: slave,
				Err: &diag,
				Env: withEnv(nil, "TERM=xterm", "NO_COLOR="+tc.noColor),
			})
			got := readTTY()
			if !errors.Is(err, context.DeadlineExceeded) {
				t.Fatalf("Run err = %v, want DeadlineExceeded (stderr=%q)", err, diag.String())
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
			// Verify at least 2 frames were rendered (0.1s cadence over 220ms) and
			// task 2 never displays task 1's activity via the symlinked session path.
			frameParts := strings.Split(got, "\x1b[?2026h\x1b[H")
			if len(frameParts)-1 < 2 {
				t.Fatalf("expected >= 2 watch frames over 220ms, got %d:\n%q", len(frameParts)-1, got)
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

	sessPath := writeWatchSessionFile(t, dir, 1, worktree, "refs/heads/task/example-1-a", t0,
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
	writeSafetyFile(t, replacement, body)
	if err := os.Rename(replacement, sessPath); err != nil {
		t.Fatal(err)
	}

	act, ok = cache.poll(1, record, t1)
	if !ok || act.Description != "Running write..." || !act.At.Equal(t1) {
		t.Fatalf("replaced poll = (%+v, %v)", act, ok)
	}

	// Swap session file with a symlink -> must fail closed and drop activity.
	realTarget := filepath.Join(t.TempDir(), "target.jsonl")
	writeSafetyFile(t, realTarget, body)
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
	writeWatchSessionFile(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
		`{"type":"message","timestamp":"`+t0.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"}]}}`,
	)

	inspector := store.NewInspector(repo)
	defer inspector.Close()
	tasks, err := inspector.Inspect(store.Prefix("EXAMPLE"))
	if err != nil {
		t.Fatal(err)
	}

	cache := newWatchStateCache(directory)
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
	writeSafetyFile(t, target, `{"worktree":"`+root+`"}`)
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
	sess1 := writeWatchSessionFile(t, directory, 1, root, "refs/heads/task/example-1-a", t0,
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
	err = watchStatus(ctx, directory, inspector, store.Prefix("EXAMPLE"), IO{Out: &frames, Env: withEnv(nil, "TERM=xterm", "NO_COLOR=1")}, clock)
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
