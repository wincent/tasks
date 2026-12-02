package cli

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestArchiveRoundTrip(t *testing.T) {
	t.Parallel()
	for _, tt := range []struct {
		number, bucket int
		prospective    bool
	}{
		{999, 0, false}, {42017, 42000, true},
	} {
		t.Run(fmt.Sprint(tt.number), func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			metadata := filepath.Join(root, "tasks")
			name := fmt.Sprintf("EXAMPLE-%d Task [literal].md", tt.number)
			id := store.Prefix("EXAMPLE").ID(tt.number)
			archived := filepath.Join("archive", fmt.Sprint(tt.bucket), name)
			artifact := filepath.Join("storage", id, "report.txt")
			original := "# " + id + ": Task [literal]\n\nStatus: closed\n\nExact bytes, no final newline"
			run(t, root, "create", "Working task", "--body", "Visible")
			testutil.WriteFile(t, filepath.Join(metadata, name), []byte(original))
			if err := os.Chmod(filepath.Join(metadata, name), 0755); err != nil {
				t.Fatal(err)
			}
			commitFixtureFiles(t, metadata, "seed ticket", name)

			testutil.WriteFile(t, filepath.Join(root, "report.txt"), []byte("artifact bytes\n"))
			run(t, root, "store", id, "report.txt")
			before := fixtureRevision(t, repo, store.Branch)
			if tt.prospective {
				fixtureRemoveWorktree(t, repo, metadata)
			}

			run(t, root, "archive", strings.ToLower(id))
			archivedHead := fixtureRevision(t, repo, store.Branch)
			assertTicketMove(t, repo, before, name, archived)
			if got := string(testutil.ReadFile(t, filepath.Join(metadata, archived))); got != original {
				t.Fatalf("changed ticket bytes: %q", got)
			}
			fails(t, root, "already archived", "archive", id)
			if tt.prospective {
				fixtureRemoveWorktree(t, repo, metadata)
			}

			for _, args := range [][]string{{"list"}, {"list", "all"}, nil, {"search", "literal"}, {"show"}} {
				if got := run(t, root, args...); strings.Contains(got, id) || strings.Contains(got, "Exact bytes") {
					t.Fatalf("archived task leaked into %v: %s", args, got)
				}
			}
			if got := run(t, root, "show"); !strings.Contains(got, "Working task") {
				t.Fatal(got)
			}
			if got := run(t, root, "show", id); !strings.Contains(got, id+" is archived") || !strings.HasSuffix(got, original) {
				t.Fatal(got)
			}
			out, diagnostic, err := invoke(root, "", "show", fmt.Sprint(tt.number), "--raw")
			if err != nil || out != original || !strings.Contains(diagnostic, id+" is archived") {
				t.Fatalf("raw show: %q %q %v", out, diagnostic, err)
			}
			if got := run(t, root, "list", "closed", "--include-archived"); !strings.Contains(got, id+"\tclosed\tTask [literal] (archived)") {
				t.Fatal(got)
			}
			if got := run(t, root, "list", "--include-archived"); strings.Contains(got, id) {
				t.Fatalf("include-archived bypassed the default status filter: %s", got)
			}
			var rows []struct {
				Number   int
				Archived *bool // Require the field on both kinds of record.
			}
			out = run(t, root, "list", "all", "--include-archived", "--json")
			if err := json.Unmarshal([]byte(out), &rows); err != nil || len(rows) != 2 || rows[0].Number != 1 || rows[0].Archived == nil || *rows[0].Archived || rows[1].Number != tt.number || rows[1].Archived == nil || !*rows[1].Archived {
				t.Fatalf("unexpected listing: %s (%v)", out, err)
			}
			if got := run(t, root, "store", id); strings.TrimSpace(got) != filepath.Join("tasks", artifact) {
				t.Fatal(got)
			}
			for _, args := range [][]string{{"run", id}, {"edit", id}, {"edit", id, "--title", "Renamed"}, {"edit", id, "--body", "no"}, {"merge", id}, {"close", id, "--body", "no"}, {"comment", id, "--body", "no"}, {"store", id, "report.txt"}} {
				fails(t, root, id+" is archived; run 'tasks unarchive "+id+"' first", args...)
			}
			if tt.prospective {
				if _, err := os.Lstat(metadata); !os.IsNotExist(err) {
					t.Fatalf("queries or rejected mutations created checkout: %v", err)
				}
			}

			run(t, root, "unarchive", fmt.Sprint(tt.number))
			assertTicketMove(t, repo, archivedHead, archived, name)
			fails(t, root, "is not archived", "unarchive", id)
			if got := run(t, root, "show", id); got != original {
				t.Fatalf("changed ticket: %q", got)
			}
			if got := string(testutil.ReadFile(t, filepath.Join(metadata, artifact))); got != "artifact bytes\n" {
				t.Fatalf("changed artifact: %q", got)
			}
			assertFixtureClean(t, metadata)
		})
	}
}

func TestArchiveMultipleTasks(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	var paths, archived, originals []string
	for _, title := range []string{"First", "Second", "Third"} {
		path := strings.TrimSpace(run(t, root, "create", title, "--body", "Original"))
		paths = append(paths, path)
		archived = append(archived, filepath.Join(root, "tasks", "archive", "0", filepath.Base(path)))
		originals = append(originals, string(testutil.ReadFile(t, path)))
	}
	metadata := filepath.Join(root, "tasks")
	before := fixtureRevision(t, repo, store.Branch)
	want := strings.Join([]string{archived[2], archived[1], archived[0]}, "\n") + "\n"
	if got := run(t, root, "archive", "3", "example-2", "1"); got != want {
		t.Fatalf("archive output = %q, want %q", got, want)
	}
	archivedHead := fixtureRevision(t, repo, store.Branch)
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != before {
		t.Fatalf("archive should write one commit on %s, got parent %s", before, got)
	}
	assertFixtureClean(t, metadata)
	for i, path := range archived {
		if got, want := string(testutil.ReadFile(t, path)), originals[i]; got != want {
			t.Fatalf("archive changed ticket contents: %q, want %q", got, want)
		}
	}

	want = strings.Join([]string{paths[1], paths[0], paths[2]}, "\n") + "\n"
	if got := run(t, root, "unarchive", "2", "EXAMPLE-1", "3"); got != want {
		t.Fatalf("unarchive output = %q, want %q", got, want)
	}
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != archivedHead {
		t.Fatalf("unarchive should write one commit on %s, got parent %s", archivedHead, got)
	}
	if fixtureRootTree(t, repo, before) != fixtureRootTree(t, repo, fixtureRevision(t, repo, store.Branch)) {
		t.Fatalf("round trip changed the tasks tree")
	}
	assertFixtureClean(t, metadata)
}

func TestArchiveBatchRejectsInvalidSelections(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "First", "--body", "Original")
	run(t, root, "create", "Second", "--body", "Original")
	metadata := filepath.Join(root, "tasks")
	assertUnchanged := func(before git.ID) {
		t.Helper()
		if got := fixtureRevision(t, repo, store.Branch); got != before {
			t.Fatalf("rejected batch changed tasks ref: %s, want %s", got, before)
		}
		assertFixtureClean(t, metadata)
	}
	before := fixtureRevision(t, repo, store.Branch)
	fails(t, root, "unexpected task prefix WRONG", "archive", "1", "WRONG-2")
	fails(t, root, "positive ticket number", "archive", "1", "0")
	fails(t, root, "duplicate task number: EXAMPLE-1", "archive", "1", "example-1")
	fails(t, root, "EXAMPLE-3 task in the shared store; found 0", "archive", "1", "3")
	fails(t, root, "mutually exclusive", "archive", "1", "2", "--query", "status:open")

	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 2)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { lock.Close() })
	fails(t, root, "EXAMPLE-2 already has a running agent or task operation", "archive", "1", "2")
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	assertUnchanged(before)

	// This also checks that the failed batch released the first task's lock.
	run(t, root, "archive", "1")
	before = fixtureRevision(t, repo, store.Branch)
	fails(t, root, "EXAMPLE-1 is already archived", "archive", "2", "1")
	fails(t, root, "EXAMPLE-2 is not archived", "unarchive", "1", "2")
	fails(t, root, "unexpected task prefix WRONG", "unarchive", "1", "WRONG-2")
	fails(t, root, "duplicate task number: EXAMPLE-1", "unarchive", "1", "example-1")
	assertUnchanged(before)
}

func assertTicketMove(t *testing.T, repo *git.Repository, previous git.ID, from, to string) {
	t.Helper()
	after := fixtureRevision(t, repo, store.Branch)
	if got := fixtureParents(t, repo, store.Branch); !slices.Equal(got, []git.ID{previous}) {
		t.Fatalf("expected one metadata commit on %s, got parents %v", previous, got)
	}
	fromEntry, ok := fixtureEntry(t, repo, previous.String(), from)
	if !ok {
		t.Fatalf("missing source ticket %s in %s", from, previous)
	}
	if fromEntry.Mode != 0100755 {
		t.Fatalf("source ticket mode = %o, want 100755", fromEntry.Mode)
	}
	wantTree, err := repo.EditTree(previous, []git.TreeEdit{
		{Path: from},
		{Path: to, ID: fromEntry.ID, Mode: fromEntry.Mode},
	})
	if err != nil {
		t.Fatal(err)
	}
	if gotTree := fixtureRootTree(t, repo, after); gotTree != wantTree {
		t.Fatalf("commit changed more than the ticket move %s -> %s: got tree %s, want %s", from, to, gotTree, wantTree)
	}
}

func TestArchiveRejectsInvalidMovesAndPreservesLocalChanges(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Target", "--body", "Original"))
	metadata := filepath.Dir(path)
	original := testutil.ReadFile(t, path)
	before := fixtureRevision(t, repo, store.Branch)
	tasksRepo := openFixtureRepo(t, metadata)
	for _, action := range []string{"archive", "unarchive"} {
		fails(t, root, "expects at least 1 positional", action)
		fails(t, root, "positive ticket number", action, "0")
		fails(t, root, "positive ticket number", action, "-1")
		fails(t, root, "prefix", action, "WRONG-1")
	}
	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	fails(t, root, "running agent or task operation", "archive", "1")
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, path, []byte("unsaved edit"))
	fails(t, root, "manual changes", "archive", "1")
	gittest.StageFiles(t, tasksRepo, filepath.Base(path))
	fails(t, root, "manual changes", "archive", "1")
	gittest.RestoreFile(t, tasksRepo, filepath.Base(path))
	bucket := filepath.Join(metadata, "archive", "0")
	if err := os.MkdirAll(bucket, 0755); err != nil {
		t.Fatal(err)
	}
	remove := func(path string) {
		t.Helper()
		if err := os.Remove(path); err != nil {
			t.Fatal(err)
		}
	}
	collision := filepath.Join(bucket, filepath.Base(path))
	testutil.WriteFile(t, collision, []byte("collision"))
	fails(t, root, "found 2", "archive", "1")
	if got := string(testutil.ReadFile(t, collision)); got != "collision" {
		t.Fatal(got)
	}
	remove(collision)
	duplicate := filepath.Join(bucket, "EXAMPLE-1 Different title.md")
	testutil.WriteFile(t, duplicate, []byte("duplicate"))
	fails(t, root, "found 2", "archive", "1")
	gittest.StageFiles(t, tasksRepo, filepath.Join("archive", "0", filepath.Base(duplicate)))
	remove(duplicate)
	fails(t, root, "duplicate path in the task index", "archive", "1")
	gittest.UnstageFile(t, tasksRepo, filepath.Join("archive", "0", filepath.Base(duplicate)))
	remove(bucket)
	outside := t.TempDir()
	if err := os.Symlink(outside, bucket); err != nil {
		t.Fatal(err)
	}
	fails(t, root, "archive directory is obstructed", "archive", "1")
	remove(bucket)
	if got := fixtureRevision(t, repo, store.Branch); got != before || string(testutil.ReadFile(t, path)) != string(original) {
		t.Fatal("rejected archive changed the ticket or metadata ref")
	}

	unrelated := filepath.Join(metadata, "unrelated")
	testutil.WriteFile(t, unrelated, []byte("staged"))
	gittest.StageFiles(t, tasksRepo, "unrelated")
	testutil.WriteFile(t, unrelated, []byte("unstaged"))
	staged, ok := fixtureIndexEntry(t, tasksRepo, "unrelated")
	if !ok {
		t.Fatal("missing staged unrelated index entry")
	}
	assertUnrelated := func() {
		t.Helper()
		gotIndex, ok := fixtureIndexEntry(t, tasksRepo, "unrelated")
		_, inHead := fixtureEntry(t, tasksRepo, "HEAD", "unrelated")
		if !ok || gotIndex != staged || string(testutil.ReadFile(t, unrelated)) != "unstaged" || inHead {
			t.Fatal("move disturbed unrelated staged or unstaged changes")
		}
	}
	run(t, root, "archive", "1")
	assertUnrelated()
	testutil.WriteFile(t, path, []byte("restore collision"))
	fails(t, root, "found 2", "unarchive", "1")
	if got := string(testutil.ReadFile(t, path)); got != "restore collision" {
		t.Fatal(got)
	}
	remove(path)
	run(t, root, "unarchive", "1")
	assertUnrelated()
}

func TestArchivedNumbersAreNotReused(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	initial, err := repo.Reference(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	const path = "archive/1000/EXAMPLE-1000 Archived.md"
	blob, err := repo.WriteBlob([]byte("Status: done\n"))
	if err != nil {
		t.Fatal(err)
	}
	who, err := repo.CommitterSignature()
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.EditTree(initial.ID, []git.TreeEdit{{Path: path, ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	onlyArchived, err := repo.WriteCommit(tree, []git.ID{initial.ID}, who, who, "import archived record\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, store.Branch, onlyArchived, initial.ID)
	t.Run("deleted archival record still reserves its number", func(t *testing.T) {
		empty, err := repo.EditTree(onlyArchived, []git.TreeEdit{{Path: path}})
		if err != nil {
			t.Fatal(err)
		}
		id, err := repo.WriteCommit(empty, []git.ID{onlyArchived}, who, who, "delete archived record\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, store.Branch, id, onlyArchived)
		if got := run(t, root, "create", "Next", "--body", "body"); !strings.Contains(got, "EXAMPLE-1001 Next.md") {
			t.Fatal(got)
		}
	})
}

func TestCleanupArchivedTaskUsesRecordedTopic(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Topic task", "--topic", "delivery", "--body", "Only on the topic")
	worktree := filepath.Join(filepath.Dir(root), "topic-task")
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
	tip := commitImplementation(t, worktree, "only-on-topic.txt", "not in main\n")
	gittest.PublishRef(t, repo, "refs/heads/delivery", tip, git.ID{})
	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	session := filepath.Join(directory, "saved.jsonl")
	testutil.WriteFile(t, session, []byte("saved session\n"))
	if err := writeTaskSession(directory, 1, taskSession{Worktree: worktree, Branch: "refs/heads/task/example-1", SessionFile: session}); err != nil {
		t.Fatal(err)
	}
	claim := testutil.ReadFile(t, taskSessionPath(directory, 1))
	run(t, root, "archive", "1")
	if got := fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD"); got != tip || string(testutil.ReadFile(t, taskSessionPath(directory, 1))) != string(claim) || string(testutil.ReadFile(t, session)) != "saved session\n" {
		t.Fatal("archive disturbed implementation worktree, branch, or saved session")
	}
	metadata := filepath.Join(root, "tasks")
	fixtureRemoveWorktree(t, repo, metadata)
	if got := run(t, root, "cleanup", "EXAMPLE-1"); !strings.Contains(got, "Would remove branch task/example-1") {
		t.Fatal(got)
	}
	if got := run(t, root, "cleanup", "--apply"); !strings.Contains(got, "Removed branch task/example-1") {
		t.Fatal(got)
	}
	if _, err := os.Stat(worktree); !os.IsNotExist(err) {
		t.Fatalf("cleanup left checkout: %v", err)
	}
	if _, err := os.Stat(metadata); !os.IsNotExist(err) {
		t.Fatalf("cleanup created metadata worktree: %v", err)
	}
	if got := run(t, root, "show", "1"); !strings.Contains(got, "Topic: delivery") {
		t.Fatal(got)
	}
}
