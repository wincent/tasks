package cli

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

func runEditorHelper() {
	draft := os.Args[len(os.Args)-1]
	original, err := os.ReadFile(draft)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(3)
	}
	capture := map[string]any{"draft": draft, "initial": string(original), "stdin_tty": terminal.IsTerminal(os.Stdin), "stdout_tty": terminal.IsTerminal(os.Stdout), "args": os.Args}
	data, _ := json.Marshal(capture)
	if err := os.WriteFile(os.Getenv("TASK_TEST_CAPTURE"), data, 0600); err != nil {
		os.Exit(4)
	}
	switch os.Getenv("TASK_TEST_EDITOR_MODE") {
	case "fail":
		os.Exit(7)
	case "empty":
		os.Exit(0)
	case "create":
		cwd, _ := os.Getwd()
		if err := Run(context.Background(), cwd, []string{"create", "Concurrent", "--body", "editor still open"}, IO{In: os.Stdin, Out: os.Stdout, Err: os.Stderr}); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(5)
		}
	case "concurrent":
		cwd, _ := os.Getwd()
		if err := Run(context.Background(), cwd, []string{"comment", "1", "--body", "Concurrent comment"}, IO{In: os.Stdin, Out: os.Stdout, Err: os.Stderr}); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(6)
		}
	case "stage":
		cwd, _ := os.Getwd()
		repo, err := git.Open(cwd)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(9)
		}
		defer repo.Close()
		tasks, err := store.Open(repo)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(10)
		}
		defer tasks.Close()
		head, err := tasks.Repository.Head()
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(11)
		}
		blob, err := tasks.Repository.WriteBlob(append(append([]byte{}, original...), []byte("\nStaged while editor open.\n")...))
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(12)
		}
		temp := filepath.Join(tasks.Paths.GitDir, "editor-stage-index")
		if err := tasks.Repository.EditIndexFile(temp, head.ID, []git.TreeEdit{{Path: filepath.Base(draft), ID: blob, Mode: 0100644}}); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(13)
		}
		if err := os.Rename(temp, filepath.Join(tasks.Paths.GitDir, "index")); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(14)
		}
	}
	if err := os.WriteFile(draft, []byte(os.Getenv("TASK_TEST_CONTENT")), 0600); err != nil {
		os.Exit(8)
	}
	fmt.Fprintln(os.Stdout, "editor output")
	os.Exit(0)
}

type editorTestFixture struct {
	repo    *git.Repository
	root    string
	capture string
	visual  string
	env     []string
}

func editorEnv(t *testing.T) (capture, visual string, env []string) {
	t.Helper()
	binary, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	capture = filepath.Join(t.TempDir(), "capture.json")
	visual = "'" + strings.ReplaceAll(binary, "'", "'\\''") + "' --flag 'argument with spaces'"
	env = withEnv(nil,
		"TASK_TEST_EDITOR_HELPER=1",
		"TASK_TEST_CAPTURE="+capture,
		"VISUAL="+visual,
		"EDITOR=/nonexistent/editor",
		"TASK_TEST_CONTENT=Description from editor.\n\n- Criterion\n",
	)
	return capture, visual, env
}

func editorFixture(t *testing.T) editorTestFixture {
	t.Helper()
	repo, root := fixture(t)
	capture, visual, env := editorEnv(t)
	return editorTestFixture{repo: repo, root: root, capture: capture, visual: visual, env: env}
}

func (e *editorTestFixture) setEnv(overrides ...string) {
	e.env = withEnv(e.env, overrides...)
}

func (e editorTestFixture) runTerminal(t *testing.T, root string, args ...string) (string, error) {
	t.Helper()
	out, _, err := uiTerminalEnv(t, root, e.env, args...)
	return out, err
}
func captured(t *testing.T, path string) map[string]any {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var result map[string]any
	if err := json.Unmarshal(data, &result); err != nil {
		t.Fatal(err)
	}
	return result
}

func TestEditorQuoting(t *testing.T) {
	t.Parallel()
	for _, test := range []struct {
		input string
		want  []string
	}{
		{`'fake editor' --flag "argument with spaces"`, []string{"fake editor", "--flag", "argument with spaces"}},
		{`vi a\ b '' ""`, []string{"vi", "a b", "", ""}},
		{`vi "$(literal)" '$HOME'`, []string{"vi", "$(literal)", "$HOME"}},
		{`vi "a\qb"`, []string{"vi", `a\qb`}},
	} {
		got, err := splitEditor(test.input)
		if err != nil || !reflect.DeepEqual(got, test.want) {
			t.Fatalf("%s: %q %v", test.input, got, err)
		}
	}
	for _, input := range []string{"", `''`, `'unterminated`, `vi \`} {
		if _, err := splitEditor(input); err == nil {
			t.Fatalf("accepted %q", input)
		}
	}
}

func TestEditorBodyPTYDoesNotHoldStoreLock(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	ef.setEnv("TASK_TEST_EDITOR_MODE=create")
	out, err := ef.runTerminal(t, ef.root, "create", "Interactive")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasSuffix(strings.TrimSpace(out), "EXAMPLE-2 Interactive.md") {
		t.Fatal(out)
	}
	result := captured(t, ef.capture)
	if result["initial"] != "" || result["stdin_tty"] != true || result["stdout_tty"] != true {
		t.Fatal(result)
	}
	if _, err := os.Stat(result["draft"].(string)); !os.IsNotExist(err) {
		t.Fatalf("draft retained %v", err)
	}
	if content := run(t, ef.root, "show", "2"); !strings.Contains(content, "Description from editor.") {
		t.Fatal(content)
	}
}

func TestEditorCancellationDoesNotAllocate(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"empty", "fail"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			ef.setEnv("TASK_TEST_EDITOR_MODE=" + mode)
			if out, err := ef.runTerminal(t, ef.root, "create", "Cancel"); err == nil || out != "" {
				t.Fatalf("%q %v", out, err)
			}
			result := captured(t, ef.capture)
			if _, err := os.Stat(result["draft"].(string)); !os.IsNotExist(err) {
				t.Fatalf("body draft retained %v", err)
			}
			paths, err := ef.repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			if _, err := os.Stat(filepath.Join(paths.CommonDir, "tasks", "ledger.json")); !os.IsNotExist(err) {
				t.Fatalf("ledger changed %v", err)
			}
			if got := run(t, ef.root, "create", "First", "--body", "works"); !strings.HasSuffix(got, "EXAMPLE-1 First.md\n") {
				t.Fatal(got)
			}
		})
	}
}

func TestEditPTYAndConcurrentDraftPreservation(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"write", "empty", "fail", "concurrent", "status"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			path := strings.TrimSpace(run(t, ef.root, "create", "Edit", "--body", "original"))
			initial := run(t, ef.root, "show", "1")
			updated := strings.Replace(initial, "original", "edited", 1)
			if mode == "status" {
				updated = strings.Replace(initial, "Status: open", "Status: active", 1)
			}
			ef.setEnv("TASK_TEST_CONTENT="+updated, "TASK_TEST_EDITOR_MODE="+mode)
			tasks, err := store.Open(ef.repo)
			if err != nil {
				t.Fatal(err)
			}
			defer tasks.Close()
			before, err := tasks.Repository.Head()
			if err != nil {
				t.Fatal(err)
			}
			out, err := ef.runTerminal(t, ef.root, "edit", "1")
			success := mode == "write" || mode == "empty" || mode == "status"
			if success != (err == nil) {
				t.Fatalf("%q %v", out, err)
			}
			result := captured(t, ef.capture)
			draft := result["draft"].(string)
			if success {
				if out != path+"\n" {
					t.Fatal(out)
				}
				if _, err := os.Stat(draft); !os.IsNotExist(err) {
					t.Fatalf("successful draft retained: %v", err)
				}
			} else {
				t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
				if _, err := os.Stat(draft); err != nil {
					t.Fatalf("failed draft lost: %v", err)
				}
			}
			actual := run(t, ef.root, "show", "1")
			switch mode {
			case "write", "status":
				if actual != updated {
					t.Fatal(actual)
				}
			case "concurrent":
				if !strings.Contains(actual, "Concurrent comment") || strings.Contains(actual, "edited") {
					t.Fatal(actual)
				}
			default:
				if actual != initial {
					t.Fatal(actual)
				}
				after, err := tasks.Repository.Head()
				if err != nil || after != before {
					t.Fatalf("unexpected commit: %+v %v", after, err)
				}
			}
		})
	}
}

func uiAbsent(t *testing.T, path string) {
	t.Helper()
	if _, err := os.Lstat(path); !os.IsNotExist(err) {
		t.Fatalf("expected absent %s: %v", path, err)
	}
}

func TestEditorOracleSelectedFileAndLinkedCheckout(t *testing.T) {
	t.Parallel()
	for _, ticket := range []string{"1", "linked"} {
		t.Run(ticket, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			repo, root, capture := ef.repo, ef.root, ef.capture
			path := strings.TrimSpace(run(t, root, "create", "Edited", "--body", "Original description"))
			original := string(uiBytes(t, path))
			updated := strings.Replace(original, "Original description", "Edited description", 1)
			other := strings.TrimSpace(run(t, root, "create", "Other", "--body", "Other description"))
			tasks, err := store.Open(repo)
			if err != nil {
				t.Fatal(err)
			}
			defer tasks.Close()
			otherCommitted := string(uiBytes(t, other))
			staged := otherCommitted + "\nStaged change\n"
			unstaged := staged + "\nUnstaged change\n"
			writeSafetyFile(t, other, staged)
			stageFixtureFiles(t, tasks.Repository, filepath.Base(other))
			writeSafetyFile(t, other, unstaged)
			beforeIndex, err := tasks.Repository.IndexEntries()
			if err != nil {
				t.Fatal(err)
			}
			beforeHead, err := tasks.Repository.Head()
			if err != nil {
				t.Fatal(err)
			}
			beforeTree, err := tasks.Repository.Tree(beforeHead.ID)
			if err != nil {
				t.Fatal(err)
			}
			implementation, err := repo.Head()
			if err != nil {
				t.Fatal(err)
			}
			cwd, number := root, ticket
			if ticket == "linked" {
				linked, err := createCheckout(repo, "ui-editor-", implementation.ID, "")
				if err != nil {
					t.Fatal(err)
				}
				cwd, number = linked.Paths.WorkDir, "EXAMPLE-1"
			}
			ef.setEnv("TASK_TEST_CONTENT=" + updated)
			out, diagnostic, err := uiTerminalEnv(t, cwd, ef.env, "edit", number)
			if err != nil || out != path+"\n" || !strings.Contains(diagnostic, "editor output") {
				t.Fatalf("%q %q %v", out, diagnostic, err)
			}
			c := captured(t, capture)
			if c["initial"] != original || c["stdin_tty"] != true || c["stdout_tty"] != true {
				t.Fatal(c)
			}
			args := c["args"].([]any)
			if !reflect.DeepEqual(args[len(args)-3:len(args)-1], []any{"--flag", "argument with spaces"}) {
				t.Fatal(args)
			}
			uiAbsent(t, c["draft"].(string))
			if string(uiBytes(t, path)) != updated || string(uiBytes(t, other)) != unstaged {
				t.Fatal("editor changed wrong bytes")
			}
			afterHead, err := tasks.Repository.Head()
			if err != nil || afterHead.ID == beforeHead.ID {
				t.Fatalf("no edit commit: %v", err)
			}
			afterTree, err := tasks.Repository.Tree(afterHead.ID)
			if err != nil {
				t.Fatal(err)
			}
			changed := []string{}
			for i, entry := range beforeTree {
				if i >= len(afterTree) {
					t.Fatal("tree lost entries")
				}
				if !reflect.DeepEqual(entry, afterTree[i]) {
					changed = append(changed, entry.Name)
				}
			}
			if len(afterTree) != len(beforeTree) || !reflect.DeepEqual(changed, []string{filepath.Base(path)}) {
				t.Fatalf("changed files: %v", changed)
			}
			entry, err := tasks.Repository.Entry(afterHead.ID, filepath.Base(path))
			if err != nil {
				t.Fatal(err)
			}
			blob, err := tasks.Repository.Blob(entry.ID)
			if err != nil || string(blob) != updated {
				t.Fatalf("committed content %q: %v", blob, err)
			}
			afterIndex, err := tasks.Repository.IndexEntries()
			if err != nil {
				t.Fatal(err)
			}
			for _, before := range beforeIndex {
				if before.Path == filepath.Base(other) {
					found := false
					for _, after := range afterIndex {
						if reflect.DeepEqual(before, after) {
							found = true
						}
					}
					if !found {
						t.Fatal("unrelated staging changed")
					}
				}
			}
			afterImplementation, err := repo.Head()
			if err != nil || implementation != afterImplementation {
				t.Fatal("implementation moved", err)
			}
		})
	}
}

func TestEditorOracleActualFallbacks(t *testing.T) {
	t.Parallel()
	for _, action := range []string{"create", "edit"} {
		for _, choice := range []string{"EDITOR", "vi"} {
			t.Run(action+"/"+choice, func(t *testing.T) {
				t.Parallel()
				ef := editorFixture(t)
				root, capture := ef.root, ef.capture
				args := []string{"create", "Edited"}
				updated := "Description from editor.\n\n- Acceptance criterion\n"
				if action == "edit" {
					run(t, root, "create", "Edited", "--body", "Original description")
					updated = strings.Replace(run(t, root, "show", "1"), "Original description", "Edited description", 1)
					args = []string{"edit", "1"}
				}
				ef.setEnv("VISUAL=  ", "EDITOR="+ef.visual)
				if choice == "vi" {
					executable, err := os.Executable()
					if err != nil {
						t.Fatal(err)
					}
					dir := t.TempDir()
					if err := os.Symlink(executable, filepath.Join(dir, "vi")); err != nil {
						t.Fatal(err)
					}
					ef.setEnv("PATH="+dir, "EDITOR=")
				}
				ef.setEnv("TASK_TEST_CONTENT=" + updated)
				out, diagnostic, err := uiTerminalEnv(t, root, ef.env, args...)
				if err != nil || !strings.Contains(diagnostic, "editor output") {
					t.Fatalf("%q %v", diagnostic, err)
				}
				if string(uiBytes(t, strings.TrimSpace(out))) != updated && action == "edit" {
					t.Fatal("fallback lost edited text")
				}
				if !strings.Contains(run(t, root, "show", "1"), strings.TrimSpace(updated)) {
					t.Fatal("fallback lost body")
				}
				c := captured(t, capture)
				if c["stdin_tty"] != true || c["stdout_tty"] != true {
					t.Fatal(c)
				}
				uiAbsent(t, c["draft"].(string))
			})
		}
	}
}

func TestEditPTYCleanAndContentValidationRejection(t *testing.T) {
	t.Parallel()
	for _, prospective := range []bool{false, true} {
		mode := "materialized"
		if prospective {
			mode = "prospective"
		}
		t.Run(mode+"/safecrlf-content", func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			metadata := filepath.Join(ef.root, "tasks")
			path := strings.TrimSpace(run(t, ef.root, "create", "Interactive LF", "--body", "Original body."))
			initial := string(uiBytes(t, path))

			writeSafetyFile(t, filepath.Join(metadata, ".gitattributes"), "*.md text eol=lf\n")
			commitFixtureFiles(t, metadata, "enforce lf line endings", ".gitattributes")
			for key, value := range map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"} {
				if err := ef.repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			if prospective {
				fixtureRemoveWorktree(t, ef.repo, metadata)
			}
			before := fixtureRevision(t, ef.repo, store.Branch)

			updated := strings.Replace(initial, "Original body.", "first\r\nsecond", 1)
			ef.setEnv("TASK_TEST_CONTENT=" + updated)
			out, err := ef.runTerminal(t, ef.root, "edit", "1")
			if out != "" || err == nil || !strings.Contains(err.Error(), "LF") {
				t.Fatalf("out=%q err=%v; want safecrlf LF rejection", out, err)
			}
			draft := captured(t, ef.capture)["draft"].(string)
			t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
			if got := string(uiBytes(t, draft)); got != updated {
				t.Fatalf("draft not preserved: %q", got)
			}
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("rejected edit committed %s (was %s)", got, before)
			}
			if prospective {
				uiAbsent(t, metadata)
			} else if got := string(uiBytes(t, path)); got != initial {
				t.Fatalf("rejected edit modified task file: %q", got)
			}
		})
	}

	t.Run("materialized/staged-index-while-editor-open", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		path := strings.TrimSpace(run(t, ef.root, "create", "Staged mid-edit", "--body", "Original body."))
		initial := string(uiBytes(t, path))
		before := fixtureRevision(t, ef.repo, store.Branch)

		updated := strings.Replace(initial, "Original body.", "Edited body.", 1)
		ef.setEnv("TASK_TEST_EDITOR_MODE=stage", "TASK_TEST_CONTENT="+updated)
		out, err := ef.runTerminal(t, ef.root, "edit", "1")
		if out != "" || err == nil || !strings.Contains(err.Error(), "manual changes to") {
			t.Fatalf("out=%q err=%v; want manual changes rejection", out, err)
		}
		draft := captured(t, ef.capture)["draft"].(string)
		t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
		if got := string(uiBytes(t, draft)); got != updated {
			t.Fatalf("draft not preserved: %q", got)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
			t.Fatalf("dirty index edit committed %s (was %s)", got, before)
		}
		if got := string(uiBytes(t, path)); got != initial {
			t.Fatalf("dirty index edit modified worktree file: %q", got)
		}
	})
}

func TestEditPTYHeadingRenameLockAndValidation(t *testing.T) {
	t.Parallel()

	t.Run("heading-change-renames-file-with-slashes-and-topic", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		metadata := filepath.Join(ef.root, "tasks")
		oldPath := strings.TrimSpace(run(t, ef.root, "create", "Original title", "--body", "Original body."))
		initial := string(uiBytes(t, oldPath))

		newTitle := "Move ADRs from docs/adr/ to docs/adrs/"
		updated := strings.Replace(initial, "# EXAMPLE-1: Original title", "# EXAMPLE-1: "+newTitle, 1)
		updated = strings.Replace(updated, "Status: open\n", "Status: open\nTopic: feat/adrs\n", 1)
		before := fixtureRevision(t, ef.repo, store.Branch)

		ef.setEnv("TASK_TEST_CONTENT=" + updated)
		out, err := ef.runTerminal(t, ef.root, "edit", "1")
		if err != nil {
			t.Fatalf("interactive heading+topic rename failed: %v (out=%q)", err, out)
		}
		wantPath := filepath.Join(metadata, store.TaskFilename("EXAMPLE-1", newTitle))
		if strings.TrimSpace(out) != wantPath {
			t.Fatalf("output path = %q, want %q", strings.TrimSpace(out), wantPath)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch+"^"); got != before {
			t.Fatalf("heading+topic edit should create one commit")
		}
		uiAbsent(t, oldPath)
		if got := string(uiBytes(t, wantPath)); got != updated {
			t.Fatalf("renamed content mismatch: %q", got)
		}
		draft := captured(t, ef.capture)["draft"].(string)
		uiAbsent(t, draft)
		if checked := run(t, ef.root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
			t.Fatalf("check failed: %q", checked)
		}
	})

	t.Run("heading-rename-blocked-by-task-lock-retains-draft", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		path := strings.TrimSpace(run(t, ef.root, "create", "Locked title", "--body", "Body."))
		initial := string(uiBytes(t, path))
		before := fixtureRevision(t, ef.repo, store.Branch)

		directory, err := operationState(ef.repo)
		if err != nil {
			t.Fatal(err)
		}
		lock, err := taskLock(directory, "EXAMPLE", 1)
		if err != nil {
			t.Fatal(err)
		}
		defer lock.Close()

		updated := strings.Replace(initial, "# EXAMPLE-1: Locked title", "# EXAMPLE-1: Renamed/locked", 1)
		ef.setEnv("TASK_TEST_CONTENT=" + updated)
		out, err := ef.runTerminal(t, ef.root, "edit", "1")
		if out != "" || err == nil || !strings.Contains(err.Error(), "already has a running agent") {
			t.Fatalf("locked heading rename: out=%q err=%v; want running agent lock error", out, err)
		}
		draft := captured(t, ef.capture)["draft"].(string)
		t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
		if got := string(uiBytes(t, draft)); got != updated {
			t.Fatalf("draft not retained on lock failure: %q", got)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
			t.Fatalf("locked rename committed %s (was %s)", got, before)
		}
		if got := string(uiBytes(t, path)); got != initial {
			t.Fatalf("original file changed on locked rename: %q", got)
		}
	})

	t.Run("self-heals-existing-mismatch", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		metadata := filepath.Join(ef.root, "tasks")
		run(t, ef.root, "init")
		oldPath := filepath.Join(metadata, "EXAMPLE-1 Stale filename.md")
		initial := "# EXAMPLE-1: Canonical/heading\n\nStatus: open\n\n## Description\n\nOriginal.\n"
		commitTaskText(t, ef.repo, oldPath, initial)
		fails(t, ef.root, "does not match filename", "check")

		updated := strings.Replace(initial, "Original.", "Repaired.", 1)
		ef.setEnv("TASK_TEST_CONTENT=" + updated)
		out, err := ef.runTerminal(t, ef.root, "edit", "1")
		if err != nil {
			t.Fatalf("self-healing interactive edit failed: %v (out=%q)", err, out)
		}
		wantPath := filepath.Join(metadata, "EXAMPLE-1 Canonical\u2215heading.md")
		if strings.TrimSpace(out) != wantPath {
			t.Fatalf("output path = %q, want %q", strings.TrimSpace(out), wantPath)
		}
		uiAbsent(t, oldPath)
		if checked := run(t, ef.root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
			t.Fatalf("check failed after self-heal: %q", checked)
		}
	})

	for _, tc := range []struct {
		name    string
		content string
		wantErr string
	}{
		{
			name:    "missing-heading",
			content: "Status: open\n\n## Description\n\nBody.\n",
			wantErr: "missing '# EXAMPLE-1: <title>' heading",
		},
		{
			name:    "wrong-id",
			content: "# EXAMPLE-2: Wrong ID\n\nStatus: open\n\n## Description\n\nBody.\n",
			wantErr: "expected '# EXAMPLE-1: <title>' heading",
		},
		{
			name:    "duplicate-heading",
			content: "# EXAMPLE-1: One\n# EXAMPLE-1: Two\n\nStatus: open\n\n## Description\n\nBody.\n",
			wantErr: "expected exactly one '# EXAMPLE-1: <title>' heading",
		},
		{
			name:    "division-slash-in-heading",
			content: "# EXAMPLE-1: Bad\u2215Title\n\nStatus: open\n\n## Description\n\nBody.\n",
			wantErr: "invalid task title",
		},
		{
			name:    "backslash-in-heading",
			content: "# EXAMPLE-1: Bad\\Title\n\nStatus: open\n\n## Description\n\nBody.\n",
			wantErr: "invalid task title",
		},
		{
			name:    "trailing-space-in-heading",
			content: "# EXAMPLE-1: Spaced \n\nStatus: open\n\n## Description\n\nBody.\n",
			wantErr: "invalid task title",
		},
	} {
		t.Run("invalid-heading/"+tc.name, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			path := strings.TrimSpace(run(t, ef.root, "create", "Valid title", "--body", "Body."))
			initial := string(uiBytes(t, path))
			before := fixtureRevision(t, ef.repo, store.Branch)

			ef.setEnv("TASK_TEST_CONTENT=" + tc.content)
			out, err := ef.runTerminal(t, ef.root, "edit", "1")
			if out != "" || err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("out=%q err=%v; want error containing %q", out, err, tc.wantErr)
			}
			draft := captured(t, ef.capture)["draft"].(string)
			t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
			if got := string(uiBytes(t, draft)); got != tc.content {
				t.Fatalf("draft not retained: %q", got)
			}
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("invalid heading edit committed %s (was %s)", got, before)
			}
			if got := string(uiBytes(t, path)); got != initial {
				t.Fatalf("original file modified on invalid heading: %q", got)
			}
		})
	}
}
