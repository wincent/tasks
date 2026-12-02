package store

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
)

// Use runStoreGit strictly for Git CLI interoperability fixtures
// (e.g. update-index --assume-unchanged/--skip-worktree or pack-refs).
func runStoreGit(t *testing.T, dir string, args ...string) {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir, "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"}, args...)...)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
}

func TestRecordedTopicsReadsOnlyDirtyWorkingFiles(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	if err := repo.SetLocalConfig("user.name", signature.Name); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.email", signature.Email); err != nil {
		t.Fatal(err)
	}
	seedLocalTasks(t, repo)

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
	firstOrig := mustRead(t, firstPath)
	mustWrite(t, firstPath, []byte(strings.Replace(string(firstOrig), "Topic: topic-one", "Topic: topic-dirty", 1)))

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
	stageIndexFile(t, tasks, "EXAMPLE-1 First.md")
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-dirty"] != "EXAMPLE-1" {
		t.Fatalf("staged workingTopics = %v (reads=%d)", working, reads)
	}
	resetIndexEntry(t, tasks, "EXAMPLE-1 First.md")
	mustWrite(t, firstPath, firstOrig)

	// Untracked root, untracked archived, and gitignored ticket files are all read.
	untrackedRoot := filepath.Join(tasksPath, "EXAMPLE-4 Untracked.md")
	untrackedArchived := filepath.Join(tasksPath, "archive", "0", "OLD-5 Archived.md")
	ignoredPath := filepath.Join(tasksPath, "EXAMPLE-6 Ignored.md")
	gitignorePath := filepath.Join(tasksPath, ".gitignore")
	mustWrite(t, gitignorePath, []byte("EXAMPLE-6 Ignored.md\n"))
	mustWrite(t, untrackedRoot, []byte("# EXAMPLE-4: Untracked\n\nStatus: open\nTopic: topic-untracked\n"))
	mustWrite(t, untrackedArchived, []byte("# OLD-5: Archived\n\nStatus: open\nTopic: topic-archived-untracked\n"))
	mustWrite(t, ignoredPath, []byte("# EXAMPLE-6: Ignored\n\nStatus: open\nTopic: topic-ignored\n"))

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
	editIndex(t, tasks, git.TreeEdit{Path: "EXAMPLE-1 First.md"})
	got, err = tasks.RecordedTopics()
	if err != nil {
		t.Fatalf("RecordedTopics after staged delete: %v", err)
	}
	if got["topic-one"] != "EXAMPLE-1" {
		t.Fatalf("lost committed topic after staged delete: %v", got)
	}
	resetIndexEntry(t, tasks, "EXAMPLE-1 First.md")
	mustWrite(t, firstPath, firstOrig)

	// Staged deletion with modified working copy (`git rm --cached`) reads the disk copy.
	editIndex(t, tasks, git.TreeEdit{Path: "EXAMPLE-1 First.md"})
	mustWrite(t, firstPath, []byte(strings.Replace(string(firstOrig), "Topic: topic-one", "Topic: topic-cached-rm", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-cached-rm"] != "EXAMPLE-1" {
		t.Fatalf("git rm --cached workingTopics = %v (reads=%d)", working, reads)
	}
	resetIndexEntry(t, tasks, "EXAMPLE-1 First.md")
	mustWrite(t, firstPath, firstOrig)

	// assume-unchanged and skip-worktree ticket edits are still inspected on disk.
	secondPath := filepath.Join(tasksPath, "EXAMPLE-2 Second.md")
	secondOrig := mustRead(t, secondPath)
	runStoreGit(t, tasksPath, "update-index", "--assume-unchanged", "EXAMPLE-2 Second.md")
	mustWrite(t, secondPath, []byte(strings.Replace(string(secondOrig), "Status: open\n", "Status: open\nTopic: topic-assume\n", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatal(err)
	}
	if reads != 1 || working["topic-assume"] != "EXAMPLE-2" {
		t.Fatalf("assume-unchanged workingTopics = %v (reads=%d)", working, reads)
	}
	runStoreGit(t, tasksPath, "update-index", "--no-assume-unchanged", "EXAMPLE-2 Second.md")
	mustWrite(t, secondPath, secondOrig)

	runStoreGit(t, tasksPath, "update-index", "--skip-worktree", "EXAMPLE-2 Second.md")
	mustWrite(t, secondPath, []byte(strings.Replace(string(secondOrig), "Status: open\n", "Status: open\nTopic: topic-skip\n", 1)))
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
	runStoreGit(t, tasksPath, "update-index", "--no-skip-worktree", "EXAMPLE-2 Second.md")
	mustWrite(t, secondPath, secondOrig)

	// Merge conflict markers in a modified working-tree ticket fail.
	mustWrite(t, secondPath, []byte("# EXAMPLE-2: Second\n\n<<<<<<< HEAD\nStatus: open\n=======\nStatus: done\n>>>>>>> other\n"))
	if _, err := tasks.WorkingTopics(); err == nil || !strings.Contains(err.Error(), "conflict") {
		t.Fatalf("expected conflict error, got %v", err)
	}
	mustWrite(t, secondPath, secondOrig)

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
	mustWrite(t, secondPath, secondOrig)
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
	publish(t, repo, Branch, commit, git.ID{})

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
	seedLocalTasks(t, repo)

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

	runStoreGit(t, tasksPath, "update-index", "--assume-unchanged", "EXAMPLE-1 First.md")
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
	seedLocalTasks(t, repo)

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
	seedLocalTasks(t, repo)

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
	mustWrite(t, filepath.Join(storageHidden, "EXAMPLE-99 Lookalike.md"), []byte("# EXAMPLE-99: Fake\n\nStatus: open\nTopic: topic-storage\n"))
	if err := os.Chmod(storageHidden, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(storageHidden, 0700) })
	if _, err := os.ReadDir(storageHidden); err == nil {
		t.Skip("host can read mode-000 directories; unreadable-storage behavior cannot be exercised")
	}

	working, reads, err := tasks.workingTopics()
	if err != nil {
		t.Fatalf("workingTopics walked storage/: %v", err)
	}
	if reads != 0 || len(working) != 0 {
		t.Fatalf("clean workingTopics with unreadable storage = %v (reads=%d)", working, reads)
	}

	// Ignored archive directory still reports ignored archived tickets.
	gitignorePath := filepath.Join(tasksPath, ".gitignore")
	mustWrite(t, gitignorePath, []byte("archive/\n"))
	ignoredArchived := filepath.Join(tasksPath, "archive", "0", "EXAMPLE-5 Ignored.md")
	mustWrite(t, ignoredArchived, []byte("# EXAMPLE-5: Ignored\n\nStatus: open\nTopic: topic-ignored-archive\n"))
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
	// FlaggedIndexEntries without copying clean entries.
	archivedPath := filepath.Join(tasksPath, "archive", "0", "EXAMPLE-2 Second.md")
	archivedOrig := mustRead(t, archivedPath)
	runStoreGit(t, tasksPath, "update-index", "--assume-unchanged", "archive/0/EXAMPLE-2 Second.md")
	mustWrite(t, archivedPath, []byte(strings.Replace(string(archivedOrig), "Topic: topic-two", "Topic: topic-two-assume", 1)))
	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("workingTopics with assume-unchanged archived ticket: %v", err)
	}
	if reads != 1 || working["topic-two-assume"] != "EXAMPLE-2" {
		t.Fatalf("assume-unchanged archived workingTopics = %v (reads=%d)", working, reads)
	}
	runStoreGit(t, tasksPath, "update-index", "--no-assume-unchanged", "archive/0/EXAMPLE-2 Second.md")
	mustWrite(t, archivedPath, archivedOrig)

	// Unreadable archive bucket directory MUST still fail.
	archiveBucketDir := filepath.Join(tasksPath, "archive", "0")
	if err := os.Chmod(archiveBucketDir, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(archiveBucketDir, 0700) })
	if _, _, err := tasks.workingTopics(); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("expected permission error for unreadable archive bucket, got %v", err)
	}
}

func TestWorkingTopicsWideStoreFallbackPreservesStorageExclusionAndFlags(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	if err := repo.SetLocalConfig("user.name", signature.Name); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.email", signature.Email); err != nil {
		t.Fatal(err)
	}
	seedLocalTasks(t, repo)

	const ticketCount = 80
	var tasksPath string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		opened.Close()

		files := make(map[string][]byte, ticketCount)
		for i := 1; i <= ticketCount; i++ {
			name := fmt.Sprintf("EXAMPLE-%d Ticket %d.md", i, i)
			files[name] = []byte(fmt.Sprintf("# EXAMPLE-%d: Ticket %d\n\nStatus: open\nTopic: topic-%d\n", i, i, i))
		}
		if _, err := session.CommitFiles(files, CommitOptions{Signature: signature, Message: "seed wide tickets"}); err != nil {
			t.Fatal(err)
		}
		if _, err := session.MoveTasks("EXAMPLE", []int{ticketCount}, true); err != nil {
			t.Fatal(err)
		}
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
	mustWrite(t, filepath.Join(storageHidden, "EXAMPLE-999 Lookalike.md"), []byte("# EXAMPLE-999: Fake\n\nStatus: open\nTopic: topic-storage\n"))
	if err := os.Chmod(storageHidden, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(storageHidden, 0700) })
	if _, err := os.ReadDir(storageHidden); err == nil {
		t.Skip("host can read mode-000 directories; unreadable-storage behavior cannot be exercised")
	}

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
	mustWrite(t, dirtyPath, []byte("# EXAMPLE-5: Ticket 5\n\nStatus: open\nTopic: topic-5-dirty\n"))
	untrackedPath := filepath.Join(tasksPath, "EXAMPLE-200 Untracked.md")
	mustWrite(t, untrackedPath, []byte("# EXAMPLE-200: Untracked\n\nStatus: open\nTopic: topic-200\n"))
	archivedRel := fmt.Sprintf("archive/0/EXAMPLE-%d Ticket %d.md", ticketCount, ticketCount)
	archivedPath := filepath.Join(tasksPath, filepath.FromSlash(archivedRel))
	runStoreGit(t, tasksPath, "update-index", "--assume-unchanged", archivedRel)
	mustWrite(t, archivedPath, []byte(fmt.Sprintf("# EXAMPLE-%d: Ticket %d\n\nStatus: open\nTopic: topic-archived-assume\n", ticketCount, ticketCount)))

	working, reads, err = tasks.workingTopics()
	if err != nil {
		t.Fatalf("dirty wide workingTopics: %v", err)
	}
	want := map[string]string{
		"topic-5-dirty":         "EXAMPLE-5",
		"topic-200":             "EXAMPLE-200",
		"topic-archived-assume": fmt.Sprintf("EXAMPLE-%d", ticketCount),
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
		if !ValidTargetBranch(valid) {
			t.Errorf("ValidTargetBranch(%q) = false; want true", valid)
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
			if ValidTargetBranch(tc.topic) {
				t.Errorf("ValidTargetBranch(%q) = true; want false", tc.topic)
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

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	mustWrite(t, filepath.Join(tasksPath, "EXAMPLE-1 Evil.md"), []byte("# EXAMPLE-1: Evil\n\nStatus: open\nTopic: feature/\u009b31mevil\n"))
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
	seed := seedLocalTasks(t, repo)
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
	publish(t, repo, Branch, commit, seed)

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
	mustWrite(t, filepath.Join(tasksPath, "EXAMPLE-99999999999999999999999 draft.md"), []byte("# EXAMPLE-99999999999999999999999: Draft\n\nStatus: open\nTopic: topic-overflow-working\n"))
	mustWrite(t, filepath.Join(tasksPath, "archive", "0", "EXAMPLE-99999999999999999999999 draft.md"), []byte("# EXAMPLE-99999999999999999999999: Draft\n\nStatus: open\nTopic: topic-overflow-working-archive\n"))
	runStoreGit(t, tasksPath, "update-index", "--assume-unchanged", "NOTE-99999999999999999999999 summary.md")
	mustWrite(t, filepath.Join(tasksPath, "NOTE-99999999999999999999999 summary.md"), []byte("# NOTE-99999999999999999999999: Modified\n\nStatus: open\nTopic: topic-overflow-flagged\n"))
	mustWrite(t, filepath.Join(tasksPath, "EXAMPLE-2 Second.md"), []byte("# EXAMPLE-2: Second\n\nStatus: open\nTopic: topic-two\n"))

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
