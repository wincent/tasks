package store

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
)

type taskRename struct {
	prefix      Prefix
	number      int
	source      string
	destination string
	alias       bool
	srcInfo     os.FileInfo
}

func isLiteralRootFilename(name string) bool {
	return name != "" && name != "." && name != ".." && !strings.EqualFold(name, ".git") && !strings.ContainsAny(name, "/\x00")
}

func literalDirEntryExists(root, target string) (bool, error) {
	entries, err := os.ReadDir(root)
	if err != nil {
		return false, err
	}
	for _, entry := range entries {
		if entry.Name() == target {
			return true, nil
		}
	}
	return false, nil
}

func (rename *taskRename) check(store *Store, head git.ID, paths *newPathState) error {
	if !isLiteralRootFilename(rename.source) || !isLiteralRootFilename(rename.destination) || rename.source == rename.destination {
		return fmt.Errorf("invalid task rename: %q -> %q", rename.source, rename.destination)
	}
	task, err := paths.snapshot.readWorking(rename.prefix, rename.number)
	if err != nil {
		return err
	}
	if store.RelativePath(task) != rename.source {
		return fmt.Errorf("%s moved during edit planning; retry", task.ID())
	}
	index, err := paths.ensureIndex(store.Repository)
	if err != nil {
		return err
	}
	indexedTickets := indexTicketPaths(index)
	for _, path := range indexedTickets[ticketKey{prefix: rename.prefix, number: rename.number}] {
		if path != rename.source {
			return fmt.Errorf("ambiguous %s: duplicate path in the task index: %s", task.ID(), path)
		}
	}
	dirIdx, err := paths.snapshot.dir("", true)
	if err != nil {
		return err
	}
	if _, exists := dirIdx.byName[rename.destination]; exists {
		return fmt.Errorf("destination path already committed: %s", rename.destination)
	}
	if obstruction, found := findIndexObstruction(index, rename.destination); found {
		return fmt.Errorf("destination path is obstructed in the task index: %s", obstruction)
	}
	srcPath := filepath.Join(store.Path, rename.source)
	srcInfo, err := os.Lstat(srcPath)
	if err != nil {
		return err
	}
	if !srcInfo.Mode().IsRegular() {
		return fmt.Errorf("task must be a regular file: %s", srcPath)
	}
	rename.srcInfo = srcInfo
	rename.alias = false

	dstPath := filepath.Join(store.Path, rename.destination)
	dstInfo, err := os.Lstat(dstPath)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if !os.SameFile(srcInfo, dstInfo) {
		return fmt.Errorf("destination path already exists; preserve it before retrying: %s", rename.destination)
	}
	// On case-insensitive or Unicode-normalizing filesystems, dstPath can stat
	// to the same inode as srcPath. Verify that destination is not a distinct
	// literal directory entry (such as a hard link) before treating it as an alias.
	entries, err := os.ReadDir(store.Path)
	if err != nil {
		return err
	}
	foundSource := false
	for _, entry := range entries {
		if entry.Name() == rename.destination {
			return fmt.Errorf("destination path already exists; preserve it before retrying: %s", rename.destination)
		}
		if entry.Name() == rename.source {
			foundSource = true
		}
	}
	if !foundSource {
		return fmt.Errorf("%s changed during edit planning; retry", rename.source)
	}
	rename.alias = true
	return nil
}

func (rename *taskRename) recheck(root string, original []byte) error {
	srcPath := filepath.Join(root, rename.source)
	current, err := regularContents(srcPath)
	if err != nil {
		return err
	}
	if !equalContents(current, original) {
		return fmt.Errorf("task changed during metadata commit: %s; retry", rename.source)
	}
	curSrc, err := os.Lstat(srcPath)
	if err != nil {
		return err
	}
	if !os.SameFile(rename.srcInfo, curSrc) {
		return fmt.Errorf("task changed during metadata commit: %s; retry", rename.source)
	}
	dstPath := filepath.Join(root, rename.destination)
	curDst, err := os.Lstat(dstPath)
	if !rename.alias {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		if err != nil {
			return err
		}
		return fmt.Errorf("destination path already exists; preserve it before retrying: %s", rename.destination)
	}
	if err != nil {
		return fmt.Errorf("task changed during metadata commit: %s; retry", rename.source)
	}
	if !os.SameFile(rename.srcInfo, curDst) {
		return fmt.Errorf("destination path already exists; preserve it before retrying: %s", rename.destination)
	}
	literalDst, err := literalDirEntryExists(root, rename.destination)
	if err != nil {
		return err
	}
	if literalDst {
		return fmt.Errorf("destination path already exists; preserve it before retrying: %s", rename.destination)
	}
	return nil
}

// RenameTask atomically renames an unarchived task file and updates its
// contents in a single metadata commit. Callers renaming a task must hold its
// task-lifetime lock before acquiring this session.
func (s *Session) RenameTask(preview *Store, expected git.ID, task Task, newName string, content []byte, message string) (string, error) {
	if err := s.check(); err != nil {
		return "", err
	}
	if task.Archived {
		return "", fmt.Errorf("%s is archived; run 'tasks unarchive %s' first", task.ID(), task.ID())
	}
	oldName := filepath.Base(task.Path)
	if !isLiteralRootFilename(oldName) || !isLiteralRootFilename(newName) || oldName == newName {
		return "", fmt.Errorf("invalid task rename: %q -> %q", oldName, newName)
	}
	match := ticketName.FindStringSubmatch(newName)
	if match == nil || Prefix(match[1]) != preview.Prefix || match[2] != strconv.Itoa(task.Number) || !validFilenameTitle(match[3]) {
		return "", fmt.Errorf("invalid task filename: %q", newName)
	}
	rename := &taskRename{
		prefix:      preview.Prefix,
		number:      task.Number,
		source:      oldName,
		destination: newName,
	}
	changes := map[string][]byte{
		oldName: nil,
		newName: content,
	}
	if preview.Prospective() {
		if err := preview.RequireClean(oldName, newName); err != nil {
			return "", err
		}
		if err := preview.ValidateContents(map[string][]byte{newName: content}); err != nil {
			return "", err
		}
		if _, err := preview.Repository.Entry(expected, newName); !git.HasCode(err, git.NotFound) {
			if err == nil {
				return "", fmt.Errorf("destination path already committed: %s", newName)
			}
			return "", err
		}
		opened, err := s.Ensure()
		if err != nil {
			return "", err
		}
		opened.Close()
	}
	if _, err := s.CommitFiles(changes, CommitOptions{
		FromEnvironment: true,
		Message:         message,
		ExpectedRefs:    map[string]git.ID{Branch: expected},
		rename:          rename,
	}); err != nil {
		return "", err
	}
	return filepath.Join(preview.Path, newName), nil
}

type installedRename struct {
	root                 string
	source               string
	destination          string
	alias                bool
	original             []byte
	dstInfo              os.FileInfo
	backupPath           string
	destinationInstalled bool
	sourceRemoved        bool
	syncDirectory        func(string) error
}

func randomBackupName() (string, error) {
	var raw [12]byte
	if _, err := rand.Read(raw[:]); err != nil {
		return "", err
	}
	return ".task-backup-" + hex.EncodeToString(raw[:]), nil
}

func linkBackup(root, srcPath string) (string, error) {
	for range 8 {
		name, err := randomBackupName()
		if err != nil {
			return "", err
		}
		backup := filepath.Join(root, name)
		err = os.Link(srcPath, backup)
		if err == nil {
			return backup, nil
		}
		if !errors.Is(err, os.ErrExist) {
			return "", err
		}
	}
	return "", errors.New("could not reserve backup name for task rename")
}

func writeRenameTemp(root string, content []byte) (string, os.FileInfo, error) {
	file, err := os.CreateTemp(root, ".task-rename-")
	if err != nil {
		return "", nil, err
	}
	name := file.Name()
	ok := false
	defer func() {
		file.Close()
		if !ok {
			os.Remove(name)
		}
	}()
	if _, err := file.Write(content); err != nil {
		return "", nil, err
	}
	if err := state.SyncFile(file); err != nil {
		return "", nil, err
	}
	if err := file.Close(); err != nil {
		return "", nil, err
	}
	info, err := os.Lstat(name)
	if err != nil {
		return "", nil, err
	}
	ok = true
	return name, info, nil
}

// installTaskRename installs destination with content and removes source before
// ref publication. For filesystem aliases (such as case-only renames on APFS),
// it links a durable backup of source, vacates the source slot, and links the
// flushed replacement with the exact destination name.
func installTaskRename(root string, rename *taskRename, content, original []byte, syncDirectory func(string) error) (*installedRename, error) {
	installed := &installedRename{
		root:          root,
		source:        filepath.Join(root, rename.source),
		destination:   filepath.Join(root, rename.destination),
		alias:         rename.alias,
		original:      original,
		syncDirectory: syncDirectory,
	}
	tempPath, dstInfo, err := writeRenameTemp(root, content)
	if err != nil {
		return installed, err
	}
	defer func() {
		if tempPath != "" {
			os.Remove(tempPath)
		}
	}()

	if !rename.alias {
		if err := os.Link(tempPath, installed.destination); err != nil {
			return installed, err
		}
		installed.destinationInstalled = true
		installed.dstInfo = dstInfo
		os.Remove(tempPath)
		tempPath = ""
		if err := syncDirectory(root); err != nil {
			return installed, err
		}
		curSrc, err := os.Lstat(installed.source)
		if err != nil {
			return installed, err
		}
		if !os.SameFile(rename.srcInfo, curSrc) {
			return installed, fmt.Errorf("task rename source changed: %s", installed.source)
		}
		if err := os.Remove(installed.source); err != nil {
			return installed, err
		}
		installed.sourceRemoved = true
		if err := syncDirectory(root); err != nil {
			return installed, err
		}
		return installed, nil
	}

	backupPath, err := linkBackup(root, installed.source)
	if err != nil {
		return installed, err
	}
	installed.backupPath = backupPath
	if err := syncDirectory(root); err != nil {
		return installed, err
	}
	curSrc, err := os.Lstat(installed.source)
	if err != nil {
		return installed, err
	}
	if !os.SameFile(rename.srcInfo, curSrc) {
		return installed, fmt.Errorf("task rename source changed: %s", installed.source)
	}
	if err := os.Remove(installed.source); err != nil {
		return installed, err
	}
	installed.sourceRemoved = true
	if err := os.Link(tempPath, installed.destination); err != nil {
		return installed, err
	}
	installed.destinationInstalled = true
	installed.dstInfo = dstInfo
	os.Remove(tempPath)
	tempPath = ""
	if err := syncDirectory(root); err != nil {
		return installed, err
	}
	literalDst, err := literalDirEntryExists(root, rename.destination)
	if err != nil {
		return installed, err
	}
	if !literalDst {
		return installed, fmt.Errorf("filesystem did not preserve renamed filename case: %s", rename.destination)
	}
	if err := os.Remove(backupPath); err != nil {
		return installed, err
	}
	installed.backupPath = ""
	if err := syncDirectory(root); err != nil {
		return installed, err
	}
	return installed, nil
}

func (installed *installedRename) checkDestination() error {
	current, err := os.Lstat(installed.destination)
	if err != nil {
		return err
	}
	if !os.SameFile(installed.dstInfo, current) {
		return fmt.Errorf("task rename destination changed: %s", installed.destination)
	}
	return nil
}

func (installed *installedRename) rollback() error {
	if !installed.alias {
		if installed.sourceRemoved {
			var batch state.Batch
			if _, err := batch.AtomicCreate(installed.source, installed.original); err != nil {
				return err
			}
			if err := installed.syncDirectory(installed.root); err != nil {
				return err
			}
		}
		if installed.destinationInstalled {
			if err := installed.checkDestination(); err != nil {
				return err
			}
			if err := os.Remove(installed.destination); err != nil {
				return err
			}
			if err := installed.syncDirectory(installed.root); err != nil {
				return err
			}
		}
		return nil
	}

	// Alias rollback must vacate destination before re-creating source with its
	// original casing.
	if installed.destinationInstalled {
		if err := installed.checkDestination(); err != nil {
			return err
		}
		if err := os.Remove(installed.destination); err != nil {
			return err
		}
		if err := installed.syncDirectory(installed.root); err != nil {
			return err
		}
	}
	if installed.sourceRemoved {
		if installed.backupPath != "" {
			if err := os.Link(installed.backupPath, installed.source); err != nil {
				return err
			}
			if err := installed.syncDirectory(installed.root); err != nil {
				return err
			}
			if err := os.Remove(installed.backupPath); err != nil {
				return err
			}
			installed.backupPath = ""
			return installed.syncDirectory(installed.root)
		}
		var batch state.Batch
		if _, err := batch.AtomicCreate(installed.source, installed.original); err != nil {
			return err
		}
		return installed.syncDirectory(installed.root)
	}
	if installed.backupPath != "" {
		if err := os.Remove(installed.backupPath); err != nil {
			return err
		}
		installed.backupPath = ""
		return installed.syncDirectory(installed.root)
	}
	return nil
}
