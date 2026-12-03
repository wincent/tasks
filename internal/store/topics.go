package store

import (
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/git"
)

func parseTicketTopicPath(name string) (string, bool) {
	// Scan all ticket prefixes; the implementation prefix can change.
	prefix, number, _, ok := parseTicketBase(filepath.Base(name))
	if !ok || !inTicketLocation(name, number) {
		return "", false
	}
	return prefix.ID(number), true
}

// CommittedTopics reads recorded topics from all active and archived tickets
// in the specified committed tree.
func (store *Store) CommittedTopics(revision git.ID) (map[string]string, error) {
	if revision == (git.ID{}) {
		return nil, fmt.Errorf("committed topics require a non-zero revision")
	}
	entries, err := store.entries("", revision)
	if err != nil {
		return nil, err
	}
	archived, err := store.archiveEntries(revision)
	if err != nil {
		return nil, err
	}
	allEntries := append(entries, archived...)
	type committedCandidate struct {
		name string
		id   string
	}
	candidates := make([]committedCandidate, 0, len(allEntries))
	oids := make([]git.ID, 0, len(allEntries))
	var nonRegularName string
	for _, entry := range allEntries {
		id, ok := parseTicketTopicPath(entry.name)
		if !ok {
			continue
		}
		if entry.tree.Mode != 0100644 && entry.tree.Mode != 0100755 {
			nonRegularName = entry.name
			break
		}
		candidates = append(candidates, committedCandidate{name: entry.name, id: id})
		oids = append(oids, entry.tree.ID)
	}
	topics := make(map[string]string)
	if len(oids) > 0 {
		scan, err := store.Repository.ScanTopicBlobs(oids)
		if err != nil {
			return nil, err
		}
		for _, match := range scan.Matches {
			candidate := candidates[match.Index]
			if match.Flags&git.TopicBlobInvalidUTF8 != 0 {
				return nil, fmt.Errorf("read topic in %s: task must be UTF-8", candidate.name)
			}
			var topic string
			var err error
			switch match.Flags {
			case git.TopicBlobTopicHeader:
				topic, err = parseTopicHeaderBytes(match.Data)
			case git.TopicBlobConflictMarker, git.TopicBlobConflictMarker | git.TopicBlobTopicHeader:
				topic, err = topicBytes(match.Data)
			default:
				if !utf8.Valid(match.Data) {
					return nil, fmt.Errorf("read topic in %s: task must be UTF-8", candidate.name)
				}
				topic, err = topicBytes(match.Data)
			}
			if err != nil {
				return nil, fmt.Errorf("read topic in %s: %w", candidate.name, err)
			}
			if topic != "" {
				topics[topic] = candidate.id
			}
		}
		if scan.FailedErr != nil {
			return nil, fmt.Errorf("read topic in %s: %w", candidates[scan.FailedIndex].name, scan.FailedErr)
		}
	}
	if nonRegularName != "" {
		return nil, fmt.Errorf("read topic in %s: task must be a regular file", nonRegularName)
	}
	return topics, nil
}

// WorkingTopics reads recorded topics from dirty, untracked, ignored, or
// index-flagged ticket files in the working tree without rereading clean
// committed tickets from disk.
func (store *Store) WorkingTopics() (map[string]string, error) {
	topics, _, err := store.workingTopics()
	return topics, err
}

func (store *Store) workingTopics() (map[string]string, int, error) {
	if store.Prospective() {
		return nil, 0, nil
	}
	rootEntries, err := os.ReadDir(store.Path)
	if err != nil {
		return nil, 0, err
	}
	scopePaths := make([]string, 0, len(rootEntries))
	for _, entry := range rootEntries {
		name := entry.Name()
		if name == archiveDirectory {
			scopePaths = append(scopePaths, name)
			continue
		}
		if _, ok := parseTicketTopicPath(name); ok {
			scopePaths = append(scopePaths, name)
		}
	}
	changes, indexEntries, err := store.Repository.StatusPathsAndFlaggedIndex(scopePaths, true)
	if err != nil {
		return nil, 0, err
	}
	type workingCandidate struct {
		id           string
		allowMissing bool
	}
	candidates := make(map[string]workingCandidate)
	for _, change := range changes {
		name := filepath.FromSlash(change.Path)
		id, ok := parseTicketTopicPath(name)
		if !ok {
			continue
		}
		candidates[name] = workingCandidate{
			id:           id,
			allowMissing: change.Status&(git.WorktreeDeleted|git.IndexDeleted|git.Conflicted) != 0,
		}
	}
	for _, entry := range indexEntries {
		if !entry.AssumeValid && !entry.SkipWorktree && !entry.IntentToAdd && entry.Stage == 0 {
			continue
		}
		name := filepath.FromSlash(entry.Path)
		id, ok := parseTicketTopicPath(name)
		if !ok {
			continue
		}
		allowMissing := entry.SkipWorktree || entry.AssumeValid || entry.Stage != 0
		if existing, exists := candidates[name]; exists {
			existing.allowMissing = existing.allowMissing || allowMissing
			candidates[name] = existing
		} else {
			candidates[name] = workingCandidate{id: id, allowMissing: allowMissing}
		}
	}
	if len(candidates) == 0 {
		return map[string]string{}, 0, nil
	}
	names := make([]string, 0, len(candidates))
	for name := range candidates {
		names = append(names, name)
	}
	sort.Strings(names)

	topics := make(map[string]string)
	checkedDirs := make(map[string]bool)
	reads := 0
	for _, name := range names {
		candidate := candidates[name]
		if dir := filepath.Dir(name); dir != "." && !checkedDirs[dir] {
			if err := metadataParents(store.Path, dir, "archive", nil); err != nil {
				return nil, reads, err
			}
			checkedDirs[dir] = true
		}
		content, err := regularContents(filepath.Join(store.Path, name))
		if err != nil {
			return nil, reads, fmt.Errorf("read topic in %s: %w", name, err)
		}
		if content == nil {
			if candidate.allowMissing {
				continue
			}
			return nil, reads, fmt.Errorf("read topic in %s: task disappeared while reading", name)
		}
		reads++
		if !utf8.Valid(content) {
			return nil, reads, fmt.Errorf("read topic in %s: task must be UTF-8", name)
		}
		topic, err := topicBytes(content)
		if err != nil {
			return nil, reads, fmt.Errorf("read topic in %s: %w", name, err)
		}
		if topic != "" {
			topics[topic] = candidate.id
		}
	}
	return topics, reads, nil
}

// RecordedTopics checks both the committed and working copies. A local edit
// must not hide a destination already recorded in shared history.
func (store *Store) RecordedTopics() (map[string]string, error) {
	head, err := store.Head()
	if err != nil {
		return nil, err
	}
	topics, err := store.CommittedTopics(head.ID)
	if err != nil {
		return nil, err
	}
	working, err := store.WorkingTopics()
	if err != nil {
		return nil, err
	}
	for topic, id := range working {
		topics[topic] = id
	}
	return topics, nil
}
