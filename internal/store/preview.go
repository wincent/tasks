package store

import (
	"errors"
	"fmt"
	"os"

	"github.com/wincent/tasks/internal/git"
)

// Preview validates the existing checkout or describes its committed future
// state without registration, ignore-file edits, or object/index writes. The
// caller can retain the metadata lock across inspection and Ensure. Returned
// non-prospective stores borrow the session's open handle and remain valid
// until the session is closed.
func (s *Session) Preview(prefix Prefix) (*Store, error) {
	if err := s.check(); err != nil {
		return nil, err
	}
	if opened, ok, err := s.reusableStore(); err != nil {
		return nil, err
	} else if ok {
		opened.Prefix = prefix
		return opened, nil
	}
	opened, err := inspectDetailed(s.Repository)
	if err != nil {
		return nil, err
	}
	if !opened.store.prospective {
		view := s.adoptStore(opened)
		view.Prefix = prefix
		return view, nil
	}
	opened.store.Prefix = prefix
	return opened.store, nil
}

// Inspect reads the registered checkout or the local task branch without
// creating state or waiting on a writer.
func Inspect(repo *git.Repository, prefix Prefix) (*Store, error) {
	tasks, err := inspect(repo)
	if err != nil {
		return nil, err
	}
	tasks.Prefix = prefix
	return tasks, nil
}

// Inspector reuses a validated tasks checkout handle across repeated read-only
// inspections. Each call re-verifies filesystem registration identity, HEAD,
// and history independence, falling back to a fresh inspect on any change.
type Inspector struct {
	repo *git.Repository
	storeCache
}

// NewInspector creates a reusable read-only store inspector for repo.
func NewInspector(repo *git.Repository) *Inspector {
	return &Inspector{repo: repo}
}

// Inspect returns a validated tasks Store for prefix. Non-prospective stores
// borrow the Inspector's open handle and remain valid until Close.
func (i *Inspector) Inspect(prefix Prefix) (*Store, error) {
	if opened, ok, err := i.reusableStore(); err != nil {
		return nil, err
	} else if ok {
		opened.Prefix = prefix
		return opened, nil
	}
	opened, err := inspectDetailed(i.repo)
	if err != nil {
		return nil, err
	}
	if !opened.store.prospective {
		view := i.adoptStore(opened)
		view.Prefix = prefix
		return view, nil
	}
	opened.store.Prefix = prefix
	return opened.store, nil
}

// Close releases any cached store handles retained by the inspector.
func (i *Inspector) Close() {
	i.closeStores()
}

func inspect(repo *git.Repository) (*Store, error) {
	opened, err := inspectDetailed(repo)
	if err != nil {
		return nil, err
	}
	return opened.store, nil
}

func inspectDetailed(repo *git.Repository) (openedStore, error) {
	paths, trees, err := repo.PathsAndWorktrees()
	if err != nil {
		return openedStore{}, err
	}
	path, common, err := locationFromPaths(paths)
	if err != nil {
		return openedStore{}, err
	}
	return inspectWithDetailed(repo, path, common, trees)
}

func inspectWith(repo *git.Repository, path, originalCommon string, trees []git.Worktree) (*Store, error) {
	opened, err := inspectWithDetailed(repo, path, originalCommon, trees)
	if err != nil {
		return nil, err
	}
	return opened.store, nil
}

func inspectWithDetailed(repo *git.Repository, path, originalCommon string, trees []git.Worktree) (openedStore, error) {
	if _, err := os.Lstat(path); err == nil {
		return openWithDetailed(path, originalCommon, trees)
	} else if !errors.Is(err, os.ErrNotExist) {
		return openedStore{}, err
	}
	var invalidTree *git.Worktree
	inspectPaths := make([]string, 0, len(trees))
	for i := range trees {
		// Invalid registrations are not permission to create a replacement checkout.
		if trees[i].InvalidReason != "" {
			invalidTree = &trees[i]
			break
		}
		inspectPaths = append(inspectPaths, trees[i].Path)
	}
	if len(inspectPaths) > 0 {
		summaries, err := repo.InspectCheckouts(inspectPaths)
		if err != nil {
			return openedStore{}, err
		}
		for i, summary := range summaries {
			if summary.HeadErr != nil {
				return openedStore{}, summary.HeadErr
			}
			if summary.Head.Branch == Branch {
				return openedStore{}, fmt.Errorf("tasks is checked out at %s; relocate it to %s without resetting it", trees[i].Path, path)
			}
		}
	}
	if invalidTree != nil {
		return openedStore{}, fmt.Errorf("inspect invalid worktree %s before bootstrapping tasks: %s", invalidTree.Path, invalidTree.InvalidReason)
	}
	ref, err := repo.Reference(Branch)
	if err != nil && !git.HasCode(err, git.NotFound) {
		return openedStore{}, err
	}
	if git.HasCode(err, git.NotFound) {
		return openedStore{}, ErrMissingLocalHistory
	} else if ref.Symbolic != "" {
		return openedStore{}, fmt.Errorf("%s must be a direct branch", Branch)
	}
	targetBranch, err := targetBranchAt(repo, ref.ID)
	if err != nil {
		return openedStore{}, err
	}
	if err := checkHistoryIndependence(repo, originalCommon, ref.ID, targetBranch); err != nil {
		return openedStore{}, err
	}

	return openedStore{
		store: &Store{Path: path, Repository: repo, prospective: true, revision: ref.ID},
	}, nil
}

func (store *Store) Head() (git.Head, error) {
	if store.prospective {
		return git.Head{Branch: Branch, ID: store.revision}, nil
	}
	return store.Repository.Head()
}

// ValidateContents retains the same selected bytes on either side of Ensure.
// Configuration admission is not a lease over independently edited config.
func (store *Store) ValidateContents(contents map[string][]byte) error {
	if store.prospective {
		ref, err := store.Repository.Reference(Branch)
		if err != nil {
			return err
		}
		if ref.ID != store.revision || ref.Symbolic != "" {
			return errors.New("tasks changed during mutation planning; retry")
		}
		return store.Repository.ValidateProspectiveWorktreeContents("tasks", Branch, contents)
	}
	return store.Repository.ValidateWorktreeContents(contents)
}

func (store *Store) withProspectiveView(inspect func(*git.Repository) error) error {
	return store.Repository.WithProspectiveWorktree("tasks", Branch, func(view *git.Repository) error {
		ref, err := view.Reference(Branch)
		if err != nil {
			return err
		}
		if ref.ID != store.revision || ref.Symbolic != "" {
			return errors.New("tasks changed during mutation planning; retry")
		}
		return inspect(view)
	})
}

// Prospective distinguishes missing-checkout snapshots from filesystem reads.
func (store *Store) Prospective() bool { return store.prospective }
