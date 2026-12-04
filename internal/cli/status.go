package cli

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
)

type homeAbbreviator struct {
	prefixes []string
}

func newHomeAbbreviator(streams IO) homeAbbreviator {
	home, err := streams.userHomeDir()
	if err != nil {
		return homeAbbreviator{}
	}
	return newHomeAbbreviatorForDir(home)
}

func newHomeAbbreviatorForDir(home string) homeAbbreviator {
	var prefixes []string
	add := func(dir string) {
		if dir == "" || !filepath.IsAbs(dir) {
			return
		}
		clean := filepath.Clean(dir)
		if clean == string(filepath.Separator) {
			return
		}
		if !slices.Contains(prefixes, clean) {
			prefixes = append(prefixes, clean)
		}
	}
	add(home)
	if len(prefixes) > 0 {
		if resolved, err := filepath.EvalSymlinks(prefixes[0]); err == nil {
			add(resolved)
		}
	}
	return homeAbbreviator{prefixes: prefixes}
}

func (a homeAbbreviator) abbreviate(path string) string {
	const sep = string(filepath.Separator)
	for _, home := range a.prefixes {
		if path == home {
			return "~"
		}
		if strings.HasPrefix(path, home+sep) {
			rest := strings.TrimLeft(path[len(home):], sep)
			if rest == "" {
				return "~"
			}
			return "~" + sep + rest
		}
	}
	return path
}

type taskActivity struct {
	Number   int    `json:"number"`
	Title    string `json:"title"`
	Status   string `json:"status"`
	PID      int    `json:"pid,omitempty"`
	Worktree string `json:"worktree,omitempty"`
	Session  string `json:"session,omitempty"`
	Reason   string `json:"reason,omitempty"`
}

// activityState caches the set of existing claim-*.json and *.lock entries in
// the local state directory from a single ReadDir so per-task activity checks
// skip absent files without issuing per-task ENOENT syscalls.
type activityState struct {
	directory string
	present   map[string]struct{} // nil if ReadDir failed with a non-NotExist error
}

func readActivityState(directory string) *activityState {
	activity, _ := readActivityStateInfo(directory)
	return activity
}

func readActivityStateInfo(directory string) (*activityState, os.FileInfo) {
	dir, info, err := state.OpenDirectoryInfo(directory)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return &activityState{directory: directory, present: map[string]struct{}{}}, nil
		}
		return &activityState{directory: directory}, nil
	}
	defer dir.Close()
	names, err := dir.Readdirnames(-1)
	if err != nil {
		return &activityState{directory: directory}, nil
	}
	present := make(map[string]struct{})
	for _, name := range names {
		if (strings.HasPrefix(name, "claim-") && strings.HasSuffix(name, ".json")) || strings.HasSuffix(name, ".lock") {
			present[name] = struct{}{}
		}
	}
	return &activityState{directory: directory, present: present}, info
}

func (s *activityState) has(name string) bool {
	if s == nil || s.present == nil {
		return true
	}
	_, ok := s.present[name]
	return ok
}

func describeActivity(state *activityState, prefix store.Prefix, task store.Task, includeArchivedSession bool) (taskActivity, *taskSession, error) {
	result := taskActivity{Number: task.Number, Title: task.Title, Status: task.Status}
	if task.Archived && !includeArchivedSession {
		return result, nil, nil
	}
	var record *taskSession
	if state.has(taskSessionName(task.Number)) {
		var err error
		record, err = readTaskSession(state.directory, task.Number)
		if err != nil {
			return result, nil, err
		}
	}
	if record != nil {
		result.Worktree, result.Session, result.Reason = record.Worktree, record.SessionFile, record.Reason
	}
	if task.Archived {
		return result, record, nil
	}
	live := false
	lockPath := activeLockPath(state.directory, prefix, task.Number, record)
	if state.has(filepath.Base(lockPath)) {
		var err error
		live, err = lockHeld(lockPath)
		if err != nil {
			return result, nil, err
		}
	}
	switch {
	case live:
		result.Status = "active"
		if record != nil && record.PID > 0 && lockPath == runLockPath(state.directory, task.Number) {
			result.PID = record.PID
		}
	case result.Status == "active":
		taskLock := taskLockPath(state.directory, prefix, task.Number)
		held := false
		if lockPath != taskLock && state.has(filepath.Base(taskLock)) {
			var err error
			held, err = lockHeld(taskLock)
			if err != nil {
				return result, nil, err
			}
		}
		if !held {
			result.Status, result.Reason = "blocked", "previous run stopped; run this task again to continue"
		}
	}
	return result, record, nil
}

func statusTask(directory string, tasks *store.Store, a arguments, streams IO) error {
	scanned, err := tasks.ScanSummaries(false)
	activity := readActivityState(directory)
	result := struct {
		Tasks   []taskActivity `json:"tasks"`
		Merging bool           `json:"merging"`
	}{Tasks: []taskActivity{}}
	result.Merging, err = joinMergeStatus(activity, err)
	for _, task := range scanned {
		info, _, e := describeActivity(activity, tasks.Prefix, task, false)
		if e != nil {
			err = errors.Join(err, e)
		} else if info.Status == "active" || info.Status == "blocked" {
			result.Tasks = append(result.Tasks, info)
		}
	}
	if a.flags["--json"] {
		return errors.Join(err, encode(streams.Out, result))
	}
	p := streams.presentation(streams.Out)
	var home homeAbbreviator
	if len(result.Tasks) > 0 {
		home = newHomeAbbreviator(streams)
	}
	if result.Merging {
		fmt.Fprintln(streams.Out, p.label("A local merge operation is in progress.", "🔄", "1;36"))
	}
	for _, task := range result.Tasks {
		status := p.status(task.Status)
		if task.PID > 0 {
			status = fmt.Sprintf("%s (pid %d)", status, task.PID)
		}
		fmt.Fprintf(streams.Out, "%s  %s  %s\n", p.paint(tasks.Prefix.ID(task.Number), "4"), status, p.paint(task.Title, "3"))
		if task.Worktree != "" {
			fmt.Fprintln(streams.Out, "  Checkout:", p.inline(home.abbreviate(task.Worktree)))
		}
		if task.Session != "" {
			fmt.Fprintln(streams.Out, "  Session:", p.inline(home.abbreviate(task.Session)))
		}
		if task.Reason != "" {
			fmt.Fprintln(streams.Out, "  "+p.text(task.Reason))
		}
	}
	if err == nil && !result.Merging && len(result.Tasks) == 0 {
		fmt.Fprintln(streams.Out, "No active runs, merges or blocked tasks.")
	}
	return err
}

func joinMergeStatus(state *activityState, err error) (bool, error) {
	if !state.has("merge.lock") {
		return false, err
	}
	held, e := lockHeld(filepath.Join(state.directory, "merge.lock"))
	return held, errors.Join(err, e)
}
