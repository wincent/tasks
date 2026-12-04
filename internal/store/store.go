// Package store implements shared orphan task metadata, independently of the
// application, CLI rendering, process launcher, and validation policy.
package store

import (
	"bytes"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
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

const (
	historyIndependenceCacheEntries = 256
	historyWitnessFileName          = "history-independence"
	historyWitnessHeader            = "v1\n"
	historyWitnessLineLen           = 40 + 1 + 40
	maxPersistedHistoryWitnesses    = 64
	maxHistoryWitnessFileBytes      = len(historyWitnessHeader) + maxPersistedHistoryWitnesses*(historyWitnessLineLen+1)
	maxHistoryDeltaCommits          = 256
	maxIncrementalWitnessCandidates = 8
)

type historyIndependenceKey struct {
	commonDir string
	tasksID   git.ID
	targetID  git.ID
}

type historyWitness struct {
	tasksID  git.ID
	targetID git.ID
}

// historyIndependenceCache memoizes proven-independent (commonDir, tasksID,
// targetID) tuples in memory and best-effort across CLI processes under
// <commonDir>/tasks/history-independence when <commonDir>/tasks already exists.
// Commit ancestry for immutable OIDs cannot change; error and non-independent
// results are never cached.
type historyIndependenceCache struct {
	mu          sync.RWMutex
	maxEntries  int // defaults to historyIndependenceCacheEntries when <= 0
	maxDelta    int // defaults to maxHistoryDeltaCommits when <= 0
	entries     map[historyIndependenceKey]struct{}
	order       []historyIndependenceKey
	next        int
	walks       atomic.Uint64
	incremental atomic.Uint64
}

var sharedHistoryIndependence historyIndependenceCache

func (c *historyIndependenceCache) limit() int {
	if c.maxEntries > 0 {
		return c.maxEntries
	}
	return historyIndependenceCacheEntries
}

func (c *historyIndependenceCache) deltaLimit() int {
	if c.maxDelta > 0 {
		return c.maxDelta
	}
	return maxHistoryDeltaCommits
}

func (c *historyIndependenceCache) contains(key historyIndependenceKey) bool {
	if key.commonDir == "" || key.tasksID == (git.ID{}) || key.targetID == (git.ID{}) || key.tasksID == key.targetID {
		return false
	}
	c.mu.RLock()
	_, ok := c.entries[key]
	c.mu.RUnlock()
	return ok
}

func (c *historyIndependenceCache) record(key historyIndependenceKey) {
	if key.commonDir == "" || key.tasksID == (git.ID{}) || key.targetID == (git.ID{}) || key.tasksID == key.targetID {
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

func (c *historyIndependenceCache) recentWitnesses(commonDir string, limit int) []historyWitness {
	if commonDir == "" || limit <= 0 {
		return nil
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	n := len(c.order)
	if n == 0 {
		return nil
	}
	result := make([]historyWitness, 0, min(limit, n))
	maxEntries := c.limit()
	start := n - 1
	if n >= maxEntries {
		start = (c.next - 1 + n) % n
	}
	for i := range n {
		idx := (start - i + n) % n
		key := c.order[idx]
		if key.commonDir == commonDir && key.tasksID != (git.ID{}) && key.targetID != (git.ID{}) && key.tasksID != key.targetID {
			result = append(result, historyWitness{tasksID: key.tasksID, targetID: key.targetID})
			if len(result) >= limit {
				break
			}
		}
	}
	return result
}

func (c *historyIndependenceCache) walkCount() uint64 {
	return c.walks.Load()
}

func (c *historyIndependenceCache) incrementalCount() uint64 {
	return c.incremental.Load()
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
	var persisted []historyWitness
	var canPersist bool
	if commonDir != "" && tasksID != (git.ID{}) && ref.ID != (git.ID{}) && tasksID != ref.ID {
		persisted, canPersist = readPersistedWitnesses(commonDir)
		for _, w := range persisted {
			if w.tasksID == tasksID && w.targetID == ref.ID {
				c.record(key)
				return nil
			}
		}
		candidates := mergeWitnessCandidates(
			c.recentWitnesses(commonDir, maxIncrementalWitnessCandidates),
			persisted,
			maxIncrementalWitnessCandidates,
		)
		if c.proveIncremental(repo, tasksID, ref.ID, candidates) {
			c.incremental.Add(1)
			c.record(key)
			if canPersist {
				persistHistoryWitness(commonDir, historyWitness{tasksID: tasksID, targetID: ref.ID})
			}
			return nil
		}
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
	if canPersist {
		persistHistoryWitness(commonDir, historyWitness{tasksID: tasksID, targetID: ref.ID})
	}
	return nil
}

func (c *historyIndependenceCache) proveIncremental(repo *git.Repository, tasksID, targetID git.ID, candidates []historyWitness) bool {
	if len(candidates) == 0 || tasksID == targetID {
		return false
	}
	limit := c.deltaLimit()
	type parentsResult struct {
		parents []git.ID
		err     error
	}
	parentsCache := make(map[git.ID]parentsResult, 16)
	parentsOf := func(id git.ID) ([]git.ID, error) {
		if cached, ok := parentsCache[id]; ok {
			return cached.parents, cached.err
		}
		info, err := repo.CommitInfo(id)
		parentsCache[id] = parentsResult{parents: info.Parents, err: err}
		return info.Parents, err
	}
	for _, w := range candidates {
		deltaT, ok := walkCommitDelta(parentsOf, tasksID, w.tasksID, limit)
		if !ok {
			continue
		}
		deltaM, ok := walkCommitDelta(parentsOf, targetID, w.targetID, limit)
		if !ok {
			continue
		}
		if setsDisjoint(deltaT, deltaM) {
			return true
		}
	}
	return false
}

// walkCommitDelta walks backward from tip, stopping at stop, and returns the
// visited delta commits when every branch reaches stop without encountering a
// root commit, error, or exceeding maxSteps commits. When ok is true, every
// ancestor of tip lies in delta union ancestors(stop) and every commit in delta
// has stop as an ancestor.
func walkCommitDelta(parentsOf func(git.ID) ([]git.ID, error), tip, stop git.ID, maxSteps int) (map[git.ID]struct{}, bool) {
	if tip == stop {
		return nil, true
	}
	if maxSteps <= 0 {
		return nil, false
	}
	delta := make(map[git.ID]struct{}, min(maxSteps, 16))
	delta[tip] = struct{}{}
	queue := make([]git.ID, 1, min(maxSteps, 16))
	queue[0] = tip
	reachedStop := false

	for len(queue) > 0 {
		current := queue[0]
		queue = queue[1:]

		parents, err := parentsOf(current)
		if err != nil || len(parents) == 0 {
			return nil, false
		}
		for _, parent := range parents {
			if parent == stop {
				reachedStop = true
				continue
			}
			if _, seen := delta[parent]; seen {
				continue
			}
			if len(delta) >= maxSteps {
				return nil, false
			}
			delta[parent] = struct{}{}
			queue = append(queue, parent)
		}
	}
	if !reachedStop {
		return nil, false
	}
	return delta, true
}

func setsDisjoint(a, b map[git.ID]struct{}) bool {
	if len(a) == 0 || len(b) == 0 {
		return true
	}
	if len(a) > len(b) {
		a, b = b, a
	}
	for id := range a {
		if _, ok := b[id]; ok {
			return false
		}
	}
	return true
}

func mergeWitnessCandidates(inMem, persisted []historyWitness, limit int) []historyWitness {
	if limit <= 0 || (len(inMem) == 0 && len(persisted) == 0) {
		return nil
	}
	capHint := min(limit, len(inMem)+len(persisted))
	candidates := make([]historyWitness, 0, capHint)
	seen := make(map[historyWitness]struct{}, capHint)
	add := func(w historyWitness) {
		if len(candidates) >= limit {
			return
		}
		if _, ok := seen[w]; ok {
			return
		}
		seen[w] = struct{}{}
		candidates = append(candidates, w)
	}
	maxLen := max(len(inMem), len(persisted))
	for i := 0; i < maxLen && len(candidates) < limit; i++ {
		if i < len(inMem) {
			add(inMem[i])
		}
		if i < len(persisted) {
			add(persisted[i])
		}
	}
	return candidates
}

func historyWitnessPath(commonDir string) string {
	return filepath.Join(commonDir, "tasks", historyWitnessFileName)
}

func readPersistedWitnesses(commonDir string) (witnesses []historyWitness, canPersist bool) {
	if commonDir == "" {
		return nil, false
	}
	tasksDir := filepath.Join(commonDir, "tasks")
	dir, _, err := state.OpenDirectoryInfo(tasksDir)
	if err != nil {
		return nil, false
	}
	dir.Close()

	data, err := state.ReadRegularLimit(filepath.Join(tasksDir, historyWitnessFileName), int64(maxHistoryWitnessFileBytes))
	if err != nil {
		if errors.Is(err, os.ErrNotExist) || errors.Is(err, state.ErrFileTooLarge) {
			return nil, true
		}
		return nil, false
	}
	parsed, ok := parseHistoryWitnesses(data)
	if !ok {
		return nil, true
	}
	return parsed, true
}

func persistHistoryWitness(commonDir string, witness historyWitness) {
	if commonDir == "" || witness.tasksID == (git.ID{}) || witness.targetID == (git.ID{}) || witness.tasksID == witness.targetID {
		return
	}
	existing, canPersist := readPersistedWitnesses(commonDir)
	if !canPersist {
		return
	}
	if len(existing) > 0 && existing[0] == witness {
		return
	}
	merged := make([]historyWitness, 0, min(len(existing)+1, maxPersistedHistoryWitnesses))
	merged = append(merged, witness)
	for _, w := range existing {
		if w == witness {
			continue
		}
		if len(merged) >= maxPersistedHistoryWitnesses {
			break
		}
		merged = append(merged, w)
	}
	data := formatHistoryWitnesses(merged)
	_ = state.AtomicWrite(historyWitnessPath(commonDir), data)
}

func parseHistoryWitnesses(data []byte) ([]historyWitness, bool) {
	if !bytes.HasPrefix(data, []byte(historyWitnessHeader)) {
		return nil, false
	}
	rest := data[len(historyWitnessHeader):]
	if len(rest) == 0 {
		return nil, true
	}
	const stride = historyWitnessLineLen + 1
	if len(rest)%stride != 0 {
		return nil, false
	}
	count := len(rest) / stride
	if count > maxPersistedHistoryWitnesses {
		return nil, false
	}
	witnesses := make([]historyWitness, 0, count)
	seen := make(map[historyWitness]struct{}, count)
	for i := 0; i < len(rest); i += stride {
		line := rest[i : i+stride]
		if line[40] != ' ' || line[historyWitnessLineLen] != '\n' {
			return nil, false
		}
		tasksID, ok1 := parseStrictHexID(line[0:40])
		targetID, ok2 := parseStrictHexID(line[41:81])
		if !ok1 || !ok2 || tasksID == targetID {
			return nil, false
		}
		w := historyWitness{tasksID: tasksID, targetID: targetID}
		if _, dup := seen[w]; dup {
			return nil, false
		}
		seen[w] = struct{}{}
		witnesses = append(witnesses, w)
	}
	return witnesses, true
}

func formatHistoryWitnesses(witnesses []historyWitness) []byte {
	const stride = historyWitnessLineLen + 1
	limit := min(len(witnesses), maxPersistedHistoryWitnesses)
	buf := make([]byte, 0, len(historyWitnessHeader)+limit*stride)
	buf = append(buf, historyWitnessHeader...)
	seen := make(map[historyWitness]struct{}, limit)
	written := 0
	for _, w := range witnesses {
		if written >= maxPersistedHistoryWitnesses {
			break
		}
		if w.tasksID == (git.ID{}) || w.targetID == (git.ID{}) || w.tasksID == w.targetID {
			continue
		}
		if _, dup := seen[w]; dup {
			continue
		}
		seen[w] = struct{}{}
		buf = hex.AppendEncode(buf, w.tasksID[:])
		buf = append(buf, ' ')
		buf = hex.AppendEncode(buf, w.targetID[:])
		buf = append(buf, '\n')
		written++
	}
	return buf
}

func parseStrictHexID(b []byte) (git.ID, bool) {
	var id git.ID
	if len(b) != 40 {
		return id, false
	}
	var nonzero byte
	for i := range id {
		hi, ok1 := parseLowerHexNibble(b[2*i])
		lo, ok2 := parseLowerHexNibble(b[2*i+1])
		if !ok1 || !ok2 {
			return git.ID{}, false
		}
		v := (hi << 4) | lo
		id[i] = v
		nonzero |= v
	}
	if nonzero == 0 {
		return git.ID{}, false
	}
	return id, true
}

func parseLowerHexNibble(c byte) (byte, bool) {
	switch {
	case c >= '0' && c <= '9':
		return c - '0', true
	case c >= 'a' && c <= 'f':
		return c - 'a' + 10, true
	default:
		return 0, false
	}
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
