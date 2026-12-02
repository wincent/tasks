package store

import (
	"context"
	"errors"
	"fmt"
	"math"
	"path/filepath"
	"time"

	"github.com/wincent/tasks/internal/git"
)

type TaskUpdate struct {
	Commit git.ID
	Time   time.Time
}

// TaskHistory resolves last changes against one committed snapshot. It uses
// ticket numbers, not working filenames or Git's rename heuristics.
type TaskHistory struct {
	store    *Store
	head     git.ID
	commits  map[git.ID]git.CommitInfo
	trees    map[git.ID]git.ID
	deltas   map[historyEdge]historyDelta
	resolved map[int]TaskUpdate

	// Full indexes are reserved for the head. Dense edges use point
	// lookups rather than keeping or repeatedly building whole indexes.
	headIndex map[string]map[int]git.TreeEntry
}

type historyEdge struct{ child, parent git.ID }

type historyDelta struct {
	changes  map[int]recordChange
	fallback bool
}

// Deltas run backwards from a child whose record was already validated.
// If no matching child entry changed, any added parent entry is a duplicate,
// even if the existing record was in a different directory.
type recordChange struct {
	prior     git.TreeEntry
	replaces  bool // The child's (known unique) record is in the delta.
	duplicate bool // Multiple matching records were added going backwards.
}

// Bound retained data per edge, even for a commit that touches every ticket.
const historyDeltaLimit = 128

func (store *Store) TaskHistory(head git.ID) *TaskHistory {
	return &TaskHistory{
		store: store, head: head,
		commits:  make(map[git.ID]git.CommitInfo),
		trees:    make(map[git.ID]git.ID),
		deltas:   make(map[historyEdge]historyDelta),
		resolved: make(map[int]TaskUpdate),
	}
}

func (h *TaskHistory) wrapError(number int, err error) error {
	return fmt.Errorf("%s: updated history unavailable: %w", h.store.Prefix.ID(number), err)
}

func (h *TaskHistory) commitInfo(revision git.ID) (git.CommitInfo, error) {
	info, ok := h.commits[revision]
	if ok {
		return info, nil
	}
	info, err := h.store.Repository.CommitInfo(revision)
	if err != nil {
		return git.CommitInfo{}, err
	}
	h.commits[revision] = info
	h.trees[revision] = info.Tree
	return info, nil
}

func (h *TaskHistory) LastUpdate(ctx context.Context, number int) (TaskUpdate, error) {
	if update, ok := h.resolved[number]; ok {
		if err := ctx.Err(); err != nil {
			return TaskUpdate{}, h.wrapError(number, err)
		}
		return update, nil
	}
	update, err := h.lastUpdate(ctx, number)
	if err != nil {
		return TaskUpdate{}, h.wrapError(number, err)
	}
	h.resolved[number] = update
	return update, nil
}

func (h *TaskHistory) lastUpdate(ctx context.Context, number int) (TaskUpdate, error) {
	revision := h.head
	current, err := h.record(revision, number)
	if err != nil {
		return TaskUpdate{}, err
	}
	if current.Name == "" {
		return TaskUpdate{}, errors.New("no committed task record")
	}
	for {
		if err := ctx.Err(); err != nil {
			return TaskUpdate{}, err
		}
		info, err := h.commitInfo(revision)
		if err != nil {
			return TaskUpdate{}, err
		}
		var same git.ID
		for _, parent := range info.Parents {
			prior, err := h.parentRecord(historyEdge{revision, parent}, number, current)
			if err != nil {
				return TaskUpdate{}, err
			}
			// An archive move or mode change is not a record edit. At a
			// merge, follow the first parent that already had the record;
			// if none did, the merge introduced this version.
			if current.Name == prior.Name && current.ID == prior.ID {
				same, current = parent, prior
				break
			}
		}
		if same == (git.ID{}) {
			return TaskUpdate{Commit: revision, Time: info.Time}, nil
		}
		revision = same
	}
}

type frontierNode struct {
	rev  git.ID
	info git.CommitInfo
	seq  int
}

type frontierHeap []frontierNode

func (f frontierHeap) less(i, j int) bool {
	if !f[i].info.Time.Equal(f[j].info.Time) {
		return f[i].info.Time.After(f[j].info.Time)
	}
	return f[i].seq < f[j].seq
}

func (f *frontierHeap) push(node frontierNode) {
	*f = append(*f, node)
	i := len(*f) - 1
	for i > 0 {
		parent := (i - 1) / 2
		if !f.less(i, parent) {
			break
		}
		(*f)[i], (*f)[parent] = (*f)[parent], (*f)[i]
		i = parent
	}
}

func (f *frontierHeap) pop() frontierNode {
	s := *f
	top := s[0]
	last := len(s) - 1
	s[0] = s[last]
	s = s[:last]
	*f = s
	i := 0
	for {
		left := 2*i + 1
		if left >= last {
			break
		}
		best := left
		if right := left + 1; right < last && f.less(right, left) {
			best = right
		}
		if !f.less(best, i) {
			break
		}
		s[i], s[best] = s[best], s[i]
		i = best
	}
	return top
}

func firstNumber(group map[int]git.TreeEntry, order map[int]int) int {
	bestNum, bestIdx := 0, math.MaxInt
	for n := range group {
		if idx := order[n]; idx < bestIdx {
			bestIdx, bestNum = idx, n
		}
	}
	return bestNum
}

// LastUpdates resolves the last committed edit for all requested ticket
// numbers in a single backwards frontier walk from h.head. On sparse edges it
// inspects only entries that changed along the edge, advancing unchanged
// tickets in O(1); on dense fallback edges it batches point lookups per parent
// tree instead of repeating one tree load per ticket.
func (h *TaskHistory) LastUpdates(ctx context.Context, numbers []int) (map[int]TaskUpdate, error) {
	results := make(map[int]TaskUpdate, len(numbers))
	if len(numbers) == 0 {
		return results, nil
	}
	order := make(map[int]int, len(numbers))
	var pending []int
	for i, number := range numbers {
		if _, seen := order[number]; seen {
			continue
		}
		order[number] = i
		if update, ok := h.resolved[number]; ok {
			results[number] = update
			continue
		}
		pending = append(pending, number)
	}
	if len(pending) == 0 {
		if err := ctx.Err(); err != nil {
			return nil, h.wrapError(numbers[0], err)
		}
		return results, nil
	}

	headActive := make(map[int]git.TreeEntry, len(pending))
	for _, number := range pending {
		entry, err := h.record(h.head, number)
		if err != nil {
			return nil, h.wrapError(number, err)
		}
		if entry.Name == "" {
			return nil, h.wrapError(number, errors.New("no committed task record"))
		}
		headActive[number] = entry
	}

	frontier := make(map[git.ID]map[int]git.TreeEntry)
	var queue frontierHeap
	seq := 0
	pushFrontier := func(rev git.ID, group map[int]git.TreeEntry) error {
		if existing, ok := frontier[rev]; ok {
			if len(group) > len(existing) {
				for n, e := range existing {
					group[n] = e
				}
				frontier[rev] = group
			} else {
				for n, e := range group {
					existing[n] = e
				}
			}
			return nil
		}
		if err := ctx.Err(); err != nil {
			return h.wrapError(firstNumber(group, order), err)
		}
		info, err := h.commitInfo(rev)
		if err != nil {
			return h.wrapError(firstNumber(group, order), err)
		}
		frontier[rev] = group
		seq++
		queue.push(frontierNode{rev: rev, info: info, seq: seq})
		return nil
	}

	if err := pushFrontier(h.head, headActive); err != nil {
		return nil, err
	}

	for len(queue) > 0 {
		if err := ctx.Err(); err != nil {
			return nil, h.wrapError(firstNumber(frontier[queue[0].rev], order), err)
		}
		node := queue.pop()
		active := frontier[node.rev]
		delete(frontier, node.rev)
		if len(active) == 0 {
			continue
		}
		if len(node.info.Parents) == 0 {
			update := TaskUpdate{Commit: node.rev, Time: node.info.Time}
			for number := range active {
				results[number] = update
				h.resolved[number] = update
			}
			continue
		}

		remaining := active
		for _, parent := range node.info.Parents {
			if len(remaining) == 0 {
				break
			}
			edge := historyEdge{node.rev, parent}
			delta, ok := h.deltas[edge]
			if !ok {
				delta = h.readDelta(edge)
				h.deltas[edge] = delta
			}
			var nextRemaining map[int]git.TreeEntry
			if !delta.fallback {
				var firstErr error
				firstErrIdx, firstErrNum := math.MaxInt, 0
				for number, change := range delta.changes {
					current, ok := remaining[number]
					if !ok {
						continue
					}
					var prior git.TreeEntry
					var err error
					if change.duplicate || change.prior.Name != "" && (!change.replaces || !regularRecord(change.prior)) {
						prior, err = h.record(parent, number)
					} else if change.replaces {
						prior = change.prior
					} else {
						prior = current
					}
					if err != nil {
						if idx := order[number]; idx < firstErrIdx {
							firstErrIdx, firstErrNum, firstErr = idx, number, err
						}
						delete(remaining, number)
						continue
					}
					if current.Name == prior.Name && current.ID == prior.ID {
						remaining[number] = prior
					} else {
						delete(remaining, number)
						if nextRemaining == nil {
							nextRemaining = make(map[int]git.TreeEntry)
						}
						nextRemaining[number] = current
					}
				}
				if firstErr != nil {
					return nil, h.wrapError(firstErrNum, firstErr)
				}
			} else {
				var err error
				nextRemaining, err = h.fallbackParentBatch(parent, remaining, order)
				if err != nil {
					return nil, err
				}
			}
			if len(remaining) > 0 {
				if err := pushFrontier(parent, remaining); err != nil {
					return nil, err
				}
			}
			remaining = nextRemaining
		}
		if len(remaining) > 0 {
			update := TaskUpdate{Commit: node.rev, Time: node.info.Time}
			for number := range remaining {
				results[number] = update
				h.resolved[number] = update
			}
		}
	}
	return results, nil
}

func (h *TaskHistory) fallbackParentBatch(parent git.ID, remaining map[int]git.TreeEntry, order map[int]int) (map[int]git.TreeEntry, error) {
	if len(remaining) == 1 {
		for number, current := range remaining {
			prior, err := h.record(parent, number)
			if err != nil {
				return nil, h.wrapError(number, err)
			}
			if current.Name == prior.Name && current.ID == prior.ID {
				remaining[number] = prior
				return nil, nil
			}
			delete(remaining, number)
			return map[int]git.TreeEntry{number: current}, nil
		}
	}
	root, err := h.rootTree(parent)
	if err != nil {
		return nil, h.wrapError(firstNumber(remaining, order), err)
	}
	nums := make([]int, 0, len(remaining))
	reqs := make([]git.HistoryRecordRequest, 0, len(remaining))
	for number := range remaining {
		nums = append(nums, number)
		reqs = append(reqs, git.HistoryRecordRequest{
			Bucket: archiveBucket(number),
			Prefix: h.store.Prefix.ID(number) + " ",
		})
	}
	recs, err := h.store.Repository.HistoryRecords(root, reqs)
	if err != nil {
		return nil, h.wrapError(firstNumber(remaining, order), fmt.Errorf("at %s: %w", parent, err))
	}
	var firstErr error
	firstErrIdx, firstErrNum := math.MaxInt, 0
	var nextRemaining map[int]git.TreeEntry
	for i, number := range nums {
		rec := recs[i]
		if rec.Err != nil {
			if idx := order[number]; idx < firstErrIdx {
				firstErrIdx, firstErrNum, firstErr = idx, number, rec.Err
			}
			continue
		}
		current := remaining[number]
		if current.Name == rec.Entry.Name && current.ID == rec.Entry.ID {
			remaining[number] = rec.Entry
		} else {
			delete(remaining, number)
			if nextRemaining == nil {
				nextRemaining = make(map[int]git.TreeEntry)
			}
			nextRemaining[number] = current
		}
	}
	if firstErr != nil {
		return nil, h.wrapError(firstErrNum, fmt.Errorf("at %s: %w", parent, firstErr))
	}
	return nextRemaining, nil
}

func (h *TaskHistory) parentRecord(edge historyEdge, number int, current git.TreeEntry) (git.TreeEntry, error) {
	delta, ok := h.deltas[edge]
	if !ok {
		delta = h.readDelta(edge)
		h.deltas[edge] = delta
	}
	if delta.fallback {
		return h.record(edge.parent, number)
	}
	change := delta.changes[number]
	if change.duplicate || change.prior.Name != "" && (!change.replaces || !regularRecord(change.prior)) {
		// Use the directory lookup for errors, so ambiguity and mode checks
		// keep their original ordering (root before the archive bucket).
		return h.record(edge.parent, number)
	}
	if change.replaces {
		return change.prior, nil
	}
	return current, nil
}

func (h *TaskHistory) readDelta(edge historyEdge) historyDelta {
	fallback := historyDelta{fallback: true}
	before, err := h.rootTree(edge.parent)
	if err != nil {
		return fallback
	}
	after, err := h.rootTree(edge.child)
	if err != nil {
		return fallback
	}
	remaining := historyDeltaLimit
	compare := func(before, after git.ID) ([]git.TreeChange, bool) {
		changes, complete, err := h.store.Repository.TreeChanges(before, after, remaining)
		remaining -= len(changes)
		return changes, complete && err == nil
	}
	root, ok := compare(before, after)
	if !ok {
		return fallback
	}

	var delta historyDelta
	add := func(entry git.TreeEntry, dir string, prior bool) {
		number, ok := h.ticketNumber(entry.Name)
		if !ok || dir != "" && dir != archiveBucket(number) {
			return
		}
		if delta.changes == nil {
			delta.changes = make(map[int]recordChange)
		}
		change := delta.changes[number]
		if prior {
			change.duplicate = change.prior.Name != ""
			change.prior = entry
		} else {
			change.replaces = true
		}
		delta.changes[number] = change
	}

	// Tree IDs prune unchanged archive directories. Never descend into
	// unrelated root directories or noncanonical archive buckets.
	var oldArchive, newArchive git.TreeEntry
	for _, change := range root {
		add(change.Before, "", true)
		add(change.After, "", false)
		if change.Before.Name == archiveDirectory {
			oldArchive = change.Before
		}
		if change.After.Name == archiveDirectory {
			newArchive = change.After
		}
	}
	if !directoryOrAbsent(oldArchive) || !directoryOrAbsent(newArchive) {
		return fallback
	}
	buckets, ok := compare(oldArchive.ID, newArchive.ID)
	if !ok {
		return fallback
	}
	for _, bucket := range buckets {
		name := bucket.Before.Name
		if name == "" {
			name = bucket.After.Name
		}
		dir := archiveDirectory + "/" + name
		if !validArchiveBucket(dir) {
			continue
		}
		if !directoryOrAbsent(bucket.Before) || !directoryOrAbsent(bucket.After) {
			return fallback
		}
		entries, ok := compare(bucket.Before.ID, bucket.After.ID)
		if !ok {
			// The failure might be in a bucket unrelated to the requested
			// ticket. Let a literal lookup decide whether to report it.
			return fallback
		}
		for _, change := range entries {
			add(change.Before, dir, true)
			add(change.After, dir, false)
		}
	}
	return delta
}

func (h *TaskHistory) rootTree(revision git.ID) (git.ID, error) {
	if tree, ok := h.trees[revision]; ok {
		return tree, nil
	}
	if info, err := h.commitInfo(revision); err == nil {
		return info.Tree, nil
	}
	tree, err := h.store.Repository.RootTreeID(revision)
	if err == nil {
		h.trees[revision] = tree
	}
	return tree, err
}

func directoryOrAbsent(entry git.TreeEntry) bool {
	return entry.Name == "" || entry.Mode == 0040000
}

func regularRecord(entry git.TreeEntry) bool {
	return entry.Mode == 0100644 || entry.Mode == 0100755
}

func (h *TaskHistory) ticketNumber(name string) (int, bool) {
	prefix, number, _, ok := parseTicketBase(name)
	if !ok || prefix != h.store.Prefix {
		return 0, false
	}
	return number, true
}

func (h *TaskHistory) record(revision git.ID, number int) (git.TreeEntry, error) {
	if revision != h.head {
		root, err := h.rootTree(revision)
		if err != nil {
			return git.TreeEntry{}, err
		}
		entry, err := h.store.Repository.HistoryRecord(root, archiveBucket(number), h.store.Prefix.ID(number)+" ")
		if err != nil {
			return entry, fmt.Errorf("at %s: %w", revision, err)
		}
		return entry, nil
	}
	if h.headIndex == nil {
		h.headIndex = make(map[string]map[int]git.TreeEntry)
	}
	var found git.TreeEntry
	for _, dir := range []string{"", archiveBucket(number)} {
		index, ok := h.headIndex[dir]
		if !ok {
			entries, err := h.store.entries(dir, revision)
			if err != nil {
				return found, err
			}
			index = make(map[int]git.TreeEntry)
			for _, entry := range entries {
				base := filepath.Base(entry.name)
				n, ok := h.ticketNumber(base)
				if !ok {
					continue
				}
				if _, duplicate := index[n]; duplicate {
					index[n] = git.TreeEntry{} // Mark duplicate numbers in this directory.
				} else {
					index[n] = entry.tree
				}
			}
			h.headIndex[dir] = index
		}
		if entry, exists := index[number]; exists {
			if entry.Name == "" || found.Name != "" {
				return found, fmt.Errorf("ambiguous committed record at %s", revision)
			}
			if !regularRecord(entry) {
				return found, fmt.Errorf("not a regular committed record at %s", revision)
			}
			found = entry
		}
	}
	return found, nil
}
