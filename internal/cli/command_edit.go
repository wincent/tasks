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

func usesEditEditor(a arguments) bool {
	return len(a.values["--title"]) == 0 && len(a.values["--body"]) == 0 && len(a.values["--body-file"]) == 0
}

func init() {
	options := bodyOptions()
	options["--title"] = valueOption
	commands.register(commandSpec{
		name: "edit", autoCorrect: usesEditEditor,
		min: 1, max: 1,
		numbered: true,
		options:  options,
		usage:    "NUMBER [--title TEXT] " + bodyUsage,
		summary:  "Edit a task's title, description, or Markdown.",
		details: `Without options, open the task's Markdown in an interactive editor using
$VISUAL, then $EDITOR, then vi. Save and quit to commit the edit, or leave
it unchanged to cancel. Editing the '# <ID>: <title>' heading automatically
renames the task file. If saving fails, print the path to the saved draft.

With --title, --body, or --body-file, update the task non-interactively in a
single commit while preserving status, topic, comments, and stored artifacts.
Forward slashes (/) are allowed in titles (stored as U+2215 (∕) in filenames);
backslashes (\) and U+2215 (∕) are disallowed.

Options:
  --title TEXT      Rename the task file and update its top-level heading.
  --body TEXT       Replace the Description section with the given text.
  --body-file FILE  Replace the Description section from FILE, or - for stdin.`,
		run: func(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
			if usesEditEditor(a) {
				return editTask(ctx, cwd, repo, a, streams)
			}
			return editTaskNonInteractive(ctx, cwd, repo, a, streams)
		},
	})
}

func editTaskNonInteractive(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
	hasTitle := len(a.values["--title"]) > 0
	var newTitle string
	if hasTitle {
		newTitle = strings.TrimSpace(a.value("--title"))
		if !store.ValidTitle(newTitle) {
			return store.ErrInvalidTitle
		}
	}
	hasBody := len(a.values["--body"]) > 0 || len(a.values["--body-file"]) > 0
	var newBody string
	if hasBody {
		var err error
		newBody, err = readBodyOption(cwd, a, streams)
		if err != nil {
			return err
		}
	}

	paths, err := a.repositoryPaths(repo)
	if err != nil {
		return err
	}
	if paths.WorkDir == "" {
		return errors.New("run task commands from an implementation worktree")
	}
	if err := a.requireLocalHistory(repo); err != nil {
		return err
	}
	if _, err := store.MetadataSignatures(repo); err != nil {
		return err
	}

	n := a.number()
	applyEdits := func(task store.Task, defaultTarget destination) (title, content string, renaming bool, err error) {
		title = task.Title
		content = task.Content
		if _, err := store.Status(content); err != nil {
			return "", "", false, err
		}
		if _, err := taskDestination(content, defaultTarget); err != nil {
			return "", "", false, err
		}
		if hasTitle {
			content, err = store.WithTitle(content, task.ID(), newTitle)
			if err != nil {
				return "", "", false, err
			}
			title = newTitle
			renaming = store.TaskFilename(task.ID(), newTitle) != filepath.Base(task.Path)
		}
		if hasBody {
			content, err = store.WithDescription(content, newBody)
			if err != nil {
				return "", "", false, err
			}
		}
		return title, content, renaming, nil
	}

	commitEdit := func(session *store.Session, tasks *store.Store, head git.ID, task store.Task, title, content string, renaming bool) error {
		if !renaming && content == task.Content {
			if err := tasks.RequireClean(filepath.Base(task.Path)); err != nil {
				return err
			}
			return taskResult(streams, "Unchanged", task.ID(), task.Title, filepath.Clean(task.Path))
		}
		if !renaming {
			path, err := writeTask(session, tasks, head, filepath.Base(task.Path), content, "edit "+task.ID())
			if err != nil {
				return err
			}
			return taskResult(streams, "Edited", task.ID(), title, filepath.Clean(path))
		}
		newName := store.TaskFilename(task.ID(), title)
		path, err := session.RenameTask(tasks, head, task, newName, []byte(content), "chore: edit "+task.ID())
		if err != nil {
			return err
		}
		return taskResult(streams, "Edited", task.ID(), title, filepath.Clean(path))
	}

	session, err := store.Begin(ctx, repo)
	if err != nil {
		return err
	}
	tasks, err := session.Preview(a.prefix)
	if err != nil {
		session.Close()
		return err
	}
	head, err := tasks.Head()
	if err != nil {
		tasks.Close()
		session.Close()
		return err
	}
	defaultTarget, err := defaultTargetAt(tasks, head.ID)
	if err != nil {
		tasks.Close()
		session.Close()
		return err
	}
	task, err := tasks.ReadWorking(n)
	if err != nil {
		tasks.Close()
		session.Close()
		return err
	}
	title, content, renaming, err := applyEdits(task, defaultTarget)
	if err != nil {
		if cleanErr := tasks.RequireClean(filepath.Base(task.Path)); cleanErr != nil {
			err = cleanErr
		}
		tasks.Close()
		session.Close()
		return err
	}
	if !renaming {
		defer session.Close()
		defer tasks.Close()
		return commitEdit(session, tasks, head.ID, task, title, content, false)
	}
	if err := tasks.RequireClean(filepath.Base(task.Path)); err != nil {
		tasks.Close()
		session.Close()
		return err
	}

	// Renaming changes the task file path; acquire the task-lifetime lock
	// before the metadata session lock so running agents cannot lose their file.
	directory := session.Directory
	tasks.Close()
	session.Close()

	lock, err := taskLock(directory, a.prefix, n)
	if err != nil {
		return fmt.Errorf("rename %s: %w", task.ID(), err)
	}
	defer lock.Close()

	session, err = store.Begin(ctx, repo)
	if err != nil {
		return err
	}
	defer session.Close()
	tasks, err = session.Preview(a.prefix)
	if err != nil {
		return err
	}
	defer tasks.Close()
	head, err = tasks.Head()
	if err != nil {
		return err
	}
	defaultTarget, err = defaultTargetAt(tasks, head.ID)
	if err != nil {
		return err
	}
	task, err = tasks.ReadWorking(n)
	if err != nil {
		return err
	}
	title, content, renaming, err = applyEdits(task, defaultTarget)
	if err != nil {
		if cleanErr := tasks.RequireClean(filepath.Base(task.Path)); cleanErr != nil {
			err = cleanErr
		}
		return err
	}
	return commitEdit(session, tasks, head.ID, task, title, content, renaming)
}
