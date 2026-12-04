package cli

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestEditNonInteractiveTitleBodyAndBodyFile(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	metadata := filepath.Join(root, "tasks")

	oldPath := strings.TrimSpace(run(t, root, "create", "Original title", "--topic", "feature/edit", "--body", "Initial description."))
	run(t, root, "comment", "1", "--body", "First comment.")
	artifactSrc := filepath.Join(root, "evidence.txt")
	testutil.WriteFile(t, artifactSrc, []byte("retained artifact\n"))
	run(t, root, "store", "1", artifactSrc)

	// Title-only edit renames file and updates heading while keeping metadata,
	// description, comments, and stored artifacts intact.
	before := fixtureRevision(t, repo, store.Branch)
	newPath := strings.TrimSpace(run(t, root, "edit", "1", "--title", "Renamed title"))
	wantPath := filepath.Join(metadata, "EXAMPLE-1 Renamed title.md")
	if newPath != wantPath {
		t.Fatalf("title edit path = %q, want %q", newPath, wantPath)
	}
	afterTitle := fixtureRevision(t, repo, store.Branch)
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != before {
		t.Fatalf("title edit should write one commit on %s, got parent %s", before, got)
	}
	if _, err := os.Lstat(oldPath); !os.IsNotExist(err) {
		t.Fatalf("old task path still exists: %v", err)
	}
	shown := run(t, root, "show", "1", "--raw")
	for _, want := range []string{
		"# EXAMPLE-1: Renamed title\n",
		"Status: open\n",
		"Topic: feature/edit\n",
		"## Description\n\nInitial description.\n",
		"First comment.\n",
	} {
		if !strings.Contains(shown, want) {
			t.Fatalf("title edit missing %q in:\n%s", want, shown)
		}
	}
	if got := run(t, root, "list"); !strings.Contains(got, "EXAMPLE-1\topen\tRenamed title") {
		t.Fatalf("list after title edit = %q", got)
	}
	if got := strings.TrimSpace(run(t, root, "store", "1")); got != filepath.Join("tasks", "storage", "EXAMPLE-1", "evidence.txt") {
		t.Fatalf("stored artifacts changed after rename: %q", got)
	}
	assertFixtureClean(t, metadata)

	// Body-only edit via --body preserves heading, metadata, and comments.
	out := strings.TrimSpace(run(t, root, "edit", "1", "--body", "Updated description.\n\n- Criterion 1\n- Criterion 2"))
	if out != wantPath {
		t.Fatalf("body edit path = %q, want %q", out, wantPath)
	}
	afterBody := fixtureRevision(t, repo, store.Branch)
	if afterBody == afterTitle {
		t.Fatal("body edit did not commit")
	}
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != afterTitle {
		t.Fatalf("body edit should write one commit on %s, got parent %s", afterTitle, got)
	}
	shown = run(t, root, "show", "1", "--raw")
	if strings.Contains(shown, "Initial description.") {
		t.Fatalf("old description remained:\n%s", shown)
	}
	for _, want := range []string{
		"# EXAMPLE-1: Renamed title\n",
		"Status: open\n",
		"Topic: feature/edit\n",
		"## Description\n\nUpdated description.\n\n- Criterion 1\n- Criterion 2\n",
		"First comment.\n",
	} {
		if !strings.Contains(shown, want) {
			t.Fatalf("body edit missing %q in:\n%s", want, shown)
		}
	}
	assertFixtureClean(t, metadata)

	// Body-only edit via --body-file (relative path) and via --body-file - (stdin).
	relFile := "new-body.md"
	testutil.WriteFile(t, filepath.Join(root, relFile), []byte("Body loaded from file.\n"))
	run(t, root, "edit", "1", "--body-file", relFile)
	shown = run(t, root, "show", "1", "--raw")
	if !strings.Contains(shown, "## Description\n\nBody loaded from file.\n") || !strings.Contains(shown, "First comment.\n") {
		t.Fatalf("body-file edit result:\n%s", shown)
	}

	stdinOut, stderr, err := invoke(root, "Body from stdin.\n\nSecond paragraph.\n", "edit", "1", "--body-file", "-")
	if err != nil || stderr != "" || strings.TrimSpace(stdinOut) != wantPath {
		t.Fatalf("stdin body-file edit: out=%q err=%q %v", stdinOut, stderr, err)
	}
	shown = run(t, root, "show", "1", "--raw")
	if !strings.Contains(shown, "## Description\n\nBody from stdin.\n\nSecond paragraph.\n") || !strings.Contains(shown, "First comment.\n") {
		t.Fatalf("stdin edit result:\n%s", shown)
	}
	assertFixtureClean(t, metadata)

	// Combined --title and --body updates both in a single atomic commit.
	beforeCombined := fixtureRevision(t, repo, store.Branch)
	combinedPath := strings.TrimSpace(run(t, root, "edit", "EXAMPLE-1", "--title", "Final title", "--body", "Final body."))
	wantCombined := filepath.Join(metadata, "EXAMPLE-1 Final title.md")
	if combinedPath != wantCombined {
		t.Fatalf("combined edit path = %q, want %q", combinedPath, wantCombined)
	}
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != beforeCombined {
		t.Fatalf("combined edit should write one atomic commit on %s, got parent %s", beforeCombined, got)
	}
	if _, err := os.Lstat(wantPath); !os.IsNotExist(err) {
		t.Fatalf("previous path remained after combined edit: %v", err)
	}
	shown = run(t, root, "show", "1", "--raw")
	for _, want := range []string{
		"# EXAMPLE-1: Final title\n",
		"Status: open\n",
		"Topic: feature/edit\n",
		"## Description\n\nFinal body.\n",
		"First comment.\n",
	} {
		if !strings.Contains(shown, want) {
			t.Fatalf("combined edit missing %q in:\n%s", want, shown)
		}
	}
	if got := strings.TrimSpace(run(t, root, "store", "1")); got != filepath.Join("tasks", "storage", "EXAMPLE-1", "evidence.txt") {
		t.Fatalf("stored artifacts changed after combined edit: %q", got)
	}
	if got := run(t, root, "check"); !strings.Contains(got, "Checked 1 task(s): OK") {
		t.Fatalf("check after edits = %q", got)
	}
	assertFixtureClean(t, metadata)
}

func TestEditNonInteractiveNoOpsAndConfirmations(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Steady title", "--body", "Steady body."))
	before := fixtureRevision(t, repo, store.Branch)

	for _, args := range [][]string{
		{"edit", "1", "--title", "Steady title"},
		{"edit", "1", "--title", "  Steady title  "},
		{"edit", "1", "--body", "Steady body."},
		{"edit", "1", "--body", "\nSteady body.\n\n"},
		{"edit", "1", "--title", "Steady title", "--body", "Steady body."},
	} {
		out := strings.TrimSpace(run(t, root, args...))
		if out != path {
			t.Fatalf("%v: output = %q, want %q", args, out, path)
		}
		if got := fixtureRevision(t, repo, store.Branch); got != before {
			t.Fatalf("%v: no-op created commit %s (was %s)", args, got, before)
		}
	}

	// Verify interactive terminal confirmation formatting for Unchanged and Edited.
	env := testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=")
	got, diagnostic, err := outputTerminalEnv(t, root, env, "edit", "1", "--title", "Steady title")
	wantUnchanged := "ℹ️ \x1b[1;36mUnchanged:\x1b[0m \x1b[4;36mEXAMPLE-1\x1b[0m \x1b[3;36mSteady title\x1b[0m\n"
	if err != nil || diagnostic != "" || got != wantUnchanged {
		t.Fatalf("unchanged confirmation = %q, %q, %v; want %q", got, diagnostic, err, wantUnchanged)
	}

	got, diagnostic, err = outputTerminalEnv(t, root, env, "edit", "1", "--title", "Fresh title")
	wantEdited := "✅ \x1b[1;32mEdited:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mFresh title\x1b[0m\n"
	if err != nil || diagnostic != "" || got != wantEdited {
		t.Fatalf("edited confirmation = %q, %q, %v; want %q", got, diagnostic, err, wantEdited)
	}
}

func TestEditNonInteractiveValidationAndMutualExclusion(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Validate me", "--body", "Body.")
	before := fixtureRevision(t, repo, store.Branch)

	emptyFile := filepath.Join(root, "empty.md")
	testutil.WriteFile(t, emptyFile, []byte("   \n\t\n"))
	invalidUTF8 := filepath.Join(root, "bad.bin")
	if err := os.WriteFile(invalidUTF8, []byte{0xff, 0xfe}, 0600); err != nil {
		t.Fatal(err)
	}

	// Mutual exclusion of --body and --body-file is a usage error (exit code 2).
	for _, args := range [][]string{
		{"edit", "1", "--body", "a", "--body-file", emptyFile},
		{"edit", "1", "--title", "New", "--body", "a", "--body-file", "-"},
	} {
		out, _, err := invoke(root, "stdin", args...)
		if out != "" || err == nil || ExitCode(err) != 2 || !strings.Contains(err.Error(), "mutually exclusive") {
			t.Fatalf("%v: out=%q err=%v; want mutual exclusion usage error", args, out, err)
		}
	}

	// Validation errors for title and body inputs.
	for _, tc := range []struct {
		args  []string
		stdin string
		want  string
	}{
		{[]string{"edit", "1", "--title", ""}, "", "title must be nonempty"},
		{[]string{"edit", "1", "--title", "   "}, "", "title must be nonempty"},
		{[]string{"edit", "1", "--title", "bad\u2215title"}, "", "title must be nonempty"},
		{[]string{"edit", "1", "--title", `bad\title`}, "", "title must be nonempty"},
		{[]string{"edit", "1", "--title", "line1\nline2"}, "", "title must be nonempty"},
		{[]string{"edit", "1", "--title", "bad\x1btitle"}, "", "title must be nonempty"},
		{[]string{"edit", "1", "--body", ""}, "", "task text must not be empty"},
		{[]string{"edit", "1", "--body", "   \n\t"}, "", "task text must not be empty"},
		{[]string{"edit", "1", "--body-file", emptyFile}, "", "task text must not be empty"},
		{[]string{"edit", "1", "--body-file", "-"}, "   \n", "task text must not be empty"},
		{[]string{"edit", "1", "--body-file", invalidUTF8}, "", "task text must be UTF-8"},
		{[]string{"edit", "1", "--body-file", filepath.Join(root, "missing.md")}, "", "no such file"},
		// Without flags, edit still requires an interactive terminal.
		{[]string{"edit", "1"}, "", "`tasks edit` requires an interactive terminal"},
	} {
		out, _, err := invoke(root, tc.stdin, tc.args...)
		if out != "" || err == nil || !strings.Contains(err.Error(), tc.want) {
			t.Fatalf("%v: out=%q err=%v; want error containing %q", tc.args, out, err, tc.want)
		}
	}
	if got := fixtureRevision(t, repo, store.Branch); got != before {
		t.Fatalf("failed validations changed tasks ref from %s to %s", before, got)
	}
}

func TestEditNonInteractiveRunningTaskLock(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	path := strings.TrimSpace(run(t, root, "create", "Running task", "--body", "Original body."))
	before := fixtureRevision(t, repo, store.Branch)

	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()

	// Renaming a running task must be refused without mutating the task.
	fails(t, root, "already has a running agent", "edit", "1", "--title", "Different title")
	fails(t, root, "already has a running agent", "edit", "1", "--title", "Different title", "--body", "New body.")
	if got := fixtureRevision(t, repo, store.Branch); got != before {
		t.Fatalf("blocked rename committed %s", got)
	}
	if _, err := os.Lstat(path); err != nil {
		t.Fatalf("original task path missing after blocked rename: %v", err)
	}

	// Same-title no-op and body-only edits do not change the filename and remain allowed.
	if out := strings.TrimSpace(run(t, root, "edit", "1", "--title", "Running task")); out != path {
		t.Fatalf("no-op title while running = %q, want %q", out, path)
	}
	if out := strings.TrimSpace(run(t, root, "edit", "1", "--body", "Updated while running.")); out != path {
		t.Fatalf("body edit while running = %q, want %q", out, path)
	}
	if shown := run(t, root, "show", "1", "--raw"); !strings.Contains(shown, "Updated while running.") {
		t.Fatalf("body edit while running lost text:\n%s", shown)
	}

	// Releasing the lock allows renaming.
	lock.Close()
	renamed := strings.TrimSpace(run(t, root, "edit", "1", "--title", "Renamed after run"))
	if !strings.HasSuffix(renamed, "EXAMPLE-1 Renamed after run.md") {
		t.Fatalf("rename after unlock = %q", renamed)
	}
}

func TestEditNonInteractiveDirtyWorktreeAndCollisions(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	metadata := filepath.Join(root, "tasks")
	first := strings.TrimSpace(run(t, root, "create", "First task", "--body", "First body."))
	second := strings.TrimSpace(run(t, root, "create", "Second task", "--body", "Second body."))

	// Dirty changes on EXAMPLE-1 block both --body and --title edits,
	// including unchanged no-ops, edits when manual changes broke Status,
	// and renames even while a task lock is held.
	originalFirst := string(testutil.ReadFile(t, first))
	dirtyFirst := originalFirst + "\nUncommitted manual edit.\n"
	testutil.WriteFile(t, first, []byte(dirtyFirst))
	before := fixtureRevision(t, repo, store.Branch)

	fails(t, root, "manual changes to", "edit", "1", "--body", "Attempt overwrite")
	fails(t, root, "manual changes to", "edit", "1", "--title", "Attempt rename")
	fails(t, root, "manual changes to", "edit", "1", "--title", "First task")
	fails(t, root, "manual changes to", "edit", "1", "--body", "First body.\n\nUncommitted manual edit.")
	fails(t, root, "manual changes to", "comment", "1", "--body", "Blocked comment")
	fails(t, root, "manual changes to", "close", "1", "--body", "Blocked close")

	// A dirty edit that breaks Status should still report manual changes before
	// reporting a status parse error.
	brokenStatus := strings.Replace(originalFirst, "Status: open", "Status: bogus", 1)
	testutil.WriteFile(t, first, []byte(brokenStatus))
	fails(t, root, "manual changes to", "edit", "1", "--body", "Attempt overwrite")
	fails(t, root, "manual changes to", "edit", "1", "--title", "Attempt rename")

	// A dirty rename fails before contending on the running-agent task lock.
	testutil.WriteFile(t, first, []byte(dirtyFirst))
	stateDir, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(stateDir, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	fails(t, root, "manual changes to", "edit", "1", "--title", "Attempt locked rename")
	lock.Close()

	if got := string(testutil.ReadFile(t, first)); got != dirtyFirst {
		t.Fatalf("dirty file was overwritten: %q", got)
	}
	if got := fixtureRevision(t, repo, store.Branch); got != before {
		t.Fatalf("dirty edit committed %s", got)
	}

	// Editing clean EXAMPLE-2 succeeds and preserves dirty EXAMPLE-1 untouched.
	renamedSecond := strings.TrimSpace(run(t, root, "edit", "2", "--title", "Second renamed", "--body", "Second updated."))
	if !strings.HasSuffix(renamedSecond, "EXAMPLE-2 Second renamed.md") {
		t.Fatalf("unrelated edit failed: %q", renamedSecond)
	}
	if got := string(testutil.ReadFile(t, first)); got != dirtyFirst {
		t.Fatalf("unrelated dirty file changed: %q", got)
	}

	// Restore EXAMPLE-1 to clean and test destination collision with a staged index entry.
	testutil.WriteFile(t, first, []byte(originalFirst))
	tasks, err := store.Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()
	blob, err := tasks.Repository.WriteBlob([]byte("staged collision\n"))
	if err != nil {
		t.Fatal(err)
	}
	tempIndex := filepath.Join(tasks.Paths.GitDir, "collision-index")
	head, err := tasks.Repository.Head()
	if err != nil {
		t.Fatal(err)
	}
	if err := tasks.Repository.EditIndexFile(tempIndex, head.ID, []git.TreeEdit{{Path: "EXAMPLE-1 Collide.md", ID: blob, Mode: 0100644}}); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tempIndex, filepath.Join(tasks.Paths.GitDir, "index")); err != nil {
		t.Fatal(err)
	}
	fails(t, root, "duplicate path in the task index", "edit", "1", "--title", "Collide")
	// Reset index back to HEAD.
	tempIndex = filepath.Join(tasks.Paths.GitDir, "clean-index")
	if err := tasks.Repository.EditIndexFile(tempIndex, head.ID, nil); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tempIndex, filepath.Join(tasks.Paths.GitDir, "index")); err != nil {
		t.Fatal(err)
	}

	// On case-insensitive filesystems, a distinct file whose name collides by
	// case must be preserved and the rename refused.
	if testutil.IsCaseInsensitiveDir(t, metadata) {
		blocker := filepath.Join(metadata, "example-1 target.md")
		testutil.WriteFile(t, blocker, []byte("unrelated file\n"))
		fails(t, root, "destination path already exists", "edit", "1", "--title", "Target")
		if got := string(testutil.ReadFile(t, blocker)); got != "unrelated file\n" {
			t.Fatalf("blocker modified: %q", got)
		}
		if _, err := os.Lstat(first); err != nil {
			t.Fatalf("original task missing after collision: %v", err)
		}
		if err := os.Remove(blocker); err != nil {
			t.Fatal(err)
		}
	}
	_ = second
}

func TestEditNonInteractiveCaseOnlyRename(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	metadata := filepath.Join(root, "tasks")
	run(t, root, "create", "Mixed Case Title", "--body", "Initial body.")

	before := fixtureRevision(t, repo, store.Branch)
	lowerPath := strings.TrimSpace(run(t, root, "edit", "1", "--title", "mixed case title"))
	wantLower := filepath.Join(metadata, "EXAMPLE-1 mixed case title.md")
	if lowerPath != wantLower {
		t.Fatalf("case-only rename path = %q, want %q", lowerPath, wantLower)
	}
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != before {
		t.Fatalf("case-only rename should create one commit")
	}
	if !testutil.HasLiteralEntry(t, metadata, "EXAMPLE-1 mixed case title.md") || testutil.HasLiteralEntry(t, metadata, "EXAMPLE-1 Mixed Case Title.md") {
		t.Fatalf("unexpected directory entries after case-only rename")
	}
	if shown := run(t, root, "show", "1", "--raw"); !strings.HasPrefix(shown, "# EXAMPLE-1: mixed case title\n") {
		t.Fatalf("heading not updated on case-only rename:\n%s", shown)
	}
	assertFixtureClean(t, metadata)
	if got := run(t, root, "check"); !strings.Contains(got, "Checked 1 task(s): OK") {
		t.Fatalf("check after case-only rename = %q", got)
	}

	// Combined case-only rename + body update in one commit.
	mid := fixtureRevision(t, repo, store.Branch)
	upperPath := strings.TrimSpace(run(t, root, "edit", "1", "--title", "MIXED CASE TITLE", "--body", "Updated after case rename."))
	wantUpper := filepath.Join(metadata, "EXAMPLE-1 MIXED CASE TITLE.md")
	if upperPath != wantUpper {
		t.Fatalf("second case-only rename path = %q, want %q", upperPath, wantUpper)
	}
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != mid {
		t.Fatalf("combined case-only rename should create one commit")
	}
	if !testutil.HasLiteralEntry(t, metadata, "EXAMPLE-1 MIXED CASE TITLE.md") {
		t.Fatalf("missing literal upper-case file")
	}
	shown := run(t, root, "show", "1", "--raw")
	if !strings.HasPrefix(shown, "# EXAMPLE-1: MIXED CASE TITLE\n") || !strings.Contains(shown, "Updated after case rename.") {
		t.Fatalf("unexpected content after combined case-only rename:\n%s", shown)
	}
	assertFixtureClean(t, metadata)
}

func TestEditNonInteractiveProspectiveStore(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Before removal", "--body", "Initial body.")
	metadata := filepath.Join(root, "tasks")
	// Remove the tasks worktree so the store is prospective.
	fixtureRemoveWorktree(t, repo, metadata)
	if _, err := os.Lstat(metadata); !os.IsNotExist(err) {
		t.Fatalf("expected missing tasks checkout: %v", err)
	}

	// A no-op edit must not bootstrap the prospective checkout.
	before := fixtureRevision(t, repo, store.Branch)
	run(t, root, "edit", "1", "--title", "Before removal")
	if _, err := os.Lstat(metadata); !os.IsNotExist(err) {
		t.Fatalf("no-op edit materialized prospective checkout: %v", err)
	}
	if got := fixtureRevision(t, repo, store.Branch); got != before {
		t.Fatalf("no-op edit committed on prospective checkout")
	}

	// A real rename + body edit materializes the checkout and commits cleanly.
	out := strings.TrimSpace(run(t, root, "edit", "1", "--title", "After prospective", "--body", "Updated body."))
	want := filepath.Join(metadata, "EXAMPLE-1 After prospective.md")
	if out != want {
		t.Fatalf("prospective edit path = %q, want %q", out, want)
	}
	if got := fixtureRevision(t, repo, store.Branch+"^"); got != before {
		t.Fatalf("prospective edit should create one commit")
	}
	assertFixtureClean(t, metadata)
	shown := run(t, root, "show", "1", "--raw")
	if !strings.HasPrefix(shown, "# EXAMPLE-1: After prospective\n") || !strings.Contains(shown, "Updated body.") {
		t.Fatalf("unexpected prospective edit content:\n%s", shown)
	}
}

func TestEditAndWriteFilterAndContentRejection(t *testing.T) {
	t.Parallel()
	for _, prospective := range []bool{false, true} {
		mode := "materialized"
		if prospective {
			mode = "prospective"
		}
		t.Run(mode+"/external-filter", func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			metadata := filepath.Join(root, "tasks")
			first := strings.TrimSpace(run(t, root, "create", "Filtered task", "--body", "Initial body."))
			original := string(testutil.ReadFile(t, first))

			// Commit .gitattributes enabling an external filter for task files.
			testutil.WriteFile(t, filepath.Join(metadata, ".gitattributes"), []byte("*.md filter=custom\n"))
			commitFixtureFiles(t, metadata, "add filter attributes", ".gitattributes")
			if err := repo.SetLocalConfig("filter.custom.clean", "must-not-run"); err != nil {
				t.Fatal(err)
			}
			if prospective {
				fixtureRemoveWorktree(t, repo, metadata)
			}
			before := fixtureRevision(t, repo, store.Branch)

			for _, args := range [][]string{
				{"create", "New filtered", "--body", "Body."},
				{"comment", "1", "--body", "Comment."},
				{"close", "1", "--body", "Close."},
				{"edit", "1", "--body", "Updated body."},
				{"edit", "1", "--title", "Renamed filtered"},
			} {
				fails(t, root, "external filter", args...)
			}
			if got := fixtureRevision(t, repo, store.Branch); got != before {
				t.Fatalf("external filter rejection moved tasks ref from %s to %s", before, got)
			}
			if prospective {
				if _, err := os.Lstat(metadata); !os.IsNotExist(err) {
					t.Fatalf("rejected prospective write materialized tasks/: %v", err)
				}
			} else if got := string(testutil.ReadFile(t, first)); got != original {
				t.Fatalf("rejected materialized write modified task file: %q", got)
			}
		})

		t.Run(mode+"/safecrlf-content", func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			metadata := filepath.Join(root, "tasks")
			first := strings.TrimSpace(run(t, root, "create", "Line endings", "--body", "Initial body."))
			original := string(testutil.ReadFile(t, first))

			testutil.WriteFile(t, filepath.Join(metadata, ".gitattributes"), []byte("*.md text eol=lf\n*EOL-CRLF*.md text eol=crlf\n"))
			commitFixtureFiles(t, metadata, "enforce line endings", ".gitattributes")
			for key, value := range map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"} {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			if prospective {
				fixtureRemoveWorktree(t, repo, metadata)
			}
			before := fixtureRevision(t, repo, store.Branch)

			for _, args := range [][]string{
				{"create", "CRLF task", "--body", "first\r\nsecond"},
				{"comment", "1", "--body", "first\r\nsecond"},
				{"edit", "1", "--title", "EOL-CRLF renamed", "--body", "first\r\nsecond"},
			} {
				fails(t, root, "LF", args...)
			}
			if got := fixtureRevision(t, repo, store.Branch); got != before {
				t.Fatalf("safecrlf rejection moved tasks ref from %s to %s", before, got)
			}
			if prospective {
				if _, err := os.Lstat(metadata); !os.IsNotExist(err) {
					t.Fatalf("rejected prospective write materialized tasks/: %v", err)
				}
			} else if got := string(testutil.ReadFile(t, first)); got != original {
				t.Fatalf("rejected materialized write modified task file: %q", got)
			}

			// Editing an LF task file in place with CRLF --body normalizes to LF,
			// so it satisfies *.md text eol=lf under core.safecrlf=true.
			run(t, root, "edit", "1", "--body", "first\r\nsecond")
			if shown := run(t, root, "show", "1", "--raw"); strings.Contains(shown, "\r\n") || !strings.Contains(shown, "first\nsecond\n") {
				t.Fatalf("LF task edit did not normalize CRLF body to LF:\n%q", shown)
			}
		})
	}
}

func TestEditNonInteractiveSlashTitleAndMismatchRepair(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	metadata := filepath.Join(root, "tasks")
	run(t, root, "create", "Plain title", "--body", "Initial body.")

	// Rename to a title with multiple slashes (including trailing slash).
	slashTitle := "Move ADRs from docs/adr/ to docs/adrs/"
	wantFile := store.TaskFilename("EXAMPLE-1", slashTitle)
	gotPath := strings.TrimSpace(run(t, root, "edit", "1", "--title", slashTitle))
	if gotPath != filepath.Join(metadata, wantFile) {
		t.Fatalf("slash rename path = %q, want %q", gotPath, filepath.Join(metadata, wantFile))
	}
	if !testutil.HasLiteralEntry(t, metadata, wantFile) {
		t.Fatalf("missing literal encoded file %q", wantFile)
	}
	if shown := run(t, root, "show", "1", "--raw"); !strings.HasPrefix(shown, "# EXAMPLE-1: "+slashTitle+"\n") {
		t.Fatalf("heading not updated with literal '/':\n%s", shown)
	}
	if listed := run(t, root, "list", "all"); !strings.Contains(listed, "EXAMPLE-1\topen\t"+slashTitle+"\n") {
		t.Fatalf("list did not show '/': %q", listed)
	}
	if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
		t.Fatalf("check failed after slash rename: %q", checked)
	}

	// Self-heal a heading/filename mismatch by matching the heading via --title
	// (even though ReadWorking already parses task.Title as the heading title).
	oldPath := filepath.Join(metadata, "EXAMPLE-2 Old name.md")
	commitTaskText(t, repo, oldPath, "# EXAMPLE-2: New/name\n\nStatus: open\n\n## Description\n\nBody.\n")
	fails(t, root, "does not match filename", "check")
	healed := strings.TrimSpace(run(t, root, "edit", "2", "--title", "New/name"))
	wantHealed := filepath.Join(metadata, "EXAMPLE-2 New\u2215name.md")
	if healed != wantHealed {
		t.Fatalf("self-heal rename path = %q, want %q", healed, wantHealed)
	}
	if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 2 task(s): OK") {
		t.Fatalf("check failed after self-heal rename: %q", checked)
	}

	// Self-heal a mismatch in the other direction (fix heading to match filename).
	thirdPath := filepath.Join(metadata, "EXAMPLE-3 Keep filename.md")
	commitTaskText(t, repo, thirdPath, "# EXAMPLE-3: Wrong heading\n\nStatus: open\n\n## Description\n\nBody.\n")
	fails(t, root, "does not match filename", "check")
	fixed := strings.TrimSpace(run(t, root, "edit", "3", "--title", "Keep filename"))
	if fixed != thirdPath {
		t.Fatalf("self-heal heading path = %q, want %q", fixed, thirdPath)
	}
	if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 3 task(s): OK") {
		t.Fatalf("check failed after self-heal heading fix: %q", checked)
	}
}

func TestRejectUnfencedConflictMarkersInCreateCommentClose(t *testing.T) {
	t.Parallel()
	const (
		unfenced = "Before\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\nAfter"
		fenced   = "Example:\n\x60\x60\x60diff\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\n\x60\x60\x60"
	)

	for _, prospective := range []bool{false, true} {
		mode := "materialized"
		if prospective {
			mode = "prospective"
		}
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			metadata := filepath.Join(root, "tasks")
			first := strings.TrimSpace(run(t, root, "create", "Clean task", "--body", "Initial body."))
			original := string(testutil.ReadFile(t, first))
			if prospective {
				fixtureRemoveWorktree(t, repo, metadata)
			}
			before := fixtureRevision(t, repo, store.Branch)

			for _, args := range [][]string{
				{"create", "Conflict body", "--body", unfenced},
				{"comment", "1", "--body", unfenced},
				{"close", "1", "--body", unfenced},
			} {
				fails(t, root, "unresolved merge conflict", args...)
			}
			if got := fixtureRevision(t, repo, store.Branch); got != before {
				t.Fatalf("rejected conflict write moved tasks ref from %s to %s", before, got)
			}
			if prospective {
				if _, err := os.Lstat(metadata); !os.IsNotExist(err) {
					t.Fatalf("rejected prospective conflict write materialized tasks/: %v", err)
				}
			} else if got := string(testutil.ReadFile(t, first)); got != original {
				t.Fatalf("rejected conflict write modified task file: %q", got)
			}

			// Fenced conflict marker examples remain valid in create, comment, and close.
			run(t, root, "create", "Fenced create", "--body", fenced)
			run(t, root, "comment", "1", "--body", fenced)
			run(t, root, "close", "1", "--body", fenced)
			if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 2 task(s): OK") {
				t.Fatalf("check failed after fenced examples: %q", checked)
			}
			assertFixtureClean(t, metadata)
		})
	}

	t.Run("cross-boundary-and-corrupted-existing-tickets", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		metadata := filepath.Join(root, "tasks")

		// A comment or close note that completes a partial conflict marker in the
		// existing ticket must be rejected before committing.
		partial := strings.TrimSpace(run(t, root, "create", "Partial marker", "--body", "<<<<<<< HEAD\nours\n======="))
		beforePartial := fixtureRevision(t, repo, store.Branch)
		fails(t, root, "unresolved merge conflict", "comment", "1", "--body", ">>>>>>> incoming")
		fails(t, root, "unresolved merge conflict", "close", "1", "--body", ">>>>>>> incoming")
		if got := fixtureRevision(t, repo, store.Branch); got != beforePartial {
			t.Fatalf("cross-boundary conflict committed %s (was %s)", got, beforePartial)
		}
		if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
			t.Fatalf("check failed on valid partial ticket: %q", checked)
		}
		_ = partial

		// Commenting on or closing an already-conflicted ticket or one with invalid
		// Status/Topic headers must be rejected without modifying the store.
		conflicted := strings.TrimSpace(run(t, root, "create", "Already conflicted", "--body", "body"))
		badStatus := strings.TrimSpace(run(t, root, "create", "Bad status", "--body", "body"))
		badTopic := strings.TrimSpace(run(t, root, "create", "Bad topic", "--body", "body"))
		commitTaskText(t, repo, conflicted, "# EXAMPLE-2: Already conflicted\n\nStatus: open\n\n## Description\n\n"+unfenced+"\n")
		commitTaskText(t, repo, badStatus, "# EXAMPLE-3: Bad status\n\nStatus: bogus\n\n## Description\n\nBody.\n")
		commitTaskText(t, repo, badTopic, "# EXAMPLE-4: Bad topic\n\nStatus: open\nTopic: refs/heads/bad\n\n## Description\n\nBody.\n")
		beforeCorrupt := fixtureRevision(t, repo, store.Branch)

		fails(t, root, "unresolved merge conflict", "comment", "2", "--body", "Normal comment.")
		fails(t, root, "unresolved merge conflict", "close", "2", "--body", "Normal close.")
		fails(t, root, "expected exactly one Status:", "comment", "3", "--body", "Normal comment.")
		fails(t, root, "expected exactly one Status:", "close", "3", "--body", "Normal close.")
		fails(t, root, "expected at most one Topic:", "comment", "4", "--body", "Normal comment.")
		fails(t, root, "expected at most one Topic:", "close", "4", "--body", "Normal close.")
		if got := fixtureRevision(t, repo, store.Branch); got != beforeCorrupt {
			t.Fatalf("rejected mutations on broken tickets committed %s (was %s)", got, beforeCorrupt)
		}
		assertFixtureClean(t, metadata)
	})
}
