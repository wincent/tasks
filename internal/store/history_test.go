package store

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
)

type taskHistoryFixture struct {
	t testing.TB
	*Store
}

func newTaskHistoryFixture(t testing.TB) taskHistoryFixture {
	t.Helper()
	repo, err := git.Init(t.TempDir(), "", true)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	return taskHistoryFixture{t, &Store{Repository: repo, Prefix: "EXAMPLE"}}
}

func (f taskHistoryFixture) blob(text string) git.ID {
	f.t.Helper()
	id, err := f.Repository.WriteBlob([]byte(text))
	if err != nil {
		f.t.Fatal(err)
	}
	return id
}

func (f taskHistoryFixture) tree(entries ...git.TreeEntry) git.ID {
	f.t.Helper()
	id, err := f.Repository.WriteTree(entries)
	if err != nil {
		f.t.Fatal(err)
	}
	return id
}

func (f taskHistoryFixture) commit(tree git.ID, age int, parents ...git.ID) git.ID {
	f.t.Helper()
	who := signature
	who.When = who.When.Add(time.Duration(age) * time.Second)
	id, err := f.Repository.WriteCommit(tree, parents, signature, who, "ticket history\n")
	if err != nil {
		f.t.Fatal(err)
	}
	return id
}

func (f taskHistoryFixture) archive(bucket string, entries ...git.TreeEntry) git.TreeEntry {
	return git.TreeEntry{Name: "archive", Mode: 0040000, ID: f.tree(
		git.TreeEntry{Name: bucket, Mode: 0040000, ID: f.tree(entries...)},
	)}
}

func (f taskHistoryFixture) check(h *TaskHistory, number int, revision git.ID, age int) {
	f.t.Helper()
	want := TaskUpdate{revision, signature.When.Add(time.Duration(age) * time.Second)}
	if got, err := h.LastUpdate(context.Background(), number); err != nil || got != want {
		f.t.Fatalf("ticket %d: got %+v, %v; want %+v", number, got, err, want)
	}
}

func TestTaskHistoryRecordIdentity(t *testing.T) {
	t.Parallel()
	f := newTaskHistoryFixture(t)
	entry := git.TreeEntry{Name: "EXAMPLE-1 First.md", ID: f.blob("record"), Mode: 0100644}
	created := f.commit(f.tree(entry), 0)
	entry.Name = "EXAMPLE-1 Renamed.md"
	renamed := f.commit(f.tree(entry), 1, created)
	entry.ID = f.blob("edited")
	edited := f.commit(f.tree(entry), 2, renamed)
	archived := f.commit(f.tree(f.archive("0", entry)), 3, edited)
	entry.Mode = 0100755
	mode := f.commit(f.tree(f.archive("0", entry)), 4, archived)
	// Same number in a noncanonical bucket is irrelevant.
	unarchived := f.commit(f.tree(entry, f.archive("1000", entry)), 5, mode)
	for _, tc := range []struct {
		head, update git.ID
		age          int
	}{{created, created, 0}, {renamed, renamed, 1}, {unarchived, edited, 2}} {
		f.check(f.TaskHistory(tc.head), 1, tc.update, tc.age)
	}
}

func TestTaskHistoryMergeParentOrder(t *testing.T) {
	t.Parallel()
	f := newTaskHistoryFixture(t)
	first := git.TreeEntry{Name: "EXAMPLE-1 First.md", ID: f.blob("record"), Mode: 0100644}
	second := git.TreeEntry{Name: "EXAMPLE-2 Second.md", ID: first.ID, Mode: first.Mode}
	empty := f.commit(f.tree(), 0)
	leftTree := f.tree(first)
	left := f.commit(leftTree, 1, empty)
	right := f.commit(f.tree(f.archive("0", first, second)), 2, empty)
	merged := f.commit(f.tree(first, second), 3, left, right)
	h := f.TaskHistory(merged)
	f.check(h, 1, left, 1)  // Both match; parent order wins, not recency.
	f.check(h, 2, right, 2) // Only the second parent matches.

	second.ID = f.blob("merge edit")
	edited := f.commit(f.tree(first, second), 4, left, right)
	f.check(f.TaskHistory(edited), 2, edited, 4)
}

func TestTaskHistoryParentErrors(t *testing.T) {
	t.Parallel()
	f := newTaskHistoryFixture(t)
	entry := git.TreeEntry{Name: "EXAMPLE-1 Record.md", ID: f.blob("record"), Mode: 0100644}
	other := git.TreeEntry{Name: "EXAMPLE-1001 Other.md", ID: entry.ID, Mode: entry.Mode}
	duplicate := entry
	duplicate.Name = "EXAMPLE-1 Duplicate.md"
	symlink := entry
	symlink.Mode = 0120000
	obstruction := git.TreeEntry{Name: "archive", ID: entry.ID, Mode: entry.Mode}
	badBucket := git.TreeEntry{Name: "archive", Mode: 0040000, ID: f.tree(
		git.TreeEntry{Name: "1000", Mode: 0100644, ID: entry.ID},
	)}
	current := f.tree(entry, other)
	for _, tc := range []struct {
		name string
		tree git.ID
		want string
	}{
		{"duplicate in root", f.tree(entry, duplicate, other), "ambiguous committed record"},
		{"duplicate across archive and root", f.tree(entry, other, f.archive("0", entry)), "ambiguous committed record"},
		{"nonregular record", f.tree(symlink, other), "not a regular committed record"},
		{"obstructed archive", f.tree(entry, other, obstruction), "archive directory is obstructed"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			parent := f.commit(tc.tree, 0)
			valid := f.commit(current, 1)
			// A bad parent before a match is still an error.
			head := f.commit(current, 2, parent, valid)
			if _, err := f.TaskHistory(head).LastUpdate(context.Background(), 1); err == nil ||
				!strings.Contains(err.Error(), "EXAMPLE-1: updated history unavailable") ||
				!strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want history error containing %q", err, tc.want)
			}
			// A bad parent after a match is not inspected for this ticket.
			head = f.commit(current, 2, valid, parent)
			f.check(f.TaskHistory(head), 1, valid, 1)
		})
	}
	t.Run("unrelated obstructed bucket", func(t *testing.T) {
		parent := f.commit(f.tree(entry, other, badBucket), 0)
		h := f.TaskHistory(f.commit(current, 1, parent))
		f.check(h, 1, parent, 0)
		if _, err := h.LastUpdate(context.Background(), 1001); err == nil ||
			!strings.Contains(err.Error(), "expected a directory") {
			t.Fatalf("got %v, want obstructed bucket error", err)
		}
	})
	t.Run("absent record and cancellation", func(t *testing.T) {
		h := f.TaskHistory(f.commit(current, 0))
		if _, err := h.LastUpdate(context.Background(), 2); err == nil ||
			!strings.Contains(err.Error(), "no committed task record") {
			t.Fatalf("got %v, want missing record error", err)
		}
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		if _, err := h.LastUpdate(ctx, 1); !errors.Is(err, context.Canceled) {
			t.Fatalf("got %v, want context cancellation", err)
		}
	})
}

func TestTaskHistoryDenseFallback(t *testing.T) {
	t.Parallel()
	f := newTaskHistoryFixture(t)
	var entries []git.TreeEntry
	blob := f.blob("record")
	for i := 1; i <= historyDeltaLimit+1; i++ {
		entries = append(entries, git.TreeEntry{Name: fmt.Sprintf("EXAMPLE-%d Record.md", i), ID: blob, Mode: 0100644})
	}
	base := f.commit(f.tree(entries...), 0)
	for i := range entries {
		entries[i].Mode = 0100755
	}
	mode := f.commit(f.tree(entries...), 1, base)
	h := f.TaskHistory(mode)
	for i := range entries {
		f.check(h, i+1, base, 0)
	}
	delta := h.deltas[historyEdge{mode, base}]
	if !delta.fallback || len(delta.changes) != 0 {
		t.Fatalf("dense edge should use bounded point lookups, got %+v", delta)
	}
}

func TestTaskHistoryPointLookupKeepsLiteralRecordRules(t *testing.T) {
	t.Parallel()
	f := newTaskHistoryFixture(t)
	blob := f.blob("record")
	record := git.TreeEntry{Name: "EXAMPLE-1 Record.md", ID: blob, Mode: 0100644}
	malformed := git.TreeEntry{Name: "EXAMPLE-1 Line\nbreak.md", ID: blob, Mode: 0100644}
	dir := git.TreeEntry{Name: "EXAMPLE-1", ID: f.tree(), Mode: 0040000}
	other := git.TreeEntry{Name: "EXAMPLE-10 Other.md", ID: blob, Mode: 0100644}
	root := f.tree(record, malformed, dir, other)
	archived := f.tree(f.archive("0", record, malformed, dir, other))
	initial := f.commit(archived, 0)
	moved := f.commit(root, 1, initial)
	for _, tree := range []git.ID{root, archived} {
		got, err := f.Repository.HistoryRecord(tree, "archive/0", "EXAMPLE-1 ")
		if err != nil || got != record {
			t.Fatalf("lookup: %+v, %v", got, err)
		}
	}
	// A dense edge taking the fallback must still follow archive moves.
	var fillers []git.TreeEntry
	for i := 0; i <= historyDeltaLimit; i++ {
		fillers = append(fillers, git.TreeEntry{Name: fmt.Sprintf("file-%d", i), ID: blob, Mode: 0100644})
	}
	head := f.commit(f.tree(append(fillers, record)...), 2, moved)
	f.check(f.TaskHistory(head), 1, initial, 0)
}

// Sparse edits across a wide root, with one bucket of archived tickets. Half
// the commits edit the root and half edit the archive. Every edit is distinct
// so caching by root identity alone cannot fix this workload.
func wideTaskHistory(t testing.TB, tickets, commits int) (taskHistoryFixture, git.ID, []git.ID) {
	t.Helper()
	f := newTaskHistoryFixture(t)
	blob1, blob2 := f.blob("original"), f.blob("edited")
	root := make([]git.TreeEntry, tickets-999, tickets-998)
	bucket := make([]git.TreeEntry, 999) // Canonical bucket 0: tickets 1 through 999.
	for number := 1; number <= tickets; number++ {
		entry := git.TreeEntry{Name: fmt.Sprintf("EXAMPLE-%d Record.md", number), ID: blob1, Mode: 0100644}
		if number < 1000 {
			bucket[number-1] = entry
		} else {
			root[number-1000] = entry
		}
	}
	root = append(root, f.archive("0", bucket...))
	head := f.commit(f.tree(root...), 0)
	tips := make([]git.ID, tickets+1)
	for i := range tips {
		tips[i] = head
	}
	for i := 1; i <= commits; i++ {
		var number int
		var path string
		if i%2 == 0 {
			number = i / 2
			path = "archive/0/" + bucket[number-1].Name
		} else {
			number = 1000 + i/2
			path = root[number-1000].Name
		}
		tree, err := f.Repository.EditTree(head, []git.TreeEdit{{Path: path, ID: blob2, Mode: 0100644}})
		if err != nil {
			t.Fatal(err)
		}
		head = f.commit(tree, i, head)
		tips[number] = head
	}
	return f, head, tips
}

func checkWideTaskHistory(t testing.TB, h *TaskHistory, tips []git.ID) {
	t.Helper()
	for number := 1; number < len(tips); number++ {
		update, err := h.LastUpdate(context.Background(), number)
		if err != nil || update.Commit != tips[number] {
			t.Fatalf("ticket %d: got %+v, %v; want commit %s", number, update, err, tips[number])
		}
	}
}

func checkWideTaskHistoryBatched(t testing.TB, h *TaskHistory, tips []git.ID) {
	t.Helper()
	numbers := make([]int, len(tips)-1)
	for i := range numbers {
		numbers[i] = i + 1
	}
	updates, err := h.LastUpdates(context.Background(), numbers)
	if err != nil {
		t.Fatalf("LastUpdates: %v", err)
	}
	for number := 1; number < len(tips); number++ {
		if update, ok := updates[number]; !ok || update.Commit != tips[number] {
			t.Fatalf("ticket %d: got %+v (ok=%v); want commit %s", number, update, ok, tips[number])
		}
	}
}

// Compact multi-bucket fixture covering sparse root and two archive buckets
// (archive/0 and archive/1000); full scale is exercised by
// BenchmarkTaskHistoryScale and BenchmarkTaskHistoryScaleBatched.
func compactMultiBucketTaskHistory(t testing.TB) (taskHistoryFixture, git.ID, []int, map[int]git.ID, int) {
	t.Helper()
	f := newTaskHistoryFixture(t)
	blob1, blob2 := f.blob("original"), f.blob("edited")
	entry := func(number int) git.TreeEntry {
		return git.TreeEntry{Name: fmt.Sprintf("EXAMPLE-%d Record.md", number), ID: blob1, Mode: 0100644}
	}
	var bucket0, bucket1000, root []git.TreeEntry
	paths := make(map[int]string)
	numbers := make([]int, 0, 18)
	for i := 1; i <= 6; i++ {
		e0 := entry(i)
		bucket0 = append(bucket0, e0)
		paths[i] = "archive/0/" + e0.Name
		numbers = append(numbers, i)

		e1000 := entry(1000 + i)
		bucket1000 = append(bucket1000, e1000)
		paths[1000+i] = "archive/1000/" + e1000.Name
		numbers = append(numbers, 1000+i)

		eRoot := entry(2000 + i)
		root = append(root, eRoot)
		paths[2000+i] = eRoot.Name
		numbers = append(numbers, 2000+i)
	}
	root = append(root, git.TreeEntry{
		Name: "archive",
		Mode: 0040000,
		ID: f.tree(
			git.TreeEntry{Name: "0", Mode: 0040000, ID: f.tree(bucket0...)},
			git.TreeEntry{Name: "1000", Mode: 0040000, ID: f.tree(bucket1000...)},
		),
	})
	head := f.commit(f.tree(root...), 0)
	tips := make(map[int]git.ID, len(paths))
	for _, number := range numbers {
		tips[number] = head
	}
	edited := []int{1, 1001, 2001, 2, 1002, 2002, 3, 1003, 2003, 4, 1004, 2004}
	for i, number := range edited {
		tree, err := f.Repository.EditTree(head, []git.TreeEdit{{Path: paths[number], ID: blob2, Mode: 0100644}})
		if err != nil {
			t.Fatal(err)
		}
		head = f.commit(tree, i+1, head)
		tips[number] = head
	}
	return f, head, numbers, tips, len(edited)
}

func TestTaskHistoryScale(t *testing.T) {
	t.Parallel()
	f, head, numbers, tips, commits := compactMultiBucketTaskHistory(t)
	h := f.TaskHistory(head)
	for _, number := range numbers {
		want := tips[number]
		update, err := h.LastUpdate(context.Background(), number)
		if err != nil || update.Commit != want {
			t.Fatalf("ticket %d: got %+v, %v; want commit %s", number, update, err, want)
		}
	}
	if len(h.deltas) != commits {
		t.Fatalf("got %d deltas, want %d", len(h.deltas), commits)
	}
	for edge, delta := range h.deltas {
		if len(delta.changes) != 1 || delta.fallback {
			t.Fatalf("edge %+v should retain one record change, got %+v", edge, delta)
		}
	}
}

func denseTaskHistory(t testing.TB) (taskHistoryFixture, git.ID, []git.ID) {
	t.Helper()
	const tickets, commits, changed = 300, 12, 150
	f := newTaskHistoryFixture(t)
	blob := f.blob("record")
	entries := make([]git.TreeEntry, tickets)
	for i := range entries {
		entries[i] = git.TreeEntry{Name: fmt.Sprintf("EXAMPLE-%d Record.md", i+1), ID: blob, Mode: 0100644}
	}
	head := f.commit(f.tree(entries...), 0)
	tips := make([]git.ID, tickets+1)
	for i := range tips {
		tips[i] = head
	}
	for i := 1; i <= commits; i++ {
		for j := 0; j < changed; j++ {
			// Each edge has 150 mode changes, with distinct snapshots.
			entries[(i*7+j)%tickets].Mode ^= 0111
		}
		head = f.commit(f.tree(entries...), i, head)
	}
	return f, head, tips
}

func BenchmarkTaskHistoryDense(b *testing.B) {
	f, head, tips := denseTaskHistory(b)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		checkWideTaskHistory(b, f.TaskHistory(head), tips)
	}
}

func BenchmarkTaskHistoryDenseBatched(b *testing.B) {
	f, head, tips := denseTaskHistory(b)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		checkWideTaskHistoryBatched(b, f.TaskHistory(head), tips)
	}
}

func BenchmarkTaskHistoryScale(b *testing.B) {
	f, head, tips := wideTaskHistory(b, 3000, 240)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		checkWideTaskHistory(b, f.TaskHistory(head), tips)
	}
}

func BenchmarkTaskHistoryScaleBatched(b *testing.B) {
	f, head, tips := wideTaskHistory(b, 3000, 240)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		checkWideTaskHistoryBatched(b, f.TaskHistory(head), tips)
	}
}

func TestTaskHistoryLastUpdatesParity(t *testing.T) {
	t.Parallel()
	ctx := context.Background()

	t.Run("empty and duplicates and cached reuse", func(t *testing.T) {
		t.Parallel()
		f := newTaskHistoryFixture(t)
		e1 := git.TreeEntry{Name: "EXAMPLE-1 First.md", ID: f.blob("one"), Mode: 0100644}
		e2 := git.TreeEntry{Name: "EXAMPLE-2 Second.md", ID: f.blob("two"), Mode: 0100644}
		c1 := f.commit(f.tree(e1), 0)
		c2 := f.commit(f.tree(e1, e2), 1, c1)

		h := f.TaskHistory(c2)
		empty, err := h.LastUpdates(ctx, nil)
		if err != nil || len(empty) != 0 {
			t.Fatalf("empty LastUpdates: %+v, %v", empty, err)
		}
		// Pre-populate ticket 1 via LastUpdate, then request [2, 1, 2].
		u1, err := h.LastUpdate(ctx, 1)
		if err != nil || u1.Commit != c1 {
			t.Fatalf("ticket 1: %+v, %v", u1, err)
		}
		got, err := h.LastUpdates(ctx, []int{2, 1, 2})
		if err != nil || len(got) != 2 || got[1] != u1 || got[2].Commit != c2 {
			t.Fatalf("batched: %+v, %v", got, err)
		}
		// Subsequent LastUpdate uses cached resolution.
		u2, err := h.LastUpdate(ctx, 2)
		if err != nil || u2 != got[2] {
			t.Fatalf("cached LastUpdate: %+v, %v", u2, err)
		}
	})

	t.Run("merge diamond with normal and skewed timestamps", func(t *testing.T) {
		t.Parallel()
		for _, skewed := range []bool{false, true} {
			name := "normal"
			if skewed {
				name = "skewed"
			}
			t.Run(name, func(t *testing.T) {
				t.Parallel()
				f := newTaskHistoryFixture(t)
				b1 := f.blob("v1")
				b2 := f.blob("v2")
				e1 := git.TreeEntry{Name: "EXAMPLE-1 One.md", ID: b1, Mode: 0100644}
				e2 := git.TreeEntry{Name: "EXAMPLE-2 Two.md", ID: b1, Mode: 0100644}
				e3 := git.TreeEntry{Name: "EXAMPLE-3 Three.md", ID: b1, Mode: 0100644}
				e4 := git.TreeEntry{Name: "EXAMPLE-4 Four.md", ID: b1, Mode: 0100644}

				baseAge, leftAge, rightAge, mergeAge := 0, 10, 20, 30
				if skewed {
					// Child timestamps older than or equal to parent timestamps.
					baseAge, leftAge, rightAge, mergeAge = 30, 10, 10, 5
				}
				root := f.commit(f.tree(e1, e2, e3), baseAge)
				e2Left := e2
				e2Left.ID = b2
				// Left edits 2 and archives 1.
				left := f.commit(f.tree(f.archive("0", e1), e2Left, e3), leftAge, root)
				// Right edits 3 and adds 4; also edits 1 so left wins by parent order.
				e1Right := e1
				e1Right.ID = b2
				e3Right := e3
				e3Right.ID = b2
				right := f.commit(f.tree(e1Right, e2, e3Right, e4), rightAge, root)
				// Merge keeps e1 (matching left -> root), e2Left (matching left),
				// e3Right (matching right), e4 (matching right), plus new edit on 5.
				e5 := git.TreeEntry{Name: "EXAMPLE-5 Five.md", ID: b2, Mode: 0100644}
				merged := f.commit(f.tree(e1, e2Left, e3Right, e4, e5), mergeAge, left, right)

				numbers := []int{1, 2, 3, 4, 5}
				got, err := f.TaskHistory(merged).LastUpdates(ctx, numbers)
				if err != nil {
					t.Fatalf("LastUpdates: %v", err)
				}
				single := f.TaskHistory(merged)
				for _, n := range numbers {
					want, err := single.LastUpdate(ctx, n)
					if err != nil {
						t.Fatalf("LastUpdate(%d): %v", n, err)
					}
					if got[n] != want {
						t.Fatalf("ticket %d: LastUpdates=%+v, LastUpdate=%+v", n, got[n], want)
					}
				}
			})
		}
	})

	t.Run("dense fallback and archive moves", func(t *testing.T) {
		t.Parallel()
		f := newTaskHistoryFixture(t)
		blob1, blob2 := f.blob("v1"), f.blob("v2")
		entries := make([]git.TreeEntry, historyDeltaLimit+10)
		for i := range entries {
			entries[i] = git.TreeEntry{Name: fmt.Sprintf("EXAMPLE-%d Record.md", i+1), ID: blob1, Mode: 0100644}
		}
		base := f.commit(f.tree(entries...), 0)
		// Flip modes of all entries (> historyDeltaLimit -> dense fallback) and
		// edit ticket 5 and archive ticket 10.
		var rootNext []git.TreeEntry
		var archived10 git.TreeEntry
		for i, e := range entries {
			e.Mode = 0100755
			if i+1 == 5 {
				e.ID = blob2
			}
			if i+1 == 10 {
				archived10 = e
				continue
			}
			rootNext = append(rootNext, e)
		}
		rootNext = append(rootNext, f.archive("0", archived10))
		head := f.commit(f.tree(rootNext...), 1, base)

		numbers := make([]int, len(entries))
		for i := range numbers {
			numbers[i] = i + 1
		}
		h := f.TaskHistory(head)
		got, err := h.LastUpdates(ctx, numbers)
		if err != nil {
			t.Fatalf("LastUpdates: %v", err)
		}
		if delta := h.deltas[historyEdge{head, base}]; !delta.fallback || len(delta.changes) != 0 {
			t.Fatalf("expected dense fallback edge, got %+v", delta)
		}
		single := f.TaskHistory(head)
		for _, n := range numbers {
			want, err := single.LastUpdate(ctx, n)
			if err != nil {
				t.Fatalf("LastUpdate(%d): %v", n, err)
			}
			if got[n] != want {
				t.Fatalf("ticket %d: LastUpdates=%+v, LastUpdate=%+v", n, got[n], want)
			}
		}
	})

	t.Run("wide multi-bucket history", func(t *testing.T) {
		t.Parallel()
		f, head, numbers, tips, commits := compactMultiBucketTaskHistory(t)
		h := f.TaskHistory(head)
		got, err := h.LastUpdates(ctx, numbers)
		if err != nil {
			t.Fatalf("LastUpdates: %v", err)
		}
		if len(got) != len(numbers) {
			t.Fatalf("got %d updates, want %d", len(got), len(numbers))
		}
		if len(h.deltas) != commits {
			t.Fatalf("got %d deltas, want %d", len(h.deltas), commits)
		}
		single := f.TaskHistory(head)
		for _, n := range numbers {
			want, err := single.LastUpdate(ctx, n)
			if err != nil {
				t.Fatalf("LastUpdate(%d): %v", n, err)
			}
			if got[n] != want || got[n].Commit != tips[n] {
				t.Fatalf("ticket %d: LastUpdates=%+v, LastUpdate=%+v, want commit %s", n, got[n], want, tips[n])
			}
		}
	})
}

func TestTaskHistoryLastUpdatesErrors(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	f := newTaskHistoryFixture(t)
	entry := git.TreeEntry{Name: "EXAMPLE-1 Record.md", ID: f.blob("record"), Mode: 0100644}
	other := git.TreeEntry{Name: "EXAMPLE-1001 Other.md", ID: entry.ID, Mode: entry.Mode}
	duplicate := entry
	duplicate.Name = "EXAMPLE-1 Duplicate.md"
	symlink := entry
	symlink.Mode = 0120000
	obstruction := git.TreeEntry{Name: "archive", ID: entry.ID, Mode: entry.Mode}
	badBucket := git.TreeEntry{Name: "archive", Mode: 0040000, ID: f.tree(
		git.TreeEntry{Name: "1000", Mode: 0100644, ID: entry.ID},
	)}
	current := f.tree(entry, other)

	for _, tc := range []struct {
		name string
		tree git.ID
		want string
	}{
		{"duplicate in root", f.tree(entry, duplicate, other), "ambiguous committed record"},
		{"duplicate across archive and root", f.tree(entry, other, f.archive("0", entry)), "ambiguous committed record"},
		{"nonregular record", f.tree(symlink, other), "not a regular committed record"},
		{"obstructed archive", f.tree(entry, other, obstruction), "archive directory is obstructed"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			parent := f.commit(tc.tree, 0)
			valid := f.commit(current, 1)
			head := f.commit(current, 2, parent, valid)
			if _, err := f.TaskHistory(head).LastUpdates(ctx, []int{1, 1001}); err == nil ||
				!strings.Contains(err.Error(), "EXAMPLE-1: updated history unavailable") ||
				!strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want history error containing %q", err, tc.want)
			}
			// Bad second parent is not inspected when all tickets match parent 1.
			head = f.commit(current, 2, valid, parent)
			got, err := f.TaskHistory(head).LastUpdates(ctx, []int{1, 1001})
			if err != nil || got[1].Commit != valid || got[1001].Commit != valid {
				t.Fatalf("got %+v, %v; want %s", got, err, valid)
			}
		})
	}

	t.Run("unrelated obstructed bucket", func(t *testing.T) {
		parent := f.commit(f.tree(entry, other, badBucket), 0)
		head := f.commit(current, 1, parent)
		got, err := f.TaskHistory(head).LastUpdates(ctx, []int{1})
		if err != nil || got[1].Commit != parent {
			t.Fatalf("ticket 1: got %+v, %v; want %s", got, err, parent)
		}
		if _, err := f.TaskHistory(head).LastUpdates(ctx, []int{1, 1001}); err == nil ||
			!strings.Contains(err.Error(), "EXAMPLE-1001: updated history unavailable") ||
			!strings.Contains(err.Error(), "expected a directory") {
			t.Fatalf("got %v, want obstructed bucket error for EXAMPLE-1001", err)
		}
	})

	t.Run("deterministic error order on fallback commit", func(t *testing.T) {
		blob := f.blob("record")
		entries := make([]git.TreeEntry, historyDeltaLimit+2)
		for i := range entries {
			entries[i] = git.TreeEntry{Name: fmt.Sprintf("EXAMPLE-%d Record.md", i+1), ID: blob, Mode: 0100644}
		}
		badEntries := append([]git.TreeEntry(nil), entries...)
		for i := range badEntries {
			badEntries[i].Mode = 0100755
		}
		badEntries[0].Mode = 0120000 // EXAMPLE-1 nonregular
		badEntries[1].Mode = 0120000 // EXAMPLE-2 nonregular
		parent := f.commit(f.tree(badEntries...), 0)
		head := f.commit(f.tree(entries...), 1, parent)
		for _, order := range [][]int{{1, 2, 3}, {2, 1, 3}} {
			_, err := f.TaskHistory(head).LastUpdates(ctx, order)
			wantPrefix := fmt.Sprintf("EXAMPLE-%d: updated history unavailable", order[0])
			if err == nil || !strings.Contains(err.Error(), wantPrefix) || !strings.Contains(err.Error(), "not a regular committed record") {
				t.Fatalf("order %v: got %v, want %q", order, err, wantPrefix)
			}
		}
	})

	t.Run("absent record and cancellation", func(t *testing.T) {
		head := f.commit(current, 0)
		if _, err := f.TaskHistory(head).LastUpdates(ctx, []int{1, 2}); err == nil ||
			!strings.Contains(err.Error(), "EXAMPLE-2: updated history unavailable") ||
			!strings.Contains(err.Error(), "no committed task record") {
			t.Fatalf("got %v, want missing record error", err)
		}
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		if _, err := f.TaskHistory(head).LastUpdates(canceled, []int{1}); !errors.Is(err, context.Canceled) {
			t.Fatalf("got %v, want context cancellation", err)
		}
		// Cancellation also applies when all numbers are already cached.
		h := f.TaskHistory(head)
		if _, err := h.LastUpdates(ctx, []int{1}); err != nil {
			t.Fatal(err)
		}
		if _, err := h.LastUpdates(canceled, []int{1}); !errors.Is(err, context.Canceled) {
			t.Fatalf("cached cancel: got %v, want context cancellation", err)
		}
	})
}

func TestTaskHistoryShallowParentAndTreeCaching(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	f := newTaskHistoryFixture(t)
	paths, err := f.Repository.Paths()
	if err != nil {
		t.Fatal(err)
	}

	b1 := f.blob("v1")
	b2 := f.blob("v2")
	e1 := git.TreeEntry{Name: "EXAMPLE-1 Edited.md", ID: b1, Mode: 0100644}
	e2 := git.TreeEntry{Name: "EXAMPLE-2 Unchanged.md", ID: b1, Mode: 0100644}
	e1Edited := git.TreeEntry{Name: "EXAMPLE-1 Edited.md", ID: b2, Mode: 0100644}

	c0 := f.commit(f.tree(e1, e2), 0)
	c1 := f.commit(f.tree(e1, e2), 1, c0)
	c2 := f.commit(f.tree(e1Edited, e2), 2, c1)

	// In a non-shallow repository, walking populates both commit metadata and
	// root tree IDs together for every visited commit.
	h := f.TaskHistory(c2)
	got, err := h.LastUpdates(ctx, []int{1, 2})
	if err != nil {
		t.Fatal(err)
	}
	if got[1].Commit != c2 || got[2].Commit != c0 {
		t.Fatalf("non-shallow updates = %+v, want 1->%s 2->%s", got, c2, c0)
	}
	for _, rev := range []git.ID{c2, c1, c0} {
		info, ok := h.commits[rev]
		if !ok {
			t.Fatalf("commit %s missing from commit cache", rev)
		}
		if tree, ok := h.trees[rev]; !ok || tree != info.Tree || tree == (git.ID{}) {
			t.Fatalf("commit %s tree cache = (%s, %v), commit.Tree = %s", rev, tree, ok, info.Tree)
		}
	}

	// Mark c1 as a shallow boundary and reopen so libgit2 loads .git/shallow.
	// Ticket 1 changed in c2 so inspecting c1's tree succeeds without hitting
	// the shallow error; ticket 2 is unchanged in c2 so walking into c1 must
	// still report shallow history.
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "shallow"), []byte(c1.String()+"\n"), 0600); err != nil {
		t.Fatal(err)
	}
	shallowRepo, err := git.Open(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	defer shallowRepo.Close()
	shallowStore := &Store{Repository: shallowRepo, Prefix: "EXAMPLE"}

	hs := shallowStore.TaskHistory(c2)
	u1, err := hs.LastUpdate(ctx, 1)
	if err != nil || u1.Commit != c2 {
		t.Fatalf("shallow parent changed ticket (LastUpdate): got %+v, %v; want %s", u1, err, c2)
	}
	if _, err := hs.LastUpdate(ctx, 2); err == nil || !strings.Contains(err.Error(), "shallow history at") {
		t.Fatalf("shallow parent unchanged ticket (LastUpdate): got %v, want shallow history error", err)
	}

	hsBatched := shallowStore.TaskHistory(c2)
	m1, err := hsBatched.LastUpdates(ctx, []int{1})
	if err != nil || m1[1].Commit != c2 {
		t.Fatalf("shallow parent changed ticket (LastUpdates): got %+v, %v; want %s", m1, err, c2)
	}
	if _, err := hsBatched.LastUpdates(ctx, []int{1, 2}); err == nil ||
		!strings.Contains(err.Error(), "EXAMPLE-2: updated history unavailable") ||
		!strings.Contains(err.Error(), "shallow history at") {
		t.Fatalf("shallow parent unchanged ticket (LastUpdates): got %v, want shallow history error", err)
	}
}
