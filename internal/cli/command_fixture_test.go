package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestMain(m *testing.M) {
	state.DisableSyncForTesting()
	if os.Getenv("TASK_TEST_EDITOR_HELPER") == "1" {
		runEditorHelper()
	}
	if os.Getenv("TASK_TEST_GLOW_HELPER") == "1" {
		runGlowHelper()
	}
	os.Exit(testutil.RunWithIsolatedHome(m.Run))
}

const mainRef = "refs/heads/main"

func initFixtureRepo(t *testing.T, branch string) (*git.Repository, string) {
	t.Helper()
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	root = filepath.Join(root, "repository")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	for key, value := range map[string]string{"user.name": "Task Test", "user.email": "task@example.invalid", "commit.gpgsign": "false"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	ref := "refs/heads/" + branch
	if branch != "main" {
		writeSafetyFile(t, filepath.Join(root, ".git", "HEAD"), "ref: "+ref+"\n")
	}
	seedBranch(t, repo, ref)
	return repo, root
}

func fixture(t *testing.T) (*git.Repository, string) {
	t.Helper()
	repo, root := initFixtureRepo(t, "main")
	seedLocalTasks(t, repo)
	return repo, root
}

func seedMain(t *testing.T, repo *git.Repository) git.ID {
	t.Helper()
	return seedBranch(t, repo, mainRef)
}

func seedBranch(t *testing.T, repo *git.Repository, ref string) git.ID {
	t.Helper()
	who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Unix(1700000000, 0)}
	empty, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	base, err := repo.WriteCommit(empty, nil, who, who, "initial\n")
	if err != nil {
		t.Fatal(err)
	}
	if err := repo.Checkout(base, base); err != nil {
		t.Fatal(err)
	}
	setRef(t, repo, ref, base, git.ID{})
	return base
}

// An empty config string means no file (or removal from an existing tree).
func commitTasksConfig(t *testing.T, repo *git.Repository, config string) git.ID {
	t.Helper()
	base, err := repo.ResolveCommit(store.Branch)
	if err != nil && !git.HasCode(err, git.NotFound) {
		t.Fatal(err)
	}
	who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Unix(1700000000, 0)}
	var tree git.ID
	var parents []git.ID
	if base == (git.ID{}) {
		var entries []git.TreeEntry
		if config != "" {
			blob, err := repo.WriteBlob([]byte(config))
			if err != nil {
				t.Fatal(err)
			}
			entries = []git.TreeEntry{{Name: ".tasks.yml", ID: blob, Mode: 0100644}}
		}
		tree, err = repo.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
	} else {
		edit := git.TreeEdit{Path: ".tasks.yml"}
		if config != "" {
			edit.ID, err = repo.WriteBlob([]byte(config))
			if err != nil {
				t.Fatal(err)
			}
			edit.Mode = 0100644
		}
		tree, err = repo.EditTree(base, []git.TreeEdit{edit})
		if err != nil {
			t.Fatal(err)
		}
		parents = []git.ID{base}
	}
	id, err := repo.WriteCommit(tree, parents, who, who, "tasks config\n")
	if err != nil {
		t.Fatal(err)
	}
	if paths, pathErr := repo.Paths(); pathErr == nil {
		if absCommon, absErr := filepath.Abs(paths.CommonDir); absErr == nil {
			if common, evalErr := filepath.EvalSymlinks(absCommon); evalErr == nil {
				location := filepath.Join(filepath.Dir(common), "tasks")
				if _, statErr := os.Stat(location); statErr == nil && base != (git.ID{}) {
					tasksRepo, openErr := git.Open(location)
					if openErr != nil {
						t.Fatal(openErr)
					}
					defer tasksRepo.Close()
					if err := tasksRepo.Checkout(base, id); err != nil {
						t.Fatal(err)
					}
				}
			}
		}
	}
	setRef(t, repo, store.Branch, id, base)
	return id
}

func setRef(t *testing.T, repo *git.Repository, name string, id, old git.ID) {
	t.Helper()
	who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Now()}
	tx, err := repo.Prepare(name, id, map[string]git.ID{name: old}, who, "fixture")
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Close()
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
}

func commitTaskText(t *testing.T, repo *git.Repository, path, content string) {
	t.Helper()
	who, err := repo.CommitterSignature()
	if err != nil {
		t.Fatal(err)
	}
	session, err := store.Begin(context.Background(), repo)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	if _, err := session.CommitFiles(map[string][]byte{filepath.Base(path): []byte(content)}, store.CommitOptions{Signature: who, Message: "fixture task state"}); err != nil {
		t.Fatal(err)
	}
}

func withEnv(base []string, overrides ...string) []string {
	if base == nil {
		base = os.Environ()
	}
	env := append([]string(nil), base...)
	for _, override := range overrides {
		key, _, hasValue := strings.Cut(override, "=")
		replaced := false
		for i, entry := range env {
			if k, _, ok := strings.Cut(entry, "="); ok && k == key {
				if hasValue {
					env[i] = override
				} else {
					env = append(env[:i], env[i+1:]...)
				}
				replaced = true
				break
			}
		}
		if hasValue && !replaced {
			env = append(env, override)
		}
	}
	return env
}

func writeSafetyFile(t *testing.T, path, content string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(content), 0600); err != nil {
		t.Fatal(err)
	}
}

func uiBytes(t *testing.T, path string) []byte {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func run(t *testing.T, root string, args ...string) string {
	t.Helper()
	out, diagnostic, err := invoke(root, "", args...)
	if err != nil {
		t.Fatalf("%v: %v\n%s", args, err, diagnostic)
	}
	return out
}
func invoke(root, input string, args ...string) (string, string, error) {
	return invokeEnv(root, input, nil, args...)
}
func invokeEnv(root, input string, env []string, args ...string) (string, string, error) {
	var out, diagnostic bytes.Buffer
	err := Run(context.Background(), root, args, IO{In: strings.NewReader(input), Out: &out, Err: &diagnostic, Env: env})
	return out.String(), diagnostic.String(), err
}
func fails(t *testing.T, root, contains string, args ...string) {
	t.Helper()
	_, _, err := invoke(root, "", args...)
	if err == nil || !strings.Contains(err.Error(), contains) {
		t.Fatalf("%v: expected %q, got %v", args, contains, err)
	}
}

func outputTerminalEnv(t *testing.T, root string, env []string, args ...string) (string, string, error) {
	t.Helper()
	return captureTerminalEnv(t, root, false, env, args...)
}

// With a shared terminal, capture the editor and command output in order.
func captureTerminalEnv(t *testing.T, root string, shared bool, env []string, args ...string) (string, string, error) {
	t.Helper()
	slave, readTTY := testutil.CapturePTY(t, 0)
	var diagnostic bytes.Buffer
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	streams := IO{Out: slave, Err: &diagnostic, Env: env}
	if shared {
		streams.In, streams.Err = slave, slave
	}
	err := Run(ctx, root, args, streams)
	return readTTY(), diagnostic.String(), err
}

func assertTaskStatus(t *testing.T, root string, n int, want string) {
	t.Helper()
	actual, err := store.Status(run(t, root, "show", strconv.Itoa(n), "--raw"))
	if err != nil || actual != want {
		t.Fatalf("task %d status = %q, want %q: %v", n, actual, want, err)
	}
}

func writeSessionFixture(t *testing.T, directory string, n int, worktree, branch string, headerTime time.Time, entries ...string) string {
	t.Helper()
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}
	if headerTime.IsZero() {
		headerTime = time.Now()
	}
	sessionID := fmt.Sprintf("22222222-3333-4444-a555-%012d", n)
	sessionFile := filepath.Join(t.TempDir(), sessionID+".jsonl")
	header, err := json.Marshal(map[string]any{
		"type":      "session",
		"version":   3,
		"id":        sessionID,
		"cwd":       worktree,
		"timestamp": headerTime.UTC().Format(time.RFC3339Nano),
	})
	if err != nil {
		t.Fatal(err)
	}
	var body strings.Builder
	body.Write(header)
	body.WriteByte('\n')
	for _, entry := range entries {
		body.WriteString(entry)
		body.WriteByte('\n')
	}
	writeSafetyFile(t, sessionFile, body.String())
	if err := writeTaskSession(directory, n, taskSession{
		Worktree:    worktree,
		Branch:      branch,
		SessionID:   &sessionID,
		SessionFile: sessionFile,
	}); err != nil {
		t.Fatal(err)
	}
	return sessionFile
}

func uiTerminalEnv(t *testing.T, root string, env []string, args ...string) (string, string, error) {
	t.Helper()
	slave, readTTY := testutil.CapturePTY(t, 0)
	var out bytes.Buffer
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	err := Run(ctx, root, args, IO{In: slave, Out: &out, Err: slave, Env: env})
	return out.String(), readTTY(), err
}
