package cli

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/rivo/uniseg"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/tail"
	"github.com/wincent/tasks/internal/terminal"
)

const (
	watchFastThreshold    = 30 * time.Second
	watchCompactThreshold = 120 * time.Second
	watchFastStep         = 100 * time.Millisecond
	watchSlowStep         = time.Second
	watchPollInterval     = 250 * time.Millisecond
	watchIdlePollInterval = time.Second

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

func formatElapsedDuration(d time.Duration) string {
	if d < 0 {
		d = 0
	}
	if d < watchCompactThreshold {
		return fmt.Sprintf("%ds", d/watchSlowStep)
	}
	return d.Truncate(watchSlowStep).String()
}

func formatActivityDuration(d time.Duration) string {
	if d < 0 {
		d = 0
	}
	if d < watchFastThreshold {
		tenths := d / watchFastStep
		return fmt.Sprintf("%d.%ds", tenths/10, tenths%10)
	}
	return formatElapsedDuration(d)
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

func nextElapsedStep(elapsed time.Duration) time.Duration {
	if elapsed < 0 {
		elapsed = 0
	}
	return watchSlowStep - (elapsed % watchSlowStep)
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
	elapsed     time.Duration
	startedAt   time.Time
	hasElapsed  bool
	ticking     bool
}

func (t watchedTask) elapsedAt(now time.Time) time.Duration {
	d := t.elapsed
	if t.ticking {
		if delta := now.Sub(t.startedAt); delta > 0 {
			d = addDurationClamped(d, delta)
		}
	}
	if d < 0 {
		return 0
	}
	return d
}

type watchSnapshot struct {
	tasks   []watchedTask
	merging bool
	err     error
}

type cachedTaskSession struct {
	info   os.FileInfo
	record *taskSession
	err    error
}

type watchStateCache struct {
	directory  string
	scope      map[int]struct{}
	dirInfo    os.FileInfo
	dirAbsent  bool
	activity   *activityState
	scan       store.ScanCache
	claims     map[int]cachedTaskSession
	locks      *state.LockProbeCache
	sessions   *sessionActivityCache
	dirReads   int
	claimReads int
	now        func() time.Time
}

func newWatchStateCache(directory string) *watchStateCache {
	return newWatchStateCacheWithScope(directory, nil)
}

func newWatchStateCacheWithScope(directory string, scope map[int]struct{}) *watchStateCache {
	return &watchStateCache{
		directory: directory,
		scope:     scope,
		claims:    map[int]cachedTaskSession{},
		locks:     state.NewLockProbeCache(),
		sessions:  newSessionActivityCache(),
	}
}

func (c *watchStateCache) close() {
	c.locks.Close()
	c.sessions.close()
}

func (c *watchStateCache) currentTime() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

func (c *watchStateCache) readActivity() *activityState {
	capturedAt := c.currentTime()
	curInfo, err := os.Lstat(c.directory)
	if errors.Is(err, os.ErrNotExist) {
		if c.dirAbsent && c.activity != nil {
			return c.activity
		}
		c.dirInfo = nil
		c.dirAbsent = true
		c.activity = &activityState{directory: c.directory, present: map[string]struct{}{}}
		return c.activity
	}
	if err == nil && curInfo.IsDir() && !c.dirAbsent && c.dirInfo != nil && state.SameVersion(c.dirInfo, curInfo) && state.VersionSettled(curInfo, capturedAt) && c.activity != nil {
		return c.activity
	}
	c.dirReads++
	activity, info := readActivityStateInfo(c.directory)
	c.dirAbsent = false
	if info != nil && err == nil && curInfo.IsDir() && state.SameVersion(curInfo, info) && state.VersionSettled(info, capturedAt) {
		c.dirInfo = info
	} else {
		c.dirInfo = nil
	}
	c.activity = activity
	return activity
}

func (c *watchStateCache) readClaim(n int) (*taskSession, error) {
	capturedAt := c.currentTime()
	path := taskSessionPath(c.directory, n)
	if curInfo, err := os.Lstat(path); err == nil && curInfo.Mode().IsRegular() {
		if prev, ok := c.claims[n]; ok && prev.info != nil && state.SameVersion(prev.info, curInfo) && state.VersionSettled(curInfo, capturedAt) {
			return prev.record, prev.err
		}
	}
	c.claimReads++
	record, info, err := readTaskSessionInfo(c.directory, n)
	if info != nil && state.VersionSettled(info, capturedAt) {
		c.claims[n] = cachedTaskSession{info: info, record: record, err: err}
	} else {
		delete(c.claims, n)
	}
	return record, err
}

func (c *watchStateCache) describeActivity(activity *activityState, prefix store.Prefix, task store.Task, seenClaims map[int]struct{}, seenLocks map[string]struct{}) (taskActivity, *taskSession, bool, error) {
	result := taskActivity{Number: task.Number, Title: task.Title, Status: task.Status}
	if task.Archived {
		return result, nil, false, nil
	}
	var record *taskSession
	if activity.has(taskSessionName(task.Number)) {
		seenClaims[task.Number] = struct{}{}
		var err error
		record, err = c.readClaim(task.Number)
		if err != nil {
			return result, nil, false, err
		}
	}
	if record != nil {
		result.Worktree, result.Session, result.Reason = record.Worktree, record.SessionFile, record.Reason
	}
	live := false
	lockPath := activeLockPath(c.directory, prefix, task.Number, record)
	if activity.has(filepath.Base(lockPath)) {
		seenLocks[lockPath] = struct{}{}
		var err error
		live, err = c.locks.Held(lockPath)
		if err != nil {
			return result, nil, false, err
		}
	}
	switch {
	case live:
		result.Status = "active"
		if record != nil && record.PID > 0 && lockPath == runLockPath(c.directory, task.Number) {
			result.PID = record.PID
		}
	case result.Status == "active":
		taskLock := taskLockPath(c.directory, prefix, task.Number)
		held := false
		if lockPath != taskLock && activity.has(filepath.Base(taskLock)) {
			seenLocks[taskLock] = struct{}{}
			var err error
			held, err = c.locks.Held(taskLock)
			if err != nil {
				return result, nil, false, err
			}
		}
		if !held {
			result.Status, result.Reason = "blocked", "previous run stopped; run this task again to continue"
		}
	}
	return result, record, live, nil
}

func (c *watchStateCache) collect(tasks *store.Store, inspectErr error, now time.Time) watchSnapshot {
	activity := c.readActivity()
	seenLocks := make(map[string]struct{})
	var merging bool
	err := inspectErr
	if activity.has("merge.lock") {
		mergeLock := filepath.Join(c.directory, "merge.lock")
		seenLocks[mergeLock] = struct{}{}
		var lockErr error
		merging, lockErr = c.locks.Held(mergeLock)
		err = errors.Join(err, lockErr)
	}
	snapshot := watchSnapshot{merging: merging, err: err}
	if tasks == nil {
		c.locks.Prune(seenLocks)
		c.sessions.prune(nil)
		clear(c.claims)
		return snapshot
	}
	scanned, scanErr := c.scan.ScanSummaries(tasks)
	snapshot.err = errors.Join(snapshot.err, scanErr)
	seenClaims := make(map[int]struct{})
	seenSessions := make(map[int]struct{})
	for _, task := range scanned {
		if c.scope != nil {
			if _, ok := c.scope[task.Number]; !ok {
				continue
			}
		}
		info, record, live, e := c.describeActivity(activity, tasks.Prefix, task, seenClaims, seenLocks)
		if e != nil {
			snapshot.err = errors.Join(snapshot.err, e)
			continue
		}
		if c.scope == nil && info.Status != "active" && info.Status != "blocked" {
			continue
		}
		var act tail.Activity
		var hasAct bool
		if info.Status == "active" || info.Status == "blocked" {
			seenSessions[info.Number] = struct{}{}
			act, hasAct = c.sessions.poll(info.Number, record, now)
		}
		watched := watchedTask{
			info:        info,
			activity:    act,
			hasActivity: hasAct,
		}
		if record != nil {
			startedAt, hasStarted := parseStartedAt(record.StartedAt)
			switch {
			case live && hasStarted:
				watched.elapsed = record.elapsedDuration()
				watched.startedAt = startedAt
				watched.hasElapsed = true
				watched.ticking = true
			case !live && hasStarted:
				elapsed := record.elapsedDuration()
				if hasAct && !act.At.IsZero() {
					if delta := act.At.Sub(startedAt); delta > 0 {
						elapsed = addDurationClamped(elapsed, delta)
					}
				}
				watched.elapsed = elapsed
				watched.hasElapsed = true
			case record.ElapsedMS != nil:
				watched.elapsed = record.elapsedDuration()
				watched.hasElapsed = true
			}
		}
		snapshot.tasks = append(snapshot.tasks, watched)
	}
	for n := range c.claims {
		if _, ok := seenClaims[n]; !ok {
			delete(c.claims, n)
		}
	}
	c.locks.Prune(seenLocks)
	c.sessions.prune(seenSessions)
	return snapshot
}

func watchSnapshotIdle(snapshot watchSnapshot) bool {
	return snapshot.err == nil && !snapshot.merging && len(snapshot.tasks) == 0
}

func watchStateInterval(snapshot watchSnapshot) time.Duration {
	if watchSnapshotIdle(snapshot) {
		return watchIdlePollInterval
	}
	return watchPollInterval
}

func nextWatchWait(snapshot watchSnapshot, now time.Time) (wait time.Duration, pollOnWake bool) {
	wait = watchStateInterval(snapshot)
	pollOnWake = true
	for _, task := range snapshot.tasks {
		if task.hasActivity {
			step := nextActivityStep(now.Sub(task.activity.At))
			if step < wait {
				wait = step
				pollOnWake = false
			}
		}
		if task.ticking {
			step := nextElapsedStep(task.elapsedAt(now))
			if step < wait {
				wait = step
				pollOnWake = false
			}
		}
	}
	return wait, pollOnWake
}

func renderWatchLines(p presentation, home homeAbbreviator, prefix store.Prefix, columns int, snapshot watchSnapshot, now time.Time) []string {
	var lines []string
	if snapshot.merging {
		lines = append(lines, p.label("A local merge operation is in progress.", "🔄", "1;36"))
	}
	for _, task := range snapshot.tasks {
		status := p.status(task.info.Status)
		var meta []string
		if task.hasElapsed {
			meta = append(meta, formatElapsedDuration(task.elapsedAt(now)))
		}
		if task.info.PID > 0 {
			meta = append(meta, fmt.Sprintf("pid %d", task.info.PID))
		}
		if len(meta) > 0 {
			status = fmt.Sprintf("%s (%s)", status, strings.Join(meta, ", "))
		}
		headline := fmt.Sprintf("%s  %s", p.paint(prefix.ID(task.info.Number), "4"), status)
		title := p.inline(task.info.Title)
		if columns > 0 {
			title = ellipsize(title, columns-uniseg.StringWidth(terminal.Plain(headline))-len("  "))
		}
		if title != "" {
			headline += "  " + p.paint(title, "3")
		}
		lines = append(lines, headline)
		if task.info.Worktree != "" {
			lines = append(lines, "  Checkout: "+p.inline(home.abbreviate(task.info.Worktree)))
		}
		if task.info.Session != "" {
			lines = append(lines, "  Session: "+p.inline(home.abbreviate(task.info.Session)))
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

type statusInspector interface {
	Inspect(store.Prefix) (*store.Store, error)
}

type watchProgramStatus struct {
	emitter     *terminal.ProgramStatus
	busy        bool
	activeTasks map[int]struct{}
}

func newWatchProgramStatus(emitter *terminal.ProgramStatus) *watchProgramStatus {
	return &watchProgramStatus{
		emitter:     emitter,
		activeTasks: make(map[int]struct{}),
	}
}

func (w *watchProgramStatus) observe(snapshot watchSnapshot) {
	if w == nil || w.emitter == nil {
		return
	}
	hasActive := false
	for _, task := range snapshot.tasks {
		if task.info.Status == "active" {
			hasActive = true
			w.activeTasks[task.info.Number] = struct{}{}
		}
	}
	if hasActive || snapshot.merging {
		w.busy = true
		w.emitter.Working()
		return
	}
	if !w.busy {
		return
	}
	w.busy = false
	failed := snapshot.err != nil
	if !failed {
		for _, task := range snapshot.tasks {
			if task.info.Status == "blocked" {
				if _, ok := w.activeTasks[task.info.Number]; ok {
					failed = true
					break
				}
			}
		}
	}
	clear(w.activeTasks)
	if failed {
		w.emitter.Error()
		return
	}
	w.emitter.Done()
}

func (w *watchProgramStatus) close() {
	if w == nil || w.emitter == nil {
		return
	}
	w.emitter.Clear()
}

type watchOptions struct {
	scope   map[int]struct{}
	done    <-chan struct{}
	resized <-chan os.Signal
}

func watchStatus(ctx context.Context, directory string, inspector statusInspector, prefix store.Prefix, streams IO, clock watchClock, programStatus *terminal.ProgramStatus) error {
	return watchStatusWithOptions(ctx, directory, inspector, prefix, streams, clock, programStatus, watchOptions{})
}

func watchStatusWithOptions(ctx context.Context, directory string, inspector statusInspector, prefix store.Prefix, streams IO, clock watchClock, programStatus *terminal.ProgramStatus, opts watchOptions) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	select {
	case <-opts.done:
		return nil
	default:
	}
	initialTasks, err := inspector.Inspect(prefix)
	if err != nil {
		return err
	}
	defer func() {
		if initialTasks != nil {
			initialTasks.Close()
		}
	}()
	if _, err := io.WriteString(streams.Out, watchEnter); err != nil {
		if errors.Is(err, syscall.EPIPE) {
			return nil
		}
		return err
	}
	defer io.WriteString(streams.Out, watchLeave)

	statusTracker := newWatchProgramStatus(programStatus)
	defer statusTracker.close()

	stateCache := newWatchStateCacheWithScope(directory, opts.scope)
	defer stateCache.close()

	resized := opts.resized
	if resized == nil && terminal.IsTerminal(streams.Out) {
		ch := make(chan os.Signal, 1)
		signal.Notify(ch, syscall.SIGWINCH)
		defer signal.Stop(ch)
		resized = ch
	}

	p := streams.presentation(streams.Out)
	home := newHomeAbbreviator(streams)
	var lastFrame string
	var snapshot watchSnapshot
	var lastPoll time.Time
	first := true
	pollDue := true
	forceRedraw := false
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		select {
		case <-opts.done:
			return nil
		default:
		}
		now := clock.now()
		polled := false
		if first || pollDue || now.Sub(lastPoll) >= watchStateInterval(snapshot) {
			var tasks *store.Store
			var inspectErr error
			if first {
				first = false
				tasks = initialTasks
				initialTasks = nil
			} else {
				tasks, inspectErr = inspector.Inspect(prefix)
			}
			snapshot = stateCache.collect(tasks, inspectErr, now)
			if tasks != nil {
				tasks.Close()
			}
			lastPoll = now
			polled = true
		}
		frame := formatWatchFrame(renderWatchLines(p, home, prefix, terminal.Columns(streams.Out), snapshot, now))
		if forceRedraw || frame != lastFrame {
			if _, err := io.WriteString(streams.Out, frame); err != nil {
				if errors.Is(err, syscall.EPIPE) {
					return nil
				}
				return err
			}
			lastFrame = frame
			forceRedraw = false
		}
		if polled {
			statusTracker.observe(snapshot)
		}
		wait, wakeForPoll := nextWatchWait(snapshot, now)
		pollDue = wakeForPoll
		ch, stop := clock.after(wait)
		select {
		case <-ctx.Done():
			stop()
			return ctx.Err()
		case <-opts.done:
			stop()
			if err := ctx.Err(); err != nil {
				return err
			}
			return nil
		case <-resized:
			stop()
			pollDue = false
			forceRedraw = true
		case <-ch:
			stop()
		}
	}
}
