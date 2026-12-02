package store

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func emptyRepository(t *testing.T) *git.Repository {
	t.Helper()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	gittest.SeedMain(t, repo)
	return repo
}

func withSession(t *testing.T, repo *git.Repository, fn func(*Session)) {
	t.Helper()
	session, err := Begin(context.Background(), repo)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	fn(session)
}

func TestBootstrapExplicitLocalHistory(t *testing.T) {
	t.Parallel()
	remote, tasks, _ := fixture(t)
	remotePaths, _ := remote.Paths()
	id, err := commitTestFiles(context.Background(), remote, map[string][]byte{"EXAMPLE-42 Remote.md": []byte("Status: open\n")}, options())
	if err != nil {
		t.Fatal(err)
	}
	repo := emptyRepository(t)
	copyFixtureTasks(t, remote, repo)
	gittest.PublishRef(t, repo, Branch, id, git.ID{})
	for key, value := range map[string]string{
		"remote.origin.url":   remotePaths.WorkDir,
		"remote.origin.fetch": "+refs/heads/main:refs/remotes/origin/main",
		"remote.alias.url":    "git@private-alias:project.git",
		"remote.second.url":   "/missing/repository.git",
	} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	paths, _ := repo.Paths()
	configPath := filepath.Join(paths.CommonDir, "config")
	config := testutil.ReadFile(t, configPath)
	for i := range 2 {
		withSession(t, repo, func(session *Session) {
			opened, err := session.Ensure()
			if err != nil {
				t.Fatal(err)
			}
			head, err := opened.Repository.Head()
			opened.Close()
			if err != nil || head.ID != id {
				t.Fatalf("advanced existing local tasks: head %v %v", head, err)
			}
			if i == 1 {
				n, err := session.NextTaskNumber("EXAMPLE")
				if err != nil || n != 43 {
					t.Fatalf("next number %d %v", n, err)
				}
			}
		})
		if !reflect.DeepEqual(config, testutil.ReadFile(t, configPath)) {
			t.Fatal("changed remote/tracking configuration")
		}
		if i == 0 {
			if _, err := commitTestFiles(context.Background(), remote, map[string][]byte{"EXAMPLE-43 Remote.md": []byte("new remote")}, options()); err != nil {
				t.Fatal(err)
			}
		}
	}
	if _, err := os.Stat(filepath.Join(tasks.Path, "EXAMPLE-42 Remote.md")); err != nil {
		t.Fatal(err)
	}
}

func TestBootstrapUnbornAndLayoutMarkerIsolation(t *testing.T) {
	t.Parallel()
	for _, layout := range []string{"ordinary", "bare-container", "separate"} {
		t.Run(layout, func(t *testing.T) {
			t.Parallel()
			root := filepath.Join(t.TempDir(), "odd\tquote'\nroot")
			path, workdir, bare := root, "", false
			if layout == "bare-container" {
				path = filepath.Join(root, ".git")
				bare = true
			}
			if layout == "separate" {
				path = filepath.Join(root, "private")
				workdir = filepath.Join(root, "checkout")
			}
			repo, err := git.Init(path, workdir, bare)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			gittest.SeedLocalTasks(t, repo, "")
			withSession(t, repo, func(session *Session) {
				opened, err := session.Ensure()
				if err != nil {
					t.Fatal(err)
				}
				defer opened.Close()
				paths, _ := repo.Paths()
				for _, marker := range []string{"MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply", "sequencer", "BISECT_START"} {
					private := filepath.Join(opened.Paths.GitDir, marker)
					testutil.WriteFile(t, filepath.Join(paths.GitDir, marker), []byte("another checkout"))
					if err := opened.RequireClean("EXAMPLE-1 task.md"); err != nil {
						t.Fatalf("foreign %s contaminated tasks: %v", marker, err)
					}
					for range 2 {
						testutil.WriteFile(t, private, []byte("local operation"))
						if err := opened.RequireClean("EXAMPLE-1 task.md"); err == nil {
							t.Fatalf("ignored %s", marker)
						}
						if err := os.Remove(private); err != nil {
							t.Fatal(err)
						}
						if err := opened.RequireClean("EXAMPLE-1 task.md"); err != nil {
							t.Fatal(err)
						}
					}
					if err := os.Remove(filepath.Join(paths.GitDir, marker)); err != nil {
						t.Fatal(err)
					}
				}
				if _, err := repo.Reference("refs/heads/main"); !git.HasCode(err, git.NotFound) {
					t.Fatalf("created implementation history: %v", err)
				}
			})
		})
	}
}

func TestBootstrapMissingLocalBranchNeverContactsRemotes(t *testing.T) {
	t.Parallel()
	var contacts atomic.Int32
	var serverURL string
	var skipHTTPErr error
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		if l6, err6 := net.Listen("tcp6", "[::1]:0"); err6 == nil {
			listener, err = l6, nil
		}
	}
	if err != nil {
		if os.Getenv("CI") == "" && (errors.Is(err, syscall.EPERM) || errors.Is(err, syscall.EACCES)) {
			skipHTTPErr = err
		} else {
			t.Fatalf("listen loopback: %v", err)
		}
	} else {
		if err := listener.Close(); err != nil {
			t.Fatalf("close loopback probe: %v", err)
		}
		server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			contacts.Add(1)
			http.Error(w, "remote must not be contacted", http.StatusForbidden)
		}))
		server.Start()
		defer server.Close()
		serverURL = server.URL
	}
	type remoteCase struct {
		name     string
		remotes  []string
		needHTTP bool
	}
	cases := []remoteCase{
		{name: "none", remotes: nil},
		{name: "/missing/repository.git", remotes: []string{"/missing/repository.git"}},
		{name: "git@private-ssh-alias:project.git", remotes: []string{"git@private-ssh-alias:project.git"}},
		{name: "http", remotes: []string{serverURL}, needHTTP: true},
		{name: "http,git@another-alias:project.git", remotes: []string{serverURL, "git@another-alias:project.git"}, needHTTP: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.needHTTP && skipHTTPErr != nil {
				t.Skipf("loopback bind denied outside CI: %v", skipHTTPErr)
			}
			repo := emptyRepository(t)
			for i, url := range tc.remotes {
				if err := repo.SetLocalConfig("remote.remote"+string(rune('a'+i))+".url", url); err != nil {
					t.Fatal(err)
				}
			}
			withSession(t, repo, func(session *Session) {
				// Begin's persistent lock directory is allowed; Ensure itself must not
				// create objects, refs, tracking config, a ledger or worktree metadata.
				paths, _ := repo.Paths()
				before := testutil.SnapshotTree(t, paths.CommonDir)
				opened, err := session.Ensure()
				if opened != nil {
					opened.Close()
					t.Fatal("opened missing local branch")
				}
				if err == nil {
					t.Fatal("silently initialized history")
				}
				for _, message := range []string{"local refs/heads/tasks is missing", "never probes or fetches", "git fetch REMOTE refs/heads/tasks:refs/heads/tasks", "Git/OpenSSH", "intentionally new independent", "git commit-tree", "git update-ref refs/heads/tasks", "tasks init"} {
					if !strings.Contains(err.Error(), message) {
						t.Fatalf("missing %q: %v", message, err)
					}
				}
				if !reflect.DeepEqual(before, testutil.SnapshotTree(t, paths.CommonDir)) {
					t.Fatal("mutated uninitialized repository")
				}
				if _, err := repo.Reference(Branch); !git.HasCode(err, git.NotFound) {
					t.Fatalf("created branch: %v", err)
				}
				location := testLocation(t, repo)
				if _, err := os.Lstat(location); !os.IsNotExist(err) {
					t.Fatalf("created checkout: %v", err)
				}
			})
		})
	}
	if contacts.Load() != 0 {
		t.Fatalf("contacted remotes %d times", contacts.Load())
	}
}

func TestBootstrapDoesNotAdoptLocalTrackingRef(t *testing.T) {
	t.Parallel()
	remote, _, _ := fixture(t)
	repo := emptyRepository(t)
	copyFixtureTasks(t, remote, repo)
	withSession(t, repo, func(session *Session) {
		paths, _ := repo.Paths()
		before := testutil.SnapshotTree(t, paths.CommonDir)
		opened, err := session.Ensure()
		if opened != nil {
			opened.Close()
			t.Fatal("adopted tracking history")
		}
		if err == nil || !strings.Contains(err.Error(), "local refs/heads/tasks is missing") {
			t.Fatalf("%v", err)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, paths.CommonDir)) {
			t.Fatal("mutated tracking-only repository")
		}
	})
}

func TestBootstrapRejectsNonOrphanBeforeCreatingCheckout(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	main, err := repo.Reference("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, main.ID, git.ID{})
	withSession(t, repo, func(session *Session) {
		paths, _ := repo.Paths()
		before := testutil.SnapshotTree(t, paths.CommonDir)
		opened, err := session.Ensure()
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "shares implementation history") {
			t.Fatalf("%v", err)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, paths.CommonDir)) {
			t.Fatal("modified rejected history")
		}
	})
}

func TestIgnoreCheckoutAtRejectsNonRegularInfoAndExclude(t *testing.T) {
	t.Parallel()

	t.Run("exclude-symlink", func(t *testing.T) {
		t.Parallel()
		commonDir := filepath.Join(t.TempDir(), "common")
		infoDir := filepath.Join(commonDir, "info")
		if err := os.MkdirAll(infoDir, 0700); err != nil {
			t.Fatal(err)
		}
		exclude := filepath.Join(infoDir, "exclude")
		outside := filepath.Join(t.TempDir(), "outside.txt")
		testutil.WriteFile(t, outside, []byte("precious\n"))
		if err := os.Symlink(outside, exclude); err != nil {
			t.Fatal(err)
		}

		var session Session
		err := session.ignoreCheckoutAt(commonDir)
		if err == nil || !strings.Contains(err.Error(), "regular file") {
			t.Fatalf("ignoreCheckoutAt(exclude symlink) = %v, want regular file error", err)
		}
		if got := string(testutil.ReadFile(t, outside)); got != "precious\n" {
			t.Fatalf("symlink target modified: %q", got)
		}
	})

	t.Run("info-symlink", func(t *testing.T) {
		t.Parallel()
		commonDir := filepath.Join(t.TempDir(), "common")
		if err := os.MkdirAll(commonDir, 0700); err != nil {
			t.Fatal(err)
		}
		outsideDir := filepath.Join(t.TempDir(), "outside-info")
		if err := os.MkdirAll(outsideDir, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outsideDir, filepath.Join(commonDir, "info")); err != nil {
			t.Fatal(err)
		}

		var session Session
		err := session.ignoreCheckoutAt(commonDir)
		if err == nil || !strings.Contains(err.Error(), "Git info directory must be a real directory") {
			t.Fatalf("ignoreCheckoutAt(info symlink) = %v, want real directory error", err)
		}
		if _, err := os.Lstat(filepath.Join(outsideDir, "exclude")); !os.IsNotExist(err) {
			t.Fatalf("symlinked info target modified: %v", err)
		}
	})
}

func TestOpenRegularAppendRejectsSymlinkFIFOAndDirectory(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "exclude")
	testutil.WriteFile(t, regular, []byte("existing\n"))
	file, err := openRegularAppend(regular, 0644)
	if err != nil {
		t.Fatalf("openRegularAppend(regular) = %v", err)
	}
	if _, err := file.WriteString("/tasks/\n"); err != nil {
		file.Close()
		t.Fatal(err)
	}
	if err := file.Close(); err != nil {
		t.Fatal(err)
	}
	if got := string(testutil.ReadFile(t, regular)); got != "existing\n/tasks/\n" {
		t.Fatalf("regular append content = %q", got)
	}

	outside := filepath.Join(dir, "outside")
	testutil.WriteFile(t, outside, []byte("precious\n"))
	link := filepath.Join(dir, "link")
	if err := os.Symlink(outside, link); err != nil {
		t.Fatal(err)
	}
	if f, err := openRegularAppend(link, 0644); err == nil {
		f.Close()
		t.Fatal("openRegularAppend followed symlink")
	}
	if got := string(testutil.ReadFile(t, outside)); got != "precious\n" {
		t.Fatalf("symlink target modified: %q", got)
	}

	absent := filepath.Join(dir, "absent")
	dangling := filepath.Join(dir, "dangling")
	if err := os.Symlink(absent, dangling); err != nil {
		t.Fatal(err)
	}
	if f, err := openRegularAppend(dangling, 0644); err == nil {
		f.Close()
		t.Fatal("openRegularAppend followed dangling symlink")
	}
	if _, err := os.Lstat(absent); !os.IsNotExist(err) {
		t.Fatalf("dangling target created: %v", err)
	}

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	// No reader: O_NONBLOCK must fail immediately without blocking.
	if f, err := openRegularAppend(fifo, 0644); err == nil || !strings.Contains(err.Error(), "regular file") {
		if f != nil {
			f.Close()
		}
		t.Fatalf("openRegularAppend(fifo no reader) = %v", err)
	}
	// Active reader: open succeeds, fstat rejects non-regular before any write.
	reader, err := os.OpenFile(fifo, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if f, err := openRegularAppend(fifo, 0644); err == nil || !strings.Contains(err.Error(), "regular file") {
		if f != nil {
			f.Close()
		}
		t.Fatalf("openRegularAppend(fifo with reader) = %v", err)
	}

	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if f, err := openRegularAppend(subdir, 0644); err == nil || !strings.Contains(err.Error(), "regular file") {
		if f != nil {
			f.Close()
		}
		t.Fatalf("openRegularAppend(directory) = %v", err)
	}
}
