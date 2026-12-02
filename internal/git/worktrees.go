package git

/*
#include <git2.h>
*/
import "C"

import (
	"path/filepath"
	"sort"
	"unsafe"
)

// Worktree describes a linked registration, including invalid and locked ones.
// The primary checkout is represented separately by PrimaryPaths. Invalid
// registrations remain visible and are never interpreted as safe to delete.
type Worktree struct {
	Name          string
	Path          string
	Locked        bool
	InvalidReason string
}

func readWorktrees(repo *C.git_repository) ([]Worktree, error) {
	var result []Worktree
	var names C.git_strarray
	if err := nativeError("list worktree names", C.git_worktree_list(&names, repo)); err != nil {
		return nil, err
	}
	defer C.git_strarray_dispose(&names)
	worktreeNames, err := nativeCStrings(unsafe.Pointer(names.strings), uint64(names.count), "worktree names")
	if err != nil {
		return nil, err
	}
	for _, name := range worktreeNames {
		var worktree *C.git_worktree
		if err := nativeError("lookup worktree", C.git_worktree_lookup(&worktree, repo, name)); err != nil {
			return nil, err
		}
		entry := Worktree{Name: C.GoString(C.git_worktree_name(worktree)), Path: filepath.Clean(C.GoString(C.git_worktree_path(worktree)))}
		code := C.git_worktree_is_locked(nil, worktree)
		if err := nativeError("read worktree lock", code); err != nil {
			C.git_worktree_free(worktree)
			return nil, err
		}
		entry.Locked = code > 0
		if err := nativeError("validate worktree", C.git_worktree_validate(worktree)); err != nil {
			entry.InvalidReason = err.Error()
		}
		C.git_worktree_free(worktree)
		result = append(result, entry)
	}
	sort.Slice(result, func(i, j int) bool { return result[i].Path < result[j].Path })
	return result, nil
}

func (r *Repository) Worktrees() ([]Worktree, error) {
	var result []Worktree
	err := r.call("list linked worktrees", func(repo *C.git_repository) error {
		var err error
		result, err = readWorktrees(repo)
		return err
	})
	return result, err
}

// PathsAndWorktrees reads repository paths and linked worktrees under one
// configuration validation pass.
func (r *Repository) PathsAndWorktrees() (Paths, []Worktree, error) {
	var paths Paths
	var result []Worktree
	err := r.call("list linked worktrees", func(repo *C.git_repository) error {
		paths = readPaths(repo)
		var err error
		result, err = readWorktrees(repo)
		return err
	})
	return paths, result, err
}

// PrimaryPaths discovers the primary repository, not the invoking linked
// checkout. Bare-in-.git layouts have no primary workdir, by design.
func (r *Repository) PrimaryPaths() (Paths, error) {
	paths, err := r.Paths()
	if err != nil {
		return Paths{}, err
	}
	if paths.GitDir == paths.CommonDir {
		return paths, nil
	}
	summary, err := InspectCheckout(paths.CommonDir)
	if err != nil {
		return Paths{}, err
	}
	return summary.Paths, nil
}
