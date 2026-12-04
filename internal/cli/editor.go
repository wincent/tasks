package cli

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

func splitEditor(value string) ([]string, error) { return process.Split(value) }

func editorCommand(streams IO) ([]string, error) {
	for _, key := range []string{"VISUAL", "EDITOR"} {
		if value := strings.TrimSpace(streams.getenv(key)); value != "" {
			return splitEditor(value)
		}
	}
	return []string{"vi"}, nil
}

func runEditor(ctx context.Context, cwd string, command []string, draft string, streams IO) error {
	executable := command[0]
	if streams.Env != nil {
		var err error
		executable, err = streams.lookPath(executable)
		if err != nil {
			return fmt.Errorf("editor failed (%v); task edit cancelled", err)
		}
	}
	args := append(append([]string{}, command[1:]...), draft)
	process := exec.CommandContext(ctx, executable, args...)
	process.Dir = cwd
	process.Env = streams.Env
	process.Stdin = streams.In
	process.Stdout = streams.Err
	process.Stderr = streams.Err
	if err := process.Run(); err != nil {
		return fmt.Errorf("editor failed (%v); task edit cancelled", err)
	}
	return nil
}

type editorDraft struct {
	directory string
	path      string
	label     string
}

func (d *editorDraft) finish(saved bool, streams IO) {
	if d == nil {
		return
	}
	if saved {
		os.RemoveAll(d.directory)
		return
	}
	errP := streams.presentation(streams.Err)
	fmt.Fprintf(streams.Err, "%s was not completed; draft retained at %s\n", d.label, errP.inline(d.path))
}

func openForEditorWithArguments(ctx context.Context, repo *git.Repository, a arguments) (*store.Session, *store.Store, error) {
	paths, err := a.repositoryPaths(repo)
	if err != nil {
		return nil, nil, err
	}
	if paths.WorkDir == "" {
		return nil, nil, errors.New("run task commands from an implementation worktree")
	}
	if err := a.requireLocalHistory(repo); err != nil {
		return nil, nil, err
	}
	if _, err := store.MetadataSignatures(repo); err != nil {
		return nil, nil, err
	}
	session, err := store.Begin(ctx, repo)
	if err != nil {
		return nil, nil, err
	}
	tasks, err := session.Preview(a.prefix)
	if err != nil {
		session.Close()
		return nil, nil, err
	}
	return session, tasks, nil
}

func editorBody(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) (string, *editorDraft, error) {
	if !terminal.IsTerminal(streams.In) || !terminal.IsTerminal(streams.Err) {
		return "", nil, errors.New("--body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)")
	}
	session, tasks, err := openForEditorWithArguments(ctx, repo, a)
	if err != nil {
		return "", nil, err
	}
	stateDir := session.Directory
	p := streams.presentation(streams.Err)
	label := p.paint("Creating task:", "1") + " " + p.paint(strings.TrimSpace(a.positional[0]), "3")
	kind := "description"
	operation := "task creation"
	draftLabel := "Task creation"
	if a.action != "create" {
		task, err := tasks.ReadWorking(a.number())
		if err == nil {
			_, err = store.Status(task.Content)
		}
		if err == nil {
			_, err = store.Topic(task.Content)
		}
		if err != nil {
			tasks.Close()
			session.Close()
			return "", nil, err
		}
		label = p.task(task.ID(), task.Title, ": ")
		kind = "comment"
		operation = "task " + a.action
		draftLabel = "Task " + a.action
	}
	tasks.Close()
	session.Close()
	command, err := editorCommand(streams)
	if err != nil {
		return "", nil, err
	}
	directory, err := os.MkdirTemp(stateDir, "task-")
	if err != nil {
		return "", nil, err
	}
	keepDraft := false
	defer func() {
		if !keepDraft {
			os.RemoveAll(directory)
		}
	}()
	draftPath := filepath.Join(directory, "body.md")
	if err := os.WriteFile(draftPath, nil, 0600); err != nil {
		return "", nil, err
	}
	// An interactive create already gets a one-line confirmation on stdout.
	// Keep guidance if that stream is redirected or if adding a note.
	if a.action != "create" || !terminal.IsTerminal(streams.Out) {
		fmt.Fprintf(streams.Err, "%s\nWrite the %s, then save and quit. Leave it empty to cancel.\n", label, kind)
	}
	if err := runEditor(ctx, cwd, command, draftPath, streams); err != nil {
		return "", nil, fmt.Errorf("%s cancelled: %w", operation, err)
	}
	data, err := state.ReadRegular(draftPath)
	if err != nil {
		return "", nil, err
	}
	draft := &editorDraft{directory: directory, path: draftPath, label: draftLabel}
	if !utf8.Valid(data) {
		keepDraft = true
		return "", draft, errors.New("editor body must be UTF-8")
	}
	body := strings.TrimSpace(string(data))
	if body == "" {
		return "", nil, fmt.Errorf("empty %s; %s cancelled", kind, operation)
	}
	keepDraft = true
	return body, draft, nil
}

func editTask(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
	return editTaskWithAfterStat(ctx, cwd, repo, a, streams, nil)
}

func editTaskWithAfterStat(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO, afterStat func() error) (err error) {
	prefix, n := a.prefix, a.number()
	session, tasks, err := openForEditorWithArguments(ctx, repo, a)
	if err != nil {
		return err
	}
	stateDir := session.Directory
	task, err := tasks.ReadWorking(n)
	if err == nil && (!terminal.IsTerminal(streams.In) || !terminal.IsTerminal(streams.Err)) {
		err = errors.New("`tasks edit` requires an interactive terminal")
	}
	if err == nil {
		err = tasks.RequireClean(filepath.Base(task.Path))
	}
	var original os.FileInfo
	if err == nil && !tasks.Prospective() {
		original, err = os.Lstat(task.Path)
	}
	tasks.Close()
	session.Close()
	if err != nil {
		return err
	}
	command, err := editorCommand(streams)
	if err != nil {
		return err
	}
	directory, err := os.MkdirTemp(session.Directory, "edit-")
	if err != nil {
		return err
	}
	draft := &editorDraft{
		directory: directory,
		path:      filepath.Join(directory, filepath.Base(task.Path)),
		label:     "Task edit",
	}
	saved := false
	defer func() {
		draft.finish(saved, streams)
	}()
	if err := os.WriteFile(draft.path, []byte(task.Content), 0600); err != nil {
		return err
	}
	p := streams.presentation(streams.Err)
	fmt.Fprintf(streams.Err, "%s %s. Save and quit to commit; leave unchanged to cancel.\n",
		p.paint("Editing", "1"), p.task(task.ID(), task.Title, " "))
	if err := runEditor(ctx, cwd, command, draft.path, streams); err != nil {
		return err
	}
	data, err := state.ReadRegular(draft.path)
	if err != nil {
		return err
	}
	if bytes.Equal(data, []byte(task.Content)) {
		saved = true
		return taskResult(streams, "Unchanged", task.ID(), task.Title, task.Path)
	}
	if !utf8.Valid(data) {
		return errors.New("edited task must be UTF-8")
	}
	editedContent := string(data)
	editedTitle, err := store.Title(editedContent, task.ID())
	if err != nil {
		return err
	}
	if _, err := store.Status(editedContent); err != nil {
		return err
	}
	if editedTopic, err := store.Topic(editedContent); err != nil {
		return err
	} else if editedTopic != "" {
		if err := destination(editedTopic).validate(); err != nil {
			return err
		}
	}
	newName := store.TaskFilename(task.ID(), editedTitle)
	renaming := newName != filepath.Base(task.Path)
	hasTaskLock := false
	if renaming {
		// Do not hold the lock while the editor runs. Take it before the
		// metadata lock and recheck the original record below.
		lock, err := taskLock(stateDir, prefix, n)
		if err != nil {
			return fmt.Errorf("rename %s: %w", task.ID(), err)
		}
		defer lock.Close()
		hasTaskLock = true
	}
	openPinned := func() (*store.Session, *store.Store, git.Head, destination, error) {
		s, err := store.Begin(ctx, repo)
		if err != nil {
			return nil, nil, git.Head{}, "", err
		}
		t, err := s.Preview(prefix)
		if err != nil {
			s.Close()
			return nil, nil, git.Head{}, "", err
		}
		h, err := t.Head()
		if err != nil {
			t.Close()
			s.Close()
			return nil, nil, git.Head{}, "", err
		}
		dt, err := defaultTargetAt(t, h.ID)
		if err != nil {
			t.Close()
			s.Close()
			return nil, nil, git.Head{}, "", err
		}
		return s, t, h, dt, nil
	}
	session, tasks, head, defaultTarget, err := openPinned()
	if err != nil {
		return err
	}
	target, err := taskDestination(editedContent, defaultTarget)
	if err != nil {
		tasks.Close()
		session.Close()
		return err
	}
	previous, prevErr := store.Topic(task.Content)
	if previous == "" && prevErr == nil {
		previous = string(defaultTarget)
	}
	changingTopic := prevErr != nil || destination(previous) != target
	if changingTopic && !hasTaskLock {
		// Do not acquire the task lock while holding the metadata lock.
		tasks.Close()
		session.Close()
		lock, err := taskLock(stateDir, prefix, n)
		if err != nil {
			return fmt.Errorf("change topic: %w", err)
		}
		defer lock.Close()
		session, tasks, head, defaultTarget, err = openPinned()
		if err != nil {
			return err
		}
		if _, err := taskDestination(editedContent, defaultTarget); err != nil {
			tasks.Close()
			session.Close()
			return err
		}
	}
	defer session.Close()
	defer tasks.Close()
	current, err := tasks.ReadWorking(n)
	if err != nil {
		return err
	}
	conflictErr := errors.New("task changed while the editor was open; reconcile the draft and retry")
	if current.Path != task.Path || current.Content != task.Content {
		return conflictErr
	}
	var actual os.FileInfo
	if !tasks.Prospective() {
		actual, err = os.Lstat(task.Path)
		if err != nil {
			if errors.Is(err, os.ErrNotExist) {
				return conflictErr
			}
			return err
		}
	}
	if afterStat != nil {
		if err := afterStat(); err != nil {
			return err
		}
	}
	if original != nil && !state.SameVersion(original, actual) {
		return conflictErr
	}
	resultPath := task.Path
	if renaming {
		path, err := session.RenameTask(tasks, head.ID, current, newName, data, "chore: edit "+task.ID())
		if err != nil {
			return err
		}
		resultPath = filepath.Clean(path)
	} else {
		changes := map[string][]byte{filepath.Base(task.Path): data}
		if tasks.Prospective() {
			if err := tasks.RequireClean(filepath.Base(task.Path)); err != nil {
				return err
			}
			if err := tasks.ValidateContents(changes); err != nil {
				return err
			}
			opened, err := session.Ensure()
			if err != nil {
				return err
			}
			opened.Close()
		}
		if _, err := session.CommitFiles(changes, store.CommitOptions{FromEnvironment: true, Message: "chore: edit " + task.ID(), ExpectedRefs: map[string]git.ID{store.Branch: head.ID}}); err != nil {
			return err
		}
	}
	saved = true
	return taskResult(streams, "Edited", task.ID(), editedTitle, resultPath)
}
