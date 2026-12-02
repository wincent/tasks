package cli

import (
	"context"
	"errors"
	"fmt"
	"path/filepath"
	"strings"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
)

type listingOptions struct {
	status, pattern string
	recent          bool
}

func listTasks(ctx context.Context, cwd string, a arguments, streams IO, invocation storeInvocation, tasks *store.Store, listing listingOptions) (err error) {
	directory, base := invocation.directory, invocation.root
	if base == "" && cwd != "" {
		if resolved, err := resolvePath(cwd); err == nil {
			base = resolved
		} else {
			base = cwd
		}
	}
	matcher := queryMatcher{expr: a.query, tasks: tasks}
	scanned, scanErr := tasks.ScanSummaries(a.flags["--include-archived"])
	// Preserve the normal error/exit-status contract while making valid results
	// available on stdout. The executable reports errors on stderr, not in JSON.
	defer func() {
		if scanErr != nil {
			err = errors.Join(err, fmt.Errorf("incomplete task results: %w", scanErr))
		}
	}()
	status, pattern := listing.status, listing.pattern
	if status != "" && status != "all" && !store.ValidStatus(status) {
		return fmt.Errorf("invalid status: %s", status)
	}
	selected := []store.Task{}
	verbose := a.flags["--verbose"]
	hasActive, hasBlocked := false, false
	type listedCandidate struct {
		task   store.Task
		info   taskActivity
		record *taskSession
	}
	candidates := make([]listedCandidate, 0, len(scanned))
	candidateTasks := make([]store.Task, 0, len(scanned))
	activity := readActivityState(directory)
	for _, task := range scanned {
		if pattern != "" && !strings.Contains(strings.ToLower(task.Title), pattern) {
			continue
		}
		info, record, err := describeActivity(activity, tasks.Prefix, task, verbose)
		if err != nil {
			return err
		}
		hasActive = hasActive || info.Status == "active"
		hasBlocked = hasBlocked || info.Status == "blocked"
		if !listing.recent && status != "all" && status != info.Status &&
			!(status == "" && (info.Status == "open" || info.Status == "active" || info.Status == "blocked")) {
			continue
		}
		candidates = append(candidates, listedCandidate{task: task, info: info, record: record})
		candidateTasks = append(candidateTasks, task)
	}
	if err := matcher.prefetch(ctx, candidateTasks); err != nil {
		return err
	}
	for _, candidate := range candidates {
		task := candidate.task
		match, _, err := matcher.match(ctx, task)
		if err != nil {
			return err
		}
		if !match {
			continue
		}
		task.Status = candidate.info.Status
		if verbose && candidate.record != nil {
			worktree := candidate.record.Worktree
			if base != "" {
				if relative, err := filepath.Rel(base, candidate.record.Worktree); err == nil {
					worktree = relative
				}
			}
			task.Activity = []store.Activity{{Worktree: worktree, SessionID: candidate.record.SessionID, SessionFile: candidate.record.SessionFile}}
		}
		selected = append(selected, task)
	}
	if a.flags["--json"] {
		return encode(streams.Out, selected)
	}
	p := streams.presentation(streams.Out)
	heading := ""
	if listing.recent {
		heading = p.paint("Recent tasks:", "1")
		if len(selected) > 10 {
			selected = selected[len(selected)-10:]
		}
		for i, j := 0, len(selected)-1; i < j; i, j = i+1, j-1 {
			selected[i], selected[j] = selected[j], selected[i]
		}
	}
	if err := printTaskListing(p, tasks, selected, heading); err != nil {
		return err
	}
	if len(selected) == 0 && scanErr == nil {
		if a.query != nil || pattern != "" {
			fmt.Fprintln(streams.Err, "No tasks match the specified filters.")
		} else if listing.recent {
			fmt.Fprintln(streams.Out, "No tasks yet. Create one with: `tasks create \"Task title\"`")
		} else if status == "" || status == "open" {
			if hasActive || hasBlocked {
				fmt.Fprintln(streams.Err, "There are no available open tasks.")
				if hasActive {
					fmt.Fprintln(streams.Err, "Run `tasks list active --verbose` to see active work.")
				}
				if hasBlocked {
					fmt.Fprintln(streams.Err, "Run `tasks list blocked` to see tasks waiting for a decision or other input.")
				}
			} else {
				fmt.Fprintln(streams.Err, "There are no uncompleted tasks.\nRun `tasks list done` or `tasks list merged` to see completed tasks.")
			}
		}
	}
	if listing.recent {
		fmt.Fprintln(streams.Out)
		return help("", streams.Out)
	}
	return nil
}

func printTaskListing(p presentation, tasks *store.Store, selected []store.Task, heading string) error {
	markers := map[string]string{}
	if !tasks.Prospective() && len(selected) > 0 {
		paths := make([]string, 0, len(selected))
		for _, task := range selected {
			paths = append(paths, filepath.ToSlash(tasks.RelativePath(task)))
		}
		changes, err := tasks.Repository.StatusPaths(paths, true)
		if err != nil {
			return err
		}
		for _, change := range changes {
			marker := "M"
			if change.Status&(git.WorktreeNew|git.Ignored) != 0 {
				marker = "?"
			}
			markers[change.Path] = marker
		}
	}
	if heading != "" {
		if _, err := fmt.Fprintln(p.out, heading); err != nil {
			return err
		}
	}
	// IDs and statuses are ASCII. Measure the visible rows before adding
	// styling, and keep tab separators when the output is redirected.
	var idWidth, statusWidth int
	if p.interactive {
		for _, task := range selected {
			idWidth = max(idWidth, len(task.ID()))
			statusWidth = max(statusWidth, len(task.Status))
		}
	}
	for _, task := range selected {
		id := task.ID()
		afterID, afterStatus := "\t", "\t"
		if p.interactive {
			afterID = strings.Repeat(" ", idWidth-len(id)+2)
			afterStatus = strings.Repeat(" ", statusWidth-len(task.Status)+2)
		}
		suffix := ""
		if task.Archived {
			suffix = " (archived)"
		}
		if marker := markers[filepath.ToSlash(tasks.RelativePath(task))]; marker != "" {
			suffix += " (" + p.changeMarker(marker) + ")"
		}
		if _, err := fmt.Fprintf(p.out, "%s%s%s%s%s%s\n", p.paint(id, "4"), afterID, p.status(task.Status), afterStatus, p.paint(task.Title, "3"), suffix); err != nil {
			return err
		}
		for _, activity := range task.Activity {
			suffix := ""
			if activity.SessionFile != "" {
				suffix = "; Pi session: " + p.inline(activity.SessionFile)
			} else if activity.SessionID != nil {
				suffix = "; Pi session: " + p.inline(*activity.SessionID)
			}
			if _, err := fmt.Fprintf(p.out, "  Worktree: %s%s\n", p.inline(activity.Worktree), suffix); err != nil {
				return err
			}
		}
	}
	return nil
}
