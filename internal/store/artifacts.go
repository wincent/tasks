package store

import (
	"cmp"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/git"
)

const artifactStorage = "storage"

func (task Task) artifactDirectory() string { return artifactStorage + "/" + task.ID() }

func (store *Store) ArtifactPath(task Task, name string) string {
	return filepath.Join(store.Path, task.artifactDirectory(), name)
}

func validArtifactName(name string) bool {
	if name == "" || name == "." || name == ".." || !utf8.ValidString(name) ||
		strings.EqualFold(name, ".git") || strings.EqualFold(name, ".gitattributes") {
		return false
	}
	for _, r := range name {
		if r == '/' || r == '\\' || unicode.IsControl(r) {
			return false
		}
	}
	return true
}

// Artifacts lists committed filenames, not untracked or staged worktree edits.
func (store *Store) Artifacts(task Task) ([]string, error) {
	head, err := store.Head()
	if err != nil {
		return nil, err
	}
	entries, err := store.Repository.TreeAt(head.ID, task.artifactDirectory())
	if git.HasCode(err, git.NotFound) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	names := make([]string, 0, len(entries))
	for _, entry := range entries {
		names = append(names, entry.Name)
	}
	slices.Sort(names)
	return names, nil
}

// ArtifactPresent also detects filesystem aliases of a committed filename.
// Uncommitted entries are obstructions, not stored items.
func (store *Store) ArtifactPresent(task Task, name string, existing []string) (bool, error) {
	if slices.Contains(existing, name) {
		return true, nil
	}
	if store.prospective || !validArtifactName(name) {
		return false, nil
	}
	if err := metadataParents(store.Path, task.artifactDirectory(), "artifact", nil); err != nil {
		return false, err
	}
	info, err := os.Lstat(filepath.Join(store.Path, task.artifactDirectory(), name))
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	for _, stored := range existing {
		other, err := os.Lstat(filepath.Join(store.Path, task.artifactDirectory(), stored))
		if err == nil && os.SameFile(info, other) {
			return true, nil
		}
	}
	return false, nil
}

func (s *Session) CommitArtifacts(preview *Store, task Task, files map[string][]byte) error {
	if err := s.check(); err != nil {
		return err
	}
	directory := task.artifactDirectory()
	changes := make(map[string][]byte, len(files))
	for name, content := range files {
		if !validArtifactName(name) {
			return fmt.Errorf("invalid artifact filename: %q", name)
		}
		changes[directory+"/"+name] = content
	}
	head, err := preview.Head()
	if err != nil {
		return err
	}
	if preview.Prospective() {
		if err := preview.ValidateContents(changes); err != nil {
			return err
		}
		opened, err := s.Ensure()
		if err != nil {
			return err
		}
		opened.Close()
	}
	_, err = s.CommitFiles(changes, CommitOptions{
		FromEnvironment: true, Message: "chore: store artifacts for " + task.ID(),
		ExpectedRefs: map[string]git.ID{Branch: head.ID}, artifactDirectory: directory,
	})
	return err
}

// metadataParents refuses symlinks and file obstructions. If creating,
// record the directories a failed publication can remove.
func metadataParents(root, directory, kind string, created *[]string) error {
	if directory == "" {
		return nil
	}
	path := root
	for _, part := range strings.Split(directory, "/") {
		path = filepath.Join(path, part)
		info, err := os.Lstat(path)
		if errors.Is(err, os.ErrNotExist) {
			if created == nil {
				return nil
			}
			if err := os.Mkdir(path, 0755); err != nil {
				return err
			}
			*created = append(*created, path)
			continue
		}
		if err != nil {
			return err
		}
		if !info.IsDir() {
			return fmt.Errorf("%s directory is obstructed: %s", kind, path)
		}
	}
	return nil
}

type newPathState struct {
	indexEntries []git.IndexEntry
	haveIndex    bool
	checkedDirs  map[string]bool
	snapshot     *ticketSnapshot
}

func loadSortedIndexEntries(repo *git.Repository) ([]git.IndexEntry, error) {
	entries, err := repo.IndexEntries()
	if err != nil {
		return nil, err
	}
	if !slices.IsSortedFunc(entries, func(a, b git.IndexEntry) int {
		return cmp.Compare(a.Path, b.Path)
	}) {
		slices.SortFunc(entries, func(a, b git.IndexEntry) int {
			return cmp.Compare(a.Path, b.Path)
		})
	}
	return entries, nil
}

func (state *newPathState) ensureIndex(repo *git.Repository) ([]git.IndexEntry, error) {
	if !state.haveIndex {
		entries, err := loadSortedIndexEntries(repo)
		if err != nil {
			return nil, err
		}
		state.indexEntries = entries
		state.haveIndex = true
	}
	return state.indexEntries, nil
}

// findIndexObstruction checks whether any entry in a path-sorted index equals
// name, lies beneath name/, or is a file obstructing an ancestor directory of
// name. It returns the lexicographically first obstructing path in O(log I).
func findIndexObstruction(sorted []git.IndexEntry, name string) (string, bool) {
	for start := 0; start < len(name); {
		slash := strings.IndexByte(name[start:], '/')
		if slash < 0 {
			break
		}
		ancestor := name[:start+slash]
		i := sort.Search(len(sorted), func(i int) bool { return sorted[i].Path >= ancestor })
		if i < len(sorted) && sorted[i].Path == ancestor {
			return sorted[i].Path, true
		}
		start += slash + 1
	}
	i := sort.Search(len(sorted), func(i int) bool { return sorted[i].Path >= name })
	if i < len(sorted) && sorted[i].Path == name {
		return sorted[i].Path, true
	}
	// Paths like name+"-" or name+"." sort between name and name+"/", so
	// search directly from name+"/" for descendants.
	prefix := name + "/"
	j := sort.Search(len(sorted), func(i int) bool { return sorted[i].Path >= prefix })
	if j < len(sorted) && strings.HasPrefix(sorted[j].Path, prefix) {
		return sorted[j].Path, true
	}
	return "", false
}

// The index and HEAD must not contain a file/directory conflict with any new
// path, even if the corresponding file has been removed from the worktree.
func (store *Store) requireNewPaths(directory, kind string, names []string, head git.ID, state *newPathState) error {
	if state == nil {
		state = &newPathState{}
	}
	if state.checkedDirs == nil || !state.checkedDirs[directory] {
		if err := metadataParents(store.Path, directory, kind, nil); err != nil {
			return err
		}
		for parent := directory; parent != "" && parent != "."; parent = filepath.Dir(parent) {
			entry, err := store.Repository.Entry(head, parent)
			if err == nil && entry.Mode != 0040000 {
				return fmt.Errorf("%s directory is obstructed in tasks: %s", kind, parent)
			}
			if err != nil && !git.HasCode(err, git.NotFound) {
				return err
			}
		}
		if state.checkedDirs != nil {
			state.checkedDirs[directory] = true
		}
	}
	index, err := state.ensureIndex(store.Repository)
	if err != nil {
		return err
	}
	var dirIdx *dirIndex
	if state.snapshot != nil && (directory == "" || validArchiveBucket(directory)) {
		dirIdx, err = state.snapshot.dir(directory, true)
		if err != nil {
			return err
		}
	}
	for _, name := range names {
		if dirIdx != nil {
			if _, exists := dirIdx.byName[name]; exists {
				return fmt.Errorf("%s path already committed: %s", kind, name)
			}
		} else if _, err := store.Repository.Entry(head, name); !git.HasCode(err, git.NotFound) {
			if err == nil {
				return fmt.Errorf("%s path already committed: %s", kind, name)
			}
			return err
		}
		if obstruction, found := findIndexObstruction(index, name); found {
			return fmt.Errorf("%s path is obstructed in the task index: %s", kind, obstruction)
		}
		if _, err := os.Lstat(filepath.Join(store.Path, name)); !errors.Is(err, os.ErrNotExist) {
			if err == nil {
				return fmt.Errorf("%s path already exists; preserve it before retrying: %s", kind, name)
			}
			return err
		}
	}
	return nil
}
