package store

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
)

// CommitOptions supplies identity and cross-workflow ref expectations. The
// callback runs under the prepared ref locks before any task files change;
// completion uses it to recheck source checkout identity and cleanliness.
type CommitOptions struct {
	Signature git.Signature
	// FromEnvironment resolves independent actors in the actual tasks checkout.
	// Otherwise Signature supplies both actors for deterministic fixture callers.
	FromEnvironment bool
	Message         string
	ExpectedRefs    map[string]git.ID
	BeforePublish   func() error

	artifactDirectory string // Nonempty only for append-only artifact batches.
	moves             []archiveMove
	rename            *taskRename
	syncDirectory     func(string) error
}

// RecoveryError never promises rollback once reference publication has been
// attempted. Recovery artifacts retain originals, proposed contents and index.
type RecoveryError struct {
	Revision  git.ID
	Directory string
	Err       error
}

func (e *RecoveryError) Error() string {
	return fmt.Sprintf("task publication/index state is uncertain at %s; inspect refs and recovery artifacts in %s before retrying: %v", e.Revision, e.Directory, e.Err)
}
func (e *RecoveryError) Unwrap() error { return e.Err }

func regularContentsInfo(path string) ([]byte, os.FileInfo, error) {
	data, info, err := state.ReadRegularInfo(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil, nil
	}
	if errors.Is(err, state.ErrNotRegularFile) {
		return nil, nil, fmt.Errorf("task must be a regular file: %s", path)
	}
	if err != nil {
		return nil, nil, err
	}
	// Preserve the distinction between an absent and an empty file.
	if data == nil {
		data = []byte{}
	}
	return data, info, nil
}

func regularContents(path string) ([]byte, error) {
	data, _, err := regularContentsInfo(path)
	return data, err
}

func equalContents(a, b []byte) bool { return (a == nil) == (b == nil) && bytes.Equal(a, b) }

// RequireClean validates selected metadata before an unlocked editor or workflow.
// Publication repeats these checks; this is not a transferable cleanliness receipt.
func (store *Store) RequireClean(names ...string) error {
	if store.prospective {
		return store.Repository.WithProspectiveWorktree("tasks", Branch, func(view *git.Repository) error {
			return view.ValidateIndexPaths(names)
		})
	}
	return store.cleanSelected(names)
}

// CheckClean validates each selected metadata path in a single batched pass
// and returns any per-path validation, cleanliness, or index-flag error
// without failing unaffected paths. Like RequireClean, this is not a
// transferable cleanliness receipt.
func (store *Store) CheckClean(names []string) map[string]error {
	errs := make(map[string]error)
	if len(names) == 0 {
		return errs
	}
	unique := make([]string, 0, len(names))
	seen := make(map[string]struct{}, len(names))
	for _, name := range names {
		if _, ok := seen[name]; ok {
			continue
		}
		seen[name] = struct{}{}
		unique = append(unique, name)
	}
	if store.prospective {
		if err := store.Repository.WithProspectiveWorktree("tasks", Branch, func(view *git.Repository) error {
			if err := view.ValidateIndexPaths(unique); err != nil {
				for _, name := range unique {
					if pathErr := view.ValidateIndexPaths([]string{name}); pathErr != nil {
						errs[name] = pathErr
					}
				}
			}
			return nil
		}); err != nil {
			for _, name := range unique {
				errs[name] = err
			}
		}
		return errs
	}

	valid := unique
	if err := store.Repository.ValidateWorktreePaths(unique); err != nil {
		valid = make([]string, 0, len(unique))
		for _, name := range unique {
			if pathErr := store.Repository.ValidateWorktreePaths([]string{name}); pathErr != nil {
				errs[name] = pathErr
			} else {
				valid = append(valid, name)
			}
		}
	}
	if len(valid) == 0 {
		return errs
	}
	if err := store.noOperation(); err != nil {
		for _, name := range valid {
			errs[name] = err
		}
		return errs
	}
	changes, flagged, err := store.Repository.StatusAndIndexFlags(valid, true)
	if err != nil {
		for _, name := range valid {
			if pathErr := store.cleanSelectedStatus([]string{name}); pathErr != nil {
				errs[name] = pathErr
			}
		}
		return errs
	}
	selected := make(map[string]bool, len(valid))
	for _, name := range valid {
		selected[name] = true
	}
	for _, change := range changes {
		if selected[change.Path] && errs[change.Path] == nil {
			errs[change.Path] = manualChangesError(store.Path, change.Path)
		}
	}
	for _, entry := range flagged {
		if selected[entry.Path] && errs[entry.Path] == nil && hasSafetyIndexFlag(entry) {
			errs[entry.Path] = indexFlagsError(entry.Path)
		}
	}
	return errs
}

func manualChangesError(root, path string) error {
	return fmt.Errorf("manual changes to %s; commit or move those changes before retrying", filepath.Join(root, path))
}

func indexFlagsError(path string) error {
	return fmt.Errorf("task index flags or conflict hide local state: %s", path)
}

func hasSafetyIndexFlag(entry git.IndexEntry) bool {
	return entry.AssumeValid || entry.SkipWorktree || entry.IntentToAdd || entry.Stage != 0
}

func (store *Store) cleanSelected(names []string) error {
	// Check the complete selection before status inspection or any index,
	// object, content or reference preparation. Do not reject unrelated paths.
	if err := store.Repository.ValidateWorktreePaths(names); err != nil {
		return err
	}
	if err := store.noOperation(); err != nil {
		return err
	}
	if len(names) == 0 {
		return nil
	}
	return store.cleanSelectedStatus(names)
}

func (store *Store) cleanSelectedStatus(names []string) error {
	selected := make(map[string]bool, len(names))
	for _, name := range names {
		selected[name] = true
	}
	changes, flagged, err := store.Repository.StatusAndIndexFlags(names, true)
	if err != nil {
		return err
	}
	for _, change := range changes {
		if selected[change.Path] {
			return manualChangesError(store.Path, change.Path)
		}
	}
	for _, entry := range flagged {
		if hasSafetyIndexFlag(entry) {
			return indexFlagsError(entry.Path)
		}
	}
	return nil
}

func (s *Session) commitFiles(changes map[string][]byte, options CommitOptions) (revision git.ID, err error) {
	if len(changes) == 0 {
		return revision, errors.New("task metadata commit requires at least one file")
	}
	names := make([]string, 0, len(changes))
	// Freeze caller-owned data before lock acquisition.
	contents := make(map[string][]byte)
	sources := make(map[string]bool, len(options.moves)+1)
	for _, move := range options.moves {
		sources[move.source] = true
	}
	if options.rename != nil {
		sources[options.rename.source] = true
	}
	for name, content := range changes {
		if len(options.moves) == 0 && options.artifactDirectory == "" && (name == "" || name == "." || name == ".." || strings.EqualFold(name, ".git") || strings.ContainsAny(name, "/\x00")) {
			return revision, fmt.Errorf("task commit requires a literal root filename: %q", name)
		}
		if content == nil {
			if !sources[name] {
				return revision, errors.New("task metadata deletion is not supported")
			}
		} else {
			contents[name] = append([]byte{}, content...)
		}
		names = append(names, name)
	}
	sort.Strings(names)
	expected := make(map[string]git.ID)
	for ref, value := range options.ExpectedRefs {
		expected[ref] = value
	}
	store, err := s.openStore()
	if err != nil {
		return revision, err
	}
	defer store.Close()
	storeDirInfo, err := os.Lstat(store.Path)
	if err != nil {
		return revision, err
	}
	storeGitDirInfo, err := os.Lstat(store.Paths.GitDir)
	if err != nil {
		return revision, err
	}
	actors := git.Signatures{Author: options.Signature, Committer: options.Signature}
	if options.FromEnvironment {
		actors, err = store.Repository.Signatures()
		if err != nil {
			return revision, err
		}
	}
	head, err := store.Repository.Head()
	if err != nil {
		return revision, err
	}
	var moveSnapshot *TicketSnapshot
	checkSelected := func() error {
		var paths newPathState
		if len(options.moves) != 0 {
			paths.checkedDirs = make(map[string]bool)
			paths.snapshot = store.TicketSnapshot(head.ID)
			moveSnapshot = paths.snapshot
			var indexedTickets map[ticketKey][]string
			for _, move := range options.moves {
				if err := move.check(store, head.ID, &paths, &indexedTickets); err != nil {
					return err
				}
			}
		}
		if options.rename != nil {
			paths.snapshot = store.TicketSnapshot(head.ID)
			if err := options.rename.check(store, &paths); err != nil {
				return err
			}
		}
		if options.artifactDirectory != "" {
			if err := store.requireNewPaths(options.artifactDirectory, "artifact", names, head.ID, &paths); err != nil {
				return err
			}
		}
		return store.cleanSelected(names)
	}
	if value, exists := expected[Branch]; exists && value != head.ID {
		return revision, errors.New("tasks ref differs from caller expectation")
	}
	expected[Branch] = head.ID
	indexPath := filepath.Join(store.Paths.GitDir, "index")
	indexLockPath := indexPath + ".lock"
	indexLock, err := os.OpenFile(indexLockPath, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return revision, fmt.Errorf("reserve task index (inspect existing locks, do not remove a live lock): %w", err)
	}
	ownedIndexLock, err := indexLock.Stat()
	if err != nil {
		indexLock.Close()
		return revision, err
	}
	defer func() {
		indexLock.Close()
		if current, statErr := os.Lstat(indexLockPath); statErr == nil && os.SameFile(ownedIndexLock, current) {
			os.Remove(indexLockPath)
		}
	}()
	if err := checkSelected(); err != nil {
		return revision, err
	}
	originals := make(map[string][]byte)
	for _, name := range names {
		if options.rename != nil && name == options.rename.destination {
			originals[name] = nil
			continue
		}
		data, err := regularContents(filepath.Join(store.Path, name))
		if err != nil {
			return revision, err
		}
		originals[name] = data
	}
	temporary, err := os.MkdirTemp(store.Paths.GitDir, "task-commit-")
	if err != nil {
		return revision, err
	}
	retain := false
	defer func() {
		if !retain {
			os.RemoveAll(temporary)
		}
	}()
	index, err := regularContents(indexPath)
	if err != nil {
		return revision, err
	}
	userIndex := filepath.Join(temporary, "user-index")
	base := head.ID
	if index != nil {
		if err := os.WriteFile(userIndex, index, 0600); err != nil {
			return revision, err
		}
		base = git.ID{}
	}
	var edits []git.TreeEdit
	if len(options.moves) != 0 {
		moveData := make([][]byte, len(options.moves))
		for i, move := range options.moves {
			data := originals[move.source]
			if data == nil || !equalContents(data, contents[move.destination]) {
				return revision, fmt.Errorf("task changed during archive planning: %s; retry", move.source)
			}
			moveData[i] = data
		}
		edits, err = archiveMovesTreeEdits(store.Repository, head.ID, moveSnapshot, options.moves, moveData)
		if err != nil {
			return revision, err
		}
	} else if options.rename != nil {
		if originals[options.rename.source] == nil {
			return revision, fmt.Errorf("task changed during rename planning: %s; retry", options.rename.source)
		}
		blob, err := store.Repository.WriteWorktreeBlob(options.rename.destination, contents[options.rename.destination])
		if err != nil {
			return revision, err
		}
		edits = []git.TreeEdit{
			{Path: options.rename.source},
			{Path: options.rename.destination, ID: blob, Mode: 0100644},
		}
	} else {
		blobs, err := store.Repository.WriteWorktreeBlobs(contents)
		if err != nil {
			return revision, err
		}
		edits = make([]git.TreeEdit, 0, len(names))
		for _, name := range names {
			edits = append(edits, git.TreeEdit{Path: name, ID: blobs[name], Mode: 0100644})
		}
	}
	tree, err := store.Repository.EditTree(head.ID, edits)
	if err != nil {
		return revision, err
	}
	revision, err = store.Repository.WriteCommit(tree, []git.ID{head.ID}, actors.Author, actors.Committer, options.Message+"\n")
	if err != nil {
		return revision, err
	}
	if err := store.Repository.EditIndexFile(userIndex, base, edits); err != nil {
		return revision, err
	}
	recovery, err := json.MarshalIndent(struct {
		Version   int               `json:"version"`
		Store     string            `json:"store"`
		Base      string            `json:"base"`
		Revision  string            `json:"revision"`
		Originals map[string][]byte `json:"originals"`
		Changes   map[string][]byte `json:"changes"`
	}{1, store.Path, head.ID.String(), revision.String(), originals, contents}, "", "  ")
	if err != nil {
		return revision, err
	}
	if err := state.AtomicWrite(filepath.Join(temporary, "recovery.json"), append(recovery, '\n')); err != nil {
		return revision, err
	}
	tx, err := store.Repository.Prepare(Branch, revision, expected, actors.Committer, options.Message)
	if err != nil {
		return revision, err
	}
	defer tx.Close()
	if options.BeforePublish != nil {
		if err := options.BeforePublish(); err != nil {
			return revision, err
		}
	}
	if err := s.ctx.Err(); err != nil {
		return revision, err
	}
	if currentDir, statErr := os.Lstat(store.Path); statErr != nil || !os.SameFile(storeDirInfo, currentDir) {
		return revision, errors.New("task checkout identity changed during metadata commit")
	}
	if currentGitDir, statErr := os.Lstat(store.Paths.GitDir); statErr != nil || !os.SameFile(storeGitDirInfo, currentGitDir) {
		return revision, errors.New("task checkout identity changed during metadata commit")
	}
	if err := store.noOperation(); err != nil {
		return revision, err
	}
	if options.BeforePublish != nil {
		fresh, err := Open(s.Repository)
		if err != nil {
			return revision, err
		}
		fresh.Close()
		if fresh.Paths != store.Paths {
			return revision, errors.New("task checkout identity changed during metadata commit")
		}
		if err := checkSelected(); err != nil {
			return revision, err
		}
	}
	if current, statErr := os.Lstat(indexLockPath); statErr != nil || !os.SameFile(ownedIndexLock, current) {
		return revision, errors.New("task index lock identity changed during metadata commit")
	}
	currentHead, err := store.Repository.Head()
	if err != nil {
		return revision, err
	}
	if currentHead != head {
		return revision, errors.New("task checkout HEAD changed during metadata commit")
	}
	currentIndex, err := regularContents(indexPath)
	if err != nil {
		return revision, err
	}
	if !equalContents(currentIndex, index) {
		return revision, errors.New("task index changed despite reserved index lock")
	}
	if options.rename != nil {
		if err := options.rename.recheck(store.Path, originals[options.rename.source]); err != nil {
			return revision, err
		}
	} else {
		for _, name := range names {
			current, err := regularContents(filepath.Join(store.Path, name))
			if err != nil {
				return revision, err
			}
			if !equalContents(current, originals[name]) {
				return revision, fmt.Errorf("task changed during metadata commit: %s; retry", name)
			}
		}
	}
	attempted := false
	var created []string
	defer func() {
		if err != nil && !attempted {
			for i := len(created) - 1; i >= 0; i-- {
				os.Remove(created[i]) // Never remove unrelated directory contents.
			}
		}
	}()
	for _, move := range options.moves {
		if err := metadataParents(store.Path, move.directory(), "archive", &created); err != nil {
			return revision, err
		}
	}
	if options.artifactDirectory != "" {
		if err := metadataParents(store.Path, options.artifactDirectory, "artifact", &created); err != nil {
			return revision, err
		}
	}
	var archiveLinks []archiveLink
	var renamed *installedRename
	var written []string
	defer func() {
		if err == nil {
			return
		}
		if attempted {
			retain = true
			err = &RecoveryError{Revision: revision, Directory: temporary, Err: err}
			return
		}
		if renamed != nil {
			if restoreErr := renamed.rollback(); restoreErr != nil {
				retain = true
				err = errors.Join(err, fmt.Errorf("restore task rename (recovery in %s): %w", temporary, restoreErr))
			}
		}
		for i := len(archiveLinks) - 1; i >= 0; i-- {
			if restoreErr := archiveLinks[i].rollback(); restoreErr != nil {
				retain = true
				err = errors.Join(err, fmt.Errorf("restore archive move (recovery in %s): %w", temporary, restoreErr))
			}
		}
		for _, name := range written {
			path := filepath.Join(store.Path, name)
			current, readErr := regularContents(path)
			if readErr != nil || !equalContents(current, contents[name]) {
				continue
			}
			var restoreErr error
			if originals[name] == nil {
				restoreErr = os.Remove(path)
			} else {
				restoreErr = state.AtomicWrite(path, originals[name])
			}
			if restoreErr != nil {
				retain = true
				err = errors.Join(err, fmt.Errorf("restore %s (recovery in %s): %w", path, temporary, restoreErr))
			}
		}
	}()
	syncDirectory := options.syncDirectory
	if syncDirectory == nil {
		syncDirectory = state.SyncDirectory
	}
	if len(options.moves) != 0 {
		archiveLinks, err = installArchiveMoves(store.Path, options.moves, created, syncDirectory)
		if err != nil {
			return revision, err
		}
	} else if options.rename != nil {
		renamed, err = installTaskRename(store.Path, options.rename, contents[options.rename.destination], originals[options.rename.source], syncDirectory)
		if err != nil {
			return revision, err
		}
	} else {
		written, err = installCommitFiles(store.Path, names, contents, options.artifactDirectory != "", created, syncDirectory)
		if err != nil {
			return revision, err
		}
	}
	if err := s.ctx.Err(); err != nil {
		return revision, err
	}
	attempted = true
	if err := tx.Commit(); err != nil {
		return revision, err
	}
	if current, statErr := os.Lstat(indexLockPath); statErr != nil || !os.SameFile(ownedIndexLock, current) {
		return revision, errors.New("task index lock lost after reference publication")
	}
	newIndex, err := os.ReadFile(userIndex)
	if err != nil {
		return revision, err
	}
	if _, err := indexLock.Write(newIndex); err != nil {
		return revision, err
	}
	if err := state.SyncFile(indexLock); err != nil {
		return revision, err
	}
	if err := indexLock.Close(); err != nil {
		return revision, err
	}
	if err := os.Rename(indexLockPath, indexPath); err != nil {
		return revision, err
	}
	if err := state.SyncDirectory(filepath.Dir(indexPath)); err != nil {
		return revision, err
	}
	if common, commonErr := canonical(store.Paths.CommonDir); commonErr == nil {
		if targetBranch, targetErr := targetBranchAt(store.Repository, revision); targetErr == nil {
			_ = checkHistoryIndependence(store.Repository, common, revision, targetBranch)
		}
	}
	return revision, nil
}

// installCommitFiles installs files in names and returns all installed names,
// even on error, for the caller to roll back before publication. It flushes
// each file's containing directory and the parent directories of newly created
// directories from leaves up to the root.
func installCommitFiles(root string, names []string, contents map[string][]byte, createOnly bool, created []string, syncDirectory func(string) error) ([]string, error) {
	written := make([]string, 0, len(names))
	var batch state.Batch
	for _, name := range names {
		path := filepath.Join(root, name)
		if createOnly {
			installed, err := batch.AtomicCreate(path, contents[name])
			if installed {
				written = append(written, name)
			}
			if err != nil {
				return written, err
			}
		} else {
			written = append(written, name)
			if err := batch.AtomicWrite(path, contents[name]); err != nil {
				return written, err
			}
		}
	}
	for i := len(created) - 1; i >= 0; i-- {
		batch.RecordDirectory(filepath.Dir(created[i]))
	}
	if err := batch.SyncDirectoriesWith(syncDirectory); err != nil {
		return written, err
	}
	return written, nil
}
