package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestListingPartialResultsAndStatusWarnings(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Matching open", "--body", "requirements"))
	run(t, root, "create", "Matching active", "--body", "requirements")
	paths, _ := repo.Paths()
	live, err := state.TryLock(runLockPath(stateDirectory(paths), 2))
	if err != nil {
		t.Fatal(err)
	}
	defer live.Close()
	conflicted := strings.TrimSpace(run(t, root, "create", "Unrelated conflict", "--body", "requirements"))
	conflict := "<<<<<<< HEAD\nStatus: open\n=======\nStatus: blocked\n>>>>>>> incoming\n"
	commitTaskText(t, repo, conflicted, conflict)
	broken := filepath.Join(filepath.Dir(path), "EXAMPLE-4 Unrelated malformed.md")
	testutil.WriteFile(t, broken, []byte("# EXAMPLE-4: Unrelated malformed\n\nStatus: invalid\n"))
	tasks, err := store.Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()
	head, _ := tasks.Repository.Head()
	index := testutil.ReadFile(t, filepath.Join(tasks.Paths.GitDir, "index"))
	contents := map[string][]byte{}
	entries, err := os.ReadDir(tasks.Path)
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if entry.Name() != ".git" {
			name := filepath.Join(tasks.Path, entry.Name())
			contents[name] = testutil.ReadFile(t, name)
		}
	}
	for _, args := range [][]string{{"list"}, {"list", "--json"}, {"list", "active", "--verbose"}, {"search", "matching"}, {"search", "matching", "--json"}, nil, {"status"}, {"status", "--json"}} {
		t.Run(strings.Join(args, " "), func(t *testing.T) {
			out, diagnostic, err := invoke(root, "", args...)
			status := len(args) > 0 && args[0] == "status"
			if err == nil || ExitCode(err) != 1 {
				t.Fatalf("missing incomplete-result failure: %q %v", out, err)
			}
			diagnostic += err.Error()
			for _, want := range []string{conflicted, "unresolved merge conflict", broken, "expected exactly one Status:"} {
				if !strings.Contains(diagnostic, want) {
					t.Fatalf("missing diagnostic %q: %q", want, diagnostic)
				}
			}
			activeOnly := status || (len(args) > 1 && args[1] == "active")
			want := []int{1, 2}
			if activeOnly {
				want = []int{2}
			}
			if len(args) > 0 && args[len(args)-1] == "--json" {
				var selected []store.Task
				if status {
					var snapshot struct {
						Tasks []store.Task `json:"tasks"`
					}
					if err := json.Unmarshal([]byte(out), &snapshot); err != nil {
						t.Fatalf("%s %v", out, err)
					}
					selected = snapshot.Tasks
				} else if err := json.Unmarshal([]byte(out), &selected); err != nil {
					t.Fatalf("invalid partial JSON: %s %v", out, err)
				}
				numbers := []int{}
				for _, task := range selected {
					numbers = append(numbers, task.Number)
				}
				if !reflect.DeepEqual(numbers, want) {
					t.Fatalf("%v != %v", numbers, want)
				}
			} else {
				for _, number := range want {
					if !strings.Contains(out, []string{"", "EXAMPLE-1\topen\tMatching open", "EXAMPLE-2\tactive\tMatching active"}[number]) && !(status && strings.Contains(out, "EXAMPLE-2  active  Matching active")) {
						t.Fatal(out)
					}
				}
				if strings.Contains(out, "EXAMPLE-3\t") || strings.Contains(out, "EXAMPLE-4\t") {
					t.Fatalf("invalid records displayed: %s", out)
				}
			}
			if len(args) == 0 && (!strings.HasPrefix(out, "Recent tasks:\n") || !strings.HasSuffix(out, run(t, root, "--help"))) {
				t.Fatal(out)
			}
		})
	}
	for _, args := range [][]string{{"list", "closed"}, {"search", "no match"}, {"search", "no match", "--json"}} {
		out, diagnostic, err := invoke(root, "", args...)
		if err == nil || diagnostic != "" || (out != "" && out != "[]\n") {
			t.Fatalf("incomplete scan claimed no matches: %q %q %v", out, diagnostic, err)
		}
	}
	if got := run(t, root, "show", "3", "--raw"); got != conflict {
		t.Fatalf("diagnostic read unavailable: %q", got)
	}
	fails(t, root, "unresolved merge conflict", "check")
	fails(t, root, "unresolved merge conflict", "close", "3", "--body", "never")
	fails(t, root, "unresolved merge conflict", "close", "3", "--body", "must not change status")
	after, _ := tasks.Repository.Head()
	if after != head || !bytes.Equal(index, testutil.ReadFile(t, filepath.Join(tasks.Paths.GitDir, "index"))) {
		t.Fatal("queries or rejected mutations changed task HEAD/index")
	}
	for name, before := range contents {
		if !bytes.Equal(before, testutil.ReadFile(t, name)) {
			t.Fatalf("changed %s", name)
		}
	}
	// Queries remain available during shared-store synchronization, but a
	// mutation must still refuse the in-progress Git operation.
	marker := filepath.Join(tasks.Paths.GitDir, "MERGE_HEAD")
	testutil.WriteFile(t, marker, []byte(head.ID.String()+"\n"))
	out, _, err := invoke(root, "", "list", "--json")
	if err == nil || !strings.Contains(out, `"number": 1`) || !strings.Contains(out, `"number": 2`) {
		t.Fatalf("merge hid unrelated records: %s %v", out, err)
	}
	fails(t, root, "Git operation in progress", "comment", "1", "--body", "never")
	if string(testutil.ReadFile(t, marker)) != head.ID.String()+"\n" {
		t.Fatal("query or rejected mutation changed merge state")
	}
}

func TestRecentListingEmptyStoreHint(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	out, diagnostic, err := invoke(root, "")
	const want = "No tasks yet. Create one with: `tasks create \"Task title\"`\n"
	if err != nil || diagnostic != "" || !strings.Contains(out, want) {
		t.Fatalf("stdout = %q, stderr = %q, error = %v; want %q in stdout", out, diagnostic, err, want)
	}
}

func TestListingNoUncompletedTasksHint(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Merged task", "--body", "requirements"))
	commitTaskText(t, repo, path, "# EXAMPLE-1: Merged task\n\nStatus: merged\n")

	out, diagnostic, err := invoke(root, "", "list")
	if err != nil || out != "" {
		t.Fatalf("expected an empty listing without error: stdout %q, stderr %q, error %v", out, diagnostic, err)
	}
	want := "There are no uncompleted tasks.\nRun `tasks list done` or `tasks list merged` to see completed tasks.\n"
	if diagnostic != want {
		t.Fatalf("stderr = %q, want %q", diagnostic, want)
	}
}

func TestListingOnlyInvalidRecordsDoesNotClaimEmptyStore(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Broken", "--body", "requirements"))
	testutil.WriteFile(t, path, []byte("Status: invalid\n"))
	for _, args := range [][]string{nil, {"list"}, {"search", "broken"}, {"list", "--json"}, {"search", "broken", "--json"}} {
		out, diagnostic, err := invoke(root, "", args...)
		if err == nil || ExitCode(err) != 1 || !strings.Contains(err.Error(), path) || diagnostic != "" {
			t.Fatalf("%v: %q %q %v", args, out, diagnostic, err)
		}
		for _, incorrect := range []string{"No tasks yet", "no uncompleted", "No tasks match"} {
			if strings.Contains(out, incorrect) {
				t.Fatalf("incomplete scan claimed empty store: %q", out)
			}
		}
		if len(args) > 1 && args[len(args)-1] == "--json" && out != "[]\n" {
			t.Fatalf("partial JSON must remain an empty array: %q", out)
		}
	}
}

func TestListingDuplicatesExcludeEveryCopy(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Original", "--body", "requirements"))
	run(t, root, "create", "Unrelated", "--body", "requirements")
	testutil.WriteFile(t, filepath.Join(filepath.Dir(path), "EXAMPLE-1 A duplicate.md"), []byte("Status: active\n"))
	testutil.WriteFile(t, filepath.Join(filepath.Dir(path), "EXAMPLE-1 Z duplicate.md"), []byte("Status: invalid\n"))
	for _, args := range [][]string{{"list", "all", "--json"}, {"search", "original", "--json"}, {"status", "--json"}} {
		out, _, err := invoke(root, "", args...)
		if err == nil || !strings.Contains(err.Error(), "duplicate EXAMPLE-1") {
			t.Fatal(err)
		}
		if strings.Contains(out, `"number": 1`) || (args[0] == "list" && !strings.Contains(out, `"number": 2`)) {
			t.Fatalf("ambiguous task was authoritative or unrelated task lost: %s", out)
		}
	}
	fails(t, root, "found 3", "show", "1", "--raw")
	fails(t, root, "found 3", "comment", "1", "--body", "must not edit")
}

func TestBareRepoVerboseListingAndSearch(t *testing.T) {
	t.Parallel()
	base := testutil.TempDir(t)
	container := filepath.Join(base, "bare-container")
	gitDir := filepath.Join(container, ".git")
	repo, err := git.Init(gitDir, "", true)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	for key, value := range map[string]string{"user.name": "Task Test", "user.email": "task@example.invalid", "commit.gpgsign": "false"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	gittest.SeedLocalTasks(t, repo, "prefix: EXAMPLE\n")
	baseCommit, err := repo.ResolveCommit(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	taskBlob, err := repo.WriteBlob([]byte("# EXAMPLE-1: Bare verbose task\n\nStatus: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.EditTree(baseCommit, []git.TreeEdit{
		{Path: "EXAMPLE-1 Bare verbose task.md", ID: taskBlob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Unix(1700000100, 0)}
	tip, err := repo.WriteCommit(tree, []git.ID{baseCommit}, who, who, "seed bare task\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, store.Branch, tip, baseCommit)

	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	worktree := filepath.Join(container, ".agent-worktrees", "example-1-1234")
	sessionFile := filepath.Join(container, "session.jsonl")
	if err := writeTaskSession(directory, 1, taskSession{
		Worktree:    worktree,
		Branch:      "refs/heads/task/example-1-1234",
		SessionFile: sessionFile,
	}); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name     string
		dir      string
		wantPath string
	}{
		{name: "container-root", dir: container, wantPath: filepath.Join(".agent-worktrees", "example-1-1234")},
		{name: "bare-git-dir", dir: gitDir, wantPath: filepath.Join("..", ".agent-worktrees", "example-1-1234")},
	} {
		t.Run(tc.name, func(t *testing.T) {
			for _, args := range [][]string{
				{"list", "--verbose"},
				{"search", "Bare verbose", "--verbose"},
			} {
				out := run(t, tc.dir, args...)
				wantLine := "  Worktree: " + tc.wantPath + "; Pi session: " + sessionFile
				if !strings.Contains(out, wantLine) {
					t.Fatalf("%v: got %q, want %q", args, out, wantLine)
				}
			}
			for _, args := range [][]string{
				{"list", "--verbose", "--json"},
				{"search", "Bare verbose", "--verbose", "--json"},
			} {
				out := run(t, tc.dir, args...)
				var selected []store.Task
				if err := json.Unmarshal([]byte(out), &selected); err != nil {
					t.Fatalf("%v: %v\n%s", args, err, out)
				}
				if len(selected) != 1 || len(selected[0].Activity) != 1 ||
					selected[0].Activity[0].Worktree != tc.wantPath ||
					selected[0].Activity[0].SessionFile != sessionFile {
					t.Fatalf("%v: got %+v, want worktree %q and session %q", args, selected, tc.wantPath, sessionFile)
				}
			}
		})
	}

	t.Run("absolute-fallback-without-base", func(t *testing.T) {
		tasks, err := store.Inspect(repo, "EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer tasks.Close()
		var out, diagnostic bytes.Buffer
		a := arguments{flags: map[string]bool{"--verbose": true, "--json": true}}
		if err := listTasks(context.Background(), "", a, IO{Out: &out, Err: &diagnostic}, storeInvocation{
			repository: repo,
			directory:  directory,
		}, tasks, listingOptions{status: "all"}); err != nil {
			t.Fatalf("listTasks: %v", err)
		}
		var selected []store.Task
		if err := json.Unmarshal(out.Bytes(), &selected); err != nil {
			t.Fatalf("%v\n%s", err, out.String())
		}
		if len(selected) != 1 || len(selected[0].Activity) != 1 || selected[0].Activity[0].Worktree != worktree {
			t.Fatalf("got %+v, want absolute worktree %q", selected, worktree)
		}
	})
}

func TestListingOpenEmptyStateUsesEffectiveActivityStatus(t *testing.T) {
	t.Parallel()

	t.Run("stopped-active-task-advises-blocked", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		path := strings.TrimSpace(run(t, root, "create", "Stopped run", "--body", "requirements"))
		commitTaskText(t, repo, path, "# EXAMPLE-1: Stopped run\n\nStatus: active\n")

		out, diagnostic, err := invoke(root, "", "list", "open")
		if err != nil || out != "" {
			t.Fatalf("stdout = %q, stderr = %q, error = %v", out, diagnostic, err)
		}
		want := "There are no available open tasks.\nRun `tasks list blocked` to see tasks waiting for a decision or other input.\n"
		if diagnostic != want {
			t.Fatalf("stderr = %q, want %q", diagnostic, want)
		}
		if blocked := run(t, root, "list", "blocked"); !strings.Contains(blocked, "EXAMPLE-1\tblocked\tStopped run") {
			t.Fatalf("list blocked = %q", blocked)
		}
	})

	t.Run("live-lock-on-open-task-advises-active", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Running task", "--body", "requirements")
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		live, err := state.TryLock(runLockPath(stateDirectory(paths), 1))
		if err != nil {
			t.Fatal(err)
		}
		defer live.Close()

		out, diagnostic, err := invoke(root, "", "list", "open")
		if err != nil || out != "" {
			t.Fatalf("stdout = %q, stderr = %q, error = %v", out, diagnostic, err)
		}
		want := "There are no available open tasks.\nRun `tasks list active --verbose` to see active work.\n"
		if diagnostic != want {
			t.Fatalf("stderr = %q, want %q", diagnostic, want)
		}
	})
}

func TestListingArchivedSkipsSessionReadWithoutVerbose(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Archived task", "--body", "requirements")
	run(t, root, "close", "1", "--body", "done")
	run(t, root, "archive", "1")
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)

	// Without --verbose, archived tasks must not open claim-N.json.
	testutil.WriteFile(t, taskSessionPath(directory, 1), []byte("{not json"))
	out := run(t, root, "list", "all", "--include-archived")
	if !strings.Contains(out, "EXAMPLE-1\tclosed\tArchived task (archived)") {
		t.Fatalf("list all --include-archived = %q", out)
	}
	// With --verbose, archived tasks still read claim-N.json and surface errors.
	_, _, err = invoke(root, "", "list", "all", "--include-archived", "--verbose")
	if err == nil {
		t.Fatal("expected --verbose to read and reject corrupt archived claim-1.json")
	}

	// Valid archived claim-1.json is shown only when --verbose is set.
	worktree := filepath.Join(root, ".agent-worktrees", "example-1-arch")
	sessionFile := filepath.Join(root, "archived.jsonl")
	if err := writeTaskSession(directory, 1, taskSession{
		Worktree:    worktree,
		Branch:      "refs/heads/task/example-1-arch",
		SessionFile: sessionFile,
	}); err != nil {
		t.Fatal(err)
	}
	out = run(t, root, "list", "all", "--include-archived", "--verbose")
	if !strings.Contains(out, "Pi session: "+sessionFile) {
		t.Fatalf("list --verbose = %q", out)
	}

	// readActivityState treats a missing state directory as an empty presence set.
	missing := readActivityState(filepath.Join(t.TempDir(), "does-not-exist"))
	if missing.has(taskSessionName(1)) || missing.has(runLockName(1)) || missing.has("merge.lock") {
		t.Fatalf("missing state directory unexpectedly reported files present: %+v", missing.present)
	}
}

func TestListingScopesStatusAndSkipsStatusWhenEmpty(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	firstPath := strings.TrimSpace(run(t, root, "create", "Open task", "--body", "requirements"))
	run(t, root, "create", "Archived task", "--body", "requirements")
	run(t, root, "close", "2", "--body", "done")
	run(t, root, "archive", "2")

	tasks, err := store.Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	// Make storage/ unreadable AND create an unreadable bucket under archive/
	// (bucket 1000, not needed by archived EXAMPLE-2 in bucket 0).
	storageSecret := filepath.Join(tasks.Path, "storage", "EXAMPLE-1", "secret")
	archiveSecret := filepath.Join(tasks.Path, "archive", "1000")
	for _, dir := range []string{storageSecret, archiveSecret} {
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(dir, "hidden.txt"), []byte("hidden\n"))
	}
	testutil.RequireUnreadableDir(t, storageSecret, archiveSecret)

	// Dirty the root task and add an untracked root task; non-archived listing
	// skips storage/ and archive/ while still displaying (M) and (?) markers.
	testutil.WriteFile(t, firstPath, []byte(string(testutil.ReadFile(t, firstPath))+"\nlocal edit\n"))
	untrackedPath := filepath.Join(tasks.Path, "EXAMPLE-3 Untracked task.md")
	testutil.WriteFile(t, untrackedPath, []byte("# EXAMPLE-3: Untracked task\n\nStatus: open\n"))

	out := run(t, root, "list")
	if !strings.Contains(out, "EXAMPLE-1\topen\tOpen task (M)") {
		t.Fatalf("missing (M) marker in root listing: %q", out)
	}
	if !strings.Contains(out, "EXAMPLE-3\topen\tUntracked task (?)") {
		t.Fatalf("missing (?) marker in root listing: %q", out)
	}

	// Listing with --include-archived inspects archive/0 for EXAMPLE-2 while
	// still skipping storage/ and unrelated archive/1000.
	archivedPath := filepath.Join(tasks.Path, "archive", "0", "EXAMPLE-2 Archived task.md")
	testutil.WriteFile(t, archivedPath, []byte(string(testutil.ReadFile(t, archivedPath))+"\narchived edit\n"))
	out, diagnostic, err := invoke(root, "", "list", "all", "--include-archived")
	// archive/1000 is unreadable during Scan(includeArchived=true) (reported as
	// incomplete results), while printTaskListing itself still renders EXAMPLE-2
	// with (archived) (M) without failing on storage/ or archive/1000.
	if err == nil || !strings.Contains(err.Error(), "incomplete task results") {
		t.Fatalf("expected scan error from unreadable archive/1000, got out=%q diag=%q err=%v", out, diagnostic, err)
	}
	if !strings.Contains(out, "EXAMPLE-2\tclosed\tArchived task (archived) (M)") {
		t.Fatalf("missing archived (M) marker: %q", out)
	}

	// Make archive/1000 readable again and verify --include-archived succeeds
	// cleanly even while storage/ remains unreadable.
	if err := os.Chmod(archiveSecret, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(archiveSecret); err != nil {
		t.Fatal(err)
	}
	out = run(t, root, "list", "all", "--include-archived")
	if !strings.Contains(out, "EXAMPLE-2\tclosed\tArchived task (archived) (M)") {
		t.Fatalf("missing archived (M) marker with unreadable storage/: %q", out)
	}

	// Empty listing short-circuits Status completely: even with an unreadable
	// tasks index, `list closed` (0 selected) and `search "no match"` succeed
	// without calling StatusPaths.
	indexPath := filepath.Join(tasks.Paths.GitDir, "index")
	indexBackup := testutil.ReadFile(t, indexPath)
	testutil.WriteFile(t, indexPath, []byte("CORRUPT-INDEX"))
	t.Cleanup(func() { os.WriteFile(indexPath, indexBackup, 0600) })

	out, diagnostic, err = invoke(root, "", "list", "done")
	if err != nil || out != "" {
		t.Fatalf("empty list done invoked Status: out=%q diag=%q err=%v", out, diagnostic, err)
	}
	out, diagnostic, err = invoke(root, "", "search", "no-such-task")
	if err != nil || out != "" || !strings.Contains(diagnostic, "No tasks match") {
		t.Fatalf("empty search invoked Status: out=%q diag=%q err=%v", out, diagnostic, err)
	}
}

func TestListWideSelectionPreservesMarkersAndStorageExclusion(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Seed", "--body", "seed")

	tasks, err := store.Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	// Seed > 64 root tasks and > 64 archived tasks so both root-only and
	// archived listings exercise the wide StatusPaths fallback.
	const wideCount = 70
	files := make(map[string][]byte, wideCount*2)
	archiveNumbers := make([]int, 0, wideCount)
	for i := 2; i <= wideCount+1; i++ {
		name := fmt.Sprintf("EXAMPLE-%d Open %d.md", i, i)
		files[name] = []byte(fmt.Sprintf("# EXAMPLE-%d: Open %d\n\nStatus: open\n", i, i))
	}
	for i := 100; i < 100+wideCount; i++ {
		name := fmt.Sprintf("EXAMPLE-%d Archived %d.md", i, i)
		files[name] = []byte(fmt.Sprintf("# EXAMPLE-%d: Archived %d\n\nStatus: closed\n", i, i))
		archiveNumbers = append(archiveNumbers, i)
	}
	session, err := store.Begin(context.Background(), repo)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := session.CommitFiles(files, store.CommitOptions{
		Signature: git.Signature{Name: "Test User", Email: "test@example.com"},
		Message:   "seed wide listing tasks",
	}); err != nil {
		session.Close()
		t.Fatal(err)
	}
	if _, err := session.MoveTasks("EXAMPLE", archiveNumbers, true); err != nil {
		session.Close()
		t.Fatal(err)
	}
	session.Close()

	storageSecret := filepath.Join(tasks.Path, "storage", "EXAMPLE-1", "secret")
	archiveSecret := filepath.Join(tasks.Path, "archive", "1000")
	for _, dir := range []string{storageSecret, archiveSecret} {
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(dir, "hidden.txt"), []byte("hidden\n"))
	}
	testutil.RequireUnreadableDir(t, storageSecret, archiveSecret)

	dirtyRoot := filepath.Join(tasks.Path, "EXAMPLE-5 Open 5.md")
	testutil.WriteFile(t, dirtyRoot, []byte(string(testutil.ReadFile(t, dirtyRoot))+"\nlocal edit\n"))
	untrackedRoot := filepath.Join(tasks.Path, "EXAMPLE-500 Untracked.md")
	testutil.WriteFile(t, untrackedRoot, []byte("# EXAMPLE-500: Untracked\n\nStatus: open\n"))
	dirtyArchived := filepath.Join(tasks.Path, "archive", "0", "EXAMPLE-105 Archived 105.md")
	testutil.WriteFile(t, dirtyArchived, []byte(string(testutil.ReadFile(t, dirtyArchived))+"\narchived edit\n"))

	// Wide root listing (> 64 root tasks) skips unreadable storage/ and archive/1000.
	out := run(t, root, "list")
	if !strings.Contains(out, "EXAMPLE-5\topen\tOpen 5 (M)") {
		t.Fatalf("missing (M) marker in wide root listing: %q", out)
	}
	if !strings.Contains(out, "EXAMPLE-500\topen\tUntracked (?)") {
		t.Fatalf("missing (?) marker in wide root listing: %q", out)
	}
	if strings.Contains(out, "EXAMPLE-6\topen\tOpen 6 (") {
		t.Fatalf("unexpected marker on clean task in wide root listing: %q", out)
	}

	// Wide archived-only listing (> 64 tasks in archive/0) uses Level 1
	// directory-scoped compaction, skipping storage/ and archive/1000.
	out, diagnostic, err := invoke(root, "", "list", "closed", "--include-archived")
	if err == nil || !strings.Contains(err.Error(), "incomplete task results") {
		t.Fatalf("expected scan error from unreadable archive/1000, got out=%q diag=%q err=%v", out, diagnostic, err)
	}
	if !strings.Contains(out, "EXAMPLE-105\tclosed\tArchived 105 (archived) (M)") {
		t.Fatalf("missing archived (M) marker in wide archived listing: %q", out)
	}
	if strings.Contains(out, "EXAMPLE-106\tclosed\tArchived 106 (archived) (") {
		t.Fatalf("unexpected marker on clean archived task: %q", out)
	}
}

func TestDescribeActivityMergingRunTaskStaysActive(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Merging active task", "--body", "requirements")
	run(t, root, "create", "Merging done task", "--body", "requirements")
	run(t, root, "create", "Merging blocked task", "--body", "requirements")

	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, "active", ""); err != nil {
		t.Fatal(err)
	}
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 2, "done", ""); err != nil {
		t.Fatal(err)
	}
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 3, "blocked", ""); err != nil {
		t.Fatal(err)
	}

	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		number int
		branch string
		reason string
	}{
		{1, "refs/heads/task/example-1-merging", ""},
		{2, "refs/heads/task/example-2-done", ""},
		{3, "refs/heads/task/example-3-blocked", "waiting for input"},
	} {
		rec := taskSession{
			Worktree:    filepath.Join(root, ".agent-worktrees", fmt.Sprintf("example-%d", tc.number)),
			Branch:      tc.branch,
			SessionFile: filepath.Join(root, fmt.Sprintf("session-%d.jsonl", tc.number)),
			Reason:      tc.reason,
		}
		if err := writeTaskSession(directory, tc.number, rec); err != nil {
			t.Fatal(err)
		}
	}

	// Simulate post-finishRun mergeWork state for task 1: run-1.lock released,
	// task-lifetime lock (example-1.lock) still held while status is active.
	runLock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	if err := runLock1.Release(); err != nil {
		t.Fatal(err)
	}
	taskLock1, err := state.TryLock(taskLockPath(directory, store.Prefix("EXAMPLE"), 1))
	if err != nil {
		t.Fatal(err)
	}
	defer taskLock1.Close()

	// Tasks 2 and 3 hold task-lifetime locks while undergoing `tasks merge`,
	// but their recorded statuses are done/blocked, not active.
	taskLock2, err := state.TryLock(taskLockPath(directory, store.Prefix("EXAMPLE"), 2))
	if err != nil {
		t.Fatal(err)
	}
	defer taskLock2.Close()
	taskLock3, err := state.TryLock(taskLockPath(directory, store.Prefix("EXAMPLE"), 3))
	if err != nil {
		t.Fatal(err)
	}
	defer taskLock3.Close()

	activity := readActivityState(directory)
	info1, _, err := describeActivity(activity, store.Prefix("EXAMPLE"), store.Task{Number: 1, Title: "Merging active task", Status: "active"}, false)
	if err != nil {
		t.Fatalf("describeActivity(1): %v", err)
	}
	if info1.Status != "active" || info1.Reason != "" || info1.PID != 0 {
		t.Fatalf("describeActivity(1) while merging = %+v, want active with empty reason and pid 0", info1)
	}

	info2, _, err := describeActivity(activity, store.Prefix("EXAMPLE"), store.Task{Number: 2, Title: "Merging done task", Status: "done"}, false)
	if err != nil {
		t.Fatalf("describeActivity(2): %v", err)
	}
	if info2.Status != "done" || info2.Reason != "" {
		t.Fatalf("describeActivity(2) while merging done task = %+v, want done", info2)
	}

	info3, _, err := describeActivity(activity, store.Prefix("EXAMPLE"), store.Task{Number: 3, Title: "Merging blocked task", Status: "blocked"}, false)
	if err != nil {
		t.Fatalf("describeActivity(3): %v", err)
	}
	if info3.Status != "blocked" || info3.Reason != "waiting for input" {
		t.Fatalf("describeActivity(3) while merging blocked task = %+v, want blocked with original reason", info3)
	}

	// Verify CLI commands (status and list) agree while merging.
	var snapshot struct {
		Tasks []taskActivity `json:"tasks"`
	}
	if err := json.Unmarshal([]byte(run(t, root, "status", "--json")), &snapshot); err != nil {
		t.Fatal(err)
	}
	if len(snapshot.Tasks) != 2 || snapshot.Tasks[0].Number != 1 || snapshot.Tasks[0].Status != "active" || snapshot.Tasks[0].Reason != "" || snapshot.Tasks[0].PID != 0 {
		t.Fatalf("status --json while merging = %+v", snapshot.Tasks)
	}
	if snapshot.Tasks[1].Number != 3 || snapshot.Tasks[1].Status != "blocked" || snapshot.Tasks[1].Reason != "waiting for input" {
		t.Fatalf("status --json task 3 = %+v", snapshot.Tasks[1])
	}
	if activeList := run(t, root, "list", "active"); !strings.Contains(activeList, "EXAMPLE-1\tactive\tMerging active task") {
		t.Fatalf("list active while merging = %q", activeList)
	}
	if blockedList := run(t, root, "list", "blocked"); strings.Contains(blockedList, "EXAMPLE-1\t") {
		t.Fatalf("list blocked unexpectedly included merging task 1: %q", blockedList)
	}

	// Releasing example-1.lock leaves both locks unheld: genuinely stopped active
	// task must now report as blocked with the stopped-run reason.
	if err := taskLock1.Release(); err != nil {
		t.Fatal(err)
	}
	activity = readActivityState(directory)
	info1, _, err = describeActivity(activity, store.Prefix("EXAMPLE"), store.Task{Number: 1, Title: "Merging active task", Status: "active"}, false)
	if err != nil {
		t.Fatalf("describeActivity(1) after crash: %v", err)
	}
	const wantStopped = "previous run stopped; run this task again to continue"
	if info1.Status != "blocked" || info1.Reason != wantStopped {
		t.Fatalf("describeActivity(1) after both locks released = %+v, want blocked (%q)", info1, wantStopped)
	}
	if blockedList := run(t, root, "list", "blocked"); !strings.Contains(blockedList, "EXAMPLE-1\tblocked\tMerging active task") {
		t.Fatalf("list blocked after crash = %q", blockedList)
	}
}
