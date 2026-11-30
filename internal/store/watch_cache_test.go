package store

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
)

func TestInspectorRefWitnessCacheAndInvalidation(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	seedLocalTasks(t, repo)

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()
	})

	inspector := NewInspector(repo)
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
	runStoreGit(t, tasksPath, "pack-refs", "--all")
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
	publish(t, repo, "refs/heads/main", tasksRef.ID, mainRef.ID)
	if _, err := inspector.Inspect("EXAMPLE"); err == nil || !strings.Contains(err.Error(), "shares implementation history") {
		t.Fatalf("expected shared history error, got %v", err)
	}
	// Restore main and verify detached HEAD is caught immediately.
	publish(t, repo, "refs/heads/main", mainRef.ID, tasksRef.ID)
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
	runStoreGit(t, tasksPath, "checkout", "--detach", "HEAD")
	if _, err := inspector.Inspect("EXAMPLE"); err == nil || !strings.Contains(err.Error(), "committed tasks branch") {
		t.Fatalf("expected detached tasks error, got %v", err)
	}
}

func TestScanCacheSummariesAndInvalidation(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	seedLocalTasks(t, repo)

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

	var cache ScanCache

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
	if cache.dirReads != 1 || cache.fileReads != 2 {
		t.Fatalf("initial counts: dirReads=%d fileReads=%d, want 1/2", cache.dirReads, cache.fileReads)
	}

	// Unchanged rescan performs zero directory or file reads.
	for range 4 {
		got, err = cache.ScanSummaries(st)
		if err != nil || len(got) != 2 {
			t.Fatalf("cached rescan = (%+v, %v)", got, err)
		}
	}
	if cache.dirReads != 1 || cache.fileReads != 2 {
		t.Fatalf("steady-state counts: dirReads=%d fileReads=%d, want 1/2", cache.dirReads, cache.fileReads)
	}

	// In-place edit of one file re-reads only that file (not the directory or
	// the untouched task).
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
	if cache.dirReads != 1 || cache.fileReads != 3 {
		t.Fatalf("after in-place edit: dirReads=%d fileReads=%d, want 1/3", cache.dirReads, cache.fileReads)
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
	seedLocalTasks(t, prospRepo)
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
	publish(t, prospRepo, Branch, tip, ref.ID)
	prosp2, err := Inspect(prospRepo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	p3, err := prospCache.ScanSummaries(prosp2)
	if err != nil || len(p3) != 1 || p3[0].Number != 1 {
		t.Fatalf("prospective updated = (%+v, %v)", p3, err)
	}
}
