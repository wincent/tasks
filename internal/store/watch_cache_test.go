package store

import (
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func TestInspectorRefWitnessCacheAndInvalidation(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath, tasksGitDir string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		tasksGitDir = opened.Paths.GitDir
		opened.Close()
	})

	inspector := NewInspector(repo)
	inspector.now = func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) }
	defer inspector.Close()

	// Call 1 opens the store; call 2 validates refs once and records witnesses.
	st, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.opens != 1 || inspector.refChecks != 1 {
		t.Fatalf("after warm-up: opens=%d refChecks=%d, want 1/1", inspector.opens, inspector.refChecks)
	}

	// Steady-state calls hit the ref-witness fast path without libgit2 ref checks.
	for range 5 {
		st, err = inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		st.Close()
	}
	if inspector.opens != 1 || inspector.refChecks != 1 {
		t.Fatalf("after steady-state: opens=%d refChecks=%d, want 1/1", inspector.opens, inspector.refChecks)
	}

	// Advancing refs/heads/tasks invalidates the witness and runs one ref check.
	withSession(t, repo, func(session *Session) {
		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 Task.md": []byte("# EXAMPLE-1: Task\n\nStatus: open\n"),
		}, CommitOptions{Signature: signature, Message: "add task"}); err != nil {
			t.Fatal(err)
		}
	})
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 2 {
		t.Fatalf("after tasks commit: refChecks=%d, want 2", inspector.refChecks)
	}
	// Subsequent unchanged call hits the refreshed witness.
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 2 {
		t.Fatalf("after re-warming: refChecks=%d, want 2", inspector.refChecks)
	}

	// Packing refs changes loose/packed ref witnesses and triggers re-validation.
	testutil.RunGit(t, tasksPath, "pack-refs", "--all")
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 3 {
		t.Fatalf("after pack-refs: refChecks=%d, want 3", inspector.refChecks)
	}
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 3 {
		t.Fatalf("after packed steady-state: refChecks=%d, want 3", inspector.refChecks)
	}

	// Editing local config invalidates the witness.
	if err := repo.SetLocalConfig("tasks.testmarker", "1"); err != nil {
		t.Fatal(err)
	}
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 4 {
		t.Fatalf("after config edit: refChecks=%d, want 4", inspector.refChecks)
	}

	// Pointing main at the tasks tip invalidates the witness and fails closed on
	// shared history.
	tasksRef, err := repo.Reference(Branch)
	if err != nil {
		t.Fatal(err)
	}
	mainRef, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, "refs/heads/main", tasksRef.ID, mainRef.ID)
	if _, err := inspector.Inspect("EXAMPLE"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
		t.Fatalf("expected shared history error, got %v", err)
	}
	// Restore main and verify detached HEAD is caught immediately.
	gittest.PublishRef(t, repo, "refs/heads/main", mainRef.ID, tasksRef.ID)
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	detachTasksHead(t, repo, tasksGitDir)
	if _, err := inspector.Inspect("EXAMPLE"); err == nil || !strings.Contains(err.Error(), "committed tasks branch") {
		t.Fatalf("expected detached tasks error, got %v", err)
	}
}

func TestInspectorRefWitnessRacyStatGuard(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath, tasksGitDir, commonDir string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		tasksGitDir = opened.Paths.GitDir
		commonDir = opened.Paths.CommonDir
		opened.Close()
	})

	// Create a second commit on main so we can test same-size in-place loose
	// ref updates without breaking history independence.
	mainRef1, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	blob, err := repo.WriteBlob([]byte("second\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.WriteTree([]git.TreeEntry{{Name: "second.txt", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	mainCommit2, err := repo.WriteCommit(tree, []git.ID{mainRef1.ID}, signature, signature, "second main commit\n")
	if err != nil {
		t.Fatal(err)
	}

	configPath := filepath.Join(commonDir, "config")
	headPath := filepath.Join(tasksGitDir, "HEAD")
	tasksRefPath := filepath.Join(commonDir, "refs", "heads", "tasks")
	mainRefPath := filepath.Join(commonDir, "refs", "heads", "main")
	packedRefsPath := filepath.Join(commonDir, "packed-refs")

	earliestMod := func(paths ...string) time.Time {
		t.Helper()
		var earliest time.Time
		for _, p := range paths {
			info, err := os.Lstat(p)
			if err != nil {
				t.Fatal(err)
			}
			if earliest.IsZero() || info.ModTime().Before(earliest) {
				earliest = info.ModTime()
			}
		}
		return earliest
	}

	now := earliestMod(configPath, headPath, tasksRefPath, mainRefPath)
	inspector := NewInspector(repo)
	inspector.now = func() time.Time { return now }
	defer inspector.Close()

	// Call 1 opens and adopts the store (refChecks == 0).
	st, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.opens != 1 || inspector.refChecks != 0 {
		t.Fatalf("after initial open: opens=%d refChecks=%d, want 1/0", inspector.opens, inspector.refChecks)
	}

	// Unsettled calls (age == 0 and exact boundary age == RacyStatMargin) must
	// re-run ref checks and refuse to cache o.refState.
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 1 || inspector.opened.refState != nil {
		t.Fatalf("after racy inspect: refChecks=%d refState=%v, want 1/nil", inspector.refChecks, inspector.opened.refState)
	}

	now = now.Add(state.RacyStatMargin)
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 2 || inspector.opened.refState != nil {
		t.Fatalf("after boundary inspect: refChecks=%d refState=%v, want 2/nil", inspector.refChecks, inspector.opened.refState)
	}

	// Same-inode, same-size (41-byte) loose ref overwrite while unsettled must
	// stay uncached and re-check on every poll.
	beforeMainInfo, err := os.Lstat(mainRefPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(mainRefPath, []byte(mainCommit2.String()+"\n"), 0644); err != nil {
		t.Fatal(err)
	}
	afterMainInfo, err := os.Lstat(mainRefPath)
	if err != nil {
		t.Fatal(err)
	}
	if !os.SameFile(beforeMainInfo, afterMainInfo) || beforeMainInfo.Size() != afterMainInfo.Size() {
		t.Fatalf("expected same-inode same-size ref edit: before=%v(%d) after=%v(%d)", beforeMainInfo, beforeMainInfo.Size(), afterMainInfo, afterMainInfo.Size())
	}
	now = afterMainInfo.ModTime().Add(state.RacyStatMargin / 2)
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 3 || inspector.opened.refState != nil {
		t.Fatalf("after racy loose-ref edit: refChecks=%d refState=%v, want 3/nil", inspector.refChecks, inspector.opened.refState)
	}

	// Backdating mtime via os.Chtimes leaves ctime fresh; ctime must block caching.
	beforeChtimes := time.Now()
	past := afterMainInfo.ModTime().Add(-time.Hour)
	for _, p := range []string{configPath, headPath, tasksRefPath, mainRefPath} {
		if err := os.Chtimes(p, past, past); err != nil {
			t.Fatal(err)
		}
	}
	now = beforeChtimes
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 4 || inspector.opened.refState != nil {
		t.Fatalf("after backdated mtime with fresh ctime: refChecks=%d refState=%v, want 4/nil", inspector.refChecks, inspector.opened.refState)
	}

	// Once strictly past RacyStatMargin, one inspect caches o.refState and
	// steady-state calls hit the witness cache with zero additional ref checks.
	settledNow := time.Now().Add(time.Hour)
	now = settledNow
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 5 || inspector.opened.refState == nil {
		t.Fatalf("after settling inspect: refChecks=%d refState=%v, want 5/non-nil", inspector.refChecks, inspector.opened.refState)
	}
	for range 4 {
		st, err = inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		st.Close()
	}
	if inspector.refChecks != 5 {
		t.Fatalf("steady-state refChecks=%d, want 5", inspector.refChecks)
	}

	// Stepping the clock back into the racy window refuses to reuse the cached
	// witness even though SameVersion matches, re-checks, and evicts o.refState.
	now = beforeChtimes
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	if inspector.refChecks != 6 || inspector.opened.refState != nil {
		t.Fatalf("after backward clock: refChecks=%d refState=%v, want 6/nil", inspector.refChecks, inspector.opened.refState)
	}

	// Verify each individual witness file (config, HEAD, refs/heads/tasks,
	// refs/heads/main) being unsettled prevents caching even when all others
	// are settled.
	wantChecks := 6
	for _, tc := range []struct {
		name string
		path string
	}{
		{name: "config", path: configPath},
		{name: "HEAD", path: headPath},
		{name: "tasks-ref", path: tasksRefPath},
		{name: "target-ref", path: mainRefPath},
	} {
		// Re-settle all files first.
		for _, p := range []string{configPath, headPath, tasksRefPath, mainRefPath} {
			if err := os.Chtimes(p, past, past); err != nil {
				t.Fatal(err)
			}
		}
		now = settledNow
		st, err = inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		st.Close()
		wantChecks++
		if inspector.refChecks != wantChecks || inspector.opened.refState == nil {
			t.Fatalf("%s settle: refChecks=%d refState=%v, want %d/non-nil", tc.name, inspector.refChecks, inspector.opened.refState, wantChecks)
		}

		// Move only tc.path's mtime into the racy window of settledNow.
		racyTime := settledNow.Add(-state.RacyStatMargin / 2)
		if err := os.Chtimes(tc.path, racyTime, racyTime); err != nil {
			t.Fatal(err)
		}
		st, err = inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		st.Close()
		wantChecks++
		if inspector.refChecks != wantChecks || inspector.opened.refState != nil {
			t.Fatalf("%s unsettled miss: refChecks=%d refState=%v, want %d/nil", tc.name, inspector.refChecks, inspector.opened.refState, wantChecks)
		}
		st, err = inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		st.Close()
		wantChecks++
		if inspector.refChecks != wantChecks || inspector.opened.refState != nil {
			t.Fatalf("%s remains uncached while unsettled: refChecks=%d refState=%v, want %d/nil", tc.name, inspector.refChecks, inspector.opened.refState, wantChecks)
		}
	}

	// Pack refs and verify packed-refs is also guarded by VersionSettled while
	// missing loose refs (nil refFileWitness.info) do not block settling.
	testutil.RunGit(t, tasksPath, "pack-refs", "--all")
	packedInfo, err := os.Lstat(packedRefsPath)
	if err != nil {
		t.Fatal(err)
	}
	packedSettled := testutil.SettledAfter(packedInfo, state.RacyStatMargin).Add(2 * time.Hour)
	racyPacked := packedSettled.Add(-state.RacyStatMargin / 2)
	if err := os.Chtimes(packedRefsPath, racyPacked, racyPacked); err != nil {
		t.Fatal(err)
	}
	now = packedSettled
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	wantChecks++
	if inspector.refChecks != wantChecks || inspector.opened.refState != nil {
		t.Fatalf("after unsettled packed-refs: refChecks=%d refState=%v, want %d/nil", inspector.refChecks, inspector.opened.refState, wantChecks)
	}

	now = packedSettled.Add(time.Second)
	st, err = inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	st.Close()
	wantChecks++
	if inspector.refChecks != wantChecks || inspector.opened.refState == nil {
		t.Fatalf("after settled packed-refs: refChecks=%d refState=%v, want %d/non-nil", inspector.refChecks, inspector.opened.refState, wantChecks)
	}
	for range 3 {
		st, err = inspector.Inspect("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		st.Close()
	}
	if inspector.refChecks != wantChecks {
		t.Fatalf("steady packed refChecks=%d, want %d", inspector.refChecks, wantChecks)
	}
}

func TestScanCacheSummariesAndInvalidation(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md":  []byte("# EXAMPLE-1: First\n\nStatus: open\n"),
			"EXAMPLE-2 Second.md": []byte("# EXAMPLE-2: Second\n\nStatus: active\n"),
		}, CommitOptions{Signature: signature, Message: "seed tasks"}); err != nil {
			t.Fatal(err)
		}
	})

	inspector := NewInspector(repo)
	defer inspector.Close()
	st, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()

	cache := ScanCache{
		now: func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) },
	}

	// Initial scan reads the directory once and both files once.
	got, err := cache.ScanSummaries(st)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 2 || got[0].Number != 1 || got[0].Status != "open" || got[1].Number != 2 || got[1].Status != "active" {
		t.Fatalf("initial summaries = %+v", got)
	}
	if got[0].Content != "" || got[1].Content != "" {
		t.Fatalf("expected empty Content in summaries: %+v", got)
	}
	if cache.dirReads != 1 || cache.skeletonBuilds != 1 || cache.fileReads != 2 {
		t.Fatalf("initial counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 1/1/2", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Unchanged rescan performs zero directory reads, skeleton builds, or file reads.
	for range 4 {
		got, err = cache.ScanSummaries(st)
		if err != nil || len(got) != 2 {
			t.Fatalf("cached rescan = (%+v, %v)", got, err)
		}
	}
	if cache.dirReads != 1 || cache.skeletonBuilds != 1 || cache.fileReads != 2 {
		t.Fatalf("steady-state counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 1/1/2", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// In-place edit of one file re-reads only that file (not the directory,
	// skeleton, or untouched task).
	firstPath := filepath.Join(st.Path, "EXAMPLE-1 First.md")
	if err := os.WriteFile(firstPath, []byte("# EXAMPLE-1: First\n\nStatus: blocked\n"), 0600); err != nil {
		t.Fatal(err)
	}
	got, err = cache.ScanSummaries(st)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 2 || got[0].Status != "blocked" || got[1].Status != "active" {
		t.Fatalf("after in-place edit = %+v", got)
	}
	if cache.dirReads != 1 || cache.skeletonBuilds != 1 || cache.fileReads != 3 {
		t.Fatalf("after in-place edit: dirReads=%d skeletonBuilds=%d fileReads=%d, want 1/1/3", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Invalid status error is cached across steady-state ticks and cleared once
	// the file is repaired.
	if err := os.WriteFile(firstPath, []byte("# EXAMPLE-1: First\n\nStatus: bogus\n"), 0600); err != nil {
		t.Fatal(err)
	}
	got, err = cache.ScanSummaries(st)
	if err == nil || len(got) != 1 || got[0].Number != 2 {
		t.Fatalf("invalid status = (%+v, %v)", got, err)
	}
	if cache.fileReads != 4 {
		t.Fatalf("after invalid status: fileReads=%d, want 4", cache.fileReads)
	}
	got, err = cache.ScanSummaries(st)
	if err == nil || len(got) != 1 {
		t.Fatalf("cached invalid status = (%+v, %v)", got, err)
	}
	if cache.fileReads != 4 {
		t.Fatalf("cached invalid status re-read file: fileReads=%d, want 4", cache.fileReads)
	}
	if err := os.WriteFile(firstPath, []byte("# EXAMPLE-1: First\n\nStatus: done\n"), 0600); err != nil {
		t.Fatal(err)
	}
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 2 || got[0].Status != "done" {
		t.Fatalf("after repair = (%+v, %v)", got, err)
	}
	if cache.fileReads != 5 {
		t.Fatalf("after repair: fileReads=%d, want 5", cache.fileReads)
	}

	// Replacing a task file with a symlink fails closed.
	target := filepath.Join(t.TempDir(), "target.md")
	if err := os.WriteFile(target, []byte("# EXAMPLE-1: First\n\nStatus: open\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(firstPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, firstPath); err != nil {
		t.Fatal(err)
	}
	got, err = cache.ScanSummaries(st)
	if err == nil || !strings.Contains(err.Error(), "regular file") || len(got) != 1 {
		t.Fatalf("symlink task = (%+v, %v), want regular-file error", got, err)
	}

	// Prospective store caching keys on revision.
	prospRepo := emptyRepository(t)
	gittest.SeedLocalTasks(t, prospRepo, "")
	prosp, err := Inspect(prospRepo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	if !prosp.Prospective() {
		t.Fatal("expected prospective store")
	}
	var prospCache ScanCache
	p1, err := prospCache.ScanSummaries(prosp)
	if err != nil || len(p1) != 0 {
		t.Fatalf("prospective initial = (%+v, %v)", p1, err)
	}
	p2, err := prospCache.ScanSummaries(prosp)
	if err != nil || len(p2) != 0 {
		t.Fatalf("prospective cached = (%+v, %v)", p2, err)
	}
	// Mutate a prospective revision directly to verify revision changes invalidate.
	blob, err := prospRepo.WriteBlob([]byte("# EXAMPLE-1: Prospective\n\nStatus: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := prospRepo.WriteTree([]git.TreeEntry{{Name: "EXAMPLE-1 Prospective.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	ref, err := prospRepo.Reference(Branch)
	if err != nil {
		t.Fatal(err)
	}
	tip, err := prospRepo.WriteCommit(tree, []git.ID{ref.ID}, signature, signature, "prospective task\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, prospRepo, Branch, tip, ref.ID)
	prosp2, err := Inspect(prospRepo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	p3, err := prospCache.ScanSummaries(prosp2)
	if err != nil || len(p3) != 1 || p3[0].Number != 1 {
		t.Fatalf("prospective updated = (%+v, %v)", p3, err)
	}
}

func TestScanCacheRacyStatGuard(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md": []byte("# EXAMPLE-1: First\n\nStatus: open\n"),
		}, CommitOptions{Signature: signature, Message: "seed task"}); err != nil {
			t.Fatal(err)
		}
	})

	inspector := NewInspector(repo)
	defer inspector.Close()
	st, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()

	dirInfo, err := os.Lstat(st.Path)
	if err != nil {
		t.Fatal(err)
	}
	now := dirInfo.ModTime()
	cache := ScanCache{now: func() time.Time { return now }}

	// Initial scan inside the racy window reads the directory without caching dirInfo.
	got, err := cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Number != 1 {
		t.Fatalf("racy initial scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 1 || cache.fileReads != 1 || cache.dirInfo != nil {
		t.Fatalf("after racy initial scan: dirReads=%d fileReads=%d dirInfo=%v, want 1/1/nil", cache.dirReads, cache.fileReads, cache.dirInfo)
	}

	// Still at the exact racy boundary (age == RacyStatMargin): must re-read
	// the directory rather than trusting the prior listing.
	now = dirInfo.ModTime().Add(state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 {
		t.Fatalf("boundary scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 2 || cache.fileReads != 2 || cache.dirInfo != nil {
		t.Fatalf("after boundary scan: dirReads=%d fileReads=%d dirInfo=%v, want 2/2/nil", cache.dirReads, cache.fileReads, cache.dirInfo)
	}

	// Backdating mtime updates ctime to now; the guard must check ctime as well.
	beforeChtimes := time.Now()
	past := dirInfo.ModTime().Add(-time.Hour)
	if err := os.Chtimes(st.Path, past, past); err != nil {
		t.Fatal(err)
	}
	now = beforeChtimes
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 {
		t.Fatalf("chtimed scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 3 || cache.dirInfo != nil {
		t.Fatalf("after backdated mtime with fresh ctime: dirReads=%d dirInfo=%v, want 3/nil", cache.dirReads, cache.dirInfo)
	}

	// Once both mtime and ctime are strictly older than capturedAt - RacyStatMargin,
	// one scan caches dirInfo and subsequent scans hit the zero-readdir cache.
	chtimedInfo, err := os.Lstat(st.Path)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 {
		t.Fatalf("settling scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 4 || cache.dirInfo == nil || len(cache.files) != 1 {
		t.Fatalf("after settling scan: dirReads=%d dirInfo=%v cachedFiles=%d, want 4/non-nil/1", cache.dirReads, cache.dirInfo, len(cache.files))
	}
	settledFileReads := cache.fileReads
	for range 4 {
		got, err = cache.ScanSummaries(st)
		if err != nil || len(got) != 1 {
			t.Fatalf("steady scan = (%+v, %v)", got, err)
		}
	}
	if cache.dirReads != 4 || cache.fileReads != settledFileReads {
		t.Fatalf("steady-state counts: dirReads=%d fileReads=%d, want 4/%d", cache.dirReads, cache.fileReads, settledFileReads)
	}

	// Stepping the clock back into the racy window fails closed and re-reads.
	now = beforeChtimes
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 {
		t.Fatalf("backward clock scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 5 || cache.dirInfo != nil {
		t.Fatalf("after backward clock: dirReads=%d dirInfo=%v, want 5/nil", cache.dirReads, cache.dirInfo)
	}

	// Re-settle, then add a new file and poll within its racy window: cache
	// invalidates immediately, does not cache while fresh, then re-settles.
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	if _, err := cache.ScanSummaries(st); err != nil {
		t.Fatal(err)
	}
	if cache.dirReads != 6 || cache.dirInfo == nil {
		t.Fatalf("after re-settling: dirReads=%d dirInfo=%v, want 6/non-nil", cache.dirReads, cache.dirInfo)
	}
	secondPath := filepath.Join(st.Path, "EXAMPLE-2 Second.md")
	if err := os.WriteFile(secondPath, []byte("# EXAMPLE-2: Second\n\nStatus: active\n"), 0600); err != nil {
		t.Fatal(err)
	}
	afterAddInfo, err := os.Lstat(st.Path)
	if err != nil {
		t.Fatal(err)
	}
	now = afterAddInfo.ModTime().Add(state.RacyStatMargin / 2)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 2 || got[1].Number != 2 {
		t.Fatalf("after add (racy) = (%+v, %v)", got, err)
	}
	if cache.dirReads != 7 || cache.dirInfo != nil {
		t.Fatalf("after add (racy): dirReads=%d dirInfo=%v, want 7/nil", cache.dirReads, cache.dirInfo)
	}
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 2 {
		t.Fatalf("second racy poll after add = (%+v, %v)", got, err)
	}
	if cache.dirReads != 8 || cache.dirInfo != nil {
		t.Fatalf("second racy poll after add: dirReads=%d dirInfo=%v, want 8/nil", cache.dirReads, cache.dirInfo)
	}
	now = testutil.SettledAfter(afterAddInfo, state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 2 {
		t.Fatalf("settled poll after add = (%+v, %v)", got, err)
	}
	if cache.dirReads != 9 || cache.dirInfo == nil {
		t.Fatalf("settled poll after add: dirReads=%d dirInfo=%v, want 9/non-nil", cache.dirReads, cache.dirInfo)
	}
	for range 3 {
		got, err = cache.ScanSummaries(st)
		if err != nil || len(got) != 2 {
			t.Fatalf("post-add steady scan = (%+v, %v)", got, err)
		}
	}
	if cache.dirReads != 9 {
		t.Fatalf("post-add steady dirReads=%d, want 9", cache.dirReads)
	}
}

func TestScanCacheFileRacyStatGuard(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	const taskName = "EXAMPLE-1 First.md"
	openContent := []byte("# EXAMPLE-1: First\n\nStatus: open\n")
	doneContent := []byte("# EXAMPLE-1: First\n\nStatus: done\n")
	if len(openContent) != len(doneContent) {
		t.Fatalf("test fixture length mismatch: %d vs %d", len(openContent), len(doneContent))
	}

	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if _, err := session.CommitFiles(map[string][]byte{
			taskName: openContent,
		}, CommitOptions{Signature: signature, Message: "seed task"}); err != nil {
			t.Fatal(err)
		}
	})

	inspector := NewInspector(repo)
	defer inspector.Close()
	st, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()

	firstPath := filepath.Join(st.Path, taskName)
	fileInfo, err := os.Lstat(firstPath)
	if err != nil {
		t.Fatal(err)
	}
	now := fileInfo.ModTime()
	cache := ScanCache{now: func() time.Time { return now }}

	// Initial scan inside the racy window reads the file without caching it.
	got, err := cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "open" {
		t.Fatalf("racy initial scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 1 || cached {
		t.Fatalf("after racy initial scan: fileReads=%d cached=%v, want 1/false", cache.fileReads, cached)
	}

	// Still at the exact racy boundary (age == RacyStatMargin): must re-read
	// the file even when its stat metadata has not changed.
	now = fileInfo.ModTime().Add(state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "open" {
		t.Fatalf("boundary scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 2 || cached {
		t.Fatalf("after boundary scan: fileReads=%d cached=%v, want 2/false", cache.fileReads, cached)
	}

	// Same-size in-place status edit while unsettled is observed immediately
	// and remains uncached until settled.
	if err := os.WriteFile(firstPath, doneContent, 0600); err != nil {
		t.Fatal(err)
	}
	editedInfo, err := os.Lstat(firstPath)
	if err != nil {
		t.Fatal(err)
	}
	if !os.SameFile(fileInfo, editedInfo) || fileInfo.Size() != editedInfo.Size() {
		t.Fatalf("expected same-inode same-size edit: before=%v(%d) after=%v(%d)", fileInfo, fileInfo.Size(), editedInfo, editedInfo.Size())
	}
	now = editedInfo.ModTime()
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "done" {
		t.Fatalf("racy post-edit scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 3 || cached {
		t.Fatalf("after racy post-edit scan: fileReads=%d cached=%v, want 3/false", cache.fileReads, cached)
	}
	now = editedInfo.ModTime().Add(state.RacyStatMargin / 2)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "done" {
		t.Fatalf("second racy post-edit scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 4 || cached {
		t.Fatalf("after second racy post-edit scan: fileReads=%d cached=%v, want 4/false", cache.fileReads, cached)
	}

	// Backdating mtime updates ctime to now; the file guard must check ctime too.
	beforeChtimes := time.Now()
	past := editedInfo.ModTime().Add(-time.Hour)
	if err := os.Chtimes(firstPath, past, past); err != nil {
		t.Fatal(err)
	}
	now = beforeChtimes
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "done" {
		t.Fatalf("chtimed file scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 5 || cached {
		t.Fatalf("after backdated file mtime with fresh ctime: fileReads=%d cached=%v, want 5/false", cache.fileReads, cached)
	}

	// Once both mtime and ctime are strictly older than capturedAt - RacyStatMargin,
	// one scan caches the file entry and subsequent scans reuse it.
	chtimedInfo, err := os.Lstat(firstPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "done" {
		t.Fatalf("settling file scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 6 || !cached {
		t.Fatalf("after settling file scan: fileReads=%d cached=%v, want 6/true", cache.fileReads, cached)
	}
	for range 4 {
		got, err = cache.ScanSummaries(st)
		if err != nil || len(got) != 1 || got[0].Status != "done" {
			t.Fatalf("steady file scan = (%+v, %v)", got, err)
		}
	}
	if cache.fileReads != 6 {
		t.Fatalf("steady-state fileReads=%d, want 6", cache.fileReads)
	}

	// Stepping the clock back into the racy window refuses to reuse the cached
	// entry even though SameVersion matches, re-reads, and evicts the entry.
	now = beforeChtimes
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "done" {
		t.Fatalf("backward clock file scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 7 || cached {
		t.Fatalf("after backward clock file scan: fileReads=%d cached=%v, want 7/false", cache.fileReads, cached)
	}

	// Re-settle, then apply another same-size in-place status edit and poll
	// within its racy window: stale cache entry is evicted immediately, new
	// status is read, remains uncached while racy, and re-settles cleanly.
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "done" {
		t.Fatalf("re-settling file scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 8 || !cached {
		t.Fatalf("after re-settling file scan: fileReads=%d cached=%v, want 8/true", cache.fileReads, cached)
	}
	if err := os.WriteFile(firstPath, openContent, 0600); err != nil {
		t.Fatal(err)
	}
	revertedInfo, err := os.Lstat(firstPath)
	if err != nil {
		t.Fatal(err)
	}
	now = revertedInfo.ModTime().Add(state.RacyStatMargin / 2)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "open" {
		t.Fatalf("racy post-revert scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 9 || cached {
		t.Fatalf("after racy post-revert scan: fileReads=%d cached=%v, want 9/false", cache.fileReads, cached)
	}
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "open" {
		t.Fatalf("second racy post-revert scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 10 || cached {
		t.Fatalf("after second racy post-revert scan: fileReads=%d cached=%v, want 10/false", cache.fileReads, cached)
	}
	now = testutil.SettledAfter(revertedInfo, state.RacyStatMargin)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Status != "open" {
		t.Fatalf("settled post-revert scan = (%+v, %v)", got, err)
	}
	if _, cached := cache.files[taskName]; cache.fileReads != 11 || !cached {
		t.Fatalf("after settled post-revert scan: fileReads=%d cached=%v, want 11/true", cache.fileReads, cached)
	}
	for range 3 {
		got, err = cache.ScanSummaries(st)
		if err != nil || len(got) != 1 || got[0].Status != "open" {
			t.Fatalf("post-revert steady scan = (%+v, %v)", got, err)
		}
	}
	if cache.fileReads != 11 {
		t.Fatalf("post-revert steady fileReads=%d, want 11", cache.fileReads)
	}
}

func TestScanCacheVerifiesOpenedDirectoryInfo(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md": []byte("# EXAMPLE-1: First\n\nStatus: open\n"),
		}, CommitOptions{Signature: signature, Message: "seed task"}); err != nil {
			t.Fatal(err)
		}
	})

	inspector := NewInspector(repo)
	defer inspector.Close()
	st, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()

	// Mutating store.Path between os.Lstat and opening the directory must
	// prevent ScanCache from caching the mismatched os.Lstat FileInfo even
	// when timestamps are outside the racy window. Backdate mtime first so the
	// concurrent file creation always changes mtime even within a coarse clock tick.
	past := time.Now().Add(-time.Hour)
	if err := os.Chtimes(st.Path, past, past); err != nil {
		t.Fatal(err)
	}
	mutated := false
	cache := ScanCache{
		now: func() time.Time { return time.Now().Add(state.RacyStatMargin + time.Hour) },
		beforeReadDir: func() {
			if mutated {
				return
			}
			mutated = true
			second := filepath.Join(st.Path, "EXAMPLE-2 Concurrent.md")
			if err := os.WriteFile(second, []byte("# EXAMPLE-2: Concurrent\n\nStatus: active\n"), 0600); err != nil {
				t.Errorf("write concurrent task: %v", err)
			}
		},
	}

	got, err := cache.ScanSummaries(st)
	if err != nil || len(got) != 2 || got[1].Number != 2 {
		t.Fatalf("concurrent mutation scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 1 || cache.dirInfo != nil {
		t.Fatalf("after Lstat/fstat mismatch: dirReads=%d dirInfo=%v, want 1/nil", cache.dirReads, cache.dirInfo)
	}

	// Next scan with matching Lstat/fstat caches cleanly.
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 2 {
		t.Fatalf("post-mismatch scan = (%+v, %v)", got, err)
	}
	if cache.dirReads != 2 || cache.dirInfo == nil {
		t.Fatalf("after matching scan: dirReads=%d dirInfo=%v, want 2/non-nil", cache.dirReads, cache.dirInfo)
	}

	// Swapping store.Path for a symlink to another directory must never be
	// cached (both on the race transition and on subsequent scans).
	twinDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(twinDir, "EXAMPLE-1 Twin.md"), []byte("# EXAMPLE-1: Twin\n\nStatus: open\n"), 0600); err != nil {
		t.Fatal(err)
	}
	realDir := filepath.Join(t.TempDir(), "real-store")
	if err := os.Mkdir(realDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(realDir, "EXAMPLE-1 Real.md"), []byte("# EXAMPLE-1: Real\n\nStatus: open\n"), 0600); err != nil {
		t.Fatal(err)
	}
	swappedStore := &Store{Prefix: "EXAMPLE", Path: realDir}
	backupDir := realDir + ".moved"
	swapped := false
	symlinkCache := ScanCache{
		now: func() time.Time { return time.Now().Add(state.RacyStatMargin + time.Hour) },
		beforeReadDir: func() {
			if swapped {
				return
			}
			swapped = true
			if err := os.Rename(realDir, backupDir); err != nil {
				t.Errorf("rename realDir: %v", err)
				return
			}
			if err := os.Symlink(twinDir, realDir); err != nil {
				t.Errorf("symlink twinDir: %v", err)
			}
		},
	}
	got, err = symlinkCache.ScanSummaries(swappedStore)
	if err != nil || len(got) != 1 || got[0].Title != "Twin" {
		t.Fatalf("symlink race scan = (%+v, %v)", got, err)
	}
	if symlinkCache.dirReads != 1 || symlinkCache.dirInfo != nil {
		t.Fatalf("after symlink race: dirReads=%d dirInfo=%v, want 1/nil", symlinkCache.dirReads, symlinkCache.dirInfo)
	}
	got, err = symlinkCache.ScanSummaries(swappedStore)
	if err != nil || len(got) != 1 || got[0].Title != "Twin" {
		t.Fatalf("steady symlink scan = (%+v, %v)", got, err)
	}
	if symlinkCache.dirReads != 2 || symlinkCache.dirInfo != nil {
		t.Fatalf("steady symlink must not cache: dirReads=%d dirInfo=%v, want 2/nil", symlinkCache.dirReads, symlinkCache.dirInfo)
	}
}

func TestScanCacheCachesHeadingTitleAndStrictValidation(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	slashTitle := "Move ADRs from docs/adr/ to docs/adrs/"
	fileName := TaskFilename("EXAMPLE-1", slashTitle)
	filePath := filepath.Join(dir, fileName)
	validContent := "# EXAMPLE-1: " + slashTitle + "\n\nStatus: open\n"
	testutil.WriteFile(t, filePath, []byte(validContent))

	st := &Store{Prefix: "EXAMPLE", Path: dir}
	settled := time.Now().Add(state.RacyStatMargin + time.Hour)
	cache := ScanCache{now: func() time.Time { return settled }}

	// First scan reads the file and parses the heading title with '/'.
	got, err := cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Title != slashTitle || got[0].Status != "open" {
		t.Fatalf("first ScanSummaries = (%+v, %v); want title %q", got, err, slashTitle)
	}
	if cache.fileReads != 1 {
		t.Fatalf("first scan fileReads = %d, want 1", cache.fileReads)
	}

	// Second scan reuses cached title and status with zero extra file reads.
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Title != slashTitle || got[0].Status != "open" {
		t.Fatalf("cached ScanSummaries = (%+v, %v); want title %q", got, err, slashTitle)
	}
	if cache.fileReads != 1 {
		t.Fatalf("cached scan fileReads = %d, want 1 (zero extra reads)", cache.fileReads)
	}

	// Mutating the file to break the heading invalidates cache and reports errors.
	for _, tc := range []struct {
		name    string
		content string
		wantErr string
	}{
		{"missing-heading", "Status: open\n", "missing '# EXAMPLE-1: <title>' heading"},
		{"invalid-u2215", "# EXAMPLE-1: Bad\u2215Title\n\nStatus: open\n", "invalid task title"},
		{"mismatch", "# EXAMPLE-1: Different/Title\n\nStatus: open\n", "does not match filename"},
	} {
		// Advance mtime by 2s and shift size to guarantee SameVersion changes.
		testutil.WriteFile(t, filePath, []byte(tc.content))
		settled = settled.Add(time.Minute)
		readsBefore := cache.fileReads
		got, err := cache.ScanSummaries(st)
		if err == nil || !strings.Contains(err.Error(), tc.wantErr) || len(got) != 0 {
			t.Fatalf("%s: ScanSummaries = (%+v, %v); want error containing %q", tc.name, got, err, tc.wantErr)
		}
		if cache.fileReads != readsBefore+1 {
			t.Fatalf("%s: fileReads = %d, want %d", tc.name, cache.fileReads, readsBefore+1)
		}
		// Subsequent scan reuses the cached error with zero extra reads.
		got, err = cache.ScanSummaries(st)
		if err == nil || !strings.Contains(err.Error(), tc.wantErr) || len(got) != 0 {
			t.Fatalf("%s cached: ScanSummaries = (%+v, %v); want error containing %q", tc.name, got, err, tc.wantErr)
		}
		if cache.fileReads != readsBefore+1 {
			t.Fatalf("%s cached: fileReads = %d, want %d", tc.name, cache.fileReads, readsBefore+1)
		}
	}

	// Restoring valid content recovers cleanly.
	testutil.WriteFile(t, filePath, []byte(validContent))
	settled = settled.Add(time.Minute)
	got, err = cache.ScanSummaries(st)
	if err != nil || len(got) != 1 || got[0].Title != slashTitle {
		t.Fatalf("recovered ScanSummaries = (%+v, %v); want title %q", got, err, slashTitle)
	}
}

func TestScanCacheSkeletonParityAndInvalidation(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	// Seed directory with unsorted ticket numbers, dotfiles, and ignored storage
	// directories alongside valid tickets.
	testutil.WriteFile(t, filepath.Join(dir, ".gitignore"), []byte("ignored\n"))
	if err := os.Mkdir(filepath.Join(dir, archiveDirectory), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(filepath.Join(dir, artifactStorage), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(dir, "EXAMPLE-10 Ten.md"), []byte("# EXAMPLE-10: Ten\n\nStatus: active\n"))
	testutil.WriteFile(t, filepath.Join(dir, "EXAMPLE-2 Two.md"), []byte("# EXAMPLE-2: Two\n\nStatus: open\n"))
	testutil.WriteFile(t, filepath.Join(dir, "EXAMPLE-1 One.md"), []byte("# EXAMPLE-1: One\n\nStatus: blocked\n"))

	st := &Store{Prefix: "EXAMPLE", Path: dir}
	now := time.Now().Add(state.RacyStatMargin + time.Hour)
	cache := ScanCache{now: func() time.Time { return now }}

	assertParity := func(label string, s *Store) ([]Task, error) {
		t.Helper()
		want, wantErr := s.ScanSummaries(false)
		got, gotErr := cache.ScanSummaries(s)
		if (gotErr == nil) != (wantErr == nil) || (gotErr != nil && gotErr.Error() != wantErr.Error()) {
			t.Fatalf("%s: error mismatch:\n got  = %v\n want = %v", label, gotErr, wantErr)
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("%s: tasks mismatch:\n got  = %+v\n want = %+v", label, got, want)
		}
		return got, gotErr
	}

	// Initial scan builds and caches the sorted skeleton.
	got, err := assertParity("initial", st)
	if err != nil || len(got) != 3 || got[0].Number != 1 || got[1].Number != 2 || got[2].Number != 10 {
		t.Fatalf("initial = (%+v, %v)", got, err)
	}
	if cache.dirReads != 1 || cache.skeletonBuilds != 1 || cache.fileReads != 3 {
		t.Fatalf("initial counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 1/1/3", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Mutating the returned slice must not affect subsequent cached scans.
	got[0].Title = "mutated"
	for range 3 {
		got, err = assertParity("settled-hit", st)
		if err != nil || got[0].Title != "One" {
			t.Fatalf("settled-hit = (%+v, %v)", got, err)
		}
	}
	if cache.dirReads != 1 || cache.skeletonBuilds != 1 || cache.fileReads != 3 {
		t.Fatalf("steady-state counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 1/1/3", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Add static filename errors (unexpected file, invalid filename title),
	// duplicate ticket files, AND a per-file content error simultaneously.
	// Backdate directory mtime before mutating so SameVersion changes reliably.
	past := time.Now().Add(-time.Hour)
	if err := os.Chtimes(dir, past, past); err != nil {
		t.Fatal(err)
	}
	unexpectedPath := filepath.Join(dir, "unexpected.txt")
	invalidTitlePath := filepath.Join(dir, "EXAMPLE-3 TrailingSpace .md")
	dupAlphaPath := filepath.Join(dir, "EXAMPLE-5 Alpha.md")
	dupBetaPath := filepath.Join(dir, "EXAMPLE-5 Beta.md")
	twoPath := filepath.Join(dir, "EXAMPLE-2 Two.md")
	testutil.WriteFile(t, unexpectedPath, []byte("not a ticket\n"))
	testutil.WriteFile(t, invalidTitlePath, []byte("# EXAMPLE-3: TrailingSpace \n\nStatus: open\n"))
	testutil.WriteFile(t, dupAlphaPath, []byte("# EXAMPLE-5: Alpha\n\nStatus: open\n"))
	testutil.WriteFile(t, dupBetaPath, []byte("# EXAMPLE-5: Beta\n\nStatus: active\n"))
	testutil.WriteFile(t, twoPath, []byte("# EXAMPLE-2: Two\n\nStatus: bogus\n"))
	now = now.Add(time.Minute)

	// Directory miss rebuilds skeleton; untouched settled files (1, 10) are not
	// re-read, duplicate 5 is excluded without reading, and 2 is re-read.
	got, err = assertParity("mixed-errors-miss", st)
	if err == nil {
		t.Fatal("expected errors for invalid/duplicate filenames and bad status")
	}
	for _, wantSub := range []string{
		"unexpected.txt",
		"invalid task title",
		"duplicate EXAMPLE-5",
		"expected exactly one Status:",
	} {
		if !strings.Contains(err.Error(), wantSub) {
			t.Fatalf("mixed errors missing %q:\n%v", wantSub, err)
		}
	}
	if len(got) != 2 || got[0].Number != 1 || got[1].Number != 10 {
		t.Fatalf("mixed errors valid tasks = %+v, want [1, 10]", got)
	}
	if cache.dirReads != 2 || cache.skeletonBuilds != 2 || cache.fileReads != 4 {
		t.Fatalf("after mixed errors miss: dirReads=%d skeletonBuilds=%d fileReads=%d, want 2/2/4", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Repeated settled cache hits reuse both cached skeleton errors and cached
	// file errors without corrupting skeleton.failures across calls.
	for range 3 {
		got, err = assertParity("mixed-errors-hit", st)
		if err == nil || len(got) != 2 {
			t.Fatalf("mixed-errors-hit = (%+v, %v)", got, err)
		}
	}
	if cache.dirReads != 2 || cache.skeletonBuilds != 2 || cache.fileReads != 4 {
		t.Fatalf("mixed-errors-hit counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 2/2/4", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// In-place edit fixes EXAMPLE-2 without invalidating the cached skeleton.
	testutil.WriteFile(t, twoPath, []byte("# EXAMPLE-2: Two\n\nStatus: active\n"))
	now = now.Add(time.Minute)
	got, err = assertParity("in-place-repair", st)
	if err == nil || len(got) != 3 || got[0].Number != 1 || got[1].Number != 2 || got[1].Status != "active" || got[2].Number != 10 {
		t.Fatalf("in-place-repair = (%+v, %v)", got, err)
	}
	if strings.Contains(err.Error(), "expected exactly one Status:") {
		t.Fatalf("repaired status error lingered: %v", err)
	}
	if cache.dirReads != 2 || cache.skeletonBuilds != 2 || cache.fileReads != 5 {
		t.Fatalf("in-place-repair counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 2/2/5", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}
	// Next settled hit returns the static skeleton error directly with zero reads.
	got, err = assertParity("static-error-only-hit", st)
	if err == nil || len(got) != 3 {
		t.Fatalf("static-error-only-hit = (%+v, %v)", got, err)
	}
	if cache.dirReads != 2 || cache.skeletonBuilds != 2 || cache.fileReads != 5 {
		t.Fatalf("static-error-only-hit counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 2/2/5", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Removing the duplicate and invalid filenames invalidates the skeleton,
	// resolves all errors, and reads only newly valid EXAMPLE-5 Alpha.md.
	if err := os.Chtimes(dir, past, past); err != nil {
		t.Fatal(err)
	}
	for _, p := range []string{unexpectedPath, invalidTitlePath, dupBetaPath} {
		if err := os.Remove(p); err != nil {
			t.Fatal(err)
		}
	}
	now = now.Add(time.Minute)
	got, err = assertParity("after-cleanup", st)
	if err != nil || len(got) != 4 || got[0].Number != 1 || got[1].Number != 2 || got[2].Number != 5 || got[3].Number != 10 {
		t.Fatalf("after-cleanup = (%+v, %v)", got, err)
	}
	if cache.dirReads != 3 || cache.skeletonBuilds != 3 || cache.fileReads != 6 {
		t.Fatalf("after-cleanup counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 3/3/6", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Adding a new file invalidates the skeleton and reads only the added file.
	if err := os.Chtimes(dir, past, past); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(dir, "EXAMPLE-4 Four.md"), []byte("# EXAMPLE-4: Four\n\nStatus: done\n"))
	now = now.Add(time.Minute)
	got, err = assertParity("after-addition", st)
	if err != nil || len(got) != 5 || got[2].Number != 4 {
		t.Fatalf("after-addition = (%+v, %v)", got, err)
	}
	if cache.dirReads != 4 || cache.skeletonBuilds != 4 || cache.fileReads != 7 {
		t.Fatalf("after-addition counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 4/4/7", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Deleting a file invalidates the skeleton, prunes cache.files, and does not
	// re-read surviving settled files.
	if err := os.Chtimes(dir, past, past); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(twoPath); err != nil {
		t.Fatal(err)
	}
	now = now.Add(time.Minute)
	got, err = assertParity("after-deletion", st)
	if err != nil || len(got) != 4 || got[0].Number != 1 || got[1].Number != 4 || got[2].Number != 5 || got[3].Number != 10 {
		t.Fatalf("after-deletion = (%+v, %v)", got, err)
	}
	if _, stillCached := cache.files["EXAMPLE-2 Two.md"]; stillCached || len(cache.files) != 4 {
		t.Fatalf("deleted file not pruned from cache.files: stillCached=%v len=%d", stillCached, len(cache.files))
	}
	if cache.dirReads != 5 || cache.skeletonBuilds != 5 || cache.fileReads != 7 {
		t.Fatalf("after-deletion counts: dirReads=%d skeletonBuilds=%d fileReads=%d, want 5/5/7", cache.dirReads, cache.skeletonBuilds, cache.fileReads)
	}

	// Unsettled dirInfo clears both dirInfo and dirSkeleton.
	curDirInfo, err := os.Lstat(dir)
	if err != nil {
		t.Fatal(err)
	}
	now = curDirInfo.ModTime()
	got, err = assertParity("unsettled-invalidation", st)
	if err != nil || len(got) != 4 {
		t.Fatalf("unsettled-invalidation = (%+v, %v)", got, err)
	}
	if cache.dirInfo != nil || len(cache.dirSkeleton.slots) != 0 || len(cache.dirSkeleton.failures) != 0 || cache.dirSkeleton.staticErr != nil {
		t.Fatalf("unsettled scan retained dir cache: dirInfo=%v skeleton=%+v", cache.dirInfo, cache.dirSkeleton)
	}

	// Re-settle, then verify Prefix change clears cached skeleton and files.
	now = testutil.SettledAfter(curDirInfo, state.RacyStatMargin)
	if _, err := assertParity("re-settled", st); err != nil {
		t.Fatal(err)
	}
	if cache.dirInfo == nil || len(cache.dirSkeleton.slots) != 4 {
		t.Fatalf("expected settled skeleton, got dirInfo=%v slots=%d", cache.dirInfo, len(cache.dirSkeleton.slots))
	}
	otherPrefix := &Store{Prefix: "OTHER", Path: dir}
	got, err = assertParity("prefix-change", otherPrefix)
	if err == nil || len(got) != 0 || !strings.Contains(err.Error(), "expected 'OTHER-<positive number> <title>.md'") {
		t.Fatalf("prefix-change = (%+v, %v)", got, err)
	}
	if len(cache.files) != 0 || len(cache.dirSkeleton.slots) != 0 || cache.dirSkeleton.staticErr == nil {
		t.Fatalf("prefix-change did not reset cache cleanly: files=%d slots=%d staticErr=%v", len(cache.files), len(cache.dirSkeleton.slots), cache.dirSkeleton.staticErr)
	}

	// Changing Path clears cached skeleton and files and loads the new directory.
	otherDir := t.TempDir()
	testutil.WriteFile(t, filepath.Join(otherDir, "OTHER-7 Seven.md"), []byte("# OTHER-7: Seven\n\nStatus: open\n"))
	otherPath := &Store{Prefix: "OTHER", Path: otherDir}
	now = time.Now().Add(state.RacyStatMargin + time.Hour)
	got, err = assertParity("path-change", otherPath)
	if err != nil || len(got) != 1 || got[0].Number != 7 {
		t.Fatalf("path-change = (%+v, %v)", got, err)
	}
	if len(cache.dirSkeleton.slots) != 1 || cache.dirSkeleton.staticErr != nil {
		t.Fatalf("path-change skeleton = %+v", cache.dirSkeleton)
	}

	// Directory read failure clears both dirInfo and dirSkeleton.
	missingPath := &Store{Prefix: "OTHER", Path: otherDir}
	if err := os.RemoveAll(otherDir); err != nil {
		t.Fatal(err)
	}
	if _, err := cache.ScanSummaries(missingPath); err == nil {
		t.Fatal("expected error after removing store directory")
	}
	if cache.dirInfo != nil || len(cache.dirSkeleton.slots) != 0 || len(cache.dirSkeleton.failures) != 0 || cache.dirSkeleton.staticErr != nil {
		t.Fatalf("dir read error retained cache: dirInfo=%v skeleton=%+v", cache.dirInfo, cache.dirSkeleton)
	}
}

func TestStoreCacheAdoptStoreHandleOwnership(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
	})

	// Un-adopted store (captureCheckoutIdentity fails): returned directly with
	// borrowed=false and prospective=false, not tracked by storeCache; caller's
	// Close releases the underlying repository handle.
	opened, err := openDetailed(repo)
	if err != nil {
		t.Fatal(err)
	}
	unadoptedOpened := opened
	unadoptedOpened.commonDir = filepath.Join(t.TempDir(), "missing-commondir")
	var cache storeCache
	unadopted := cache.adoptStore(unadoptedOpened)
	if cache.opened != nil || len(cache.retired) != 0 {
		t.Fatalf("un-adopted store mutated cache: opened=%v retired=%d", cache.opened, len(cache.retired))
	}
	if unadopted.borrowed || unadopted.prospective {
		t.Fatalf("un-adopted flags: borrowed=%v prospective=%v, want false/false", unadopted.borrowed, unadopted.prospective)
	}
	if _, err := unadopted.Repository.Head(); err != nil {
		t.Fatalf("un-adopted Head before Close: %v", err)
	}
	unadopted.Close()
	if _, err := unadopted.Repository.Head(); !errors.Is(err, git.ErrClosed) {
		t.Fatalf("un-adopted Head after Close = %v, want git.ErrClosed", err)
	}
	cache.closeStores()

	// Adopted store: returned as borrowed view; Store.Close is a no-op until
	// storeCache.closeStores runs.
	opened2, err := openDetailed(repo)
	if err != nil {
		t.Fatal(err)
	}
	borrowed := cache.adoptStore(opened2)
	if cache.opened == nil || !borrowed.borrowed || borrowed.prospective {
		t.Fatalf("adopted store state: opened=%v borrowed=%v prospective=%v", cache.opened != nil, borrowed.borrowed, borrowed.prospective)
	}
	borrowed.Close()
	if _, err := borrowed.Repository.Head(); err != nil {
		t.Fatalf("borrowed Head after Store.Close = %v, want nil", err)
	}
	cache.closeStores()
	if _, err := borrowed.Repository.Head(); !errors.Is(err, git.ErrClosed) {
		t.Fatalf("borrowed Head after closeStores = %v, want git.ErrClosed", err)
	}

	// Prospective store: Store.Close is a no-op and leaves repo open.
	prospRepo := emptyRepository(t)
	gittest.SeedLocalTasks(t, prospRepo, "")
	prosp, err := Inspect(prospRepo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	if !prosp.Prospective() {
		t.Fatal("expected prospective store")
	}
	prosp.Close()
	if _, err := prospRepo.Head(); err != nil {
		t.Fatalf("prospective repo Head after Store.Close = %v, want nil", err)
	}
}
