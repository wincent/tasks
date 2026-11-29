package cli

import (
	"context"
	"errors"
	"fmt"
	"io"
	"strings"
	"syscall"
	"time"

	"github.com/rivo/uniseg"

	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/tail"
	"github.com/wincent/tasks/internal/terminal"
)

const (
	watchFastThreshold = 30 * time.Second
	watchFastStep      = 100 * time.Millisecond
	watchSlowStep      = time.Second
	watchPollInterval  = 250 * time.Millisecond

	watchEnter = "\x1b[?1049h\x1b[?25l"
	watchLeave = "\x1b[?25h\x1b[?1049l"
)

type watchClock struct {
	now   func() time.Time
	after func(time.Duration) (<-chan time.Time, func())
}

func systemWatchClock() watchClock {
	return watchClock{
		now: time.Now,
		after: func(d time.Duration) (<-chan time.Time, func()) {
			timer := time.NewTimer(d)
			return timer.C, func() { timer.Stop() }
		},
	}
}

func formatActivityDuration(d time.Duration) string {
	if d < 0 {
		d = 0
	}
	if d < watchFastThreshold {
		tenths := d / watchFastStep
		return fmt.Sprintf("%d.%ds", tenths/10, tenths%10)
	}
	return fmt.Sprintf("%ds", d/watchSlowStep)
}

func nextActivityStep(age time.Duration) time.Duration {
	if age < 0 {
		age = 0
	}
	if age < watchFastThreshold {
		return watchFastStep - (age % watchFastStep)
	}
	return watchSlowStep - (age % watchSlowStep)
}

type sessionKey struct {
	worktree    string
	sessionFile string
	sessionID   string
}

type trackedSession struct {
	key     sessionKey
	tracker *tail.ActivityTracker
}

type sessionActivityCache struct {
	sessions map[int]*trackedSession
}

func newSessionActivityCache() *sessionActivityCache {
	return &sessionActivityCache{sessions: map[int]*trackedSession{}}
}

func (c *sessionActivityCache) poll(n int, record *taskSession, now time.Time) (tail.Activity, bool) {
	if record == nil || record.SessionFile == "" {
		c.delete(n)
		return tail.Activity{}, false
	}
	id := ""
	if record.SessionID != nil {
		id = *record.SessionID
	}
	key := sessionKey{
		worktree:    record.Worktree,
		sessionFile: record.SessionFile,
		sessionID:   id,
	}
	if existing, ok := c.sessions[n]; ok {
		if existing.key == key {
			if act, hasAct, err := existing.tracker.Poll(now); err == nil {
				return act, hasAct
			}
		}
		c.delete(n)
	}
	file, err := openSession(*record)
	if err != nil {
		return tail.Activity{}, false
	}
	tracker, err := tail.NewActivityTracker(file)
	if err != nil {
		file.Close()
		return tail.Activity{}, false
	}
	act, hasAct, err := tracker.Poll(now)
	if err != nil {
		tracker.Close()
		return tail.Activity{}, false
	}
	c.sessions[n] = &trackedSession{key: key, tracker: tracker}
	return act, hasAct
}

func (c *sessionActivityCache) delete(n int) {
	if existing, ok := c.sessions[n]; ok {
		existing.tracker.Close()
		delete(c.sessions, n)
	}
}

func (c *sessionActivityCache) prune(seen map[int]struct{}) {
	for n := range c.sessions {
		if _, ok := seen[n]; !ok {
			c.delete(n)
		}
	}
}

func (c *sessionActivityCache) close() {
	for n := range c.sessions {
		c.delete(n)
	}
}

type watchedTask struct {
	info        taskActivity
	activity    tail.Activity
	hasActivity bool
}

type watchSnapshot struct {
	tasks   []watchedTask
	merging bool
	err     error
}

func collectWatchSnapshot(directory string, tasks *store.Store, inspectErr error, cache *sessionActivityCache, now time.Time) watchSnapshot {
	activity := readActivityState(directory)
	merging, err := joinMergeStatus(activity, inspectErr)
	snapshot := watchSnapshot{merging: merging, err: err}
	if tasks == nil {
		cache.prune(nil)
		return snapshot
	}
	scanned, scanErr := tasks.Scan(false)
	snapshot.err = errors.Join(snapshot.err, scanErr)
	seen := make(map[int]struct{})
	for _, task := range scanned {
		info, record, e := describeActivity(activity, tasks.Prefix, task, false)
		if e != nil {
			snapshot.err = errors.Join(snapshot.err, e)
			continue
		}
		if info.Status != "active" && info.Status != "blocked" {
			continue
		}
		seen[info.Number] = struct{}{}
		act, hasAct := cache.poll(info.Number, record, now)
		snapshot.tasks = append(snapshot.tasks, watchedTask{
			info:        info,
			activity:    act,
			hasActivity: hasAct,
		})
	}
	cache.prune(seen)
	return snapshot
}

func nextWatchWait(snapshot watchSnapshot, now time.Time) time.Duration {
	wait := watchPollInterval
	for _, task := range snapshot.tasks {
		if !task.hasActivity {
			continue
		}
		step := nextActivityStep(now.Sub(task.activity.At))
		if step < wait {
			wait = step
		}
	}
	return wait
}

func renderWatchLines(p presentation, prefix store.Prefix, columns int, snapshot watchSnapshot, now time.Time) []string {
	var lines []string
	if snapshot.merging {
		lines = append(lines, p.label("A local merge operation is in progress.", "🔄", "1;36"))
	}
	for _, task := range snapshot.tasks {
		lines = append(lines, fmt.Sprintf("%s  %s  %s", p.paint(prefix.ID(task.info.Number), "4"), p.status(task.info.Status), p.paint(task.info.Title, "3")))
		if task.info.Worktree != "" {
			lines = append(lines, "  Checkout: "+p.inline(task.info.Worktree))
		}
		if task.info.Session != "" {
			lines = append(lines, "  Session: "+p.inline(task.info.Session))
		}
		if task.hasActivity {
			linePrefix := fmt.Sprintf("  Last activity (%s): ", formatActivityDuration(now.Sub(task.activity.At)))
			desc := p.inline(task.activity.Description)
			if columns > 0 {
				desc = ellipsize(desc, columns-uniseg.StringWidth(linePrefix))
			}
			lines = append(lines, linePrefix+desc)
		}
		if task.info.Reason != "" {
			for i, line := range strings.Split(p.text(task.info.Reason), "\n") {
				if i == 0 {
					lines = append(lines, "  "+line)
				} else {
					lines = append(lines, line)
				}
			}
		}
	}
	if snapshot.err == nil && !snapshot.merging && len(snapshot.tasks) == 0 {
		lines = append(lines, "No active runs, merges or blocked tasks.")
	}
	if snapshot.err != nil {
		for i, line := range strings.Split(p.text(snapshot.err.Error()), "\n") {
			if i == 0 {
				lines = append(lines, p.paint("Error:", "1;31")+" "+line)
			} else {
				lines = append(lines, line)
			}
		}
	}
	return lines
}

func formatWatchFrame(lines []string) string {
	var b strings.Builder
	b.WriteString("\x1b[?2026h\x1b[H")
	for i, line := range lines {
		if i > 0 {
			b.WriteByte('\n')
		}
		b.WriteString(line)
		b.WriteString("\x1b[K")
	}
	b.WriteString("\x1b[J\x1b[?2026l")
	return b.String()
}

func watchStatus(ctx context.Context, directory string, inspector *store.Inspector, prefix store.Prefix, streams IO, clock watchClock) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	tasks, err := inspector.Inspect(prefix)
	if err != nil {
		return err
	}
	if _, err := io.WriteString(streams.Out, watchEnter); err != nil {
		if errors.Is(err, syscall.EPIPE) {
			return nil
		}
		return err
	}
	defer io.WriteString(streams.Out, watchLeave)

	cache := newSessionActivityCache()
	defer cache.close()

	p := streams.presentation(streams.Out)
	var lastFrame string
	first := true
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		var inspectErr error
		if first {
			first = false
		} else {
			tasks, inspectErr = inspector.Inspect(prefix)
		}
		now := clock.now()
		snapshot := collectWatchSnapshot(directory, tasks, inspectErr, cache, now)
		frame := formatWatchFrame(renderWatchLines(p, prefix, terminal.Columns(streams.Out), snapshot, now))
		if frame != lastFrame {
			if _, err := io.WriteString(streams.Out, frame); err != nil {
				if errors.Is(err, syscall.EPIPE) {
					return nil
				}
				return err
			}
			lastFrame = frame
		}
		ch, stop := clock.after(nextWatchWait(snapshot, now))
		select {
		case <-ctx.Done():
			stop()
			return ctx.Err()
		case <-ch:
			stop()
		}
	}
}
