package store

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func TestRecordedTopicsReadsOnlyDirtyWorkingFiles(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	if err := repo.SetLocalConfig("user.name", signature.Name); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.email", signature.Email); err != nil {
		t.Fatal(err)
	}
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()

		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md":  []byte("# EXAMPLE-1: First\n\nStatus: open\nTopic: topic-one\n\n## Description\n\nOne.\n"),
			"EXAMPLE-2 Second.md": []byte("# EXAMPLE-2: Second\n\nStatus: open\n\n## Description\n\nTwo.\n"),
			"EXAMPLE-3 Third.md":  []byte("# EXAMPLE-3: Third\n\nStatus: open\nTopic: topic-three\n\n## Description\n\nThree.\n"),
		}, CommitOptions{Signature: signature, Message: "add initial tasks"}); err != nil {
			t.Fatal(err)
		}
		if _, err := session.MoveTasks("EXAMPLE", []int{3}, true); err != nil {
			t.Fatal(err)
		}
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	// Clean checkout: workingTopics performs zero filesystem ticket reads,
	// while RecordedTopics returns both active and archived committed topics.
	working, reads, err := tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 0 || len(working) != 0 {
		t.Fatalf("clean workingTopics = %v (reads=%d), want empty (reads=0)", working, reads)
	}
	got, err := tasks.RecordedTopics()
	if err != nil {
		t.Fatal(err)
	}
	want := map[string]string{
		"topic-one":   "EXAMPLE-1",
		"topic-three": "EXAMPLE-3",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("clean RecordedTopics = %v, want %v", got, want)
	}

	// Modify one active ticket on disk: only that single dirty file is read,
	// and RecordedTopics retains both the committed and working topics.
	firstPath := filepath.Join(tasksPath, "EXAMPLE-1 First.md")
	firstOrig := testutil.ReadFile(t, firstPath)
	testutil.WriteFile(t, firstPath, []byte(strings.Replace(string(firstOrig), "Topic: topic-one", "Topic: topic-dirty", 1)))

	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 {
		t.Fatalf("dirty workingTopics reads = %d, want 1", reads)
	}
	if !reflect.DeepEqual(working, map[string]string{"topic-dirty": "EXAMPLE-1"}) {
		t.Fatalf("dirty workingTopics = %v", working)
	}
	got, err = tasks.RecordedTopics()
	if err != nil {
		t.Fatal(err)
	}
	wantWithDirty := map[string]string{
		"topic-one":   "EXAMPLE-1",
		"topic-dirty": "EXAMPLE-1",
		"topic-three": "EXAMPLE-3",
	}
	if !reflect.DeepEqual(got, wantWithDirty) {
		t.Fatalf("dirty RecordedTopics = %v, want %v", got, wantWithDirty)
	}

	// Stage the change: IndexModified is still read from the working tree.
	gittest.StageFiles(t, tasks.Repository, "EXAMPLE-1 First.md")
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-dirty"] != "EXAMPLE-1" {
		t.Fatalf("staged workingTopics = %v (reads=%d)", working, reads)
	}
	gittest.ResetIndexEntry(t, tasks.Repository, "EXAMPLE-1 First.md")
	testutil.WriteFile(t, firstPath, firstOrig)

	// Untracked root, untracked archived, and gitignored ticket files are all read.
	untrackedRoot := filepath.Join(tasksPath, "EXAMPLE-4 Untracked.md")
	untrackedArchived := filepath.Join(tasksPath, "archive", "0", "OLD-5 Archived.md")
	ignoredPath := filepath.Join(tasksPath, "EXAMPLE-6 Ignored.md")
	gitignorePath := filepath.Join(tasksPath, ".gitignore")
	testutil.WriteFile(t, gitignorePath, []byte("EXAMPLE-6 Ignored.md\n"))
	testutil.WriteFile(t, untrackedRoot, []byte("# EXAMPLE-4: Untracked\n\nStatus: open\nTopic: topic-untracked\n"))
	testutil.WriteFile(t, untrackedArchived, []byte("# OLD-5: Archived\n\nStatus: open\nTopic: topic-archived-untracked\n"))
	testutil.WriteFile(t, ignoredPath, []byte("# EXAMPLE-6: Ignored\n\nStatus: open\nTopic: topic-ignored\n"))

	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 3 {
		t.Fatalf("untracked/ignored workingTopics reads = %d, want 3", reads)
	}
	wantUntracked := map[string]string{
		"topic-untracked":          "EXAMPLE-4",
		"topic-archived-untracked": "OLD-5",
		"topic-ignored":            "EXAMPLE-6",
	}
	if !reflect.DeepEqual(working, wantUntracked) {
		t.Fatalf("untracked/ignored workingTopics = %v, want %v", working, wantUntracked)
	}
	for _, p := range []string{untrackedRoot, untrackedArchived, ignoredPath, gitignorePath} {
		if err := os.Remove(p); err != nil {
			t.Fatal(err)
		}
	}

	// Deleted working-tree ticket (unstaged and staged) does not error and
	// preserves the committed topic.
	if err := os.Remove(firstPath); err != nil {
		t.Fatal(err)
	}
	got, err = tasks.RecordedTopics()
	if err != nil {
		t.Fatalf("RecordedTopics after unstaged delete: %v", err)
	}
	if got["topic-one"] != "EXAMPLE-1" {
		t.Fatalf("lost committed topic after unstaged delete: %v", got)
	}
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: "EXAMPLE-1 First.md"})
	got, err = tasks.RecordedTopics()
	if err != nil {
		t.Fatalf("RecordedTopics after staged delete: %v", err)
	}
	if got["topic-one"] != "EXAMPLE-1" {
		t.Fatalf("lost committed topic after staged delete: %v", got)
	}
	gittest.ResetIndexEntry(t, tasks.Repository, "EXAMPLE-1 First.md")
	testutil.WriteFile(t, firstPath, firstOrig)

	// Staged deletion with modified working copy (`git rm --cached`) reads the disk copy.
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: "EXAMPLE-1 First.md"})
	testutil.WriteFile(t, firstPath, []byte(strings.Replace(string(firstOrig), "Topic: topic-one", "Topic: topic-cached-rm", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-cached-rm"] != "EXAMPLE-1" {
		t.Fatalf("git rm --cached workingTopics = %v (reads=%d)", working, reads)
	}
	gittest.ResetIndexEntry(t, tasks.Repository, "EXAMPLE-1 First.md")
	testutil.WriteFile(t, firstPath, firstOrig)

	// assume-unchanged and skip-worktree ticket edits are still inspected on disk.
	secondPath := filepath.Join(tasksPath, "EXAMPLE-2 Second.md")
	secondOrig := testutil.ReadFile(t, secondPath)
	gittest.SetAssumeValid(t, tasks.Repository, "EXAMPLE-2 Second.md", true)
	testutil.WriteFile(t, secondPath, []byte(strings.Replace(string(secondOrig), "Status: open\n", "Status: open\nTopic: topic-assume\n", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-assume"] != "EXAMPLE-2" {
		t.Fatalf("assume-unchanged workingTopics = %v (reads=%d)", working, reads)
	}
	gittest.SetAssumeValid(t, tasks.Repository, "EXAMPLE-2 Second.md", false)
	testutil.WriteFile(t, secondPath, secondOrig)

	gittest.SetSkipWorktree(t, tasks.Repository, "EXAMPLE-2 Second.md", true)
	testutil.WriteFile(t, secondPath, []byte(strings.Replace(string(secondOrig), "Status: open\n", "Status: open\nTopic: topic-skip\n", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-skip"] != "EXAMPLE-2" {
		t.Fatalf("skip-worktree modified workingTopics = %v (reads=%d)", working, reads)
	}
	if err := os.Remove(secondPath); err != nil {
		t.Fatal(err)
	}
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("skip-worktree absent workingTopics: %v", err)
	}
	if reads != 0 || len(working) != 0 {
		t.Fatalf("skip-worktree absent workingTopics = %v (reads=%d)", working, reads)
	}
	gittest.SetSkipWorktree(t, tasks.Repository, "EXAMPLE-2 Second.md", false)
	testutil.WriteFile(t, secondPath, secondOrig)

	// Merge conflict markers in a modified working-tree ticket fail.
	testutil.WriteFile(t, secondPath, []byte("# EXAMPLE-2: Second\n\n<<<<<<< HEAD\nStatus: open\n=======\nStatus: done\n>>>>>>> other\n"))
	if _, err := tasks.WorkingTopics(); err == nil || !strings.Contains(err.Error(), "conflict") {
		t.Fatalf("expected conflict error, got %v", err)
	}
	testutil.WriteFile(t, secondPath, secondOrig)

	// Symlink replacing a ticket file is rejected.
	if err := os.Remove(secondPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(firstPath, secondPath); err != nil {
		t.Fatal(err)
	}
	if _, err := tasks.WorkingTopics(); err == nil || !strings.Contains(err.Error(), "regular file") {
		t.Fatalf("expected regular file error for symlink, got %v", err)
	}
	if err := os.Remove(secondPath); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, secondPath, secondOrig)
}

func TestRecordedTopicsProspectiveStore(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	blob, err := repo.WriteBlob([]byte("# EXAMPLE-1: Prospective\n\nStatus: open\nTopic: topic-prospective\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.WriteTree([]git.TreeEntry{{Name: "EXAMPLE-1 Prospective.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	commit, err := repo.WriteCommit(tree, nil, signature, signature, "seed prospective tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, commit, git.ID{})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()
	if !tasks.Prospective() {
		t.Fatal("expected prospective store")
	}
	working, reads, err := tasks.workingTopics()
	if err != nil || reads != 0 || working != nil {
		t.Fatalf("prospective workingTopics = %v, reads=%d, err=%v", working, reads, err)
	}
	got, err := tasks.RecordedTopics()
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(got, map[string]string{"topic-prospective": "EXAMPLE-1"}) {
		t.Fatalf("prospective RecordedTopics = %v", got)
	}
}

func TestRecordedTopicsAllowsAbsentAssumeUnchangedTicket(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	if err := repo.SetLocalConfig("user.name", signature.Name); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.email", signature.Email); err != nil {
		t.Fatal(err)
	}
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()

		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md": []byte("# EXAMPLE-1: First\n\nStatus: open\nTopic: topic-one\n\n## Description\n\nOne.\n"),
		}, CommitOptions{Signature: signature, Message: "add task"}); err != nil {
			t.Fatal(err)
		}
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	gittest.SetAssumeValid(t, tasks.Repository, "EXAMPLE-1 First.md", true)
	if err := os.Remove(filepath.Join(tasksPath, "EXAMPLE-1 First.md")); err != nil {
		t.Fatal(err)
	}

	working, err := tasks.WorkingTopics()
	if err != nil {
		t.Fatalf("WorkingTopics with absent assume-unchanged ticket: %v", err)
	}
	if len(working) != 0 {
		t.Fatalf("WorkingTopics with absent assume-unchanged ticket = %v, want empty", working)
	}

	got, err := tasks.RecordedTopics()
	if err != nil {
		t.Fatalf("RecordedTopics with absent assume-unchanged ticket: %v", err)
	}
	want := map[string]string{"topic-one": "EXAMPLE-1"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("RecordedTopics with absent assume-unchanged ticket = %v, want %v", got, want)
	}
}

func TestInspectorReusesHandleAndDetectsChanges(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	var tasksGitDir string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksGitDir = opened.Paths.GitDir
		opened.Close()
	})

	inspector := NewInspector(repo)
	defer inspector.Close()

	first, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	first.Close()
	if inspector.opens != 1 {
		t.Fatalf("opens after first Inspect = %d, want 1", inspector.opens)
	}

	second, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	second.Close()
	if inspector.opens != 1 {
		t.Fatalf("opens after second Inspect = %d, want 1", inspector.opens)
	}

	// Advancing refs/heads/tasks re-validates without reopening the checkout.
	withSession(t, repo, func(session *Session) {
		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 Task.md": []byte("# EXAMPLE-1: Task\n\nStatus: open\n"),
		}, CommitOptions{Signature: signature, Message: "add task"}); err != nil {
			t.Fatal(err)
		}
	})
	third, err := inspector.Inspect("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	third.Close()
	if inspector.opens != 1 {
		t.Fatalf("opens after tasks commit = %d, want 1", inspector.opens)
	}

	// Detaching HEAD on the tasks checkout is detected immediately.
	detachTasksHead(t, repo, tasksGitDir)
	if _, err := inspector.Inspect("EXAMPLE"); err == nil || !strings.Contains(err.Error(), "committed tasks branch") {
		t.Fatalf("expected detached tasks error, got %v", err)
	}
}

func TestWorkingTopicsSkipsStorageAndInspectsArchiveAndFlags(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	if err := repo.SetLocalConfig("user.name", signature.Name); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.email", signature.Email); err != nil {
		t.Fatal(err)
	}
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()

		if _, err := session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md":  []byte("# EXAMPLE-1: First\n\nStatus: open\nTopic: topic-one\n"),
			"EXAMPLE-2 Second.md": []byte("# EXAMPLE-2: Second\n\nStatus: open\nTopic: topic-two\n"),
		}, CommitOptions{Signature: signature, Message: "add tasks"}); err != nil {
			t.Fatal(err)
		}
		if _, err := session.MoveTasks("EXAMPLE", []int{2}, true); err != nil {
			t.Fatal(err)
		}
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	// Unreadable directory and ticket-lookalike files under storage/ must never
	// be walked or read by workingTopics.
	storageHidden := filepath.Join(tasksPath, "storage", "EXAMPLE-1", "hidden")
	if err := os.MkdirAll(storageHidden, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(storageHidden, "EXAMPLE-99 Lookalike.md"), []byte("# EXAMPLE-99: Fake\n\nStatus: open\nTopic: topic-storage\n"))
	testutil.RequireUnreadableDir(t, storageHidden)

	working, reads, err := tasks.workingTopics()
	if err != nil {
		t.Fatalf("workingTopics walked storage/: %v", err)
	}
	if reads != 0 || len(working) != 0 {
		t.Fatalf("clean workingTopics with unreadable storage = %v (reads=%d)", working, reads)
	}

	// Ignored archive directory still reports ignored archived tickets.
	gitignorePath := filepath.Join(tasksPath, ".gitignore")
	testutil.WriteFile(t, gitignorePath, []byte("archive/\n"))
	ignoredArchived := filepath.Join(tasksPath, "archive", "0", "EXAMPLE-5 Ignored.md")
	testutil.WriteFile(t, ignoredArchived, []byte("# EXAMPLE-5: Ignored\n\nStatus: open\nTopic: topic-ignored-archive\n"))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("workingTopics with ignored archive/: %v", err)
	}
	if reads != 1 || working["topic-ignored-archive"] != "EXAMPLE-5" {
		t.Fatalf("workingTopics with ignored archive/ = %v (reads=%d)", working, reads)
	}
	if err := os.Remove(ignoredArchived); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(gitignorePath); err != nil {
		t.Fatal(err)
	}

	// Flagged archived index entry (assume-unchanged) is still inspected via
	// StatusPathsAndFlaggedIndex without copying clean entries.
	archivedPath := filepath.Join(tasksPath, "archive", "0", "EXAMPLE-2 Second.md")
	archivedOrig := testutil.ReadFile(t, archivedPath)
	gittest.SetAssumeValid(t, tasks.Repository, "archive/0/EXAMPLE-2 Second.md", true)
	testutil.WriteFile(t, archivedPath, []byte(strings.Replace(string(archivedOrig), "Topic: topic-two", "Topic: topic-two-assume", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("workingTopics with assume-unchanged archived ticket: %v", err)
	}
	if reads != 1 || working["topic-two-assume"] != "EXAMPLE-2" {
		t.Fatalf("assume-unchanged archived workingTopics = %v (reads=%d)", working, reads)
	}
	gittest.SetAssumeValid(t, tasks.Repository, "archive/0/EXAMPLE-2 Second.md", false)
	testutil.WriteFile(t, archivedPath, archivedOrig)

	// Unreadable archive bucket directory MUST still fail.
	archiveBucketDir := filepath.Join(tasksPath, "archive", "0")
	testutil.RequireUnreadableDir(t, archiveBucketDir)
	if _, _, err := tasks.workingTopics(); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("expected permission error for unreadable archive bucket, got %v", err)
	}
}

func TestWorkingTopicsWideStoreFallbackPreservesStorageExclusionAndFlags(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)

	const (
		rootTicketCount = 66
		archivedTicket  = rootTicketCount + 1
	)
	archivedBlob, err := repo.WriteBlob([]byte(fmt.Sprintf("# EXAMPLE-%d: Ticket %d\n\nStatus: open\nTopic: topic-%d\n", archivedTicket, archivedTicket, archivedTicket)))
	if err != nil {
		t.Fatal(err)
	}
	bucketTree, err := repo.WriteTree([]git.TreeEntry{{
		Name: fmt.Sprintf("EXAMPLE-%d Ticket %d.md", archivedTicket, archivedTicket),
		ID:   archivedBlob,
		Mode: 0100644,
	}})
	if err != nil {
		t.Fatal(err)
	}
	archiveTree, err := repo.WriteTree([]git.TreeEntry{{
		Name: "0",
		ID:   bucketTree,
		Mode: 0040000,
	}})
	if err != nil {
		t.Fatal(err)
	}
	rootEntries := make([]git.TreeEntry, 0, rootTicketCount+1)
	for i := 1; i <= rootTicketCount; i++ {
		blob, err := repo.WriteBlob([]byte(fmt.Sprintf("# EXAMPLE-%d: Ticket %d\n\nStatus: open\nTopic: topic-%d\n", i, i, i)))
		if err != nil {
			t.Fatal(err)
		}
		rootEntries = append(rootEntries, git.TreeEntry{
			Name: fmt.Sprintf("EXAMPLE-%d Ticket %d.md", i, i),
			ID:   blob,
			Mode: 0100644,
		})
	}
	rootEntries = append(rootEntries, git.TreeEntry{
		Name: "archive",
		ID:   archiveTree,
		Mode: 0040000,
	})
	rootTree, err := repo.WriteTree(rootEntries)
	if err != nil {
		t.Fatal(err)
	}
	commit, err := repo.WriteCommit(rootTree, nil, signature, signature, "seed wide tickets\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, commit, git.ID{})

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	// Unreadable directory and ticket lookalike under storage/ must not break
	// or leak into workingTopics even above the literal-pathspec threshold.
	storageHidden := filepath.Join(tasksPath, "storage", "EXAMPLE-1", "hidden")
	if err := os.MkdirAll(storageHidden, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(storageHidden, "EXAMPLE-999 Lookalike.md"), []byte("# EXAMPLE-999: Fake\n\nStatus: open\nTopic: topic-storage\n"))
	testutil.RequireUnreadableDir(t, storageHidden)

	// Clean wide store performs zero ticket reads.
	working, reads, err := tasks.workingTopics()
	if err != nil {
		t.Fatalf("clean wide workingTopics: %v", err)
	}
	if reads != 0 || len(working) != 0 {
		t.Fatalf("clean wide workingTopics = %v (reads=%d)", working, reads)
	}

	// Dirty root ticket, untracked root ticket, and assume-unchanged archived
	// ticket are all detected in a single index pass without reading clean files.
	dirtyPath := filepath.Join(tasksPath, "EXAMPLE-5 Ticket 5.md")
	testutil.WriteFile(t, dirtyPath, []byte("# EXAMPLE-5: Ticket 5\n\nStatus: open\nTopic: topic-5-dirty\n"))
	untrackedPath := filepath.Join(tasksPath, "EXAMPLE-200 Untracked.md")
	testutil.WriteFile(t, untrackedPath, []byte("# EXAMPLE-200: Untracked\n\nStatus: open\nTopic: topic-200\n"))
	archivedRel := fmt.Sprintf("archive/0/EXAMPLE-%d Ticket %d.md", archivedTicket, archivedTicket)
	archivedPath := filepath.Join(tasksPath, filepath.FromSlash(archivedRel))
	gittest.SetAssumeValid(t, tasks.Repository, archivedRel, true)
	testutil.WriteFile(t, archivedPath, []byte(fmt.Sprintf("# EXAMPLE-%d: Ticket %d\n\nStatus: open\nTopic: topic-archived-assume\n", archivedTicket, archivedTicket)))

	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("dirty wide workingTopics: %v", err)
	}
	want := map[string]string{
		"topic-5-dirty":         "EXAMPLE-5",
		"topic-200":             "EXAMPLE-200",
		"topic-archived-assume": fmt.Sprintf("EXAMPLE-%d", archivedTicket),
	}
	if reads != 3 || !reflect.DeepEqual(working, want) {
		t.Fatalf("dirty wide workingTopics = %v (reads=%d), want %v (reads=3)", working, reads, want)
	}
}

func TestValidTopicAndTopicHeaderRejectControlCharacters(t *testing.T) {
	t.Parallel()
	for _, valid := range []string{"main", "feature/export", "feature/café"} {
		if !ValidTopic(valid) {
			t.Errorf("ValidTopic(%q) = false; want true", valid)
		}
		if !validTargetBranch(valid) {
			t.Errorf("validTargetBranch(%q) = false; want true", valid)
		}
		got, err := Topic("# EXAMPLE-1: Title\n\nStatus: open\nTopic: " + valid + "\n")
		if err != nil || got != valid {
			t.Errorf("Topic(%q) = %q, %v; want %q, nil", valid, got, err, valid)
		}
	}

	for _, tc := range []struct {
		name  string
		topic string
	}{
		{"c0-nul", "feature/a\x00b"},
		{"c0-bel", "feature/a\ab"},
		{"c0-bs", "feature/a\bb"},
		{"c0-tab", "feature/a\tb"},
		{"c0-lf", "feature/a\nb"},
		{"c0-vt", "feature/a\vb"},
		{"c0-ff", "feature/a\fb"},
		{"c0-cr", "feature/a\rb"},
		{"c0-esc", "feature/a\x1b[31mb"},
		{"del", "feature/a\x7fb"},
		{"c1-pad", "feature/a\u0080b"},
		{"c1-nel", "feature/a\u0085b"},
		{"c1-csi", "feature/a\u009b31mb"},
		{"c1-st", "feature/a\u009cb"},
		{"c1-osc", "feature/a\u009d0;title\u009cb"},
		{"c1-apc", "feature/a\u009fb"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			if ValidTopic(tc.topic) {
				t.Errorf("ValidTopic(%q) = true; want false", tc.topic)
			}
			if validTargetBranch(tc.topic) {
				t.Errorf("validTargetBranch(%q) = true; want false", tc.topic)
			}
			if !strings.Contains(tc.topic, "\n") {
				if got, err := Topic("# EXAMPLE-1: Title\n\nStatus: open\nTopic: " + tc.topic + "\n"); err == nil {
					t.Errorf("Topic(%q) accepted %q; want error", tc.topic, got)
				}
			}
		})
	}
}

func TestWorkingTopicsRejectsC1ControlInTopicHeader(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-1 Evil.md"), []byte("# EXAMPLE-1: Evil\n\nStatus: open\nTopic: feature/\u009b31mevil\n"))
	if _, err := tasks.WorkingTopics(); err == nil || !strings.Contains(err.Error(), "Topic: BRANCH") {
		t.Fatalf("WorkingTopics() with C1 control topic = %v; want Topic validation error", err)
	}
}

func TestTopicsIgnoreOutOfRangeNumericSuffixes(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name   string
		path   string
		wantID string
		wantOK bool
	}{
		{name: "valid root", path: "EXAMPLE-1 First.md", wantID: "EXAMPLE-1", wantOK: true},
		{name: "valid archive", path: "archive/0/EXAMPLE-1 First.md", wantID: "EXAMPLE-1", wantOK: true},
		{name: "wrong archive bucket", path: "archive/1000/EXAMPLE-1 First.md", wantOK: false},
		{name: "storage lookalike", path: "storage/EXAMPLE-1/EXAMPLE-2 Lookalike.md", wantOK: false},
		{name: "out-of-range root", path: "NOTE-99999999999999999999999 summary.md", wantOK: false},
		{name: "out-of-range archive", path: "archive/0/NOTE-99999999999999999999999 summary.md", wantOK: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			gotID, gotOK := parseTicketTopicPath(tc.path)
			if gotID != tc.wantID || gotOK != tc.wantOK {
				t.Fatalf("parseTicketTopicPath(%q) = (%q, %v), want (%q, %v)", tc.path, gotID, gotOK, tc.wantID, tc.wantOK)
			}
		})
	}

	repo := emptyRepository(t)
	if err := repo.SetLocalConfig("user.name", signature.Name); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.email", signature.Email); err != nil {
		t.Fatal(err)
	}
	seed := gittest.SeedLocalTasks(t, repo, "")
	var edits []git.TreeEdit
	for path, body := range map[string][]byte{
		"EXAMPLE-1 First.md":                                 []byte("# EXAMPLE-1: First\n\nStatus: open\nTopic: topic-one\n"),
		"NOTE-99999999999999999999999 summary.md":            []byte("# NOTE-99999999999999999999999: Summary\n\nStatus: open\nTopic: topic-overflow-root\n"),
		"archive/0/NOTE-99999999999999999999999 archived.md": []byte("# NOTE-99999999999999999999999: Archived\n\nStatus: open\nTopic: topic-overflow-archive\n"),
	} {
		blob, err := repo.WriteBlob(body)
		if err != nil {
			t.Fatal(err)
		}
		edits = append(edits, git.TreeEdit{Path: path, ID: blob, Mode: 0100644})
	}
	tree, err := repo.EditTree(seed, edits)
	if err != nil {
		t.Fatal(err)
	}
	commit, err := repo.WriteCommit(tree, []git.ID{seed}, signature, signature, "add valid and out-of-range files\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, commit, seed)

	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	head, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}

	wantCommitted := map[string]string{"topic-one": "EXAMPLE-1"}
	committed, err := tasks.CommittedTopics(head.ID)
	if err != nil {
		t.Fatalf("CommittedTopics: %v", err)
	}
	if !reflect.DeepEqual(committed, wantCommitted) {
		t.Fatalf("CommittedTopics = %v, want %v", committed, wantCommitted)
	}

	working, reads, err := tasks.workingTopics()
	if err != nil {
		t.Fatalf("clean workingTopics: %v", err)
	}
	if reads != 0 || len(working) != 0 {
		t.Fatalf("clean workingTopics = %v (reads=%d), want empty (reads=0)", working, reads)
	}

	recorded, err := tasks.RecordedTopics()
	if err != nil {
		t.Fatalf("clean RecordedTopics: %v", err)
	}
	if !reflect.DeepEqual(recorded, wantCommitted) {
		t.Fatalf("clean RecordedTopics = %v, want %v", recorded, wantCommitted)
	}

	// Working-tree untracked, modified, and index-flagged files with out-of-range
	// numeric suffixes must be ignored while valid working tickets are still read.
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-99999999999999999999999 draft.md"), []byte("# EXAMPLE-99999999999999999999999: Draft\n\nStatus: open\nTopic: topic-overflow-working\n"))
	testutil.WriteFile(t, filepath.Join(tasksPath, "archive", "0", "EXAMPLE-99999999999999999999999 draft.md"), []byte("# EXAMPLE-99999999999999999999999: Draft\n\nStatus: open\nTopic: topic-overflow-working-archive\n"))
	gittest.SetAssumeValid(t, tasks.Repository, "NOTE-99999999999999999999999 summary.md", true)
	testutil.WriteFile(t, filepath.Join(tasksPath, "NOTE-99999999999999999999999 summary.md"), []byte("# NOTE-99999999999999999999999: Modified\n\nStatus: open\nTopic: topic-overflow-flagged\n"))
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-2 Second.md"), []byte("# EXAMPLE-2: Second\n\nStatus: open\nTopic: topic-two\n"))

	wantWorking := map[string]string{"topic-two": "EXAMPLE-2"}
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("workingTopics with out-of-range files: %v", err)
	}
	if reads != 1 || !reflect.DeepEqual(working, wantWorking) {
		t.Fatalf("workingTopics = %v (reads=%d), want %v (reads=1)", working, reads, wantWorking)
	}

	workingPublic, err := tasks.WorkingTopics()
	if err != nil {
		t.Fatalf("WorkingTopics with out-of-range files: %v", err)
	}
	if !reflect.DeepEqual(workingPublic, wantWorking) {
		t.Fatalf("WorkingTopics = %v, want %v", workingPublic, wantWorking)
	}

	wantRecorded := map[string]string{
		"topic-one": "EXAMPLE-1",
		"topic-two": "EXAMPLE-2",
	}
	recorded, err = tasks.RecordedTopics()
	if err != nil {
		t.Fatalf("RecordedTopics with out-of-range files: %v", err)
	}
	if !reflect.DeepEqual(recorded, wantRecorded) {
		t.Fatalf("RecordedTopics = %v, want %v", recorded, wantRecorded)
	}
}

func TestTopicBytesParity(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name    string
		content string
	}{
		{"empty", ""},
		{"valid-simple", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: feature/one\n\n## Description\n\nBody.\n"},
		{"valid-utf8-branch", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: feature/café\n\n## Description\n\nBody.\n"},
		{"valid-crlf", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: feature/crlf\r\n\r\n## Description\r\n\r\nBody.\r\n"},
		{"valid-offset-zero", "Topic: first-line\n\n## Description\n\nBody.\n"},
		{"valid-no-body-marker", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: no-body\n\nPlain text without heading.\n"},
		{"valid-heading-at-offset-zero", "## Description\n\nTopic: offset-zero-heading\n"},
		{"valid-adjacent-body", "# EXAMPLE-1: Title\nStatus: open\nTopic: adjacent\n## Description\n\nTopic: ignored\n"},
		{"omitted-with-body", "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nTopic: in-body\n"},
		{"omitted-indented-and-prefix", "# EXAMPLE-1: Title\n  Topic: indented\nSubTopic: other\nTopic\n\n## Description\n\nBody.\n"},
		{"invalid-missing-space", "# EXAMPLE-1: Title\n\nStatus: open\nTopic:\n"},
		{"invalid-no-space-value", "# EXAMPLE-1: Title\n\nStatus: open\nTopic:feature\n"},
		{"invalid-empty-value", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: \n"},
		{"invalid-duplicate", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: one\nTopic: two\n"},
		{"invalid-control-c0", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: feat/\x00bad\n"},
		{"invalid-control-c1", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: feat/\u009b31m\n"},
		{"invalid-branch-name", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: bad..branch\n"},
		{"invalid-tasks-branch", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: tasks\n"},
		{"invalid-refs-prefix", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: refs/heads/main\n"},
		{"conflict-in-preamble", "# EXAMPLE-1: Title\n<<<<<<< HEAD\nTopic: one\n=======\nTopic: two\n>>>>>>> other\n"},
		{"conflict-in-body", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: one\n\n## Description\n\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n"},
		{"conflict-fenced-backticks", "# EXAMPLE-1: Title\n\nStatus: open\nTopic: fenced-ok\n\n## Description\n\n```text\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```\n"},
		{"conflict-fenced-tildes", "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\n~~~\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n~~~\n"},
		{"conflict-incomplete", "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\n<<<<<<< HEAD\nno divider\n"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wantTopic, wantErr := Topic(tc.content)
			gotTopic, gotErr := topicBytes([]byte(tc.content))
			if gotTopic != wantTopic {
				t.Fatalf("topicBytes() topic = %q, want %q", gotTopic, wantTopic)
			}
			if (gotErr == nil) != (wantErr == nil) || (gotErr != nil && gotErr.Error() != wantErr.Error()) {
				t.Fatalf("topicBytes() err = %v, want %v", gotErr, wantErr)
			}
		})
	}
}

func TestTopicBytesAvoidsFullFileCopy(t *testing.T) {
	largeBody := strings.Repeat("Large ticket body content line for allocation check.\n", 1200) // > 60 KB
	noTopic := []byte("# EXAMPLE-1: Large\n\nStatus: done\n\n## Description\n\n" + largeBody)
	withTopic := []byte("# EXAMPLE-2: Large\n\nStatus: open\nTopic: feature/large\n\n## Description\n\n" + largeBody)
	noMarkerWithTopic := []byte("# EXAMPLE-3: Large\n\nStatus: open\nTopic: feature/no-marker\n\n" + largeBody)

	if allocs := testing.AllocsPerRun(20, func() {
		topic, err := topicBytes(noTopic)
		if err != nil || topic != "" {
			t.Fatalf("topicBytes(noTopic) = %q, %v", topic, err)
		}
	}); allocs != 0 {
		t.Fatalf("topicBytes(noTopic) allocs = %v, want 0", allocs)
	}

	for _, tc := range []struct {
		name string
		data []byte
		want string
	}{
		{"with-topic", withTopic, "feature/large"},
		{"no-marker-with-topic", noMarkerWithTopic, "feature/no-marker"},
	} {
		// Warm up once, then verify per-call heap bytes stay tiny compared to
		// the 60 KB file (only the short topic string may allocate).
		if topic, err := topicBytes(tc.data); err != nil || topic != tc.want {
			t.Fatalf("topicBytes(%s) = %q, %v", tc.name, topic, err)
		}
		const iters = 100
		var before, after runtime.MemStats
		runtime.ReadMemStats(&before)
		for range iters {
			topic, err := topicBytes(tc.data)
			if err != nil || topic != tc.want {
				t.Fatalf("topicBytes(%s) = %q, %v", tc.name, topic, err)
			}
		}
		runtime.ReadMemStats(&after)
		bytesPerOp := (after.TotalAlloc - before.TotalAlloc) / iters
		if bytesPerOp >= 1024 {
			t.Fatalf("topicBytes(%s) allocated %d B/op; want < 1024 B/op (must not copy full %d-byte file)", tc.name, bytesPerOp, len(tc.data))
		}
	}
}

// referenceCommittedTopics implements the original per-entry Blob + Topic
// algorithm for exact parity comparison in tests.
func referenceCommittedTopics(store *Store, revision git.ID) (map[string]string, error) {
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
	topics := make(map[string]string)
	for _, entry := range append(entries, archived...) {
		id, ok := parseTicketTopicPath(entry.name)
		if !ok {
			continue
		}
		content, err := store.readTaskEntry(entry, true, false)
		if err != nil {
			return nil, fmt.Errorf("read topic in %s: %w", entry.name, err)
		}
		topic, err := Topic(string(content))
		if err != nil {
			return nil, fmt.Errorf("read topic in %s: %w", entry.name, err)
		}
		if topic != "" {
			topics[topic] = id
		}
	}
	return topics, nil
}

func TestCommittedTopicsParityAndEdgeCases(t *testing.T) {
	t.Parallel()

	commitTreeFiles := func(t *testing.T, repo *git.Repository, parent git.ID, files map[string]struct {
		body []byte
		mode uint32
	}) git.ID {
		t.Helper()
		edits := make([]git.TreeEdit, 0, len(files))
		for path, f := range files {
			blob, err := repo.WriteBlob(f.body)
			if err != nil {
				t.Fatal(err)
			}
			mode := f.mode
			if mode == 0 {
				mode = 0100644
			}
			edits = append(edits, git.TreeEdit{Path: path, ID: blob, Mode: mode})
		}
		tree, err := repo.EditTree(parent, edits)
		if err != nil {
			t.Fatal(err)
		}
		var parents []git.ID
		if parent != (git.ID{}) {
			parents = []git.ID{parent}
		}
		commit, err := repo.WriteCommit(tree, parents, signature, signature, "fixture\n")
		if err != nil {
			t.Fatal(err)
		}
		return commit
	}

	assertParity := func(t *testing.T, s *Store, rev git.ID) (map[string]string, error) {
		t.Helper()
		got, gotErr := s.CommittedTopics(rev)
		want, wantErr := referenceCommittedTopics(s, rev)
		if (gotErr == nil) != (wantErr == nil) || (gotErr != nil && gotErr.Error() != wantErr.Error()) {
			t.Fatalf("CommittedTopics err = %v, reference err = %v", gotErr, wantErr)
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("CommittedTopics = %v, reference = %v", got, want)
		}
		return got, gotErr
	}

	t.Run("zero-revision", func(t *testing.T) {
		t.Parallel()
		repo := emptyRepository(t)
		s := &Store{Prefix: "EXAMPLE", Repository: repo}
		_, err := assertParity(t, s, git.ID{})
		if err == nil || !strings.Contains(err.Error(), "non-zero revision") {
			t.Fatalf("zero revision err = %v", err)
		}
	})

	t.Run("valid-active-archived-executable-fenced-and-body-topics", func(t *testing.T) {
		t.Parallel()
		repo := emptyRepository(t)
		seed := gittest.SeedLocalTasks(t, repo, "")
		rev := commitTreeFiles(t, repo, seed, map[string]struct {
			body []byte
			mode uint32
		}{
			"EXAMPLE-1 Active.md":                  {body: []byte("# EXAMPLE-1: Active\n\nStatus: open\nTopic: feature/active\n\n## Description\n\nBody.\n")},
			"EXAMPLE-2 No topic.md":                {body: []byte("# EXAMPLE-2: No topic\n\nStatus: done\n\n## Description\n\nTopic: ignored-in-body\n")},
			"EXAMPLE-3 Executable.md":              {body: []byte("# EXAMPLE-3: Executable\n\nStatus: open\nTopic: feature/exec\n\n## Description\n\nBody.\n"), mode: 0100755},
			"EXAMPLE-4 Fenced conflict.md":         {body: []byte("# EXAMPLE-4: Fenced\n\nStatus: open\nTopic: feature/fenced\n\n## Description\n\n```text\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```\n")},
			"EXAMPLE-7 LF adjacent.md":             {body: []byte("# EXAMPLE-7: LF adjacent\nStatus: open\nTopic: feature/lf-adj\n## Description\n\nBody.\n")},
			"EXAMPLE-8 CRLF adjacent.md":           {body: []byte("# EXAMPLE-8: CRLF adjacent\r\nStatus: open\r\nTopic: feature/crlf-adj\r\n## Description\r\n\r\nBody.\r\n")},
			"EXAMPLE-9 No heading.md":              {body: []byte("# EXAMPLE-9: No heading\n\nStatus: open\nTopic: feature/no-heading\n")},
			"EXAMPLE-10 Heading zero.md":           {body: []byte("## Description\n\nTopic: feature/heading-zero\n")},
			"EXAMPLE-11 Large body.md":             {body: []byte("# EXAMPLE-11: Large\n\nStatus: open\nTopic: feature/large\n\n## Description\n\n" + strings.Repeat("Large body line.\n", 200))},
			"archive/0/EXAMPLE-5 Archived.md":      {body: []byte("# EXAMPLE-5: Archived\n\nStatus: merged\nTopic: feature/archived-0\n\n## Description\n\nBody.\n")},
			"archive/0/EXAMPLE-6 Archived bare.md": {body: []byte("# EXAMPLE-6: Archived bare\n\nStatus: closed\n\n## Description\n\nNo topic.\n")},
			"archive/1000/OLD-1001 Bucket.md":      {body: []byte("# OLD-1001: Bucket\r\n\r\nStatus: merged\r\nTopic: feature/bucket-1000\r\n\r\n## Description\r\n\r\nBody.\r\n")},
		})
		s := &Store{Prefix: "EXAMPLE", Repository: repo}
		got, err := assertParity(t, s, rev)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		want := map[string]string{
			"feature/active":       "EXAMPLE-1",
			"feature/exec":         "EXAMPLE-3",
			"feature/fenced":       "EXAMPLE-4",
			"feature/lf-adj":       "EXAMPLE-7",
			"feature/crlf-adj":     "EXAMPLE-8",
			"feature/no-heading":   "EXAMPLE-9",
			"feature/heading-zero": "EXAMPLE-10",
			"feature/large":        "EXAMPLE-11",
			"feature/archived-0":   "EXAMPLE-5",
			"feature/bucket-1000":  "OLD-1001",
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("CommittedTopics = %v, want %v", got, want)
		}
	})

	errorCases := []struct {
		name  string
		files map[string]struct {
			body []byte
			mode uint32
		}
		wantSubstr string
	}{
		{
			name: "invalid-utf8-active",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Bad.md": {body: []byte("# EXAMPLE-1: Bad\n\nStatus: open\n\n## Description\n\n\xff\n")},
			},
			wantSubstr: "task must be UTF-8",
		},
		{
			name: "invalid-utf8-archived",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Good.md":          {body: []byte("# EXAMPLE-1: Good\n\nStatus: open\nTopic: ok\n")},
				"archive/0/EXAMPLE-2 Bad.md": {body: []byte("# EXAMPLE-2: Bad\n\nStatus: open\n\n## Description\n\n\xed\xa0\x80\n")},
			},
			wantSubstr: "task must be UTF-8",
		},
		{
			name: "conflict-marker-active",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Conflict.md": {body: []byte("# EXAMPLE-1: Conflict\n\nStatus: open\n\n## Description\n\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n")},
			},
			wantSubstr: "unresolved merge conflict markers",
		},
		{
			name: "conflict-marker-archived",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"archive/0/EXAMPLE-1 Conflict.md": {body: []byte("# EXAMPLE-1: Conflict\n<<<<<<< HEAD\nStatus: open\n=======\nStatus: done\n>>>>>>> other\n")},
			},
			wantSubstr: "unresolved merge conflict markers",
		},
		{
			name: "duplicate-topic-active",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Dup.md": {body: []byte("# EXAMPLE-1: Dup\n\nStatus: open\nTopic: first\nTopic: second\n")},
			},
			wantSubstr: "expected at most one Topic: BRANCH",
		},
		{
			name: "malformed-topic-archived",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"archive/0/EXAMPLE-1 Malformed.md": {body: []byte("# EXAMPLE-1: Malformed\n\nStatus: open\nTopic:\n")},
			},
			wantSubstr: "expected at most one Topic: BRANCH",
		},
		{
			name: "non-regular-symlink",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Link.md": {body: []byte("target"), mode: 0120000},
			},
			wantSubstr: "task must be a regular file",
		},
		{
			name: "earlier-utf8-error-beats-later-symlink",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Bad.md":  {body: []byte("# EXAMPLE-1: Bad\n\xff\n")},
				"EXAMPLE-2 Link.md": {body: []byte("target"), mode: 0120000},
			},
			wantSubstr: "read topic in EXAMPLE-1 Bad.md: task must be UTF-8",
		},
		{
			name: "invalid-utf8-in-body-after-topic",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 BadBody.md": {body: []byte("# EXAMPLE-1: BadBody\n\nStatus: open\nTopic: feature/ok\n\n## Description\n\n\xff\n")},
			},
			wantSubstr: "task must be UTF-8",
		},
		{
			name: "conflict-marker-in-body-after-topic",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 ConflictBody.md": {body: []byte("# EXAMPLE-1: ConflictBody\n\nStatus: open\nTopic: feature/ok\n\n## Description\n\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n")},
			},
			wantSubstr: "unresolved merge conflict markers",
		},
		{
			name: "invalid-utf8-and-conflict-in-body-after-topic",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 BothBody.md": {body: []byte("# EXAMPLE-1: BothBody\n\nStatus: open\nTopic: feature/ok\n\n## Description\n\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n\xff\n")},
			},
			wantSubstr: "task must be UTF-8",
		},
		{
			name: "duplicate-topic-with-body",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 DupBody.md": {body: []byte("# EXAMPLE-1: DupBody\n\nStatus: open\nTopic: first\nTopic: second\n\n## Description\n\nBody.\n")},
			},
			wantSubstr: "expected at most one Topic: BRANCH",
		},
		{
			name: "malformed-topic-with-body",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 MalformedBody.md": {body: []byte("# EXAMPLE-1: MalformedBody\n\nStatus: open\nTopic:\n\n## Description\n\nBody.\n")},
			},
			wantSubstr: "expected at most one Topic: BRANCH",
		},
		{
			name: "invalid-topic-value-with-body",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 InvalidValueBody.md": {body: []byte("# EXAMPLE-1: InvalidValueBody\n\nStatus: open\nTopic: bad..branch\n\n## Description\n\nBody.\n")},
			},
			wantSubstr: "expected at most one Topic: BRANCH",
		},
		{
			name: "earlier-topic-error-beats-later-symlink",
			files: map[string]struct {
				body []byte
				mode uint32
			}{
				"EXAMPLE-1 Dup.md":  {body: []byte("# EXAMPLE-1: Dup\nTopic: a\nTopic: b\n")},
				"EXAMPLE-2 Link.md": {body: []byte("target"), mode: 0120000},
			},
			wantSubstr: "read topic in EXAMPLE-1 Dup.md: expected at most one Topic: BRANCH",
		},
	}

	for _, tc := range errorCases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo := emptyRepository(t)
			seed := gittest.SeedLocalTasks(t, repo, "")
			rev := commitTreeFiles(t, repo, seed, tc.files)
			s := &Store{Prefix: "EXAMPLE", Repository: repo}
			_, err := assertParity(t, s, rev)
			if err == nil || !strings.Contains(err.Error(), tc.wantSubstr) {
				t.Fatalf("err = %v, want substring %q", err, tc.wantSubstr)
			}
		})
	}
}

func BenchmarkTopicBytes(b *testing.B) {
	largeBody := strings.Repeat("Detailed ticket notes and history context.\n", 500) // ~22 KB
	withTopic := []byte("# EXAMPLE-1: Benchmark\n\nStatus: open\nTopic: feature/bench\n\n## Description\n\n" + largeBody)
	noTopic := []byte("# EXAMPLE-2: Benchmark\n\nStatus: done\n\n## Description\n\n" + largeBody)

	b.Run("TopicBytes/WithTopic", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if got, err := topicBytes(withTopic); err != nil || got != "feature/bench" {
				b.Fatalf("topicBytes: %q %v", got, err)
			}
		}
	})
	b.Run("TopicStringCopy/WithTopic", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if got, err := Topic(string(withTopic)); err != nil || got != "feature/bench" {
				b.Fatalf("Topic: %q %v", got, err)
			}
		}
	})
	b.Run("TopicBytes/NoTopic", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if got, err := topicBytes(noTopic); err != nil || got != "" {
				b.Fatalf("topicBytes: %q %v", got, err)
			}
		}
	})
	b.Run("TopicStringCopy/NoTopic", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if got, err := Topic(string(noTopic)); err != nil || got != "" {
				b.Fatalf("Topic: %q %v", got, err)
			}
		}
	})
}

func BenchmarkCommittedTopics(b *testing.B) {
	repo, err := git.Init(filepath.Join(b.TempDir(), "repository"), "", true)
	if err != nil {
		b.Fatal(err)
	}
	defer repo.Close()

	body := strings.Repeat("Detailed ticket notes and history context.\n", 45) // ~2 KB
	const activeCount = 100
	const archivedCount = 400
	edits := make([]git.TreeEdit, 0, activeCount+archivedCount)
	wantTopics := 0
	for i := 1; i <= activeCount+archivedCount; i++ {
		var content string
		if i%10 == 0 {
			content = fmt.Sprintf("# EXAMPLE-%d: Task %d\n\nStatus: open\nTopic: feature/topic-%d\n\n## Description\n\n%s", i, i, i, body)
			wantTopics++
		} else {
			content = fmt.Sprintf("# EXAMPLE-%d: Task %d\n\nStatus: done\n\n## Description\n\n%s", i, i, body)
		}
		if !utf8.ValidString(content) {
			b.Fatal("generated invalid UTF-8")
		}
		blob, err := repo.WriteBlob([]byte(content))
		if err != nil {
			b.Fatal(err)
		}
		name := fmt.Sprintf("EXAMPLE-%d Task %d.md", i, i)
		if i > activeCount {
			name = filepath.ToSlash(filepath.Join(archiveBucket(i), name))
		}
		edits = append(edits, git.TreeEdit{Path: name, ID: blob, Mode: 0100644})
	}
	tree, err := repo.EditTree(git.ID{}, edits)
	if err != nil {
		b.Fatal(err)
	}
	rev, err := repo.WriteCommit(tree, nil, signature, signature, "seed benchmark tasks\n")
	if err != nil {
		b.Fatal(err)
	}
	s := &Store{Prefix: "EXAMPLE", Repository: repo}

	b.Run("Batched", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			got, err := s.CommittedTopics(rev)
			if err != nil || len(got) != wantTopics {
				b.Fatalf("CommittedTopics: len=%d err=%v", len(got), err)
			}
		}
	})
	b.Run("ReferencePerEntry", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			got, err := referenceCommittedTopics(s, rev)
			if err != nil || len(got) != wantTopics {
				b.Fatalf("referenceCommittedTopics: len=%d err=%v", len(got), err)
			}
		}
	})
}
