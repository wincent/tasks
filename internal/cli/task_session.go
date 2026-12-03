package cli

import (
	"bufio"
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
	"unicode/utf16"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/tail"
)

type taskSession struct {
	Worktree    string  `json:"worktree"`
	Branch      string  `json:"branch,omitempty"`
	SessionID   *string `json:"session_id,omitempty"`
	SessionFile string  `json:"session_file,omitempty"`
	Reason      string  `json:"reason,omitempty"`
	Summary     string  `json:"summary,omitempty"`
	ElapsedMS   *int64  `json:"elapsed_ms,omitempty"`
	StartedAt   string  `json:"started_at,omitempty"`
	PID         int     `json:"pid,omitempty"`
}

func parseStartedAt(raw string) (time.Time, bool) {
	if raw == "" {
		return time.Time{}, false
	}
	t, err := time.Parse(time.RFC3339Nano, raw)
	if err != nil {
		return time.Time{}, false
	}
	return t, true
}

const maxElapsedMS = math.MaxInt64 / int64(time.Millisecond)

func addDurationClamped(base, delta time.Duration) time.Duration {
	if delta <= 0 {
		return base
	}
	if base > time.Duration(math.MaxInt64)-delta {
		return time.Duration(math.MaxInt64)
	}
	return base + delta
}

func (r *taskSession) elapsedDuration() time.Duration {
	if r == nil || r.ElapsedMS == nil || *r.ElapsedMS <= 0 {
		return 0
	}
	ms := *r.ElapsedMS
	if ms > maxElapsedMS {
		ms = maxElapsedMS
	}
	return time.Duration(ms) * time.Millisecond
}

func (r *taskSession) setElapsedDuration(d time.Duration) {
	if d < 0 {
		d = 0
	}
	ms := d.Milliseconds()
	r.ElapsedMS = &ms
}

func (r *taskSession) startRun(at time.Time) {
	r.StartedAt = at.UTC().Format(time.RFC3339Nano)
	r.PID = os.Getpid()
}

func (r *taskSession) finishRun(at time.Time) {
	startedAt, ok := parseStartedAt(r.StartedAt)
	r.StartedAt = ""
	r.PID = 0
	if !ok {
		return
	}
	delta := at.Sub(startedAt)
	if delta < 0 {
		delta = 0
	}
	r.setElapsedDuration(addDurationClamped(r.elapsedDuration(), delta))
}

func taskSessionName(n int) string {
	return "claim-" + strconv.Itoa(n) + ".json"
}

func taskSessionPath(directory string, n int) string {
	return filepath.Join(directory, taskSessionName(n))
}

func readTaskSession(directory string, n int) (*taskSession, error) {
	record, _, err := readTaskSessionInfo(directory, n)
	return record, err
}

func readTaskSessionInfo(directory string, n int) (*taskSession, os.FileInfo, error) {
	data, info, err := state.ReadRegularInfo(taskSessionPath(directory, n))
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil, nil
	}
	if err != nil {
		return nil, nil, err
	}
	var record taskSession
	if err := json.Unmarshal(data, &record); err != nil {
		return nil, info, err
	}
	if !filepath.IsAbs(record.Worktree) || (record.SessionFile != "" && !filepath.IsAbs(record.SessionFile)) {
		return nil, info, fmt.Errorf("invalid saved checkout or session in %s", filepath.Base(taskSessionPath(directory, n)))
	}
	return &record, info, nil
}

func writeTaskSession(directory string, n int, record taskSession) error {
	data, err := json.Marshal(record)
	if err != nil {
		return err
	}
	data = append(data, '\n')
	var batch state.Batch
	if record.SessionFile != "" && record.Branch != "" {
		if err := batch.AtomicWrite(checkoutSessionPath(directory, record.Worktree, record.Branch), data); err != nil {
			return err
		}
	}
	if err := batch.AtomicWrite(taskSessionPath(directory, n), data); err != nil {
		return err
	}
	return batch.SyncDirectories()
}

func checkoutSessionPath(directory, worktree, branch string) string {
	key := sha256.Sum256([]byte(worktree + "\x00" + branch))
	return filepath.Join(directory, fmt.Sprintf("checkout-%x.json", key))
}

// Older launches kept an exact checkout-to-session pointer. Read it when
// continuing existing work; never search by timestamp.
func legacySession(directory, worktree string, n int) (string, error) {
	var b bytes.Buffer
	encoder := json.NewEncoder(&b)
	encoder.SetEscapeHTML(false)
	_ = encoder.Encode(worktree)
	var quoted strings.Builder
	for _, r := range strings.TrimSuffix(b.String(), "\n") {
		switch {
		case r <= 127:
			quoted.WriteRune(r)
		case r <= 0xffff:
			fmt.Fprintf(&quoted, "\\u%04x", r)
		default:
			a, b := utf16.EncodeRune(r)
			fmt.Fprintf(&quoted, "\\u%04x\\u%04x", a, b)
		}
	}
	hash := sha256.Sum256([]byte(fmt.Sprintf("[%s, %d]", quoted.String(), n)))
	data, err := state.ReadRegular(filepath.Join(directory, fmt.Sprintf("session-%x.launch", hash)))
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	if err != nil {
		return "", err
	}
	path := strings.TrimSpace(string(data))
	if !filepath.IsAbs(path) || filepath.Dir(path) != filepath.Join(directory, "sessions") {
		return "", errors.New("invalid saved task session path")
	}
	return path, nil
}

func openSession(record taskSession) (*os.File, error) {
	file, err := state.OpenRegular(record.SessionFile)
	if err != nil {
		return nil, err
	}
	header, err := bufio.NewReader(file).ReadBytes('\n')
	id := ""
	if record.SessionID != nil {
		id = *record.SessionID
	}
	if err == nil {
		err = tail.ValidateHeader(header, record.Worktree, id)
	}
	if err == nil {
		_, err = file.Seek(0, 0)
	}
	if err != nil {
		file.Close()
		return nil, err
	}
	return file, nil
}

func newSessionDirectory(scope string, streams IO) (string, error) {
	agentDir := streams.getenv("PI_CODING_AGENT_DIR")
	if agentDir == "" || agentDir == "~" || strings.HasPrefix(agentDir, "~/") {
		home, err := streams.userHomeDir()
		if err != nil {
			return "", fmt.Errorf("locate Pi session store: %w", err)
		}
		switch {
		case agentDir == "":
			agentDir = filepath.Join(home, ".pi", "agent")
		case agentDir == "~":
			agentDir = home
		default:
			agentDir = filepath.Join(home, agentDir[2:])
		}
	}
	if !filepath.IsAbs(agentDir) {
		// Relative overrides are resolved from Pi's launch directory.
		agentDir = filepath.Join(scope, agentDir)
	}
	// Pi's all-projects picker scans the immediate subdirectories of sessions.
	return filepath.Join(agentDir, "sessions", "dev.wincent.tasks"), nil
}

func prepareSession(directory, scope, root, branch string, n int, saved *taskSession, streams IO) (taskSession, error) {
	return prepareSessionWithSync(directory, scope, root, branch, n, saved, streams, nil)
}

func prepareSessionWithSync(directory, scope, root, branch string, n int, saved *taskSession, streams IO, syncDirectory func(string) error) (taskSession, error) {
	record := taskSession{Worktree: root, Branch: branch}
	var prior *taskSession
	if saved != nil && saved.Worktree == root && (saved.Branch == "" || saved.Branch == branch) {
		prior = saved
	} else {
		data, err := state.ReadRegular(checkoutSessionPath(directory, root, branch))
		if err == nil {
			var previous taskSession
			if err := json.Unmarshal(data, &previous); err != nil {
				return record, err
			}
			if previous.Worktree != root || previous.Branch != branch || !filepath.IsAbs(previous.SessionFile) {
				return record, errors.New("saved session identifies a different task checkout")
			}
			prior = &previous
		} else if !errors.Is(err, os.ErrNotExist) {
			return record, err
		}
	}
	var crashedStart time.Time
	var hasCrashedStart bool
	if prior != nil {
		record.SessionFile, record.SessionID = prior.SessionFile, prior.SessionID
		if prior.ElapsedMS != nil {
			record.setElapsedDuration(prior.elapsedDuration())
		}
		crashedStart, hasCrashedStart = parseStartedAt(prior.StartedAt)
	}
	var err error
	if record.SessionFile == "" {
		record.SessionFile, err = legacySession(directory, root, n)
		if err != nil {
			return record, err
		}
	}
	if record.SessionFile != "" {
		file, err := openSession(record)
		if err == nil {
			if hasCrashedStart {
				var segment time.Duration
				if tracker, err := tail.NewActivityTracker(file); err == nil {
					act, hasAct, pollErr := tracker.Poll(time.Time{})
					closeErr := tracker.Close()
					if pollErr == nil && hasAct && !act.At.IsZero() {
						if delta := act.At.Sub(crashedStart); delta > 0 {
							segment = delta
						}
					}
					record.setElapsedDuration(addDurationClamped(record.elapsedDuration(), segment))
					return record, closeErr
				}
				record.setElapsedDuration(record.elapsedDuration())
				return record, file.Close()
			}
			return record, file.Close()
		}
		if !errors.Is(err, os.ErrNotExist) {
			return record, fmt.Errorf("open saved Pi session: %w", err)
		}
	}
	if hasCrashedStart {
		record.setElapsedDuration(record.elapsedDuration())
	}

	path, err := newSessionDirectory(scope, streams)
	if err != nil {
		return record, err
	}
	if err := os.MkdirAll(path, 0700); err != nil {
		return record, err
	}
	info, err := os.Lstat(path)
	if err != nil {
		return record, err
	}
	if !info.IsDir() {
		return record, fmt.Errorf("session directory is not a real directory: %s", path)
	}
	hex, err := token()
	if err != nil {
		return record, err
	}
	id := hex[:8] + "-" + hex[8:12] + "-4" + hex[13:16] + "-a" + hex[17:20] + "-" + hex[20:]
	record.SessionID = &id
	record.SessionFile = filepath.Join(path, id+".jsonl")
	var header bytes.Buffer
	if err := json.NewEncoder(&header).Encode(map[string]any{
		"type":      "session",
		"version":   3,
		"id":        id,
		"cwd":       root,
		"timestamp": streams.currentTime().UTC().Format(time.RFC3339Nano),
	}); err != nil {
		return record, err
	}
	var batch state.Batch
	if _, err := batch.AtomicCreate(record.SessionFile, header.Bytes()); err != nil {
		return record, err
	}
	if err := batch.SyncDirectoriesWith(syncDirectory); err != nil {
		return record, err
	}
	return record, nil
}

func lockHeld(path string) (bool, error) {
	p, err := state.ProbeLock(path)
	if err != nil {
		return false, err
	}
	return p.Held, p.Close()
}

func runLockName(n int) string {
	return "run-" + strconv.Itoa(n) + ".lock"
}

func runLockPath(directory string, n int) string {
	return filepath.Join(directory, runLockName(n))
}

func activeLockPath(directory string, prefix store.Prefix, n int, saved *taskSession) string {
	if saved != nil && saved.Branch == "" {
		// Older launchers only held the task-wide lifetime lock.
		return taskLockPath(directory, prefix, n)
	}
	return runLockPath(directory, n)
}
