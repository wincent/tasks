package store

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"github.com/wincent/tasks/internal/state"
)

// Ensure never resets an existing branch or replaces a filesystem obstruction.
// Initialization is local-only: users supply task history through their own Git workflow.
// Returned stores borrow the session's open handle and remain valid until the
// session is closed.
func (s *Session) Ensure() (*Store, error) {
	if err := s.check(); err != nil {
		return nil, err
	}
	if opened, ok, err := s.reusableStore(); err != nil {
		return nil, err
	} else if ok {
		if err := s.ignoreCheckoutAt(opened.Paths.CommonDir); err != nil {
			return nil, err
		}
		return opened, nil
	}
	paths, worktrees, err := s.Repository.PathsAndWorktrees()
	if err != nil {
		return nil, err
	}
	path, common, err := locationFromPaths(paths)
	if err != nil {
		return nil, err
	}
	if _, err := os.Lstat(path); err == nil {
		opened, err := openWithDetailed(path, common, worktrees)
		if err != nil {
			return nil, err
		}
		if err := s.ignoreCheckoutAt(paths.CommonDir); err != nil {
			opened.store.Close()
			return nil, err
		}
		return s.adoptStore(opened), nil
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}
	preview, err := inspectWith(s.Repository, path, common, worktrees)
	if err != nil {
		return nil, err
	}
	preview.Close()
	if err := s.ignoreCheckoutAt(paths.CommonDir); err != nil {
		return nil, err
	}
	if err := s.Repository.AddWorktree("tasks", path, Branch); err != nil {
		return nil, err
	}
	opened, err := openDetailed(s.Repository)
	if err != nil {
		return nil, err
	}
	return s.adoptStore(opened), nil
}

func (s *Session) ignoreCheckoutAt(commonDir string) error {
	directory := filepath.Join(commonDir, "info")
	if err := os.Mkdir(directory, 0755); err != nil && !errors.Is(err, os.ErrExist) {
		return err
	}
	info, err := os.Lstat(directory)
	if err != nil {
		return err
	}
	if !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return errors.New("Git info directory must be a real directory")
	}
	path := filepath.Join(directory, "exclude")
	data, err := regularContents(path)
	if err != nil {
		return err
	}
	for _, line := range strings.Split(string(data), "\n") {
		if line == "/tasks/" {
			return nil
		}
	}
	suffix := "/tasks/\n"
	if len(data) > 0 && data[len(data)-1] != '\n' {
		suffix = "\n" + suffix
	}
	// Append preserves preexisting exclusion rules and file permissions.
	file, err := openRegularAppend(path, 0644)
	if err != nil {
		return err
	}
	defer file.Close()
	if _, err := file.WriteString(suffix); err != nil {
		return err
	}
	return state.SyncFile(file)
}

func openRegularAppend(path string, perm os.FileMode) (*os.File, error) {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, perm)
	if err != nil {
		if errors.Is(err, syscall.ELOOP) || errors.Is(err, syscall.ENXIO) || errors.Is(err, syscall.EOPNOTSUPP) || errors.Is(err, syscall.EISDIR) {
			return nil, fmt.Errorf("Git exclude must be a regular file: %s", path)
		}
		return nil, err
	}
	info, err := file.Stat()
	if err != nil {
		file.Close()
		return nil, err
	}
	if !info.Mode().IsRegular() {
		file.Close()
		return nil, fmt.Errorf("Git exclude must be a regular file: %s", path)
	}
	return file, nil
}
