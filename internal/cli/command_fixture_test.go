package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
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
	os.Exit(testutil.RunWithIsolatedHome(func() int {
		defer cleanupSharedPiStub()
		return m.Run()
	}))
}

const (
	mainRef               = gittest.MainBranch
	fixtureLocalGitConfig = "[user]\n\tname = Task Test\n\temail = task@example.invalid\n[commit]\n\tgpgsign = false\n"
)

func appendFixtureGitConfig(t *testing.T, root, config string) {
	t.Helper()
	f, err := os.OpenFile(filepath.Join(root, ".git", "config"), os.O_APPEND|os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.WriteString(config); err != nil {
		_ = f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
}

func initFixtureRepo(t *testing.T, branch string) (*git.Repository, string) {
	t.Helper()
	root := filepath.Join(testutil.TempDir(t), "repository")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	appendFixtureGitConfig(t, root, fixtureLocalGitConfig)
	ref := "refs/heads/" + branch
	if branch != "main" {
		testutil.WriteFile(t, filepath.Join(root, ".git", "HEAD"), []byte("ref: "+ref+"\n"))
	}
	gittest.SeedBranch(t, repo, ref)
	return repo, root
}

func fixture(t *testing.T) (*git.Repository, string) {
	t.Helper()
	repo, root := initFixtureRepo(t, "main")
	gittest.SeedLocalTasks(t, repo, "prefix: EXAMPLE\n")
	return repo, root
}

// An empty config string means no file (or removal from an existing tree).
func commitTasksConfig(t *testing.T, repo *git.Repository, config string) git.ID {
	t.Helper()
	base, err := repo.ResolveCommit(store.Branch)
	if err != nil && !git.HasCode(err, git.NotFound) {
		t.Fatal(err)
	}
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
	id, err := repo.WriteCommit(tree, parents, gittest.Signature, gittest.Signature, "tasks config\n")
	if err != nil {
		t.Fatal(err)
	}
	syncTasksWorktree(t, repo, base, id)
	gittest.PublishRef(t, repo, store.Branch, id, base)
	return id
}

func syncTasksWorktree(t *testing.T, repo *git.Repository, base, id git.ID) {
	t.Helper()
	if base == (git.ID{}) {
		return
	}
	paths, err := repo.Paths()
	if err != nil {
		return
	}
	absCommon, err := filepath.Abs(paths.CommonDir)
	if err != nil {
		return
	}
	common, err := filepath.EvalSymlinks(absCommon)
	if err != nil {
		return
	}
	location := filepath.Join(filepath.Dir(common), "tasks")
	if _, err := os.Stat(location); err != nil {
		return
	}
	tasksRepo, err := git.Open(location)
	if err != nil {
		t.Fatal(err)
	}
	defer tasksRepo.Close()
	if err := tasksRepo.Checkout(base, id); err != nil {
		t.Fatal(err)
	}
}

// seedTaskTexts writes task files (including archived paths such as
// "archive/0/...") directly onto refs/heads/tasks in a single commit.
func seedTaskTexts(t *testing.T, repo *git.Repository, files map[string]string) git.ID {
	t.Helper()
	base, err := repo.ResolveCommit(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	names := slices.Sorted(maps.Keys(files))
	edits := make([]git.TreeEdit, 0, len(names))
	for _, name := range names {
		blob, err := repo.WriteBlob([]byte(files[name]))
		if err != nil {
			t.Fatal(err)
		}
		edits = append(edits, git.TreeEdit{Path: name, ID: blob, Mode: 0100644})
	}
	tree, err := repo.EditTree(base, edits)
	if err != nil {
		t.Fatal(err)
	}
	id, err := repo.WriteCommit(tree, []git.ID{base}, gittest.Signature, gittest.Signature, "fixture task state\n")
	if err != nil {
		t.Fatal(err)
	}
	syncTasksWorktree(t, repo, base, id)
	gittest.PublishRef(t, repo, store.Branch, id, base)
	return id
}

func commitTaskTexts(t *testing.T, repo *git.Repository, files map[string]string) {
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
	changes := make(map[string][]byte, len(files))
	for name, content := range files {
		changes[name] = []byte(content)
	}
	if _, err := session.CommitFiles(changes, store.CommitOptions{Signature: who, Message: "fixture task state"}); err != nil {
		t.Fatal(err)
	}
}

func commitTaskText(t *testing.T, repo *git.Repository, path, content string) {
	t.Helper()
	commitTaskTexts(t, repo, map[string]string{filepath.Base(path): content})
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
	testutil.WriteFile(t, sessionFile, []byte(body.String()))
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

func TestInitFixtureRepoLocalConfig(t *testing.T) {
	t.Parallel()
	repo, _ := initFixtureRepo(t, "main")
	for key, want := range map[string]string{
		"user.name":      "Task Test",
		"user.email":     "task@example.invalid",
		"commit.gpgsign": "false",
	} {
		got, err := repo.Config(key)
		if err != nil || got != want {
			t.Fatalf("%s = %q (%v), want %q", key, got, err, want)
		}
	}
	who, err := repo.CommitterSignature()
	if err != nil || who.Name != "Task Test" || who.Email != "task@example.invalid" {
		t.Fatalf("CommitterSignature() = %+v (%v)", who, err)
	}
	if err := repo.SetLocalConfig("commit.gpgsign", "true"); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("user.name", "Override"); err != nil {
		t.Fatal(err)
	}
	for key, want := range map[string]string{
		"user.name":      "Override",
		"user.email":     "task@example.invalid",
		"commit.gpgsign": "true",
	} {
		got, err := repo.Config(key)
		if err != nil || got != want {
			t.Fatalf("after override %s = %q (%v), want %q", key, got, err, want)
		}
	}
	dir1 := sharedPiStubDir(t)
	dir2 := sharedPiStubDir(t)
	if dir1 != dir2 {
		t.Fatalf("sharedPiStubDir returned %q then %q", dir1, dir2)
	}
	info, err := os.Stat(filepath.Join(dir1, "pi"))
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm()&0111 == 0 {
		t.Fatalf("shared pi stub mode = %o, want executable", info.Mode().Perm())
	}
}
