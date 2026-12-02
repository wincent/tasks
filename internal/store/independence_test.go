package store

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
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

	// Changed tasks OID misses cache, walks once, then hits.
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("changed tasks OID: %v", err)
	}
	if got := cache.walkCount(); got != 2 {
		t.Fatalf("walks after changed tasks OID = %d, want 2", got)
	}
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("cached changed tasks OID: %v", err)
	}
	if got := cache.walkCount(); got != 2 {
		t.Fatalf("walks after second hit = %d, want 2", got)
	}

	// Changed target branch ref OID misses cache, walks once, then hits.
	gittest.PublishRef(t, repo, "refs/heads/main", main2, mainRef.ID)
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("changed target OID: %v", err)
	}
	if got := cache.walkCount(); got != 3 {
		t.Fatalf("walks after changed target OID = %d, want 3", got)
	}
	if err := cache.check(repo, commonDir, orphan2, "main"); err != nil {
		t.Fatalf("cached changed target OID: %v", err)
	}
	if got := cache.walkCount(); got != 3 {
		t.Fatalf("walks after third hit = %d, want 3", got)
	}

	// Different commonDir does not collide with the cached entry.
	if err := cache.check(repo, commonDir+"-other", orphan2, "main"); err != nil {
		t.Fatalf("different commonDir: %v", err)
	}
	if got := cache.walkCount(); got != 4 {
		t.Fatalf("walks after different commonDir = %d, want 4", got)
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
