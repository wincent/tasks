package store

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func TestFindIndexObstructionMatchesLinearScan(t *testing.T) {
	t.Parallel()
	linear := func(entries []git.IndexEntry, name string) (string, bool) {
		for _, entry := range entries {
			if entry.Path == name || strings.HasPrefix(entry.Path, name+"/") || strings.HasPrefix(name, entry.Path+"/") {
				return entry.Path, true
			}
		}
		return "", false
	}

	rawPaths := []string{
		"EXAMPLE-1 Task.md",
		"EXAMPLE-2 Task.md ",
		"EXAMPLE-2 Task.md!",
		"EXAMPLE-2 Task.md-1",
		"EXAMPLE-2 Task.md.bak",
		"EXAMPLE-2 Task.md/child",
		"EXAMPLE-2 Task.md0",
		"archive",
		"archive-extra/file",
		"archive.bak",
		"archive/0/EXAMPLE-10 Old.md",
		"archive/0/EXAMPLE-11 Conflict.md", // repeated below with stage 2/3
		"archive/0/EXAMPLE-12 Nested.md-copy",
		"archive/0/EXAMPLE-12 Nested.md.orig",
		"archive/0/EXAMPLE-12 Nested.md/a",
		"archive/0/EXAMPLE-12 Nested.md/b",
		"storage/EXAMPLE-1",
		"storage/EXAMPLE-2/report.txt-prev",
		"storage/EXAMPLE-2/report.txt.bak",
		"storage/EXAMPLE-2/report.txt/nested",
		"storage/EXAMPLE-2/report.txt0",
	}
	var entries []git.IndexEntry
	for _, p := range rawPaths {
		if p == "archive/0/EXAMPLE-11 Conflict.md" {
			for stage := 1; stage <= 3; stage++ {
				entries = append(entries, git.IndexEntry{Path: p, Stage: stage})
			}
			continue
		}
		entries = append(entries, git.IndexEntry{Path: p})
	}
	slices.SortFunc(entries, func(a, b git.IndexEntry) int {
		if c := cmp.Compare(a.Path, b.Path); c != 0 {
			return c
		}
		return cmp.Compare(a.Stage, b.Stage)
	})

	queries := []string{
		"EXAMPLE-1 Task.md",
		"EXAMPLE-2 Task.md",
		"EXAMPLE-3 Free.md",
		"archive",
		"archive/0",
		"archive/0/EXAMPLE-10 Old.md",
		"archive/0/EXAMPLE-11 Conflict.md",
		"archive/0/EXAMPLE-12 Nested.md",
		"archive/0/EXAMPLE-13 Free.md",
		"archive/1000/EXAMPLE-1001 Free.md",
		"storage",
		"storage/EXAMPLE-1",
		"storage/EXAMPLE-1/artifact.txt",
		"storage/EXAMPLE-2",
		"storage/EXAMPLE-2/report.txt",
		"storage/EXAMPLE-2/report.txt-other",
		"storage/EXAMPLE-2/other.txt",
		"storage/EXAMPLE-3/file.txt",
		"zzz",
	}

	// Empty index never reports an obstruction.
	for _, query := range queries {
		if got, found := findIndexObstruction(nil, query); found || got != "" {
			t.Fatalf("empty index query %q = (%q, %v), want (\"\", false)", query, got, found)
		}
	}

	// Every query on the populated index must match the linear scan exactly.
	for _, query := range queries {
		wantPath, wantFound := linear(entries, query)
		gotPath, gotFound := findIndexObstruction(entries, query)
		if gotFound != wantFound || gotPath != wantPath {
			t.Fatalf("findIndexObstruction(%q) = (%q, %v), want (%q, %v)", query, gotPath, gotFound, wantPath, wantFound)
		}
	}

	// Verify tricky cases specifically hit the expected branch.
	if got, found := findIndexObstruction(entries, "EXAMPLE-2 Task.md"); !found || got != "EXAMPLE-2 Task.md/child" {
		t.Fatalf("descendant behind '-' and '.' = (%q, %v), want EXAMPLE-2 Task.md/child", got, found)
	}
	if got, found := findIndexObstruction(entries, "storage/EXAMPLE-1/artifact.txt"); !found || got != "storage/EXAMPLE-1" {
		t.Fatalf("ancestor file obstruction = (%q, %v), want storage/EXAMPLE-1", got, found)
	}
	if got, found := findIndexObstruction(entries, "storage/EXAMPLE-2/report.txt"); !found || got != "storage/EXAMPLE-2/report.txt/nested" {
		t.Fatalf("artifact descendant behind '-' and '.' = (%q, %v), want storage/EXAMPLE-2/report.txt/nested", got, found)
	}
}

func TestTicketSnapshotScansEachTouchedDirectoryOnce(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	tasks.Prefix = "EXAMPLE"
	ctx := context.Background()

	// Seed tasks across root, archive/0, archive/1000, and an untouched archive/2000.
	files := map[string][]byte{}
	for i := 1; i <= 15; i++ {
		name := fmt.Sprintf("EXAMPLE-%d Root %d.md", i, i)
		files[name] = []byte(fmt.Sprintf("# EXAMPLE-%d: Root %d\n\nStatus: open\n", i, i))
	}
	for i := 1001; i <= 1010; i++ {
		name := fmt.Sprintf("EXAMPLE-%d Thousand %d.md", i, i)
		files[name] = []byte(fmt.Sprintf("# EXAMPLE-%d: Thousand %d\n\nStatus: open\n", i, i))
	}
	for i := 2001; i <= 2005; i++ {
		name := fmt.Sprintf("EXAMPLE-%d TwoThousand %d.md", i, i)
		files[name] = []byte(fmt.Sprintf("# EXAMPLE-%d: TwoThousand %d\n\nStatus: open\n", i, i))
	}
	if _, err := commitTestFiles(ctx, repo, files, options()); err != nil {
		t.Fatal(err)
	}
	for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}

	// Archive some tickets in buckets 0, 1000, and 2000.
	withSession(t, repo, func(s *Session) {
		if _, err := s.MoveTasks("EXAMPLE", []int{11, 12, 13, 14, 15, 1006, 1007, 1008, 2001, 2002}, true); err != nil {
			t.Fatal(err)
		}
	})

	head, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}
	snap := tasks.TicketSnapshot(head.ID)

	// Read 20 tickets spanning root, archive/0, and archive/1000 (not archive/2000).
	targets := []int{1, 2, 3, 4, 5, 11, 12, 13, 14, 15, 1001, 1002, 1003, 1006, 1007, 1008}
	for _, n := range targets {
		got, err := snap.read("EXAMPLE", n, true, false)
		if err != nil {
			t.Fatalf("snap.read(%d): %v", n, err)
		}
		want, err := tasks.Read(n)
		if err != nil {
			t.Fatalf("tasks.Read(%d): %v", n, err)
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("ticket %d mismatch: got %+v, want %+v", n, got, want)
		}
		rel := tasks.RelativePath(got)
		gotEntry, err := snap.committedEntry(rel)
		if err != nil {
			t.Fatalf("snap.committedEntry(%q): %v", rel, err)
		}
		wantEntry, err := tasks.Repository.Entry(head.ID, rel)
		if err != nil {
			t.Fatalf("Entry(%q): %v", rel, err)
		}
		if gotEntry != wantEntry {
			t.Fatalf("entry %q mismatch: got %+v, want %+v", rel, gotEntry, wantEntry)
		}
	}

	// Only root, archive/0, and archive/1000 should have been scanned once each.
	if snap.workingScans != 3 || snap.committedScans != 3 {
		t.Fatalf("scans = (working=%d, committed=%d), want (3, 3)", snap.workingScans, snap.committedScans)
	}

	// Archived ticket is rejected by readWorking.
	if _, err := snap.readWorking("EXAMPLE", 11); err == nil || !strings.Contains(err.Error(), "is archived") {
		t.Fatalf("readWorking on archived ticket = %v", err)
	}
	// Missing ticket returns ErrTaskNotFound without extra scans for bucket 0.
	if _, err := snap.read("EXAMPLE", 999, true, false); !errors.Is(err, ErrTaskNotFound) {
		t.Fatalf("read missing ticket = %v, want ErrTaskNotFound", err)
	}
	if snap.workingScans != 3 || snap.committedScans != 3 {
		t.Fatalf("scans after cached-bucket misses = (working=%d, committed=%d), want (3, 3)", snap.workingScans, snap.committedScans)
	}

	// Committed-but-deleted ticket is detected by a fresh snapshot.
	deletedPath := filepath.Join(tasks.Path, "EXAMPLE-1 Root 1.md")
	if err := os.Remove(deletedPath); err != nil {
		t.Fatal(err)
	}
	freshSnap := tasks.TicketSnapshot(head.ID)
	if _, err := freshSnap.read("EXAMPLE", 1, true, false); err == nil || !strings.Contains(err.Error(), "missing from the shared checkout") {
		t.Fatalf("expected missing-checkout error, got %v", err)
	}
}

func TestBatchArchiveUnarchiveArtifactsAndPlanSafety(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	tasks.Prefix = "EXAMPLE"
	for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	ctx := context.Background()
	files := map[string][]byte{
		"EXAMPLE-1 First.md":     []byte("# EXAMPLE-1: First\n\nStatus: merged\n"),
		"EXAMPLE-2 Second.md":    []byte("# EXAMPLE-2: Second\n\nStatus: merged\n"),
		"EXAMPLE-3 Third.md":     []byte("# EXAMPLE-3: Third\n\nStatus: merged\n"),
		"EXAMPLE-1001 Bucket.md": []byte("# EXAMPLE-1001: Bucket\n\nStatus: merged\n"),
		"EXAMPLE-1002 Other.md":  []byte("# EXAMPLE-1002: Other\n\nStatus: merged\n"),
	}
	if _, err := commitTestFiles(ctx, repo, files, options()); err != nil {
		t.Fatal(err)
	}

	// Stage a tricky descendant obstruction in the index with a neighboring
	// ".bak" entry sorting between destination and destination+"/".
	blob, err := repo.WriteBlob([]byte("obstruct\n"))
	if err != nil {
		t.Fatal(err)
	}
	neighbor := "archive/0/EXAMPLE-2 Second.md.bak"
	descendant := "archive/0/EXAMPLE-2 Second.md/child"
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: neighbor, ID: blob, Mode: 0100644})
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: descendant, ID: blob, Mode: 0100644})

	withSession(t, repo, func(s *Session) {
		_, err := s.MoveTasks("EXAMPLE", []int{1, 2, 1001}, true)
		if err == nil || !strings.Contains(err.Error(), "obstructed in the task index") || !strings.Contains(err.Error(), descendant) {
			t.Fatalf("expected index obstruction %q, got %v", descendant, err)
		}
	})

	// Removing only the descendant leaves the non-obstructing ".bak" entry;
	// batch archive across buckets 0 and 1000 must now succeed.
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: descendant})

	// Conflicting .gitattributes on destination rejects the whole batch
	// without moving any earlier ticket.
	attrPath := filepath.Join(tasks.Path, ".gitattributes")
	testutil.WriteFile(t, attrPath, []byte("archive/1000/* filter=custom\n"))
	if err := repo.SetLocalConfig("filter.custom.clean", "never-execute"); err != nil {
		t.Fatal(err)
	}
	headBefore, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}
	withSession(t, repo, func(s *Session) {
		_, err := s.MoveTasks("EXAMPLE", []int{1, 2, 1001}, true)
		if err == nil || !strings.Contains(err.Error(), "external filter") {
			t.Fatalf("expected external filter rejection on destination, got %v", err)
		}
	})
	if headAfter, err := tasks.Head(); err != nil || headAfter != headBefore {
		t.Fatalf("rejected batch changed HEAD: %+v vs %+v (%v)", headAfter, headBefore, err)
	}
	if err := os.Remove(attrPath); err != nil {
		t.Fatal(err)
	}

	// Batch archive across buckets 0 and 1000 succeeds.
	withSession(t, repo, func(s *Session) {
		moved, err := s.MoveTasks("EXAMPLE", []int{1, 2, 1001}, true)
		if err != nil {
			t.Fatalf("MoveTasks archive: %v", err)
		}
		if len(moved) != 3 {
			t.Fatalf("moved = %d, want 3", len(moved))
		}
		for _, task := range moved {
			if !task.Archived {
				t.Fatalf("expected %s to be archived", task.ID())
			}
		}
		// Batch unarchive across both buckets restores all 3 tickets.
		restored, err := s.MoveTasks("EXAMPLE", []int{1, 2, 1001}, false)
		if err != nil {
			t.Fatalf("MoveTasks unarchive: %v", err)
		}
		if len(restored) != 3 {
			t.Fatalf("restored = %d, want 3", len(restored))
		}
		for _, task := range restored {
			if task.Archived {
				t.Fatalf("expected %s to be unarchived", task.ID())
			}
		}
	})

	// Multi-artifact CommitArtifacts rejects tricky index obstruction and
	// succeeds once cleared.
	task1, err := tasks.Read(1)
	if err != nil {
		t.Fatal(err)
	}
	artNeighbor := "storage/EXAMPLE-1/report.txt-old"
	artDescendant := "storage/EXAMPLE-1/report.txt/nested"
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: artNeighbor, ID: blob, Mode: 0100644})
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: artDescendant, ID: blob, Mode: 0100644})
	withSession(t, repo, func(s *Session) {
		preview, err := s.Preview("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer preview.Close()
		head, err := preview.Head()
		if err != nil {
			t.Fatal(err)
		}
		err = s.CommitArtifacts(preview, head.ID, task1, map[string][]byte{
			"a.txt":      []byte("a\n"),
			"report.txt": []byte("report\n"),
			"z.txt":      []byte("z\n"),
		})
		if err == nil || !strings.Contains(err.Error(), "obstructed in the task index") || !strings.Contains(err.Error(), artDescendant) {
			t.Fatalf("expected artifact index obstruction %q, got %v", artDescendant, err)
		}
	})
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: artDescendant})
	withSession(t, repo, func(s *Session) {
		preview, err := s.Preview("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer preview.Close()
		head, err := preview.Head()
		if err != nil {
			t.Fatal(err)
		}
		if err := s.CommitArtifacts(preview, head.ID, task1, map[string][]byte{
			"a.txt":      []byte("a\n"),
			"report.txt": []byte("report\n"),
			"z.txt":      []byte("z\n"),
		}); err != nil {
			t.Fatalf("CommitArtifacts: %v", err)
		}
	})

	// PlanArchive + ArchiveTasks batch flow across buckets 0 and 1000.
	head, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}
	candidates, err := tasks.ScanArchiveCandidates(head.ID)
	if err != nil {
		t.Fatal(err)
	}
	plan, err := tasks.PlanArchive(head.ID, candidates, nil)
	if err != nil {
		t.Fatalf("PlanArchive: %v", err)
	}
	if len(plan.tickets) != 5 {
		t.Fatalf("planned %d tickets, want 5", len(plan.tickets))
	}

	// Modifying one ticket between PlanArchive and ArchiveTasks rejects the batch.
	t3Path := filepath.Join(tasks.Path, "EXAMPLE-3 Third.md")
	origT3 := testutil.ReadFile(t, t3Path)
	testutil.WriteFile(t, t3Path, append(origT3, []byte("\nEdited.\n")...))
	withSession(t, repo, func(s *Session) {
		if _, err := s.ArchiveTasks(plan); err == nil || !strings.Contains(err.Error(), "changed since archive selection") {
			t.Fatalf("expected changed-ticket rejection, got %v", err)
		}
	})
	testutil.WriteFile(t, t3Path, origT3)

	// With unmodified files, ArchiveTasks archives all 5 tickets in one commit.
	withSession(t, repo, func(s *Session) {
		archived, err := s.ArchiveTasks(plan)
		if err != nil {
			t.Fatalf("ArchiveTasks: %v", err)
		}
		if len(archived) != 5 {
			t.Fatalf("archived = %d, want 5", len(archived))
		}
		for _, task := range archived {
			if !task.Archived {
				t.Fatalf("expected %s to be archived", task.ID())
			}
		}
	})
}

func TestProspectiveBatchArchiveAndPlan(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	initial := gittest.SeedLocalTasks(t, repo, "")
	var edits []git.TreeEdit
	for _, item := range []struct{ name, body string }{
		{"EXAMPLE-1 One.md", "# EXAMPLE-1: One\n\nStatus: merged\n"},
		{"EXAMPLE-2 Two.md", "# EXAMPLE-2: Two\n\nStatus: merged\n"},
		{"EXAMPLE-1001 Three.md", "# EXAMPLE-1001: Three\n\nStatus: merged\n"},
	} {
		blob, err := repo.WriteBlob([]byte(item.body))
		if err != nil {
			t.Fatal(err)
		}
		edits = append(edits, git.TreeEdit{Path: item.name, ID: blob, Mode: 0100644})
	}
	tree, err := repo.EditTree(initial, edits)
	if err != nil {
		t.Fatal(err)
	}
	seeded, err := repo.WriteCommit(tree, []git.ID{initial}, signature, signature, "seed tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, seeded, initial)

	// Prospective PlanArchive followed by prospective ArchiveTasks bootstraps
	// and archives all 3 tickets across two buckets in one commit.
	inspected, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer inspected.Close()
	if !inspected.Prospective() {
		t.Fatal("expected prospective store before bootstrap")
	}
	head, err := inspected.Head()
	if err != nil {
		t.Fatal(err)
	}
	candidates, err := inspected.ScanArchiveCandidates(head.ID)
	if err != nil {
		t.Fatal(err)
	}
	plan, err := inspected.PlanArchive(head.ID, candidates, nil)
	if err != nil {
		t.Fatalf("prospective PlanArchive: %v", err)
	}
	withSession(t, repo, func(s *Session) {
		archived, err := s.ArchiveTasks(plan)
		if err != nil {
			t.Fatalf("prospective ArchiveTasks: %v", err)
		}
		if len(archived) != 3 {
			t.Fatalf("archived = %d, want 3", len(archived))
		}
	})
}

func TestArchiveMovesTreeEditsReusesSnapshotAndFallback(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	tasks.Prefix = "EXAMPLE"
	for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	ctx := context.Background()
	files := map[string][]byte{
		"EXAMPLE-1 First.md":     []byte("# EXAMPLE-1: First\n\nStatus: merged\n"),
		"EXAMPLE-2 Second.md":    []byte("# EXAMPLE-2: Second\n\nStatus: merged\n"),
		"EXAMPLE-1001 Bucket.md": []byte("# EXAMPLE-1001: Bucket\n\nStatus: merged\n"),
	}
	if _, err := commitTestFiles(ctx, repo, files, options()); err != nil {
		t.Fatal(err)
	}
	withSession(t, repo, func(s *Session) {
		if _, err := s.MoveTasks("EXAMPLE", []int{1001}, true); err != nil {
			t.Fatal(err)
		}
	})

	head, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}
	snap := tasks.TicketSnapshot(head.ID)
	for _, n := range []int{1, 2, 1001} {
		if _, err := snap.read("EXAMPLE", n, true, false); err != nil {
			t.Fatalf("snap.read(%d): %v", n, err)
		}
	}
	committedBefore := snap.committedScans
	workingBefore := snap.workingScans

	moves := []archiveMove{
		{prefix: "EXAMPLE", number: 1, source: "EXAMPLE-1 First.md", destination: "archive/0/EXAMPLE-1 First.md"},
		{prefix: "EXAMPLE", number: 2, source: "EXAMPLE-2 Second.md", destination: "archive/0/EXAMPLE-2 Second.md"},
		{prefix: "EXAMPLE", number: 1001, source: "archive/1000/EXAMPLE-1001 Bucket.md", destination: "EXAMPLE-1001 Bucket.md"},
	}
	data := [][]byte{
		files["EXAMPLE-1 First.md"],
		files["EXAMPLE-2 Second.md"],
		files["EXAMPLE-1001 Bucket.md"],
	}

	gotSnap, err := archiveMovesTreeEdits(tasks.Repository, head.ID, snap, moves, data)
	if err != nil {
		t.Fatalf("archiveMovesTreeEdits(snap): %v", err)
	}
	if snap.committedScans != committedBefore || snap.workingScans != workingBefore {
		t.Fatalf("archiveMovesTreeEdits performed extra snapshot scans: got (%d, %d), want (%d, %d)",
			snap.workingScans, snap.committedScans, workingBefore, committedBefore)
	}

	gotFallback, err := archiveMovesTreeEdits(tasks.Repository, head.ID, nil, moves, data)
	if err != nil {
		t.Fatalf("archiveMovesTreeEdits(nil): %v", err)
	}
	if !reflect.DeepEqual(gotSnap, gotFallback) {
		t.Fatalf("snapshot edits %+v != fallback edits %+v", gotSnap, gotFallback)
	}
	if len(gotSnap) != 2*len(moves) {
		t.Fatalf("len(edits) = %d, want %d", len(gotSnap), 2*len(moves))
	}
	for i, move := range moves {
		wantEntry, err := tasks.Repository.Entry(head.ID, move.source)
		if err != nil {
			t.Fatalf("Entry(%q): %v", move.source, err)
		}
		if gotSnap[2*i] != (git.TreeEdit{Path: move.source}) {
			t.Fatalf("delete edit %d = %+v, want delete %q", i, gotSnap[2*i], move.source)
		}
		wantAdd := git.TreeEdit{Path: move.destination, ID: wantEntry.ID, Mode: wantEntry.Mode}
		if gotSnap[2*i+1] != wantAdd {
			t.Fatalf("add edit %d = %+v, want %+v", i, gotSnap[2*i+1], wantAdd)
		}
	}
}
