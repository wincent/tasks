package store

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func commitEmpty(t *testing.T, repo *git.Repository, parents []git.ID, message string) git.ID {
	t.Helper()
	tree, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	id, err := repo.WriteCommit(tree, parents, signature, signature, message+"\n")
	if err != nil {
		t.Fatal(err)
	}
	return id
}

func TestHistoryIndependenceCacheHitsMissesAndRejections(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	commonDir, err := canonical(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	mainRef, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	orphan1 := commitEmpty(t, repo, nil, "orphan 1")
	orphan2 := commitEmpty(t, repo, []git.ID{orphan1}, "orphan 2")
	orphanOther := commitEmpty(t, repo, nil, "unrelated orphan")
	main2 := commitEmpty(t, repo, []git.ID{mainRef.ID}, "main 2")
	merged := commitEmpty(t, repo, []git.ID{orphan1, mainRef.ID}, "merged main into tasks")

	var cache historyIndependenceCache

	// First check walks once and records the tuple.
	if err := cache.check(repo, commonDir, orphan1, "main"); err != nil {
		t.Fatalf("first independent check: %v", err)
	}
	if got := cache.walkCount(); got != 1 {
		t.Fatalf("walks after first check = %d, want 1", got)
	}

	// Repeated check hits the cache with no additional graph walk.
	if err := cache.check(repo, commonDir, orphan1, "main"); err != nil {
		t.Fatalf("cached independent check: %v", err)
	}
	if got := cache.walkCount(); got != 1 {
		t.Fatalf("walks after cache hit = %d, want 1", got)
	}

	// Missing target branch succeeds without walking or caching.
	if err := cache.check(repo, commonDir, orphan1, "nonexistent"); err != nil {
		t.Fatalf("missing target branch: %v", err)
	}
	if got := cache.walkCount(); got != 1 {
		t.Fatalf("walks after missing target = %d, want 1", got)
	}

	// Forward advance on tasks is proven incrementally without MergeBases, then hits.
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("changed tasks OID: %v", err)
	}
	if got := cache.walkCount(); got != 1 {
		t.Fatalf("walks after tasks forward advance = %d, want 1", got)
	}
	if got := cache.incrementalCount(); got != 1 {
		t.Fatalf("incremental proofs after tasks forward advance = %d, want 1", got)
	}
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("cached changed tasks OID: %v", err)
	}
	if got := cache.walkCount(); got != 1 || cache.incrementalCount() != 1 {
		t.Fatalf("after second hit: walks=%d incremental=%d, want 1/1", got, cache.incrementalCount())
	}

	// Forward advance on target branch is proven incrementally without MergeBases, then hits.
	gittest.PublishRef(t, repo, "refs/heads/main", main2, mainRef.ID)
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("changed target OID: %v", err)
	}
	if got := cache.walkCount(); got != 1 {
		t.Fatalf("walks after target forward advance = %d, want 1", got)
	}
	if got := cache.incrementalCount(); got != 2 {
		t.Fatalf("incremental proofs after target forward advance = %d, want 2", got)
	}
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("cached changed target OID: %v", err)
	}
	if got := cache.walkCount(); got != 1 || cache.incrementalCount() != 2 {
		t.Fatalf("after third hit: walks=%d incremental=%d, want 1/2", got, cache.incrementalCount())
	}

	// Unrelated root commit misses incremental walk and falls back to MergeBases.
	if err := cache.check(repo, commonDir, orphanOther, "main"); err != nil {
		t.Fatalf("unrelated orphan root: %v", err)
	}
	if got := cache.walkCount(); got != 2 {
		t.Fatalf("walks after unrelated orphan root = %d, want 2", got)
	}

	// Different commonDir does not collide with the cached entry.
	if err := cache.check(repo, commonDir+"-other", orphan2, "main"); err != nil {
		t.Fatalf("different commonDir: %v", err)
	}
	if got := cache.walkCount(); got != 3 {
		t.Fatalf("walks after different commonDir = %d, want 3", got)
	}

	// Non-independent histories (same commit or merged history) are rejected
	// and never cached.
	for _, related := range []git.ID{main2, mainRef.ID, merged} {
		before := cache.walkCount()
		for range 2 {
			err := cache.check(repo, commonDir, related, "main")
			if err == nil || !strings.Contains(err.Error(), "shares implementation history") {
				t.Fatalf("related commit %s: got %v, want shared-history error", related, err)
			}
		}
		if got := cache.walkCount(); got != before+2 {
			t.Fatalf("non-independent commit %s was cached: walks = %d, want %d", related, got, before+2)
		}
		if cache.contains(historyIndependenceKey{commonDir: commonDir, tasksID: related, targetID: main2}) {
			t.Fatalf("non-independent commit %s present in cache", related)
		}
	}

	// Missing commit object errors are rejected and never cached.
	missingID := git.ID{1, 2, 3, 4}
	before := cache.walkCount()
	for range 2 {
		err := cache.check(repo, commonDir, missingID, "main")
		if err == nil || !strings.Contains(err.Error(), "cannot verify task history independence") {
			t.Fatalf("missing commit: got %v", err)
		}
	}
	if got := cache.walkCount(); got != before+2 {
		t.Fatalf("missing commit error was cached: walks = %d, want %d", got, before+2)
	}
	if cache.contains(historyIndependenceKey{commonDir: commonDir, tasksID: missingID, targetID: main2}) {
		t.Fatal("missing commit present in cache")
	}

	// Symbolic target branch is rejected before any cache hit or walk.
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "heads", "alias"), []byte("ref: refs/heads/main\n"))
	before = cache.walkCount()
	if err := cache.check(repo, commonDir, orphan2, "alias"); err == nil || !strings.Contains(err.Error(), "must be a direct branch") {
		t.Fatalf("symbolic target branch: got %v", err)
	}
	if got := cache.walkCount(); got != before {
		t.Fatalf("symbolic target branch performed walk: %d != %d", got, before)
	}
}

func TestHistoryIndependenceCacheBoundsAndEviction(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	commonDir, err := canonical(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	mainRef, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}

	var defaultCache historyIndependenceCache
	if defaultCache.limit() != historyIndependenceCacheEntries {
		t.Fatalf("default limit = %d, want %d", defaultCache.limit(), historyIndependenceCacheEntries)
	}

	const bound = 4
	cache := historyIndependenceCache{maxEntries: bound}
	orphans := make([]git.ID, bound+2)
	var parent []git.ID
	for i := range orphans {
		orphans[i] = commitEmpty(t, repo, parent, "orphan-"+string(rune('a'+i)))
		parent = []git.ID{orphans[i]}
	}

	for i := range bound {
		if err := cache.check(repo, commonDir, orphans[i], "main"); err != nil {
			t.Fatalf("check %d: %v", i, err)
		}
		if len(cache.entries) != i+1 || len(cache.order) != i+1 {
			t.Fatalf("after %d inserts: entries=%d order=%d", i+1, len(cache.entries), len(cache.order))
		}
	}

	// Re-recording an existing key does not evict any entry.
	cache.record(historyIndependenceKey{commonDir: commonDir, tasksID: orphans[0], targetID: mainRef.ID})
	if len(cache.entries) != bound || len(cache.order) != bound {
		t.Fatalf("duplicate record changed size: entries=%d order=%d", len(cache.entries), len(cache.order))
	}
	for i := range bound {
		if !cache.contains(historyIndependenceKey{commonDir: commonDir, tasksID: orphans[i], targetID: mainRef.ID}) {
			t.Fatalf("duplicate record evicted entry %d", i)
		}
	}

	// Inserting two more entries evicts the two oldest (0 and 1) and keeps the
	// cache strictly bounded at maxEntries.
	for i := bound; i < len(orphans); i++ {
		if err := cache.check(repo, commonDir, orphans[i], "main"); err != nil {
			t.Fatalf("check %d: %v", i, err)
		}
		if len(cache.entries) > bound || len(cache.order) > bound {
			t.Fatalf("cache exceeded bound %d: entries=%d order=%d", bound, len(cache.entries), len(cache.order))
		}
	}

	// Entries 2..bound+1 remain cached (0 walks).
	walksBefore := cache.walkCount()
	for i := 2; i < len(orphans); i++ {
		if err := cache.check(repo, commonDir, orphans[i], "main"); err != nil {
			t.Fatalf("recheck retained %d: %v", i, err)
		}
	}
	if cache.walkCount() != walksBefore {
		t.Fatalf("retained entries walked again: %d -> %d", walksBefore, cache.walkCount())
	}

	// Evicted entry 0 must walk again.
	if err := cache.check(repo, commonDir, orphans[0], "main"); err != nil {
		t.Fatalf("recheck evicted 0: %v", err)
	}
	if cache.walkCount() != walksBefore+1 {
		t.Fatalf("evicted entry did not walk: %d -> %d", walksBefore, cache.walkCount())
	}
	if len(cache.entries) > bound {
		t.Fatalf("cache exceeded bound after reinsert: %d > %d", len(cache.entries), bound)
	}
}

func TestHistoryIndependenceCacheConcurrent(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	commonDir, err := canonical(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	mainRef, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	related := commitEmpty(t, repo, []git.ID{mainRef.ID}, "related")

	const (
		bound   = 8
		workers = 4
	)
	orphans := make([]git.ID, 12)
	var parent []git.ID
	for i := range orphans {
		orphans[i] = commitEmpty(t, repo, parent, "concurrent-orphan")
		parent = []git.ID{orphans[i]}
	}

	cache := historyIndependenceCache{maxEntries: bound}
	var wg sync.WaitGroup
	errs := make(chan error, workers)
	for g := range workers {
		wg.Add(1)
		go func(g int) {
			defer wg.Done()
			for i := range len(orphans) {
				id := orphans[(i+g)%len(orphans)]
				if err := cache.check(repo, commonDir, id, "main"); err != nil {
					errs <- err
					return
				}
				if (i+g)%4 == 0 {
					if err := cache.check(repo, commonDir, related, "main"); err == nil {
						errs <- errors.New("accepted related commit under concurrency")
						return
					}
				}
			}
		}(g)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatal(err)
	}

	cache.mu.RLock()
	size := len(cache.entries)
	orderLen := len(cache.order)
	cache.mu.RUnlock()
	if size > bound || orderLen > bound {
		t.Fatalf("concurrent cache exceeded bound %d: entries=%d order=%d", bound, size, orderLen)
	}
	if cache.contains(historyIndependenceKey{commonDir: commonDir, tasksID: related, targetID: mainRef.ID}) {
		t.Fatal("related commit entered cache under concurrency")
	}
}

func TestSharedHistoryIndependenceViaStoreAPIs(t *testing.T) {
	t.Parallel()
	repo, tasks, initial := fixture(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	commonDir, err := canonical(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	mainRef, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	key := historyIndependenceKey{commonDir: commonDir, tasksID: initial, targetID: mainRef.ID}
	if !sharedHistoryIndependence.contains(key) {
		t.Fatal("Open in fixture did not populate sharedHistoryIndependence cache")
	}

	// Pointing main at initial must be rejected across all entry points and
	// must not be cached.
	gittest.PublishRef(t, repo, "refs/heads/main", initial, mainRef.ID)
	badKey := historyIndependenceKey{commonDir: commonDir, tasksID: initial, targetID: initial}
	if opened, err := Open(repo); err == nil {
		opened.Close()
		t.Fatal("Open accepted shared history")
	}
	if inspected, err := Inspect(repo, "EXAMPLE"); err == nil {
		inspected.Close()
		t.Fatal("Inspect accepted shared history")
	}
	if _, err := MetadataSignatures(repo); err == nil {
		t.Fatal("MetadataSignatures accepted shared history")
	}
	withSession(t, repo, func(s *Session) {
		if opened, err := s.Ensure(); err == nil {
			opened.Close()
			t.Fatal("Ensure accepted shared history")
		}
	})
	if sharedHistoryIndependence.contains(badKey) {
		t.Fatal("shared history was cached")
	}

	// Restore main and verify the checkout still opens cleanly.
	gittest.PublishRef(t, repo, "refs/heads/main", mainRef.ID, initial)
	if head, err := tasks.Head(); err != nil || head.ID != initial {
		t.Fatalf("head after restore: %+v %v", head, err)
	}
}

func TestSessionReusesOpenStoreAcrossPhases(t *testing.T) {
	t.Parallel()

	t.Run("existing-checkout", func(t *testing.T) {
		t.Parallel()
		repo, _, initial := fixture(t)
		var borrowedRepo *git.Repository
		withSession(t, repo, func(s *Session) {
			previewA, err := s.Preview("ALPHA")
			if err != nil {
				t.Fatal(err)
			}
			defer previewA.Close()
			if s.opens != 1 {
				t.Fatalf("opens after Preview = %d, want 1", s.opens)
			}
			borrowedRepo = previewA.Repository

			// Second Preview with a different prefix reuses the handle without
			// mutating the first view's Prefix.
			previewB, err := s.Preview("BETA")
			if err != nil {
				t.Fatal(err)
			}
			previewB.Close() // Closing a borrowed view must not close the session handle.
			if previewA.Prefix != "ALPHA" || previewB.Prefix != "BETA" {
				t.Fatalf("prefix clobbered: A=%q B=%q", previewA.Prefix, previewB.Prefix)
			}
			if s.opens != 1 {
				t.Fatalf("opens after second Preview = %d, want 1", s.opens)
			}

			n, err := s.NextTaskNumber("ALPHA")
			if err != nil || n != 1 {
				t.Fatalf("NextTaskNumber = %d, %v", n, err)
			}
			if s.opens != 1 {
				t.Fatalf("opens after NextTaskNumber = %d, want 1", s.opens)
			}

			ensured, err := s.Ensure()
			if err != nil {
				t.Fatal(err)
			}
			ensured.Close()
			if s.opens != 1 {
				t.Fatalf("opens after Ensure = %d, want 1", s.opens)
			}

			rev, err := s.CommitFiles(
				map[string][]byte{"ALPHA-1 Reused.md": []byte("# ALPHA-1: Reused\n\nStatus: open\n")},
				CommitOptions{Signature: signature, Message: "chore: create ALPHA-1", ExpectedRefs: map[string]git.ID{Branch: initial}},
			)
			if err != nil {
				t.Fatal(err)
			}
			if rev == initial {
				t.Fatal("commit did not advance tasks branch")
			}
			if s.opens != 1 {
				t.Fatalf("opens after CommitFiles = %d, want 1", s.opens)
			}
		})

		// Closing the session closes the owned repository handle.
		if _, err := borrowedRepo.Head(); !errors.Is(err, git.ErrClosed) {
			t.Fatalf("session Close did not close store repository: %v", err)
		}
	})

	t.Run("bootstrap-from-prospective", func(t *testing.T) {
		t.Parallel()
		repo := emptyRepository(t)
		initial := gittest.SeedLocalTasks(t, repo, "")
		withSession(t, repo, func(s *Session) {
			preview, err := s.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()
			if !preview.Prospective() || s.opens != 0 {
				t.Fatalf("prospective=%v opens=%d, want true, 0", preview.Prospective(), s.opens)
			}
			n, err := s.NextTaskNumber("EXAMPLE")
			if err != nil || n != 1 {
				t.Fatalf("NextTaskNumber = %d, %v", n, err)
			}
			if s.opens != 0 {
				t.Fatalf("opens after prospective NextTaskNumber = %d, want 0", s.opens)
			}
			ensured, err := s.Ensure()
			if err != nil {
				t.Fatal(err)
			}
			ensured.Close()
			if s.opens != 1 {
				t.Fatalf("opens after Ensure bootstrap = %d, want 1", s.opens)
			}
			if _, err := s.CommitFiles(
				map[string][]byte{"EXAMPLE-1 Bootstrapped.md": []byte("# EXAMPLE-1: Bootstrapped\n\nStatus: open\n")},
				CommitOptions{Signature: signature, Message: "chore: create EXAMPLE-1", ExpectedRefs: map[string]git.ID{Branch: initial}},
			); err != nil {
				t.Fatal(err)
			}
			if s.opens != 1 {
				t.Fatalf("opens after CommitFiles = %d, want 1", s.opens)
			}
		})
	})
}

func TestSessionStoreReuseRevalidatesExternalChanges(t *testing.T) {
	t.Parallel()

	t.Run("target-ref-updated-to-share-history", func(t *testing.T) {
		t.Parallel()
		repo, _, initial := fixture(t)
		mainRef, err := repo.Reference("refs/heads/main")
		if err != nil {
			t.Fatal(err)
		}
		withSession(t, repo, func(s *Session) {
			preview, err := s.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()

			// Force-update main to share history with tasks while session is open.
			gittest.PublishRef(t, repo, "refs/heads/main", initial, mainRef.ID)
			if opened, err := s.Ensure(); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
				if opened != nil {
					opened.Close()
				}
				t.Fatalf("Ensure bypassed history check: %v", err)
			}
			if _, err := s.CommitFiles(map[string][]byte{"EXAMPLE-1 Bad.md": []byte("body\n")}, options()); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
				t.Fatalf("CommitFiles bypassed history check: %v", err)
			}
		})
	})

	t.Run("head-switched-mid-session", func(t *testing.T) {
		t.Parallel()
		repo, tasks, _ := fixture(t)
		withSession(t, repo, func(s *Session) {
			preview, err := s.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()

			testutil.WriteFile(t, filepath.Join(tasks.Paths.GitDir, "HEAD"), []byte("ref: refs/heads/main\n"))
			if opened, err := s.Ensure(); err == nil || !strings.Contains(err.Error(), "must have the committed tasks branch checked out") {
				if opened != nil {
					opened.Close()
				}
				t.Fatalf("Ensure accepted wrong branch: %v", err)
			}
		})
	})

	t.Run("worktree-registration-broken-mid-session", func(t *testing.T) {
		t.Parallel()
		repo, tasks, _ := fixture(t)
		withSession(t, repo, func(s *Session) {
			preview, err := s.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()

			if err := os.Remove(filepath.Join(tasks.Paths.GitDir, "gitdir")); err != nil {
				t.Fatal(err)
			}
			if opened, err := s.Ensure(); err == nil {
				opened.Close()
				t.Fatal("Ensure accepted deregistered worktree")
			}
		})
	})

	t.Run("checkout-replaced-with-symlink-mid-session", func(t *testing.T) {
		t.Parallel()
		repo, tasks, _ := fixture(t)
		withSession(t, repo, func(s *Session) {
			preview, err := s.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()

			moved := tasks.Path + "-moved"
			if err := os.Rename(tasks.Path, moved); err != nil {
				t.Fatal(err)
			}
			if err := os.Symlink(moved, tasks.Path); err != nil {
				t.Fatal(err)
			}
			if opened, err := s.Ensure(); err == nil || !strings.Contains(err.Error(), "real directory") {
				if opened != nil {
					opened.Close()
				}
				t.Fatalf("Ensure accepted symlinked checkout: %v", err)
			}
		})
	})

	t.Run("attributes-and-config-updated-between-preview-and-commit", func(t *testing.T) {
		t.Parallel()
		repo, tasks, _ := fixture(t)
		session, err := Begin(context.Background(), repo)
		if err != nil {
			t.Fatal(err)
		}
		defer session.Close()
		preview, err := session.Preview("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer preview.Close()
		if session.opens != 1 {
			t.Fatalf("opens after Preview = %d, want 1", session.opens)
		}

		testutil.WriteFile(t, filepath.Join(tasks.Path, ".gitattributes"), []byte("EXAMPLE-1* filter=custom\n"))
		if err := repo.SetLocalConfig("filter.custom.clean", "never-execute-this"); err != nil {
			t.Fatal(err)
		}
		_, err = session.CommitFiles(map[string][]byte{"EXAMPLE-1 Filtered.md": []byte("body\n")}, options())
		if err == nil || !strings.Contains(err.Error(), "external filter") {
			t.Fatalf("reused store missed updated filter config/attributes: %v", err)
		}
		if session.opens != 1 {
			t.Fatalf("opens after CommitFiles = %d, want 1", session.opens)
		}
	})
}

func prepareWitnessRepo(t *testing.T) (*git.Repository, string, git.ID, git.ID) {
	t.Helper()
	repo := emptyRepository(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	commonDir, err := canonical(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(filepath.Join(commonDir, "tasks"), 0700); err != nil {
		t.Fatal(err)
	}
	mainRef, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	tasksRoot := commitEmpty(t, repo, nil, "tasks root")
	return repo, commonDir, tasksRoot, mainRef.ID
}

func TestHistoryIndependencePersistedExactAndIncrementalCrossProcess(t *testing.T) {
	t.Parallel()
	repo, commonDir, t0, m0 := prepareWitnessRepo(t)
	witnessPath := historyWitnessPath(commonDir)

	// Process 1: cold cache proves (t0, m0) via MergeBases and writes witness file.
	var proc1 historyIndependenceCache
	if err := proc1.check(repo, commonDir, t0, "main"); err != nil {
		t.Fatalf("proc1 check: %v", err)
	}
	if proc1.walkCount() != 1 || proc1.incrementalCount() != 0 {
		t.Fatalf("proc1 counts: walks=%d incremental=%d, want 1/0", proc1.walkCount(), proc1.incrementalCount())
	}
	infoBefore, err := os.Lstat(witnessPath)
	if err != nil || !infoBefore.Mode().IsRegular() {
		t.Fatalf("witness file after proc1: info=%v err=%v", infoBefore, err)
	}

	// Process 2: fresh cache gets an exact persisted hit with 0 MergeBases,
	// 0 incremental walks, and does not rewrite the witness file.
	var proc2 historyIndependenceCache
	if err := proc2.check(repo, commonDir, t0, "main"); err != nil {
		t.Fatalf("proc2 exact hit: %v", err)
	}
	if proc2.walkCount() != 0 || proc2.incrementalCount() != 0 {
		t.Fatalf("proc2 counts: walks=%d incremental=%d, want 0/0", proc2.walkCount(), proc2.incrementalCount())
	}
	infoAfter, err := os.Lstat(witnessPath)
	if err != nil || !state.SameVersion(infoBefore, infoAfter) {
		t.Fatalf("exact persisted hit modified witness file: before=%+v after=%+v err=%v", infoBefore, infoAfter, err)
	}

	// Linear advance on main (m0 -> m1 -> m2): fresh process proves incrementally.
	m1 := commitEmpty(t, repo, []git.ID{m0}, "main 1")
	m2 := commitEmpty(t, repo, []git.ID{m1}, "main 2")
	gittest.PublishRef(t, repo, "refs/heads/main", m2, m0)

	var proc3 historyIndependenceCache
	if err := proc3.check(repo, commonDir, t0, "main"); err != nil {
		t.Fatalf("proc3 linear main advance: %v", err)
	}
	if proc3.walkCount() != 0 || proc3.incrementalCount() != 1 {
		t.Fatalf("proc3 counts: walks=%d incremental=%d, want 0/1", proc3.walkCount(), proc3.incrementalCount())
	}

	// Fresh process gets exact hit on newly persisted (t0, m2).
	var proc4 historyIndependenceCache
	if err := proc4.check(repo, commonDir, t0, "main"); err != nil {
		t.Fatalf("proc4 exact hit on (t0, m2): %v", err)
	}
	if proc4.walkCount() != 0 || proc4.incrementalCount() != 0 {
		t.Fatalf("proc4 counts: walks=%d incremental=%d, want 0/0", proc4.walkCount(), proc4.incrementalCount())
	}

	// Linear advance on tasks (t0 -> t1 -> t2): fresh process proves incrementally.
	t1 := commitEmpty(t, repo, []git.ID{t0}, "tasks 1")
	t2 := commitEmpty(t, repo, []git.ID{t1}, "tasks 2")

	var proc5 historyIndependenceCache
	if err := proc5.check(repo, commonDir, t2, "main"); err != nil {
		t.Fatalf("proc5 linear tasks advance: %v", err)
	}
	if proc5.walkCount() != 0 || proc5.incrementalCount() != 1 {
		t.Fatalf("proc5 counts: walks=%d incremental=%d, want 0/1", proc5.walkCount(), proc5.incrementalCount())
	}

	// Merge commits (diamond merges) on BOTH main and tasks simultaneously.
	ta := commitEmpty(t, repo, []git.ID{t2}, "tasks branch a")
	tb := commitEmpty(t, repo, []git.ID{t2}, "tasks branch b")
	tMerge := commitEmpty(t, repo, []git.ID{ta, tb}, "tasks merge")
	tTip := commitEmpty(t, repo, []git.ID{tMerge}, "tasks tip")

	ma := commitEmpty(t, repo, []git.ID{m2}, "main branch a")
	mb := commitEmpty(t, repo, []git.ID{m2}, "main branch b")
	mMerge := commitEmpty(t, repo, []git.ID{ma, mb}, "main merge")
	mTip := commitEmpty(t, repo, []git.ID{mMerge}, "main tip")
	gittest.PublishRef(t, repo, "refs/heads/main", mTip, m2)

	var proc6 historyIndependenceCache
	if err := proc6.check(repo, commonDir, tTip, "main"); err != nil {
		t.Fatalf("proc6 dual merge advance: %v", err)
	}
	if proc6.walkCount() != 0 || proc6.incrementalCount() != 1 {
		t.Fatalf("proc6 counts: walks=%d incremental=%d, want 0/1", proc6.walkCount(), proc6.incrementalCount())
	}

	// Fresh process gets exact hit on (tTip, mTip).
	var proc7 historyIndependenceCache
	if err := proc7.check(repo, commonDir, tTip, "main"); err != nil {
		t.Fatalf("proc7 exact hit on (tTip, mTip): %v", err)
	}
	if proc7.walkCount() != 0 || proc7.incrementalCount() != 0 {
		t.Fatalf("proc7 counts: walks=%d incremental=%d, want 0/0", proc7.walkCount(), proc7.incrementalCount())
	}
}

func TestHistoryIndependenceIncrementalFailClosedCases(t *testing.T) {
	t.Parallel()

	seed := func(t *testing.T) (*git.Repository, string, git.ID, git.ID, git.ID, git.ID) {
		t.Helper()
		repo, commonDir, t0, m0 := prepareWitnessRepo(t)
		t1 := commitEmpty(t, repo, []git.ID{t0}, "tasks 1")
		m1 := commitEmpty(t, repo, []git.ID{m0}, "main 1")
		gittest.PublishRef(t, repo, "refs/heads/main", m1, m0)
		var initCache historyIndependenceCache
		if err := initCache.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("seed check: %v", err)
		}
		if initCache.walkCount() != 1 {
			t.Fatalf("seed walks = %d, want 1", initCache.walkCount())
		}
		return repo, commonDir, t0, t1, m0, m1
	}

	t.Run("rebase-tasks-onto-new-root", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, _, _, _ := seed(t)
		rebasedTasksRoot := commitEmpty(t, repo, nil, "rebased tasks root")
		rebasedTasksTip := commitEmpty(t, repo, []git.ID{rebasedTasksRoot}, "rebased tasks tip")

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, rebasedTasksTip, "main"); err != nil {
			t.Fatalf("rebased tasks check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("rebased tasks counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
	})

	t.Run("rebase-main-onto-new-root", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, _, m1 := seed(t)
		rebasedRoot := commitEmpty(t, repo, nil, "rebased root")
		rebasedTip := commitEmpty(t, repo, []git.ID{rebasedRoot}, "rebased tip")
		gittest.PublishRef(t, repo, "refs/heads/main", rebasedTip, m1)

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("rebased main check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("rebased main counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
	})

	t.Run("reset-main-backward", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, m0, m1 := seed(t)
		gittest.PublishRef(t, repo, "refs/heads/main", m0, m1)

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("reset main check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("reset main counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
	})

	t.Run("merge-branch-forked-before-cached-tip", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, m0, m1 := seed(t)
		// Side branch forked from m0 (before cached witness m1) bypasses m1 on
		// backward walk and hits main's root commit, so it must fail closed.
		side := commitEmpty(t, repo, []git.ID{m0}, "side from m0")
		merged := commitEmpty(t, repo, []git.ID{m1, side}, "merge side into m1")
		gittest.PublishRef(t, repo, "refs/heads/main", merged, m1)

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("side-branch merge check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("side-branch merge counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
	})

	t.Run("merge-unrelated-orphan-root-into-main", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, _, m1 := seed(t)
		extraRoot := commitEmpty(t, repo, nil, "extra unrelated root")
		merged := commitEmpty(t, repo, []git.ID{m1, extraRoot}, "merge unrelated root")
		gittest.PublishRef(t, repo, "refs/heads/main", merged, m1)

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("unrelated root merge check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("unrelated root merge counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
	})

	t.Run("step-budget-boundary-and-overflow", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, _, m1 := seed(t)
		witnessBytes := testutil.ReadFile(t, historyWitnessPath(commonDir))

		// Build a 257-commit linear chain from m1.
		cur := m1
		var atBudget git.ID
		for i := 1; i <= maxHistoryDeltaCommits+1; i++ {
			cur = commitEmpty(t, repo, []git.ID{cur}, fmt.Sprintf("step %d", i))
			if i == maxHistoryDeltaCommits {
				atBudget = cur
			}
		}
		overBudget := cur

		// Exactly maxHistoryDeltaCommits (256) commits succeeds incrementally.
		gittest.PublishRef(t, repo, "refs/heads/main", atBudget, m1)
		var atLimitCache historyIndependenceCache
		if err := atLimitCache.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("at-budget check: %v", err)
		}
		if atLimitCache.walkCount() != 0 || atLimitCache.incrementalCount() != 1 {
			t.Fatalf("at-budget counts: walks=%d incremental=%d, want 0/1", atLimitCache.walkCount(), atLimitCache.incrementalCount())
		}

		// Restore witness file to only (t1, m1) so overBudget is 257 commits ahead.
		testutil.WriteFile(t, historyWitnessPath(commonDir), witnessBytes)
		gittest.PublishRef(t, repo, "refs/heads/main", overBudget, atBudget)
		var overLimitCache historyIndependenceCache
		if err := overLimitCache.check(repo, commonDir, t1, "main"); err != nil {
			t.Fatalf("over-budget check: %v", err)
		}
		if overLimitCache.walkCount() != 1 || overLimitCache.incrementalCount() != 0 {
			t.Fatalf("over-budget counts: walks=%d incremental=%d, want 1/0", overLimitCache.walkCount(), overLimitCache.incrementalCount())
		}

		// Also verify tasks-side budget overflow (256 passes, 257 fails closed).
		gittest.PublishRef(t, repo, "refs/heads/main", m1, overBudget)
		testutil.WriteFile(t, historyWitnessPath(commonDir), witnessBytes)
		tCur := t1
		var tAtBudget git.ID
		for i := 1; i <= maxHistoryDeltaCommits+1; i++ {
			tCur = commitEmpty(t, repo, []git.ID{tCur}, fmt.Sprintf("tasks step %d", i))
			if i == maxHistoryDeltaCommits {
				tAtBudget = tCur
			}
		}
		var tasksAtLimit historyIndependenceCache
		if err := tasksAtLimit.check(repo, commonDir, tAtBudget, "main"); err != nil {
			t.Fatalf("tasks at-budget check: %v", err)
		}
		if tasksAtLimit.walkCount() != 0 || tasksAtLimit.incrementalCount() != 1 {
			t.Fatalf("tasks at-budget counts: walks=%d incremental=%d, want 0/1", tasksAtLimit.walkCount(), tasksAtLimit.incrementalCount())
		}
		testutil.WriteFile(t, historyWitnessPath(commonDir), witnessBytes)
		var tasksOverLimit historyIndependenceCache
		if err := tasksOverLimit.check(repo, commonDir, tCur, "main"); err != nil {
			t.Fatalf("tasks over-budget check: %v", err)
		}
		if tasksOverLimit.walkCount() != 1 || tasksOverLimit.incrementalCount() != 0 {
			t.Fatalf("tasks over-budget counts: walks=%d incremental=%d, want 1/0", tasksOverLimit.walkCount(), tasksOverLimit.incrementalCount())
		}
	})

	t.Run("shared-history-detection-remains-fail-closed", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, _, m1 := seed(t)

		// 1. Merge tasks into main.
		mainMergedTasks := commitEmpty(t, repo, []git.ID{m1, t1}, "merge tasks into main")
		gittest.PublishRef(t, repo, "refs/heads/main", mainMergedTasks, m1)
		var c1 historyIndependenceCache
		if err := c1.check(repo, commonDir, t1, "main"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
			t.Fatalf("merge tasks into main: got %v, want shared-history error", err)
		}
		if c1.walkCount() != 1 || c1.incrementalCount() != 0 {
			t.Fatalf("merge tasks into main counts: walks=%d incremental=%d, want 1/0", c1.walkCount(), c1.incrementalCount())
		}

		// 2. Merge main into tasks.
		gittest.PublishRef(t, repo, "refs/heads/main", m1, mainMergedTasks)
		tasksMergedMain := commitEmpty(t, repo, []git.ID{t1, m1}, "merge main into tasks")
		var c2 historyIndependenceCache
		if err := c2.check(repo, commonDir, tasksMergedMain, "main"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
			t.Fatalf("merge main into tasks: got %v, want shared-history error", err)
		}
		if c2.walkCount() != 1 || c2.incrementalCount() != 0 {
			t.Fatalf("merge main into tasks counts: walks=%d incremental=%d, want 1/0", c2.walkCount(), c2.incrementalCount())
		}

		// 3. Point main directly at tasks tip (identical OIDs).
		gittest.PublishRef(t, repo, "refs/heads/main", t1, m1)
		var c3 historyIndependenceCache
		if err := c3.check(repo, commonDir, t1, "main"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
			t.Fatalf("identical tips: got %v, want shared-history error", err)
		}
		if c3.walkCount() != 1 || c3.incrementalCount() != 0 {
			t.Fatalf("identical tips counts: walks=%d incremental=%d, want 1/0", c3.walkCount(), c3.incrementalCount())
		}

		// 4. Both branches merge a shared third commit.
		sharedThird := commitEmpty(t, repo, nil, "shared third root")
		tBoth := commitEmpty(t, repo, []git.ID{t1, sharedThird}, "tasks merges shared")
		mBoth := commitEmpty(t, repo, []git.ID{m1, sharedThird}, "main merges shared")
		gittest.PublishRef(t, repo, "refs/heads/main", mBoth, t1)
		var c4 historyIndependenceCache
		if err := c4.check(repo, commonDir, tBoth, "main"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
			t.Fatalf("shared third merge: got %v, want shared-history error", err)
		}
		if c4.walkCount() != 1 || c4.incrementalCount() != 0 {
			t.Fatalf("shared third merge counts: walks=%d incremental=%d, want 1/0", c4.walkCount(), c4.incrementalCount())
		}

		// None of the rejected pairs were persisted.
		persisted, ok := readPersistedWitnesses(commonDir)
		if !ok || len(persisted) != 1 || persisted[0] != (historyWitness{tasksID: t1, targetID: m1}) {
			t.Fatalf("witness file mutated by rejected checks: ok=%v persisted=%+v", ok, persisted)
		}
	})

	t.Run("missing-oid-fails-closed", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, _, t1, _, m1 := seed(t)
		missingID := git.ID{9, 8, 7, 6}
		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, missingID, "main"); err == nil || !strings.Contains(err.Error(), "cannot verify task history independence") {
			t.Fatalf("missing OID: got %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("missing OID counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
		persisted, ok := readPersistedWitnesses(commonDir)
		if !ok || len(persisted) != 1 || persisted[0] != (historyWitness{tasksID: t1, targetID: m1}) {
			t.Fatalf("missing OID mutated witness file: ok=%v persisted=%+v", ok, persisted)
		}
	})
}

func TestHistoryIndependenceWitnessFileSecurityAndCorruption(t *testing.T) {
	t.Parallel()

	t.Run("corrupt-regular-files-fail-closed-and-heal", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, t0, m0 := prepareWitnessRepo(t)
		witnessPath := historyWitnessPath(commonDir)
		validLine := t0.String() + " " + m0.String() + "\n"
		oversized := append([]byte(historyWitnessHeader), bytes.Repeat([]byte(validLine), maxPersistedHistoryWitnesses+2)...)

		cases := []struct {
			name    string
			payload []byte
		}{
			{"empty", []byte{}},
			{"wrong-version", []byte("v2\n" + validLine)},
			{"garbage", []byte("corrupt witness bytes\n")},
			{"truncated-line", []byte(historyWitnessHeader + t0.String() + " " + m0.String()[:12] + "\n")},
			{"missing-newline", []byte(historyWitnessHeader + t0.String() + " " + m0.String())},
			{"uppercase-hex", []byte(historyWitnessHeader + strings.ToUpper(t0.String()) + " " + m0.String() + "\n")},
			{"zero-oid", []byte(historyWitnessHeader + strings.Repeat("0", 40) + " " + m0.String() + "\n")},
			{"identical-oids", []byte(historyWitnessHeader + t0.String() + " " + t0.String() + "\n")},
			{"duplicate-lines", []byte(historyWitnessHeader + validLine + validLine)},
			{"crlf", []byte(historyWitnessHeader + t0.String() + " " + m0.String() + "\r\n")},
			{"oversized", oversized},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				testutil.WriteFile(t, witnessPath, tc.payload)

				// Shared history with corrupt file must still reject without writing.
				var badCache historyIndependenceCache
				if err := badCache.check(repo, commonDir, m0, "main"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
					t.Fatalf("shared history under corrupt file: %v", err)
				}
				if badCache.walkCount() != 1 {
					t.Fatalf("shared history walks = %d, want 1", badCache.walkCount())
				}

				// Independent pair falls back to MergeBases and heals the file.
				var fresh historyIndependenceCache
				if err := fresh.check(repo, commonDir, t0, "main"); err != nil {
					t.Fatalf("independent check under corrupt file: %v", err)
				}
				if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
					t.Fatalf("corrupt file counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
				}

				// Healed file now produces an exact hit in a fresh process.
				var healed historyIndependenceCache
				if err := healed.check(repo, commonDir, t0, "main"); err != nil {
					t.Fatalf("healed check: %v", err)
				}
				if healed.walkCount() != 0 || healed.incrementalCount() != 0 {
					t.Fatalf("healed counts: walks=%d incremental=%d, want 0/0", healed.walkCount(), healed.incrementalCount())
				}
			})
		}
	})

	t.Run("symlink-witness-file-fails-closed-and-unmodified", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, t0, m0 := prepareWitnessRepo(t)
		witnessPath := historyWitnessPath(commonDir)

		outside := filepath.Join(t.TempDir(), "outside-witness")
		outsidePayload := []byte(historyWitnessHeader + t0.String() + " " + m0.String() + "\n")
		testutil.WriteFile(t, outside, outsidePayload)
		if err := os.Symlink(outside, witnessPath); err != nil {
			t.Fatal(err)
		}

		for range 2 {
			var fresh historyIndependenceCache
			if err := fresh.check(repo, commonDir, t0, "main"); err != nil {
				t.Fatalf("symlink witness check: %v", err)
			}
			if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
				t.Fatalf("symlink witness counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
			}
		}
		info, err := os.Lstat(witnessPath)
		if err != nil || info.Mode()&os.ModeSymlink == 0 {
			t.Fatalf("symlink was replaced: info=%v err=%v", info, err)
		}
		if got := testutil.ReadFile(t, outside); !bytes.Equal(got, outsidePayload) {
			t.Fatalf("symlink target modified: %q", got)
		}
	})

	t.Run("dangling-symlink-witness-file-fails-closed", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, t0, _ := prepareWitnessRepo(t)
		witnessPath := historyWitnessPath(commonDir)
		target := filepath.Join(t.TempDir(), "missing-target")
		if err := os.Symlink(target, witnessPath); err != nil {
			t.Fatal(err)
		}

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, t0, "main"); err != nil {
			t.Fatalf("dangling symlink check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("dangling symlink counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}
		if _, err := os.Lstat(target); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("dangling symlink target was created: %v", err)
		}
	})

	t.Run("directory-and-fifo-at-witness-path-fail-closed", func(t *testing.T) {
		t.Parallel()
		repo, commonDir, t0, _ := prepareWitnessRepo(t)
		witnessPath := historyWitnessPath(commonDir)

		if err := os.Mkdir(witnessPath, 0700); err != nil {
			t.Fatal(err)
		}
		var dirCache historyIndependenceCache
		if err := dirCache.check(repo, commonDir, t0, "main"); err != nil {
			t.Fatalf("directory witness check: %v", err)
		}
		if dirCache.walkCount() != 1 {
			t.Fatalf("directory witness walks = %d, want 1", dirCache.walkCount())
		}
		if err := os.Remove(witnessPath); err != nil {
			t.Fatal(err)
		}

		if err := syscall.Mkfifo(witnessPath, 0600); err != nil {
			t.Fatal(err)
		}
		var fifoCache historyIndependenceCache
		if err := fifoCache.check(repo, commonDir, t0, "main"); err != nil {
			t.Fatalf("fifo witness check: %v", err)
		}
		if fifoCache.walkCount() != 1 {
			t.Fatalf("fifo witness walks = %d, want 1", fifoCache.walkCount())
		}
		if info, err := os.Lstat(witnessPath); err != nil || info.Mode()&os.ModeNamedPipe == 0 {
			t.Fatalf("fifo was modified: info=%v err=%v", info, err)
		}
	})

	t.Run("symlink-tasks-state-directory-fails-closed-and-unmodified", func(t *testing.T) {
		t.Parallel()
		repo := emptyRepository(t)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		commonDir, err := canonical(paths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		mainRef, err := repo.Reference("refs/heads/main")
		if err != nil {
			t.Fatal(err)
		}
		t0 := commitEmpty(t, repo, nil, "tasks root")

		foreign := t.TempDir()
		foreignPayload := []byte(historyWitnessHeader + t0.String() + " " + mainRef.ID.String() + "\n")
		testutil.WriteFile(t, filepath.Join(foreign, historyWitnessFileName), foreignPayload)
		if err := os.Symlink(foreign, filepath.Join(commonDir, "tasks")); err != nil {
			t.Fatal(err)
		}

		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, t0, "main"); err != nil {
			t.Fatalf("symlink state dir check: %v", err)
		}
		if fresh.walkCount() != 1 || fresh.incrementalCount() != 0 {
			t.Fatalf("symlink state dir counts: walks=%d incremental=%d, want 1/0", fresh.walkCount(), fresh.incrementalCount())
		}

		// Advancing main must not write into the symlinked foreign directory.
		m1 := commitEmpty(t, repo, []git.ID{mainRef.ID}, "main 1")
		gittest.PublishRef(t, repo, "refs/heads/main", m1, mainRef.ID)
		var fresh2 historyIndependenceCache
		if err := fresh2.check(repo, commonDir, t0, "main"); err != nil {
			t.Fatalf("symlink state dir second check: %v", err)
		}
		if got := testutil.ReadFile(t, filepath.Join(foreign, historyWitnessFileName)); !bytes.Equal(got, foreignPayload) {
			t.Fatalf("foreign directory witness file modified: %q", got)
		}
	})
}

func TestHistoryIndependencePersistedWitnessBounds(t *testing.T) {
	t.Parallel()
	repo, commonDir, _, m0 := prepareWitnessRepo(t)
	total := maxPersistedHistoryWitnesses + 10
	roots := make([]git.ID, total)
	for i := range total {
		roots[i] = commitEmpty(t, repo, nil, fmt.Sprintf("root-%d", i))
		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, roots[i], "main"); err != nil {
			t.Fatalf("check root %d: %v", i, err)
		}
	}

	data := testutil.ReadFile(t, historyWitnessPath(commonDir))
	if len(data) > maxHistoryWitnessFileBytes {
		t.Fatalf("witness file size = %d, exceeds bound %d", len(data), maxHistoryWitnessFileBytes)
	}
	persisted, ok := parseHistoryWitnesses(data)
	if !ok {
		t.Fatal("persisted witness file failed strict parse")
	}
	if len(persisted) != maxPersistedHistoryWitnesses {
		t.Fatalf("persisted entries = %d, want %d", len(persisted), maxPersistedHistoryWitnesses)
	}
	if persisted[0] != (historyWitness{tasksID: roots[total-1], targetID: m0}) {
		t.Fatalf("newest witness = %+v, want root %d", persisted[0], total-1)
	}
	if persisted[len(persisted)-1] != (historyWitness{tasksID: roots[10], targetID: m0}) {
		t.Fatalf("oldest retained witness = %+v, want root 10", persisted[len(persisted)-1])
	}
}

func TestHistoryIndependencePersistedConcurrentProcesses(t *testing.T) {
	t.Parallel()
	repo, commonDir, t0, m0 := prepareWitnessRepo(t)
	related := commitEmpty(t, repo, []git.ID{m0}, "related")

	chain := make([]git.ID, 12)
	prev := t0
	for i := range chain {
		chain[i] = commitEmpty(t, repo, []git.ID{prev}, fmt.Sprintf("chain-%d", i))
		prev = chain[i]
	}

	const workers = 4
	var wg sync.WaitGroup
	errs := make(chan error, workers)
	for g := range workers {
		wg.Add(1)
		go func(g int) {
			defer wg.Done()
			for i := range len(chain) {
				var proc historyIndependenceCache
				if err := proc.check(repo, commonDir, chain[(i+g)%len(chain)], "main"); err != nil {
					errs <- err
					return
				}
				if (i+g)%3 == 0 {
					var badProc historyIndependenceCache
					if err := badProc.check(repo, commonDir, related, "main"); err == nil {
						errs <- errors.New("accepted related commit concurrently")
						return
					}
				}
			}
		}(g)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatal(err)
	}

	data := testutil.ReadFile(t, historyWitnessPath(commonDir))
	persisted, ok := parseHistoryWitnesses(data)
	if !ok || len(persisted) == 0 || len(persisted) > maxPersistedHistoryWitnesses {
		t.Fatalf("persisted file invalid after concurrent writes: ok=%v len=%d", ok, len(persisted))
	}
	for _, w := range persisted {
		if w.tasksID == related {
			t.Fatal("related commit persisted under concurrency")
		}
	}
}

func TestHistoryIndependenceReadOnlyDoesNotCreateStateDir(t *testing.T) {
	t.Parallel()

	t.Run("prospective-inspect-without-checkout", func(t *testing.T) {
		t.Parallel()
		repo := emptyRepository(t)
		gittest.SeedLocalTasks(t, repo, "")
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		stateDir := filepath.Join(paths.CommonDir, "tasks")

		inspected, err := Inspect(repo, "EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		inspected.Close()
		if _, err := os.Lstat(stateDir); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("Inspect created %s: %v", stateDir, err)
		}
	})

	t.Run("open-inspect-and-signatures-without-session", func(t *testing.T) {
		t.Parallel()
		repo, tasks, initial := fixture(t)
		for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
			if err := repo.SetLocalConfig(key, value); err != nil {
				t.Fatal(err)
			}
		}
		stateDir := filepath.Join(tasks.Paths.CommonDir, "tasks")
		if _, err := os.Lstat(stateDir); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("fixture created %s: %v", stateDir, err)
		}

		// Even a fresh cache checking directly must not create .git/tasks/.
		commonDir, err := canonical(tasks.Paths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		var fresh historyIndependenceCache
		if err := fresh.check(repo, commonDir, initial, "main"); err != nil {
			t.Fatal(err)
		}
		if _, err := os.Lstat(stateDir); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("cache.check created %s: %v", stateDir, err)
		}

		opened, err := Open(repo)
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		inspector := NewInspector(repo)
		view, err := inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		view.Close()
		inspector.Close()
		if _, err := MetadataSignatures(repo); err != nil {
			t.Fatal(err)
		}
		if _, err := os.Lstat(stateDir); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("read-only store APIs created %s: %v", stateDir, err)
		}

		// Once a session creates .git/tasks/ and commits, the witness file is
		// populated and a fresh cache gets an exact hit with 0 MergeBases walks.
		rev, err := commitTestFiles(context.Background(), repo, map[string][]byte{
			"EXAMPLE-1 Persisted.md": []byte("# EXAMPLE-1: Persisted\n\nStatus: open\n"),
		}, options())
		if err != nil {
			t.Fatal(err)
		}
		var afterCommit historyIndependenceCache
		if err := afterCommit.check(repo, commonDir, rev, "main"); err != nil {
			t.Fatal(err)
		}
		if afterCommit.walkCount() != 0 || afterCommit.incrementalCount() != 0 {
			t.Fatalf("post-commit fresh cache counts: walks=%d incremental=%d, want 0/0", afterCommit.walkCount(), afterCommit.incrementalCount())
		}
	})
}
