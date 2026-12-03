package store

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

var signature = gittest.Signature

func testLocation(t *testing.T, repo *git.Repository) string {
	t.Helper()
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	path, _, err := locationFromPaths(paths)
	if err != nil {
		t.Fatal(err)
	}
	return path
}

func commitTestFiles(ctx context.Context, repository *git.Repository, changes map[string][]byte, options CommitOptions) (git.ID, error) {
	session, err := Begin(ctx, repository)
	if err != nil {
		return git.ID{}, err
	}
	defer session.Close()
	return session.CommitFiles(changes, options)
}

func fixture(t *testing.T) (*git.Repository, *Store, git.ID) {
	t.Helper()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	gittest.SeedMain(t, repo)
	initial := gittest.SeedLocalTasks(t, repo, "")
	path := testLocation(t, repo)
	if err := repo.AddWorktree("tasks", path, Branch); err != nil {
		t.Fatal(err)
	}
	store, err := Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(store.Close)
	return repo, store, initial
}

func options() CommitOptions {
	return CommitOptions{Signature: signature, Message: "chore: update task"}
}

func TestCommitSelectedFilesPreservesOtherContentAndStaging(t *testing.T) {
	t.Parallel()
	repo, store, initial := fixture(t)
	ctx := context.Background()
	name := "EXAMPLE-1 literal[abc]\nname.md"
	first, err := commitTestFiles(ctx, repo, map[string][]byte{name: []byte("first\n")}, options())
	if err != nil {
		t.Fatal(err)
	}
	if first == initial {
		t.Fatal("did not commit")
	}
	blob, err := repo.WriteBlob([]byte("staged bytes"))
	if err != nil {
		t.Fatal(err)
	}
	gittest.EditIndex(t, store.Repository, git.TreeEdit{Path: "unrelated", ID: blob, Mode: 0100755})
	testutil.WriteFile(t, filepath.Join(store.Path, "unrelated"), []byte("unstaged bytes"))
	testutil.WriteFile(t, filepath.Join(store.Path, "untracked"), []byte("untracked bytes"))
	testutil.WriteFile(t, filepath.Join(store.Path, ".gitignore"), []byte("ignored\n"))
	testutil.WriteFile(t, filepath.Join(store.Path, "ignored"), []byte("ignored bytes"))
	revision, err := commitTestFiles(ctx, repo, map[string][]byte{name: []byte("updated\n")}, options())
	if err != nil {
		t.Fatal(err)
	}
	entries, err := store.Repository.IndexEntries()
	if err != nil || len(entries) != 2 {
		t.Fatalf("index: %+v %v", entries, err)
	}
	if entries[1].Path != "unrelated" || entries[1].ID != blob || entries[1].Mode != 0100755 {
		t.Fatalf("lost unrelated staging: %+v", entries)
	}
	if string(testutil.ReadFile(t, filepath.Join(store.Path, "unrelated"))) != "unstaged bytes" {
		t.Fatal("lost unstaged bytes")
	}
	for _, path := range []string{"untracked", "ignored"} {
		if string(testutil.ReadFile(t, filepath.Join(store.Path, path))) != path+" bytes" {
			t.Fatalf("lost %s", path)
		}
	}
	committed, err := repo.Tree(revision)
	if err != nil || len(committed) != 1 || committed[0].Name != name {
		t.Fatalf("committed unrelated files: %+v %v", committed, err)
	}
	content, err := repo.Blob(committed[0].ID)
	if err != nil || string(content) != "updated\n" {
		t.Fatalf("committed content: %q %v", content, err)
	}
	if ancestor, err := repo.IsAncestor(first, revision); err != nil || !ancestor {
		t.Fatalf("lost history: %v %v", ancestor, err)
	}
	if _, err := os.Lstat(filepath.Join(store.Paths.GitDir, "index.lock")); !os.IsNotExist(err) {
		t.Fatalf("index lock leaked: %v", err)
	}
}

func TestMetadataRefVerificationAndRacePreservation(t *testing.T) {
	t.Parallel()
	for _, race := range []string{"stale-ref", "callback-error", "file", "index", "index-lock", "head", "operation"} {
		t.Run(race, func(t *testing.T) {
			t.Parallel()
			repo, store, _ := fixture(t)
			name := "EXAMPLE-1 task.md"
			first, err := commitTestFiles(context.Background(), repo, map[string][]byte{name: []byte("first")}, options())
			if err != nil {
				t.Fatal(err)
			}
			index := filepath.Join(store.Paths.GitDir, "index")
			beforeIndex := testutil.ReadFile(t, index)
			opts := options()
			main, _ := repo.Reference("refs/heads/main")
			opts.ExpectedRefs = map[string]git.ID{"refs/heads/main": main.ID}
			if race == "stale-ref" {
				opts.ExpectedRefs["refs/heads/main"] = git.ID{}
			}
			callbackErr := errors.New("refused completion")
			opts.BeforePublish = func() error {
				// Ref verification locks must still be held while callback runs.
				tx, lockErr := repo.Prepare("refs/heads/main", first, map[string]git.ID{"refs/heads/main": main.ID}, signature, "interloper")
				if tx != nil {
					tx.Close()
				}
				if !git.HasCode(lockErr, git.Locked) {
					t.Fatalf("verification ref unlocked: %v", lockErr)
				}
				switch race {
				case "callback-error":
					return callbackErr
				case "file":
					testutil.WriteFile(t, filepath.Join(store.Path, name), []byte("other writer"))
				case "index":
					testutil.WriteFile(t, index, []byte("other index"))
				case "index-lock":
					if err := os.Remove(index + ".lock"); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, index+".lock", []byte("new owner"))
				case "head":
					testutil.WriteFile(t, filepath.Join(store.Paths.GitDir, "HEAD"), []byte(first.String()+"\n"))
				case "operation":
					testutil.WriteFile(t, filepath.Join(store.Paths.GitDir, "MERGE_HEAD"), []byte(main.ID.String()+"\n"))
				}
				return nil
			}
			_, err = commitTestFiles(context.Background(), repo, map[string][]byte{name: []byte("attempted")}, opts)
			if err == nil {
				t.Fatal("race accepted")
			}
			if race == "callback-error" && !errors.Is(err, callbackErr) {
				t.Fatalf("lost cause: %v", err)
			}
			ref, err := repo.Reference(Branch)
			if err != nil || ref.ID != first {
				t.Fatalf("published on race: %+v %v", ref, err)
			}
			want := "first"
			if race == "file" {
				want = "other writer"
			}
			if string(testutil.ReadFile(t, filepath.Join(store.Path, name))) != want {
				t.Fatal("overwrote task content")
			}
			if race != "index" && !bytes.Equal(beforeIndex, testutil.ReadFile(t, index)) {
				t.Fatal("changed index on failed commit")
			}
			if race == "index" && string(testutil.ReadFile(t, index)) != "other index" {
				t.Fatal("discarded concurrent index")
			}
			if race == "index-lock" {
				if string(testutil.ReadFile(t, index+".lock")) != "new owner" {
					t.Fatal("removed another owner's replacement lock")
				}
			} else if _, err := os.Lstat(index + ".lock"); !os.IsNotExist(err) {
				t.Fatalf("leaked own index lock: %v", err)
			}
		})
	}
}

func TestMetadataRefusesManualChangesAndOperationMarkers(t *testing.T) {
	t.Parallel()
	for _, obstruction := range []string{"untracked", "modified", "symlink", "directory", "operation", "index-lock", "traversal"} {
		t.Run(obstruction, func(t *testing.T) {
			t.Parallel()
			repo, store, initial := fixture(t)
			name := "EXAMPLE-1 task.md"
			path := filepath.Join(store.Path, name)
			if obstruction == "modified" {
				var err error
				initial, err = commitTestFiles(context.Background(), repo, map[string][]byte{name: []byte("committed")}, options())
				if err != nil {
					t.Fatal(err)
				}
			}
			switch obstruction {
			case "untracked", "modified":
				testutil.WriteFile(t, path, []byte("precious"))
			case "symlink":
				if err := os.Symlink("missing-target", path); err != nil {
					t.Fatal(err)
				}
			case "directory":
				if err := os.Mkdir(path, 0700); err != nil {
					t.Fatal(err)
				}
			case "operation":
				testutil.WriteFile(t, filepath.Join(store.Paths.GitDir, "CHERRY_PICK_HEAD"), []byte(initial.String()+"\n"))
			case "index-lock":
				testutil.WriteFile(t, filepath.Join(store.Paths.GitDir, "index.lock"), []byte("other owner"))
			case "traversal":
				name = "../escape"
			}
			_, err := commitTestFiles(context.Background(), repo, map[string][]byte{name: []byte("attempted")}, options())
			if err == nil {
				t.Fatal("accepted obstruction")
			}
			ref, err := repo.Reference(Branch)
			if err != nil || ref.ID != initial {
				t.Fatalf("ref changed: %+v %v", ref, err)
			}
			if obstruction == "index-lock" && string(testutil.ReadFile(t, filepath.Join(store.Paths.GitDir, "index.lock"))) != "other owner" {
				t.Fatal("removed another operation's index lock")
			}
		})
	}
}

func TestPublicationFailureRetainsRecoveryEvidence(t *testing.T) {
	t.Parallel()
	repo, store, initial := fixture(t)
	index := filepath.Join(store.Paths.GitDir, "index")
	before := testutil.ReadFile(t, index)
	opts := options()
	opts.BeforePublish = func() error {
		// Fault injection affects only this disposable fixture's own ref lock.
		return os.Remove(filepath.Join(store.Paths.CommonDir, "refs", "heads", "tasks.lock"))
	}
	revision, err := commitTestFiles(context.Background(), repo, map[string][]byte{"EXAMPLE-1 task.md": []byte("proposed")}, opts)
	var recovery *RecoveryError
	if !errors.As(err, &recovery) || recovery.Revision != revision {
		t.Fatalf("missing uncertainty: %v", err)
	}
	if len(testutil.ReadFile(t, filepath.Join(recovery.Directory, "recovery.json"))) == 0 || len(testutil.ReadFile(t, filepath.Join(recovery.Directory, "user-index"))) == 0 {
		t.Fatal("missing recovery artifacts")
	}
	if string(testutil.ReadFile(t, filepath.Join(store.Path, "EXAMPLE-1 task.md"))) != "proposed" {
		t.Fatal("silently rolled back after publication attempt")
	}
	if !bytes.Equal(before, testutil.ReadFile(t, index)) {
		t.Fatal("installed index after failed ref publication")
	}
	ref, err := repo.Reference(Branch)
	if err != nil || ref.ID != initial {
		t.Fatalf("fault injection did not prevent publication: %+v %v", ref, err)
	}
}

func TestMetadataRejectsSymlinkStateDirectory(t *testing.T) {
	t.Parallel()
	repo, _, initial := fixture(t)
	paths, _ := repo.Paths()
	foreign := t.TempDir()
	if err := os.Symlink(foreign, filepath.Join(paths.CommonDir, "tasks")); err != nil {
		t.Fatal(err)
	}
	if _, err := commitTestFiles(context.Background(), repo, map[string][]byte{"EXAMPLE-1 task.md": []byte("attempted")}, options()); err == nil {
		t.Fatal("followed state directory symlink")
	}
	entries, err := os.ReadDir(foreign)
	if err != nil || len(entries) != 0 {
		t.Fatalf("modified foreign directory: %v %v", entries, err)
	}
	ref, err := repo.Reference(Branch)
	if err != nil || ref.ID != initial {
		t.Fatalf("changed tasks: %+v %v", ref, err)
	}
}

func TestMetadataDoesNotRecreateMovedRepository(t *testing.T) {
	t.Parallel()
	repo, _, _ := fixture(t)
	paths, _ := repo.Paths()
	if err := os.Rename(paths.WorkDir, paths.WorkDir+"-moved"); err != nil {
		t.Fatal(err)
	}
	if _, err := commitTestFiles(context.Background(), repo, map[string][]byte{"EXAMPLE-1 task.md": []byte("attempted")}, options()); err == nil {
		t.Fatal("accepted stale repository paths")
	}
	if _, err := os.Lstat(paths.WorkDir); !os.IsNotExist(err) {
		t.Fatalf("recreated old repository path: %v", err)
	}
}

func TestStoreRejectsRelatedHistoryAndWrongBranch(t *testing.T) {
	t.Parallel()
	repo, store, initial := fixture(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	main, _ := repo.Reference("refs/heads/main")
	gittest.PublishRef(t, repo, "refs/heads/main", initial, main.ID)
	if opened, err := Open(repo); err == nil {
		opened.Close()
		t.Fatal("accepted related tasks history")
	}
	gittest.PublishRef(t, repo, "refs/heads/main", main.ID, initial)
	testutil.WriteFile(t, filepath.Join(store.Paths.GitDir, "HEAD"), []byte("ref: refs/heads/main\n"))
	if opened, err := Open(repo); err == nil {
		opened.Close()
		t.Fatal("accepted wrong branch")
	}
	if strings.Contains(store.Paths.GitDir, paths.GitDir+"/tasks") {
		t.Fatal("task store confused with local state")
	}
}

func TestBatchArchiveMoveChecksSharedIndexEntries(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	// MoveTasks resolves commit identity instead of taking an explicit signature.
	for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	ctx := context.Background()
	files := map[string][]byte{
		"EXAMPLE-1 First.md":  []byte("# EXAMPLE-1: First\n\nStatus: merged\n"),
		"EXAMPLE-2 Second.md": []byte("# EXAMPLE-2: Second\n\nStatus: merged\n"),
		"EXAMPLE-3 Third.md":  []byte("# EXAMPLE-3: Third\n\nStatus: merged\n"),
	}
	if _, err := commitTestFiles(ctx, repo, files, options()); err != nil {
		t.Fatal(err)
	}

	// Stage a duplicate index path for EXAMPLE-2 in its archive bucket; the
	// batch move must reject it while reading the index once per check.
	blob, err := repo.WriteBlob([]byte("duplicate\n"))
	if err != nil {
		t.Fatal(err)
	}
	dupPath := filepath.Join("archive", "0", "EXAMPLE-2 Duplicate.md")
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: dupPath, ID: blob, Mode: 0100644})

	session, err := Begin(ctx, repo)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	_, err = session.MoveTasks("EXAMPLE", []int{1, 2, 3}, true)
	if err == nil || !strings.Contains(err.Error(), "duplicate path in the task index") {
		t.Fatalf("expected duplicate index path rejection, got %v", err)
	}

	// Remove the duplicate index entry and confirm the whole batch succeeds.
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: dupPath})
	moved, err := session.MoveTasks("EXAMPLE", []int{1, 2, 3}, true)
	if err != nil {
		t.Fatalf("batch archive failed: %v", err)
	}
	if len(moved) != 3 {
		t.Fatalf("expected 3 moved tasks, got %d", len(moved))
	}
	for _, task := range moved {
		if !task.Archived {
			t.Fatalf("expected %s to be archived", task.ID())
		}
	}
}

func TestConcurrentMetadataCommitsDoNotLoseUpdates(t *testing.T) {
	t.Parallel()
	repo, store, _ := fixture(t)
	var wg sync.WaitGroup
	failures := make(chan error, 6)
	for i := range 6 {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			name := "EXAMPLE-" + string(rune('1'+i)) + " concurrent.md"
			_, err := commitTestFiles(context.Background(), repo, map[string][]byte{name: []byte(name)}, options())
			failures <- err
		}(i)
	}
	wg.Wait()
	close(failures)
	for err := range failures {
		if err != nil {
			t.Fatal(err)
		}
	}
	head, err := store.Repository.Head()
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.Tree(head.ID)
	if err != nil || len(tree) != 6 {
		t.Fatalf("lost commits: %+v %v", tree, err)
	}
}

func TestRegularContentsRejectsSymlinkFIFOAndDirectory(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "task.md")
	testutil.WriteFile(t, regular, []byte("hello"))
	got, err := regularContents(regular)
	if err != nil || string(got) != "hello" {
		t.Fatalf("regular: %q, %v", got, err)
	}

	empty := filepath.Join(dir, "empty.md")
	testutil.WriteFile(t, empty, nil)
	got, err = regularContents(empty)
	if err != nil || got == nil || len(got) != 0 {
		t.Fatalf("empty: %#v, %v", got, err)
	}

	got, err = regularContents(filepath.Join(dir, "missing.md"))
	if err != nil || got != nil {
		t.Fatalf("missing: %#v, %v", got, err)
	}

	link := filepath.Join(dir, "link.md")
	if err := os.Symlink(regular, link); err != nil {
		t.Fatal(err)
	}
	if _, err := regularContents(link); err == nil || !strings.Contains(err.Error(), "task must be a regular file") {
		t.Fatalf("symlink: got %v", err)
	}

	dangling := filepath.Join(dir, "dangling.md")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	if _, err := regularContents(dangling); err == nil || !strings.Contains(err.Error(), "task must be a regular file") {
		t.Fatalf("dangling symlink: got %v", err)
	}

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := regularContents(fifo); err == nil || !strings.Contains(err.Error(), "task must be a regular file") {
		t.Fatalf("fifo: got %v", err)
	}

	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := regularContents(subdir); err == nil || !strings.Contains(err.Error(), "task must be a regular file") {
		t.Fatalf("directory: got %v", err)
	}
}

func TestCleanSelectedScopedToRequestedPaths(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	ctx := context.Background()
	first := "EXAMPLE-1 First.md"
	second := "EXAMPLE-2 Second.md"
	if _, err := commitTestFiles(ctx, repo, map[string][]byte{
		first:  []byte("# EXAMPLE-1: First\n\nStatus: open\n"),
		second: []byte("# EXAMPLE-2: Second\n\nStatus: open\n"),
	}, options()); err != nil {
		t.Fatal(err)
	}

	// Unrelated unreadable directories under storage/ and archive/ must not
	// block cleanSelected / CommitFiles on a root ticket.
	storageSecret := filepath.Join(tasks.Path, "storage", "EXAMPLE-1", "secret")
	archiveSecret := filepath.Join(tasks.Path, "archive", "0")
	for _, dir := range []string{storageSecret, archiveSecret} {
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(dir, "hidden.txt"), []byte("hidden"))
	}
	testutil.RequireUnreadableDir(t, storageSecret, archiveSecret)

	// Unrelated dirty and index-flagged tickets must not block committing first.
	testutil.WriteFile(t, filepath.Join(tasks.Path, second), []byte("# EXAMPLE-2: Second\n\nStatus: done\n"))
	gittest.SetAssumeValid(t, tasks.Repository, second, true)
	if err := tasks.RequireClean(first); err != nil {
		t.Fatalf("RequireClean(%q) blocked by unrelated state: %v", first, err)
	}
	if _, err := commitTestFiles(ctx, repo, map[string][]byte{
		first: []byte("# EXAMPLE-1: First\n\nStatus: open\n\nUpdated.\n"),
	}, options()); err != nil {
		t.Fatalf("CommitFiles(%q) blocked by unrelated state: %v", first, err)
	}

	// Selected path with assume-unchanged or skip-worktree MUST be rejected.
	if err := tasks.RequireClean(second); err == nil || !strings.Contains(err.Error(), "index flags or conflict") {
		t.Fatalf("expected index flag refusal for %q, got %v", second, err)
	}
	gittest.UpdateIndexFlags(t, tasks.Repository, second, func(entry *git.IndexEntry) {
		entry.AssumeValid = false
		entry.SkipWorktree = true
	})
	if err := tasks.RequireClean(second); err == nil || !strings.Contains(err.Error(), "index flags or conflict") {
		t.Fatalf("expected skip-worktree refusal for %q, got %v", second, err)
	}
	gittest.SetSkipWorktree(t, tasks.Repository, second, false)

	// Selected path whose own parent directory is unreadable MUST be rejected.
	if err := tasks.RequireClean("archive/0/EXAMPLE-3 Archived.md"); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("expected permission error for unreadable parent directory, got %v", err)
	}
}

func TestCommitArtifactsSyncsCreatedParentDirectories(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name      string
		setup     func(t *testing.T, root string)
		wantSyncs []string
		failDir   string
	}{
		{
			name:      "new storage and task directory",
			wantSyncs: []string{"storage/EXAMPLE-1", "storage", "."},
		},
		{
			name: "existing storage directory",
			setup: func(t *testing.T, root string) {
				if err := os.Mkdir(filepath.Join(root, "storage"), 0755); err != nil {
					t.Fatal(err)
				}
			},
			wantSyncs: []string{"storage/EXAMPLE-1", "storage"},
		},
		{
			name: "existing task artifact directory",
			setup: func(t *testing.T, root string) {
				if err := os.MkdirAll(filepath.Join(root, "storage", "EXAMPLE-1"), 0755); err != nil {
					t.Fatal(err)
				}
			},
			wantSyncs: []string{"storage/EXAMPLE-1"},
		},
		{
			name:      "sync failure rolls back files and created directories",
			wantSyncs: []string{"storage/EXAMPLE-1", "storage"},
			failDir:   "storage",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, tasks, initial := fixture(t)
			if tc.setup != nil {
				tc.setup(t, tasks.Path)
			}
			changes := map[string][]byte{
				"storage/EXAMPLE-1/a.txt": []byte("alpha\n"),
				"storage/EXAMPLE-1/b.txt": []byte("beta\n"),
			}
			syncErr := errors.New("injected artifact directory sync failure")
			var synced []string
			opts := options()
			opts.artifactDirectory = "storage/EXAMPLE-1"
			opts.syncDirectory = func(dir string) error {
				ref, err := repo.Reference(Branch)
				if err != nil {
					return err
				}
				if ref.ID != initial {
					t.Fatalf("tasks ref published before syncing %s: got %s, want %s", dir, ref.ID, initial)
				}
				for name, want := range changes {
					if got := testutil.ReadFile(t, filepath.Join(tasks.Path, name)); !bytes.Equal(got, want) {
						t.Fatalf("artifact %s = %q during sync of %s, want %q", name, got, dir, want)
					}
				}
				rel, err := filepath.Rel(tasks.Path, dir)
				if err != nil {
					return err
				}
				synced = append(synced, rel)
				if tc.failDir != "" && rel == tc.failDir {
					return syncErr
				}
				return state.SyncDirectory(dir)
			}

			revision, err := commitTestFiles(context.Background(), repo, changes, opts)
			if !slices.Equal(synced, tc.wantSyncs) {
				t.Fatalf("directory syncs = %v, want %v (err: %v)", synced, tc.wantSyncs, err)
			}
			if tc.failDir != "" {
				if !errors.Is(err, syncErr) {
					t.Fatalf("commitFiles error = %v, want %v", err, syncErr)
				}
				ref, refErr := repo.Reference(Branch)
				if refErr != nil || ref.ID != initial {
					t.Fatalf("tasks ref changed after sync failure: %+v (%v)", ref, refErr)
				}
				if _, statErr := os.Lstat(filepath.Join(tasks.Path, "storage")); !errors.Is(statErr, os.ErrNotExist) {
					t.Fatalf("created storage directory not rolled back: %v", statErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("commitFiles failed: %v", err)
			}
			ref, err := repo.Reference(Branch)
			if err != nil || ref.ID != revision {
				t.Fatalf("tasks ref = %+v (%v), want %s", ref, err, revision)
			}
			for name, want := range changes {
				if got := testutil.ReadFile(t, filepath.Join(tasks.Path, name)); !bytes.Equal(got, want) {
					t.Fatalf("committed artifact %s = %q, want %q", name, got, want)
				}
			}
		})
	}
}

func TestCommitArtifactsRejectsStaleExpectedHead(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		archive bool
	}{
		{name: "archived", archive: true},
		{name: "deleted", archive: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, tasks, _ := fixture(t)
			for key, value := range map[string]string{
				"user.name":      signature.Name,
				"user.email":     signature.Email,
				"commit.gpgsign": "false",
			} {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			const ticketName = "EXAMPLE-1 Artifact target.md"
			const ticketBody = "# EXAMPLE-1: Artifact target\n\nStatus: open\n"
			if _, err := commitTestFiles(context.Background(), repo, map[string][]byte{
				ticketName: []byte(ticketBody),
			}, options()); err != nil {
				t.Fatal(err)
			}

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
			head, err := preview.Head()
			if err != nil {
				t.Fatal(err)
			}
			task, err := preview.ReadWorking(1)
			if err != nil {
				t.Fatal(err)
			}

			// Simulate a direct external git commit that archives or deletes
			// the task on refs/heads/tasks after head and task were read.
			edits := []git.TreeEdit{{Path: ticketName}}
			if tc.archive {
				blob, err := tasks.Repository.WriteBlob([]byte(ticketBody))
				if err != nil {
					t.Fatal(err)
				}
				archivePath := filepath.Join(tasks.Path, "archive", "0", ticketName)
				if err := os.MkdirAll(filepath.Dir(archivePath), 0755); err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, archivePath, []byte(ticketBody))
				edits = append(edits, git.TreeEdit{Path: "archive/0/" + ticketName, ID: blob, Mode: 0100644})
			}
			if err := os.Remove(filepath.Join(tasks.Path, ticketName)); err != nil {
				t.Fatal(err)
			}
			gittest.EditIndex(t, tasks.Repository, edits...)
			tree, err := tasks.Repository.IndexTree()
			if err != nil {
				t.Fatal(err)
			}
			externalTip, err := tasks.Repository.WriteCommit(tree, []git.ID{head.ID}, signature, signature, "external "+tc.name+"\n")
			if err != nil {
				t.Fatal(err)
			}
			gittest.PublishRef(t, tasks.Repository, Branch, externalTip, head.ID)

			err = session.CommitArtifacts(preview, head.ID, task, map[string][]byte{
				"report.txt": []byte("evidence\n"),
			})
			if err == nil || !strings.Contains(err.Error(), "tasks ref differs from caller expectation") {
				t.Fatalf("CommitArtifacts error = %v; want stale ref rejection", err)
			}
			ref, err := repo.Reference(Branch)
			if err != nil || ref.ID != externalTip {
				t.Fatalf("tasks ref = %+v (%v); want external tip %s", ref, err, externalTip)
			}
			if _, err := repo.Entry(externalTip, "storage/EXAMPLE-1/report.txt"); !git.HasCode(err, git.NotFound) {
				t.Fatalf("artifact unexpectedly committed: %v", err)
			}
			if _, err := os.Lstat(filepath.Join(tasks.Path, "storage")); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("storage directory unexpectedly exists: %v", err)
			}
		})
	}
}
