package cli

import (
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
)

type storeRequirements struct {
	mutation bool
	taskLock bool
	body     bool
	prepare  func(arguments) error
}

type storeInvocation struct {
	repository *git.Repository
	session    *store.Session
	root       string
	directory  string
	body       string
}

func identity(repository *git.Repository) (git.Signature, error) {
	return repository.CommitterSignature()
}

func usesBodyEditor(a arguments) bool {
	return len(a.values["--body"]) == 0 && len(a.values["--body-file"]) == 0
}

func readBodyOption(cwd string, a arguments, streams IO) (string, error) {
	var body string
	if len(a.values["--body"]) > 0 {
		body = a.value("--body")
	} else {
		var data []byte
		var err error
		if a.value("--body-file") == "-" {
			data, err = io.ReadAll(streams.In)
		} else {
			path := a.value("--body-file")
			if !filepath.IsAbs(path) {
				path = filepath.Join(cwd, path)
			}
			data, err = os.ReadFile(path)
		}
		if err != nil {
			return "", err
		}
		body = string(data)
	}
	if !utf8.ValidString(body) {
		return "", errors.New("task text must be UTF-8")
	}
	body = strings.TrimSpace(body)
	if body == "" {
		return "", errors.New("task text must not be empty")
	}
	return body, nil
}

// withTaskStore preserves the shared precondition and cleanup order. Commands
// explicitly choose facilities; read-only commands never acquire an actor.
func withTaskStore(require storeRequirements, run func(context.Context, string, arguments, IO, storeInvocation) error) commandHandler {
	return func(ctx context.Context, cwd string, repository *git.Repository, a arguments, streams IO) error {
		if require.prepare != nil {
			if err := require.prepare(a); err != nil {
				return err
			}
		}
		var body string
		var err error
		if require.body && !usesBodyEditor(a) {
			body, err = readBodyOption(cwd, a, streams)
			if err != nil {
				return err
			}
		}
		paths, err := a.repositoryPaths(repository)
		if err != nil {
			return err
		}
		root := paths.WorkDir
		if root == "" {
			return errors.New("run task commands from an implementation worktree")
		}
		root, err = filepath.EvalSymlinks(root)
		if err != nil {
			return err
		}
		if err := a.requireLocalHistory(repository); err != nil {
			return err
		}
		a.paths = paths
		a.hasPaths = true
		a.localHistoryVerified = true
		// Reject invalid actors before even creating the metadata lock directory.
		if require.mutation {
			if _, err := store.MetadataSignatures(repository); err != nil {
				return err
			}
		}
		saved := false
		if require.body && usesBodyEditor(a) {
			if require.taskLock {
				// Probe without holding the lock across the editor session.
				if err := checkTasksUnlocked(stateDirectory(paths), a.prefix, a.numbers()); err != nil {
					return err
				}
			}
			var draft *editorDraft
			body, draft, err = editorBody(ctx, cwd, repository, a, streams)
			if draft != nil {
				defer func() {
					draft.finish(saved, streams)
				}()
			}
			if err != nil {
				return err
			}
		}
		if require.taskLock {
			directory, err := ensureOperationStateDirectory(stateDirectory(paths))
			if err != nil {
				return err
			}
			unlock, err := lockTasks(directory, a.prefix, a.numbers())
			if err != nil {
				return err
			}
			defer unlock()
		}
		session, err := store.Begin(ctx, repository)
		if err != nil {
			return err
		}
		defer session.Close()
		if err := run(ctx, cwd, a, streams, storeInvocation{repository: repository, session: session, root: root, directory: session.Directory, body: body}); err != nil {
			return err
		}
		saved = true
		return nil
	}
}

func checkTasksUnlocked(directory string, prefix store.Prefix, numbers []int) error {
	info, err := os.Lstat(directory)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return errors.New("task state must be a real directory")
	}
	ordered := slices.Clone(numbers)
	slices.Sort(ordered)
	for _, number := range ordered {
		held, err := lockHeld(taskLockPath(directory, prefix, number))
		if err != nil {
			return err
		}
		if held {
			return taskLockBusyError(directory, prefix, number)
		}
	}
	return nil
}

// lockTasks takes lifetime locks in ticket order before the metadata session.
func lockTasks(directory string, prefix store.Prefix, numbers []int) (func(), error) {
	slices.Sort(numbers)
	locks := make([]*state.Lock, 0, len(numbers))
	unlock := func() {
		for _, lock := range locks {
			lock.Close()
		}
	}
	for _, number := range numbers {
		lock, err := taskLock(directory, prefix, number)
		if err != nil {
			unlock()
			return nil, err
		}
		locks = append(locks, lock)
	}
	return unlock, nil
}

func withTasks(run func(context.Context, string, arguments, IO, storeInvocation, *store.Store) error) commandHandler {
	return func(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
		if err := a.requireLocalHistory(repo); err != nil {
			return err
		}
		paths, err := a.repositoryPaths(repo)
		if err != nil {
			return err
		}
		tasks, err := store.Inspect(repo, a.prefix)
		if err != nil {
			return err
		}
		defer tasks.Close()
		return run(ctx, cwd, a, streams, storeInvocation{repository: repo, root: paths.WorkDir, directory: stateDirectory(paths)}, tasks)
	}
}
