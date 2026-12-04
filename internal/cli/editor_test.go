package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
	"github.com/wincent/tasks/internal/testutil"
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
	case "replace-symlink":
		if err := os.Remove(draft); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(17)
		}
		if err := os.Symlink(os.Getenv("TASK_TEST_REPLACE_TARGET"), draft); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(18)
		}
		os.Exit(0)
	case "replace-dangling":
		if err := os.Remove(draft); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(19)
		}
		if err := os.Symlink(filepath.Join(filepath.Dir(draft), "absent-target"), draft); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(20)
		}
		os.Exit(0)
	case "replace-fifo":
		if err := os.Remove(draft); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(21)
		}
		if err := syscall.Mkfifo(draft, 0600); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(22)
		}
		os.Exit(0)
	case "replace-dir":
		if err := os.Remove(draft); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(23)
		}
		if err := os.Mkdir(draft, 0700); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(24)
		}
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
	case "concurrent-rename":
		cwd, _ := os.Getwd()
		if err := Run(context.Background(), cwd, []string{"edit", "1", "--title", "Concurrent rename"}, IO{In: os.Stdin, Out: os.Stdout, Err: os.Stderr}); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(25)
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
	case "wait-proceed":
		if ready := os.Getenv("TASK_TEST_READY_FILE"); ready != "" {
			if err := os.WriteFile(ready, []byte("ready\n"), 0600); err != nil {
				fmt.Fprintln(os.Stderr, err)
				os.Exit(15)
			}
		}
		proceed := os.Getenv("TASK_TEST_PROCEED_FILE")
		deadline := time.Now().Add(5 * time.Second)
		for {
			if _, err := os.Stat(proceed); err == nil {
				break
			}
			if time.Now().After(deadline) {
				fmt.Fprintln(os.Stderr, "timed out waiting for proceed file")
				os.Exit(16)
			}
			time.Sleep(5 * time.Millisecond)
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
	env = testutil.EnvWithOverrides(nil,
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
	e.env = testutil.EnvWithOverrides(e.env, overrides...)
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

func TestEditPTYConcurrentRenameReportsConflictAndPreservesDraft(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	metadata := filepath.Join(ef.root, "tasks")
	oldPath := strings.TrimSpace(run(t, ef.root, "create", "Original title", "--body", "Original body."))
	initial := string(testutil.ReadFile(t, oldPath))
	updated := strings.Replace(initial, "Original body.", "Edited body.", 1)
	before := fixtureRevision(t, ef.repo, store.Branch)

	ef.setEnv("TASK_TEST_EDITOR_MODE=concurrent-rename", "TASK_TEST_CONTENT="+updated)
	out, diagnostic, err := uiTerminalEnv(t, ef.root, ef.env, "edit", "1")
	const wantErr = "task changed while the editor was open; reconcile the draft and retry"
	if out != "" || err == nil || err.Error() != wantErr {
		t.Fatalf("out=%q err=%v; want %q", out, err, wantErr)
	}
	if errors.Is(err, os.ErrNotExist) {
		t.Fatalf("err wrapped os.ErrNotExist: %v", err)
	}

	draft := captured(t, ef.capture)["draft"].(string)
	t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
	if got := string(testutil.ReadFile(t, draft)); got != updated {
		t.Fatalf("retained draft = %q, want %q", got, updated)
	}
	wantNotice := "Task edit was not completed; draft retained at " + draft
	if !strings.Contains(diagnostic, wantNotice) {
		t.Fatalf("diagnostic %q missing %q", diagnostic, wantNotice)
	}

	if got := fixtureRevision(t, ef.repo, store.Branch+"^"); got != before {
		t.Fatalf("rejected edit changed commit history: parent=%s want=%s", got, before)
	}
	uiAbsent(t, oldPath)
	renamedPath := filepath.Join(metadata, "EXAMPLE-1 Concurrent rename.md")
	got := string(testutil.ReadFile(t, renamedPath))
	if !strings.HasPrefix(got, "# EXAMPLE-1: Concurrent rename\n") || !strings.Contains(got, "Original body.") || strings.Contains(got, "Edited body.") {
		t.Fatalf("unexpected task content after concurrent rename: %q", got)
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
			original := string(testutil.ReadFile(t, path))
			updated := strings.Replace(original, "Original description", "Edited description", 1)
			other := strings.TrimSpace(run(t, root, "create", "Other", "--body", "Other description"))
			tasks, err := store.Open(repo)
			if err != nil {
				t.Fatal(err)
			}
			defer tasks.Close()
			otherCommitted := string(testutil.ReadFile(t, other))
			staged := otherCommitted + "\nStaged change\n"
			unstaged := staged + "\nUnstaged change\n"
			testutil.WriteFile(t, other, []byte(staged))
			gittest.StageFiles(t, tasks.Repository, filepath.Base(other))
			testutil.WriteFile(t, other, []byte(unstaged))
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
			if string(testutil.ReadFile(t, path)) != updated || string(testutil.ReadFile(t, other)) != unstaged {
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
				if string(testutil.ReadFile(t, strings.TrimSpace(out))) != updated && action == "edit" {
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
			initial := string(testutil.ReadFile(t, path))

			testutil.WriteFile(t, filepath.Join(metadata, ".gitattributes"), []byte("*.md text eol=lf\n"))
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
			if got := string(testutil.ReadFile(t, draft)); got != updated {
				t.Fatalf("draft not preserved: %q", got)
			}
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("rejected edit committed %s (was %s)", got, before)
			}
			if prospective {
				uiAbsent(t, metadata)
			} else if got := string(testutil.ReadFile(t, path)); got != initial {
				t.Fatalf("rejected edit modified task file: %q", got)
			}
		})
	}

	t.Run("materialized/staged-index-while-editor-open", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		path := strings.TrimSpace(run(t, ef.root, "create", "Staged mid-edit", "--body", "Original body."))
		initial := string(testutil.ReadFile(t, path))
		before := fixtureRevision(t, ef.repo, store.Branch)

		updated := strings.Replace(initial, "Original body.", "Edited body.", 1)
		ef.setEnv("TASK_TEST_EDITOR_MODE=stage", "TASK_TEST_CONTENT="+updated)
		out, err := ef.runTerminal(t, ef.root, "edit", "1")
		if out != "" || err == nil || !strings.Contains(err.Error(), "manual changes to") {
			t.Fatalf("out=%q err=%v; want manual changes rejection", out, err)
		}
		draft := captured(t, ef.capture)["draft"].(string)
		t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
		if got := string(testutil.ReadFile(t, draft)); got != updated {
			t.Fatalf("draft not preserved: %q", got)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
			t.Fatalf("dirty index edit committed %s (was %s)", got, before)
		}
		if got := string(testutil.ReadFile(t, path)); got != initial {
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
		initial := string(testutil.ReadFile(t, oldPath))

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
		if got := string(testutil.ReadFile(t, wantPath)); got != updated {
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
		initial := string(testutil.ReadFile(t, path))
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
		if got := string(testutil.ReadFile(t, draft)); got != updated {
			t.Fatalf("draft not retained on lock failure: %q", got)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
			t.Fatalf("locked rename committed %s (was %s)", got, before)
		}
		if got := string(testutil.ReadFile(t, path)); got != initial {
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
			initial := string(testutil.ReadFile(t, path))
			before := fixtureRevision(t, ef.repo, store.Branch)

			ef.setEnv("TASK_TEST_CONTENT=" + tc.content)
			out, err := ef.runTerminal(t, ef.root, "edit", "1")
			if out != "" || err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("out=%q err=%v; want error containing %q", out, err, tc.wantErr)
			}
			draft := captured(t, ef.capture)["draft"].(string)
			t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
			if got := string(testutil.ReadFile(t, draft)); got != tc.content {
				t.Fatalf("draft not retained: %q", got)
			}
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("invalid heading edit committed %s (was %s)", got, before)
			}
			if got := string(testutil.ReadFile(t, path)); got != initial {
				t.Fatalf("original file modified on invalid heading: %q", got)
			}
		})
	}
}

func bareEditorRepo(t *testing.T) (*git.Repository, string, string) {
	t.Helper()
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
	taskBlob, err := repo.WriteBlob([]byte("# EXAMPLE-1: Bare task\n\nStatus: open\n\n## Description\n\nBody.\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.EditTree(baseCommit, []git.TreeEdit{
		{Path: "EXAMPLE-1 Bare task.md", ID: taskBlob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	tip, err := repo.WriteCommit(tree, []git.ID{baseCommit}, gittest.Signature, gittest.Signature, "seed bare task\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, store.Branch, tip, baseCommit)
	return repo, container, gitDir
}

func TestBareRepoRejectsInteractiveEditors(t *testing.T) {
	t.Parallel()
	for _, location := range []string{"container-root", "bare-git-dir"} {
		for _, tc := range []struct {
			name string
			args []string
		}{
			{"create", []string{"create", "Bare interactive"}},
			{"comment", []string{"comment", "1"}},
			{"close", []string{"close", "1"}},
			{"edit", []string{"edit", "1"}},
		} {
			t.Run(location+"/"+tc.name, func(t *testing.T) {
				t.Parallel()
				repo, container, gitDir := bareEditorRepo(t)
				dir := container
				if location == "bare-git-dir" {
					dir = gitDir
				}
				before := fixtureRevision(t, repo, store.Branch)
				capture, _, env := editorEnv(t)

				out, _, err := uiTerminalEnv(t, dir, env, tc.args...)
				if out != "" || err == nil || !strings.Contains(err.Error(), "run task commands from an implementation worktree") {
					t.Fatalf("%v: out=%q err=%v; want worktree error", tc.args, out, err)
				}
				uiAbsent(t, capture)
				uiAbsent(t, filepath.Join(gitDir, "tasks"))
				if got := fixtureRevision(t, repo, store.Branch); got != before {
					t.Fatalf("%v mutated tasks ref in bare repo: %s (was %s)", tc.args, got, before)
				}
			})
		}
	}
}

func TestInteractiveEditorPreconditionsBeforeOpeningEditor(t *testing.T) {
	t.Parallel()

	t.Run("missing-actor-before-editor", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name  string
			seed  bool
			args  []string
			noDir bool
		}{
			{"create", false, []string{"create", "No actor"}, true},
			{"comment", true, []string{"comment", "1"}, false},
			{"close", true, []string{"close", "1"}, false},
			{"edit", true, []string{"edit", "1"}, false},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				ef := editorFixture(t)
				if tc.seed {
					run(t, ef.root, "create", "Seeded", "--body", "Original body.")
				}
				for _, key := range []string{"user.name", "user.email"} {
					if err := ef.repo.SetLocalConfig(key, ""); err != nil {
						t.Fatal(err)
					}
				}
				paths, err := ef.repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				before := fixtureRevision(t, ef.repo, store.Branch)

				out, _, err := uiTerminalEnv(t, ef.root, ef.env, tc.args...)
				if out != "" || err == nil {
					t.Fatalf("%v: out=%q err=%v; want missing identity error", tc.args, out, err)
				}
				uiAbsent(t, ef.capture)
				if tc.noDir {
					uiAbsent(t, filepath.Join(paths.CommonDir, "tasks"))
				}
				if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
					t.Fatalf("%v changed tasks ref: %s (was %s)", tc.args, got, before)
				}
			})
		}
	})

	t.Run("openForEditorWithArguments-requires-local-history", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t)
		ref, err := repo.Reference(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, store.Branch, git.ID{}, ref.ID)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}

		session, tasks, err := openForEditorWithArguments(context.Background(), repo, arguments{prefix: "EXAMPLE"})
		if tasks != nil {
			tasks.Close()
		}
		if session != nil {
			session.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "local refs/heads/tasks is missing") {
			t.Fatalf("openForEditorWithArguments without tasks branch: err=%v; want missing local history error", err)
		}
		uiAbsent(t, filepath.Join(paths.CommonDir, "tasks"))
	})
}

func TestInteractiveBodyDraftRetentionOnPostEditorFailure(t *testing.T) {
	t.Parallel()

	t.Run("close-post-editor-lock-failure-retains-draft", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		run(t, ef.root, "create", "Close race", "--body", "Initial description.")
		before := fixtureRevision(t, ef.repo, store.Branch)
		directory, err := operationState(ef.repo)
		if err != nil {
			t.Fatal(err)
		}

		syncDir := t.TempDir()
		ready := filepath.Join(syncDir, "ready")
		proceed := filepath.Join(syncDir, "proceed")
		note := "Closing note written before concurrent lock.\n"
		ef.setEnv(
			"TASK_TEST_EDITOR_MODE=wait-proceed",
			"TASK_TEST_READY_FILE="+ready,
			"TASK_TEST_PROCEED_FILE="+proceed,
			"TASK_TEST_CONTENT="+note,
		)

		stop := make(chan struct{})
		done := make(chan struct{})
		var heldLock interface{ Close() error }
		var lockErr error
		go func() {
			defer close(done)
			for {
				if _, err := os.Stat(ready); err == nil {
					heldLock, lockErr = taskLock(directory, "EXAMPLE", 1)
					_ = os.WriteFile(proceed, []byte("go\n"), 0600)
					return
				}
				select {
				case <-stop:
					return
				case <-time.After(5 * time.Millisecond):
				}
			}
		}()

		out, diagnostic, err := uiTerminalEnv(t, ef.root, ef.env, "close", "1")
		close(stop)
		<-done
		defer func() {
			if heldLock != nil {
				heldLock.Close()
			}
		}()
		if lockErr != nil {
			t.Fatalf("concurrent taskLock while editor was open failed: %v", lockErr)
		}
		if out != "" || err == nil || !strings.Contains(err.Error(), "EXAMPLE-1 already has a running agent or task operation") {
			t.Fatalf("out=%q err=%v diagnostic=%q; want post-editor task lock error", out, err, diagnostic)
		}
		draft := captured(t, ef.capture)["draft"].(string)
		t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
		if got := string(testutil.ReadFile(t, draft)); got != note {
			t.Fatalf("retained draft = %q, want %q", got, note)
		}
		wantNotice := "Task close was not completed; draft retained at " + draft
		if !strings.Contains(diagnostic, wantNotice) {
			t.Fatalf("diagnostic %q missing %q", diagnostic, wantNotice)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
			t.Fatalf("failed close committed %s (was %s)", got, before)
		}

		if err := heldLock.Close(); err != nil {
			t.Fatal(err)
		}
		heldLock = nil

		ef.setEnv("TASK_TEST_EDITOR_MODE=", "TASK_TEST_CONTENT=Closed after unlock.\n")
		out, _, err = uiTerminalEnv(t, ef.root, ef.env, "close", "1")
		if err != nil || !strings.HasSuffix(strings.TrimSpace(out), "EXAMPLE-1 Close race.md") {
			t.Fatalf("interactive close after unlock: out=%q err=%v", out, err)
		}
		uiAbsent(t, captured(t, ef.capture)["draft"].(string))
		if shown := run(t, ef.root, "show", "1"); !strings.Contains(shown, "Status: closed") || !strings.Contains(shown, "Closed after unlock.") {
			t.Fatalf("unexpected closed task: %s", shown)
		}
	})

	for _, tc := range []struct {
		name      string
		args      []string
		wantLabel string
	}{
		{"create", []string{"create", "CRLF create"}, "Task creation"},
		{"comment", []string{"comment", "1"}, "Task comment"},
		{"close", []string{"close", "1"}, "Task close"},
	} {
		t.Run("commit-failure/"+tc.name, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			metadata := filepath.Join(ef.root, "tasks")
			run(t, ef.root, "create", "Existing LF task", "--body", "Initial body.")
			testutil.WriteFile(t, filepath.Join(metadata, ".gitattributes"), []byte("*.md text eol=lf\n"))
			commitFixtureFiles(t, metadata, "enforce lf line endings", ".gitattributes")
			for key, value := range map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"} {
				if err := ef.repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			before := fixtureRevision(t, ef.repo, store.Branch)

			body := "first\r\nsecond\n"
			ef.setEnv("TASK_TEST_CONTENT=" + body)
			out, diagnostic, err := uiTerminalEnv(t, ef.root, ef.env, tc.args...)
			if out != "" || err == nil || !strings.Contains(err.Error(), "LF") {
				t.Fatalf("%v: out=%q err=%v; want safecrlf LF rejection", tc.args, out, err)
			}
			draft := captured(t, ef.capture)["draft"].(string)
			t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
			if got := string(testutil.ReadFile(t, draft)); got != body {
				t.Fatalf("retained draft = %q, want %q", got, body)
			}
			wantNotice := tc.wantLabel + " was not completed; draft retained at " + draft
			if !strings.Contains(diagnostic, wantNotice) {
				t.Fatalf("diagnostic %q missing %q", diagnostic, wantNotice)
			}
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("rejected %s committed %s (was %s)", tc.name, got, before)
			}
		})
	}

	t.Run("invalid-utf8-retains-draft", func(t *testing.T) {
		t.Parallel()
		ef := editorFixture(t)
		run(t, ef.root, "create", "UTF8 task", "--body", "Initial body.")
		before := fixtureRevision(t, ef.repo, store.Branch)

		invalid := string([]byte{'b', 'a', 'd', ' ', 0xff, 0xfe, '\n'})
		ef.setEnv("TASK_TEST_CONTENT=" + invalid)
		out, diagnostic, err := uiTerminalEnv(t, ef.root, ef.env, "comment", "1")
		if out != "" || err == nil || !strings.Contains(err.Error(), "editor body must be UTF-8") {
			t.Fatalf("out=%q err=%v; want UTF-8 error", out, err)
		}
		draft := captured(t, ef.capture)["draft"].(string)
		t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
		if got := string(testutil.ReadFile(t, draft)); got != invalid {
			t.Fatalf("retained draft bytes mismatch: %x, want %x", got, invalid)
		}
		wantNotice := "Task comment was not completed; draft retained at " + draft
		if !strings.Contains(diagnostic, wantNotice) {
			t.Fatalf("diagnostic %q missing %q", diagnostic, wantNotice)
		}
		if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
			t.Fatalf("rejected invalid UTF-8 committed %s (was %s)", got, before)
		}
	})
}

func TestEditorRejectsNonRegularDraftFiles(t *testing.T) {
	t.Parallel()

	const secretSentinel = "SECRET_EDITOR_TARGET_SENTINEL"

	for _, action := range []string{"create", "edit"} {
		for _, mode := range []string{"replace-symlink", "replace-dangling", "replace-fifo", "replace-dir"} {
			t.Run(action+"/"+mode, func(t *testing.T) {
				t.Parallel()
				ef := editorFixture(t)
				secretDir := t.TempDir()
				secretPath := filepath.Join(secretDir, "secret.md")

				var args []string
				var initial string
				if action == "create" {
					if err := os.WriteFile(secretPath, []byte(secretSentinel+"\n"), 0600); err != nil {
						t.Fatal(err)
					}
					args = []string{"create", "Interactive safety"}
				} else {
					run(t, ef.root, "create", "Editable", "--body", "Original body.")
					initial = run(t, ef.root, "show", "1")
					updated := strings.Replace(initial, "Original body.", secretSentinel, 1)
					if err := os.WriteFile(secretPath, []byte(updated), 0600); err != nil {
						t.Fatal(err)
					}
					args = []string{"edit", "1"}
				}
				before := fixtureRevision(t, ef.repo, store.Branch)

				ef.setEnv(
					"TASK_TEST_EDITOR_MODE="+mode,
					"TASK_TEST_REPLACE_TARGET="+secretPath,
				)
				out, _, err := uiTerminalEnv(t, ef.root, ef.env, args...)
				if out != "" {
					t.Fatalf("%v returned unexpected stdout %q", args, out)
				}
				if !errors.Is(err, state.ErrNotRegularFile) {
					t.Fatalf("%v err = %v; want state.ErrNotRegularFile", args, err)
				}
				if mode == "replace-dangling" && errors.Is(err, os.ErrNotExist) {
					t.Fatalf("%v err = %v; must not report os.ErrNotExist", args, err)
				}
				if strings.Contains(err.Error(), secretSentinel) {
					t.Fatalf("%v error leaked symlink target contents: %v", args, err)
				}
				if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
					t.Fatalf("%v mutated tasks ref from %s to %s", args, before, got)
				}

				draft := captured(t, ef.capture)["draft"].(string)
				if action == "create" {
					uiAbsent(t, draft)
				} else {
					t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
					if got := run(t, ef.root, "show", "1"); got != initial {
						t.Fatalf("task content changed after rejected edit: %q", got)
					}
				}
			})
		}
	}
}

func TestEditTaskRejectsConcurrentExternalCommitAfterStat(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name   string
		rename bool
	}{
		{name: "edit", rename: false},
		{name: "rename", rename: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			ticket := strings.TrimSpace(run(t, ef.root, "create", "Original title", "--body", "Original body."))
			metadata := filepath.Dir(ticket)
			initial := string(testutil.ReadFile(t, ticket))
			edited := strings.Replace(initial, "Original body.", "Draft body.", 1)
			if tc.rename {
				edited = strings.Replace(edited, "# EXAMPLE-1: Original title", "# EXAMPLE-1: Renamed title", 1)
			}
			external := strings.Replace(initial, "Original body.", "External commit body.", 1)
			ef.setEnv("TASK_TEST_CONTENT=" + edited)

			a, err := parse([]string{"edit", "1"})
			if err != nil {
				t.Fatal(err)
			}
			a.prefix = "EXAMPLE"

			slave, readTTY := testutil.CapturePTY(t, 0)
			var out bytes.Buffer
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()

			var externalTip git.ID
			err = editTaskWithAfterStat(ctx, ef.root, ef.repo, a, IO{In: slave, Out: &out, Err: slave, Env: ef.env}, func() error {
				testutil.WriteFile(t, ticket, []byte(external))
				externalTip = commitFixtureFiles(t, metadata, "external commit after stat", filepath.Base(ticket))
				return nil
			})
			diagnostic := readTTY()

			if out.Len() != 0 {
				t.Fatalf("unexpected stdout: %q", out.String())
			}
			if err == nil || !strings.Contains(err.Error(), "tasks ref differs from caller expectation") {
				t.Fatalf("editTask error = %v; want stale ref rejection", err)
			}

			draft := captured(t, ef.capture)["draft"].(string)
			t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
			if got := string(testutil.ReadFile(t, draft)); got != edited {
				t.Fatalf("retained draft = %q, want %q", got, edited)
			}
			wantNotice := "Task edit was not completed; draft retained at " + draft
			if !strings.Contains(diagnostic, wantNotice) {
				t.Fatalf("diagnostic %q missing %q", diagnostic, wantNotice)
			}

			if got := fixtureRevision(t, ef.repo, store.Branch); got != externalTip {
				t.Fatalf("tasks ref = %s; want external tip %s", got, externalTip)
			}
			if got := string(testutil.ReadFile(t, ticket)); got != external {
				t.Fatalf("ticket overwritten: got %q, want %q", got, external)
			}
			if tc.rename {
				uiAbsent(t, filepath.Join(metadata, "EXAMPLE-1 Renamed title.md"))
			}
		})
	}
}

func TestInteractiveCreateCommentCloseConflictValidation(t *testing.T) {
	t.Parallel()
	const unfenced = "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\n"

	for _, tc := range []struct {
		name      string
		args      []string
		wantLabel string
	}{
		{name: "create", args: []string{"create", "Conflict draft"}, wantLabel: "Task creation"},
		{name: "comment", args: []string{"comment", "1"}, wantLabel: "Task comment"},
		{name: "close", args: []string{"close", "1"}, wantLabel: "Task close"},
	} {
		t.Run("draft-with-conflict/"+tc.name, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			run(t, ef.root, "create", "Seeded", "--body", "Original body.")
			before := fixtureRevision(t, ef.repo, store.Branch)
			ef.setEnv("TASK_TEST_CONTENT=" + unfenced)

			out, diagnostic, err := uiTerminalEnv(t, ef.root, ef.env, tc.args...)
			if out != "" || err == nil || !strings.Contains(err.Error(), "unresolved merge conflict") {
				t.Fatalf("%v: out=%q err=%v; want unresolved merge conflict error", tc.args, out, err)
			}
			draft := captured(t, ef.capture)["draft"].(string)
			t.Cleanup(func() { os.RemoveAll(filepath.Dir(draft)) })
			if got := string(testutil.ReadFile(t, draft)); got != unfenced {
				t.Fatalf("retained draft = %q, want %q", got, unfenced)
			}
			wantNotice := tc.wantLabel + " was not completed; draft retained at " + draft
			if !strings.Contains(diagnostic, wantNotice) {
				t.Fatalf("diagnostic %q missing %q", diagnostic, wantNotice)
			}
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("%v committed %s (was %s)", tc.args, got, before)
			}
		})
	}

	for _, action := range []string{"comment", "close"} {
		t.Run("conflicted-ticket-rejected-before-editor/"+action, func(t *testing.T) {
			t.Parallel()
			ef := editorFixture(t)
			ticket := strings.TrimSpace(run(t, ef.root, "create", "Conflicted", "--body", "Original."))
			commitTaskText(t, ef.repo, ticket, "# EXAMPLE-1: Conflicted\n\nStatus: open\n\n## Description\n\n"+unfenced)
			before := fixtureRevision(t, ef.repo, store.Branch)

			out, _, err := uiTerminalEnv(t, ef.root, ef.env, action, "1")
			if out != "" || err == nil || !strings.Contains(err.Error(), "unresolved merge conflict") {
				t.Fatalf("%s 1: out=%q err=%v; want unresolved merge conflict error", action, out, err)
			}
			uiAbsent(t, ef.capture)
			if got := fixtureRevision(t, ef.repo, store.Branch); got != before {
				t.Fatalf("%s 1 committed %s (was %s)", action, got, before)
			}
		})
	}
}
