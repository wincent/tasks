package cli

import (
	"context"
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestSlashTitlesAcrossCommands(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	metadata := filepath.Join(root, "tasks")

	// Create rejects U+2215 and backslash.
	fails(t, root, "without backslashes or U+2215", "create", "bad\u2215title", "--body", "Body.")
	fails(t, root, "without backslashes or U+2215", "create", `bad\title`, "--body", "Body.")

	const title = "Move ADRs from docs/adr/ to docs/adrs/"
	wantFilename := "EXAMPLE-1 Move ADRs from docs\u2215adr\u2215 to docs\u2215adrs\u2215.md"
	created := strings.TrimSpace(run(t, root, "create", title, "--body", "Move them cleanly."))
	if created != filepath.Join(metadata, wantFilename) {
		t.Fatalf("create path = %q, want %q", created, filepath.Join(metadata, wantFilename))
	}

	// Edge-case slash titles: slash-only and consecutive slashes.
	slashOnly := strings.TrimSpace(run(t, root, "create", "/", "--body", "Slash only."))
	if filepath.Base(slashOnly) != "EXAMPLE-2 \u2215.md" {
		t.Fatalf("slash-only path = %q", slashOnly)
	}
	doubleSlash := strings.TrimSpace(run(t, root, "create", "a//b/", "--body", "Consecutive slashes."))
	if filepath.Base(doubleSlash) != "EXAMPLE-3 a\u2215\u2215b\u2215.md" {
		t.Fatalf("double-slash path = %q", doubleSlash)
	}

	// tasks show displays the canonical '/' heading.
	if shown := run(t, root, "show", "1", "--raw"); !strings.HasPrefix(shown, "# EXAMPLE-1: "+title+"\n") {
		t.Fatalf("show 1 = %q", shown)
	}

	// tasks list (text and JSON) displays '/' in titles.
	listed := run(t, root, "list", "all")
	for _, wantRow := range []string{
		"EXAMPLE-1\topen\t" + title + "\n",
		"EXAMPLE-2\topen\t/\n",
		"EXAMPLE-3\topen\ta//b/\n",
	} {
		if !strings.Contains(listed, wantRow) {
			t.Fatalf("list missing %q:\n%s", wantRow, listed)
		}
	}
	var listedJSON []store.Task
	if err := json.Unmarshal([]byte(run(t, root, "list", "all", "--json")), &listedJSON); err != nil {
		t.Fatal(err)
	}
	if len(listedJSON) != 3 || listedJSON[0].Title != title || listedJSON[1].Title != "/" || listedJSON[2].Title != "a//b/" {
		t.Fatalf("list --json = %+v", listedJSON)
	}

	// tasks search matches literal '/' in titles (not U+2215).
	if found := run(t, root, "search", "docs/adr/"); found != "EXAMPLE-1\topen\t"+title+"\n" {
		t.Fatalf("search docs/adr/ = %q", found)
	}
	if found := run(t, root, "search", "a//b/"); found != "EXAMPLE-3\topen\ta//b/\n" {
		t.Fatalf("search a//b/ = %q", found)
	}
	if found := run(t, root, "list", "all", "-q", `title:"docs/adr/"`); found != "EXAMPLE-1\topen\t"+title+"\n" {
		t.Fatalf("query title:\"docs/adr/\" = %q", found)
	}

	// tasks status (text and JSON) displays '/' when task is active/blocked.
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	lock, err := state.TryLock(runLockPath(stateDirectory(paths), 1))
	if err != nil {
		t.Fatal(err)
	}
	statusText := run(t, root, "status")
	if !strings.Contains(statusText, "EXAMPLE-1") || !strings.Contains(statusText, title) {
		t.Fatalf("status text = %q; want title %q", statusText, title)
	}
	var statusJSON struct {
		Tasks []store.Task `json:"tasks"`
	}
	if err := json.Unmarshal([]byte(run(t, root, "status", "--json")), &statusJSON); err != nil {
		t.Fatal(err)
	}
	if len(statusJSON.Tasks) != 1 || statusJSON.Tasks[0].Title != title {
		t.Fatalf("status --json = %+v", statusJSON)
	}
	lock.Close()

	// tasks archive and unarchive preserve encoded filename and '/' title.
	run(t, root, "archive", "1")
	if archivedList := run(t, root, "list", "all", "--include-archived"); !strings.Contains(archivedList, "EXAMPLE-1\topen\t"+title+" (archived)\n") {
		t.Fatalf("archived list = %q", archivedList)
	}
	if shownArchived := run(t, root, "show", "1", "--raw"); !strings.HasPrefix(shownArchived, "# EXAMPLE-1: "+title+"\n") {
		t.Fatalf("show archived 1 = %q", shownArchived)
	}
	if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 3 task(s): OK") {
		t.Fatalf("check while archived = %q", checked)
	}
	run(t, root, "unarchive", "1")
	if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 3 task(s): OK") {
		t.Fatalf("check after unarchive = %q", checked)
	}
}

func TestGoAndMergeCommitMessageWithSlashTitle(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	const title = "Move ADRs from docs/adr/ to docs/adrs/"
	wantFilename := store.TaskFilename("EXAMPLE-1", title)
	out, err := wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
		const wantTask = "# EXAMPLE-1: " + title + "\n\nStatus: active\n\n## Description\n\nNone provided.\n"
		if got := run(t, root, "show", "1", "--raw"); got != wantTask {
			t.Fatalf("task at launch: got %q, want %q", got, wantTask)
		}
		commitImplementation(t, root, "main-only.txt", "diverged\n")
		commitImplementation(t, piWorktree(t, child), "moved.txt", "done\n")
		return process.Result{}
	}, "go", title)
	if err != nil {
		t.Fatalf("go with slash title failed: %v\n%s", err, out)
	}
	path, _, _ := strings.Cut(out, "\n")
	if filepath.Base(path) != wantFilename {
		t.Fatalf("created filename = %q, want %q", filepath.Base(path), wantFilename)
	}
	if !strings.Contains(out, "EXAMPLE-1 ("+title+") merged into local main.\n") {
		t.Fatalf("merge summary missing slash title:\n%s", out)
	}
	// Verify the merge commit message uses the canonical '/' title, not U+2215.
	gotMsg := strings.TrimSpace(testutil.RunGit(t, root, "log", "-1", "--format=%B", "main"))
	wantMsg := "Merge EXAMPLE-1: " + title
	if gotMsg != wantMsg {
		t.Fatalf("merge commit message = %q, want %q", gotMsg, wantMsg)
	}
	if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
		t.Fatalf("check after go+merge = %q", checked)
	}
}

func TestCheckReportsHeadingErrors(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name     string
		filename string
		content  string
		archived bool
		wantErr  string
	}{
		{
			name:     "missing-heading",
			filename: "EXAMPLE-1 Missing.md",
			content:  "Status: open\n",
			wantErr:  "missing '# EXAMPLE-1: <title>' heading",
		},
		{
			name:     "wrong-id",
			filename: "EXAMPLE-1 Wrong.md",
			content:  "# EXAMPLE-2: Wrong\n\nStatus: open\n",
			wantErr:  "expected '# EXAMPLE-1: <title>' heading",
		},
		{
			name:     "invalid-u2215-heading",
			filename: "EXAMPLE-1 Slash\u2215title.md",
			content:  "# EXAMPLE-1: Slash\u2215title\n\nStatus: open\n",
			wantErr:  "invalid task title",
		},
		{
			name:     "invalid-backslash-heading",
			filename: "EXAMPLE-1 Plain.md",
			content:  "# EXAMPLE-1: Bad\\title\n\nStatus: open\n",
			wantErr:  "invalid task title",
		},
		{
			name:     "heading-filename-mismatch",
			filename: "EXAMPLE-1 File title.md",
			content:  "# EXAMPLE-1: Heading/title\n\nStatus: open\n",
			wantErr:  "does not match filename",
		},
		{
			name:     "archived-heading-mismatch",
			filename: "EXAMPLE-1 File title.md",
			content:  "# EXAMPLE-1: Different title\n\nStatus: merged\n",
			archived: true,
			wantErr:  "does not match filename",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			metadata := filepath.Join(root, "tasks")
			run(t, root, "init")
			target := filepath.Join(metadata, tc.filename)
			if tc.archived {
				target = filepath.Join(metadata, "archive", "0", tc.filename)
			}
			commitTaskText(t, repo, target, tc.content)
			fails(t, root, tc.wantErr, "check")
		})
	}
}
