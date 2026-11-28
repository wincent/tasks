// Package store implements shared orphan task metadata, independently of the
// application, CLI rendering, process launcher, and validation policy.
package store

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"

	"github.com/wincent/tasks/internal/git"
)

const Branch = "refs/heads/tasks"

// Store owns its repository handle except for a read-only prospective store
// (which borrows its source handle) or a view borrowed from an active Session.
// Open validates fresh registration/history; callers must reopen at lock
// boundaries rather than cache validity.
type Store struct {
	Prefix      Prefix
	Path        string
	Repository  *git.Repository
	Paths       git.Paths
	prospective bool
	borrowed    bool
	revision    git.ID
}

type openedStore struct {
	store        *Store
	commonDir    string
	headID       git.ID
	targetBranch string
}

const historyIndependenceCacheEntries = 256

type historyIndependenceKey struct {
	commonDir string
	tasksID   git.ID
	targetID  git.ID
}

// historyIndependenceCache memoizes proven-independent (commonDir, tasksID,
// targetID) tuples. Commit ancestry for immutable OIDs cannot change; error
// and non-independent results are never cached.
type historyIndependenceCache struct {
	mu         sync.RWMutex
	maxEntries int // defaults to historyIndependenceCacheEntries when <= 0
	entries    map[historyIndependenceKey]struct{}
	order      []historyIndependenceKey
	next       int
	walks      atomic.Uint64
}

var sharedHistoryIndependence historyIndependenceCache

func (c *historyIndependenceCache) limit() int {
	if c.maxEntries > 0 {
		return c.maxEntries
	}
	return historyIndependenceCacheEntries
}

func (c *historyIndependenceCache) contains(key historyIndependenceKey) bool {
	if key.commonDir == "" || key.tasksID == (git.ID{}) || key.targetID == (git.ID{}) {
		return false
	}
	c.mu.RLock()
	_, ok := c.entries[key]
	c.mu.RUnlock()
	return ok
}

func (c *historyIndependenceCache) record(key historyIndependenceKey) {
	if key.commonDir == "" || key.tasksID == (git.ID{}) || key.targetID == (git.ID{}) {
		return
	}
	limit := c.limit()
	c.mu.Lock()
	if _, ok := c.entries[key]; !ok {
		if c.entries == nil {
			c.entries = make(map[historyIndependenceKey]struct{}, min(limit, 16))
		}
		if len(c.entries) >= limit {
			delete(c.entries, c.order[c.next])
			c.order[c.next] = key
			c.next = (c.next + 1) % limit
		} else {
			c.order = append(c.order, key)
		}
		c.entries[key] = struct{}{}
	}
	c.mu.Unlock()
}

func (c *historyIndependenceCache) walkCount() uint64 {
	return c.walks.Load()
}

func (c *historyIndependenceCache) check(repo *git.Repository, commonDir string, tasksID git.ID, targetBranch string) error {
	ref, err := repo.Reference("refs/heads/" + targetBranch)
	if git.HasCode(err, git.NotFound) {
		return nil
	}
	if err != nil {
		return err
	}
	if ref.Symbolic != "" {
		return fmt.Errorf("%s must be a direct branch to verify task history independence", targetBranch)
	}
	key := historyIndependenceKey{commonDir: commonDir, tasksID: tasksID, targetID: ref.ID}
	if c.contains(key) {
		return nil
	}
	c.walks.Add(1)
	bases, err := repo.MergeBases(tasksID, ref.ID)
	if err != nil {
		return fmt.Errorf("cannot verify task history independence: %w", err)
	}
	if len(bases) != 0 {
		return fmt.Errorf("tasks shares implementation history with %s; reconcile onto independent orphan history without discarding existing task history", targetBranch)
	}
	c.record(key)
	return nil
}

func canonical(path string) (string, error) {
	absolute, err := filepath.Abs(path)
	if err != nil {
		return "", err
	}
	return filepath.EvalSymlinks(absolute)
}

func locationFromPaths(paths git.Paths) (path, common string, err error) {
	common, err = canonical(paths.CommonDir)
	if err != nil {
		return "", "", err
	}
	return filepath.Join(filepath.Dir(common), "tasks"), common, nil
}

func Open(repository *git.Repository) (*Store, error) {
	opened, err := openDetailed(repository)
	if err != nil {
		return nil, err
	}
	return opened.store, nil
}

func openDetailed(repository *git.Repository) (openedStore, error) {
	paths, worktrees, err := repository.PathsAndWorktrees()
	if err != nil {
		return openedStore{}, err
	}
	path, common, err := locationFromPaths(paths)
	if err != nil {
		return openedStore{}, err
	}
	return openWithDetailed(path, common, worktrees)
}

func openWith(path, originalCommon string, worktrees []git.Worktree) (*Store, error) {
	opened, err := openWithDetailed(path, originalCommon, worktrees)
	if err != nil {
		return nil, err
	}
	return opened.store, nil
}

func openWithDetailed(path, originalCommon string, worktrees []git.Worktree) (openedStore, error) {
	info, err := os.Lstat(path)
	if err != nil || !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return openedStore{}, fmt.Errorf("task checkout must be a real directory at %s; preserve obstructions and run `tasks init`", path)
	}
	registered := false
	for _, worktree := range worktrees {
		resolved, resolveErr := canonical(worktree.Path)
		if resolveErr == nil && resolved == path && worktree.InvalidReason == "" {
			registered = true
		}
	}
	if !registered {
		return openedStore{}, fmt.Errorf("expected a registered tasks worktree at %s; restore its tasks branch without resetting it", path)
	}
	tasks, summary, err := git.OpenCheckout(path)
	if err != nil {
		return openedStore{}, err
	}
	ok := false
	defer func() {
		if !ok {
			tasks.Close()
		}
	}()
	common, err := canonical(summary.Paths.CommonDir)
	if err != nil {
		return openedStore{}, err
	}
	if common != originalCommon {
		return openedStore{}, fmt.Errorf("task checkout belongs to another repository: %s", path)
	}
	if summary.HeadErr != nil {
		return openedStore{}, summary.HeadErr
	}
	head := summary.Head
	if head.Branch != Branch || head.ID == (git.ID{}) {
		return openedStore{}, fmt.Errorf("%s must have the committed tasks branch checked out; preserve its edits before switching branches", path)
	}
	targetBranch, err := targetBranchAt(tasks, head.ID)
	if err != nil {
		return openedStore{}, err
	}
	if err := checkHistoryIndependence(tasks, common, head.ID, targetBranch); err != nil {
		return openedStore{}, err
	}
	ok = true
	return openedStore{
		store:        &Store{Path: path, Repository: tasks, Paths: summary.Paths},
		commonDir:    common,
		headID:       head.ID,
		targetBranch: targetBranch,
	}, nil
}

func checkHistoryIndependence(repo *git.Repository, commonDir string, tasksID git.ID, targetBranch string) error {
	return sharedHistoryIndependence.check(repo, commonDir, tasksID, targetBranch)
}

func (store *Store) Close() {
	if !store.prospective && !store.borrowed {
		store.Repository.Close()
	}
}

func (store *Store) noOperation() error {
	for _, name := range []string{"MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply", "sequencer", "BISECT_START"} {
		_, err := os.Lstat(filepath.Join(store.Paths.GitDir, name))
		if err == nil {
			return fmt.Errorf("Git operation in progress in task checkout: %s; finish it before editing tasks", name)
		}
		if !errors.Is(err, os.ErrNotExist) {
			return err
		}
	}
	return nil
}
