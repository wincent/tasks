package git

import (
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestWorktreeConfigMaterialization(t *testing.T) {
	for _, mode := range []string{"counted", "parameters", "onbranch", "gitdir", "local-onbranch", "frozen-include"} {
		t.Run(mode, func(t *testing.T) {
			original, root := fixture(t, false)
			if err := original.SetLocalConfig("core.autocrlf", "false"); err != nil {
				t.Fatal(err)
			}
			tip := commitFiles(t, original, ID{}, map[string]string{
				"fixture.txt":    "line\n",
				"encoded.txt":    "A\n",
				".gitattributes": "encoded.txt text eol=crlf working-tree-encoding=UTF-16LE\n",
			})
			publish(t, original, "refs/heads/tasks", tip, ID{})
			paths, err := original.Paths()
			if err != nil {
				t.Fatal(err)
			}
			// Parent-only attributes must not influence the child's content.
			if err := os.WriteFile(filepath.Join(root, ".gitattributes"), []byte("* -text filter=parent\n"), 0600); err != nil {
				t.Fatal(err)
			}
			if err := original.SetLocalConfig("filter.parent.smudge", "must-not-run"); err != nil {
				t.Fatal(err)
			}
			included := filepath.Join(t.TempDir(), "included")
			if err := os.WriteFile(included, []byte("[core]\nautocrlf = true\n"), 0600); err != nil {
				t.Fatal(err)
			}
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			switch mode {
			case "counted":
				injectConfiguration(t, [2]string{"core.autocrlf", "true"})
			case "parameters":
				injectConfiguration(t, [2]string{"core.autocrlf", "false"})
				t.Setenv("GIT_CONFIG_PARAMETERS", "'core.autocrlf=true'")
			case "onbranch":
				injectConfiguration(t, [2]string{"includeIf.onbranch:tasks.path", included})
			case "gitdir":
				injectConfiguration(t, [2]string{"includeIf.gitdir:" + filepath.Join(paths.CommonDir, "worktrees", "child") + ".path", included})
			case "local-onbranch":
				injectConfiguration(t)
				if err := original.SetLocalConfig("includeIf.onbranch:tasks.path", included); err != nil {
					t.Fatal(err)
				}
			case "frozen-include":
				injectConfiguration(t, [2]string{"include.path", included})
			}
			repo, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			if mode == "frozen-include" {
				if err := os.WriteFile(included, []byte("[core]\nautocrlf = false\n"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			// No subsequent environment read may change this handle's command layer.
			injectConfiguration(t)
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			destination := filepath.Join(t.TempDir(), "child")
			if err := repo.AddWorktree("child", destination, "refs/heads/tasks"); err != nil {
				t.Fatal(err)
			}
			if got := testutil.ReadFile(t, filepath.Join(destination, "fixture.txt")); !bytes.Equal(got, []byte("line\r\n")) {
				t.Fatalf("line endings: %q", got)
			}
			if got := testutil.ReadFile(t, filepath.Join(destination, "encoded.txt")); !bytes.Equal(got, []byte{'A', 0, '\r', 0, '\n', 0}) {
				t.Fatalf("encoding: %x", got)
			}
		})
	}
}

func TestWorktreeConfigRejectsBeforeRegistration(t *testing.T) {
	original, root := fixture(t, false)
	filterWithFileTip := commitFiles(t, original, ID{}, map[string]string{".gitattributes": "*.txt filter=future\n", "fixture.txt": "line\n"})
	filterOnlyTip := commitFiles(t, original, ID{}, map[string]string{".gitattributes": "*.txt filter=future\n"})
	encodingTip := commitFiles(t, original, ID{}, map[string]string{".gitattributes": "*.txt working-tree-encoding=UTF-16LE\n"})
	publish(t, original, "refs/heads/tasks-filter", filterWithFileTip, ID{})
	publish(t, original, "refs/heads/tasks-selected-clean", filterOnlyTip, ID{})
	publish(t, original, "refs/heads/tasks-selected-encoding", encodingTip, ID{})

	for _, mode := range []string{"smudge", "process", "selected-clean", "selected-encoding"} {
		t.Run(mode, func(t *testing.T) {
			branch := "tasks-filter"
			command := mode
			switch mode {
			case "selected-clean":
				branch = "tasks-selected-clean"
				command = "clean"
			case "selected-encoding":
				branch = "tasks-selected-encoding"
			}
			include := filepath.Join(t.TempDir(), "future")
			data := "[filter \"future\"]\n" + command + " = must-not-run\n"
			if mode == "selected-encoding" {
				data = "[core]\nautocrlf = false\n"
			}
			if err := os.WriteFile(include, []byte(data), 0600); err != nil {
				t.Fatal(err)
			}
			injectConfiguration(t, [2]string{"includeIf.onbranch:" + branch + ".path", include})
			repo, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			destination := filepath.Join(t.TempDir(), "child")
			before := testutil.SnapshotTree(t, root)
			if strings.HasPrefix(mode, "selected-") {
				err = repo.ValidateProspectiveWorktreeContents("child", "refs/heads/"+branch, map[string][]byte{"new.txt": []byte("x")})
			} else {
				err = repo.AddWorktree("child", destination, "refs/heads/"+branch)
			}
			want := "external filter"
			if mode == "selected-encoding" {
				want = "working-tree-encoding"
			}
			if err == nil || !strings.Contains(err.Error(), want) {
				t.Fatalf("expected %s: %v", want, err)
			}
			if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
				t.Fatal("rejection changed registration, index, workdir or ODB")
			}
			if _, err := os.Lstat(destination); !os.IsNotExist(err) {
				t.Fatalf("destination exists: %v", err)
			}
		})
	}
}

func TestWorktreeConfigProspectiveUnbornAndFrozenConditional(t *testing.T) {
	_, root := fixture(t, false)
	include := filepath.Join(t.TempDir(), "future")
	if err := os.WriteFile(include, []byte("[tasktool]\ncontext = first\n"), 0600); err != nil {
		t.Fatal(err)
	}
	injectConfiguration(t, [2]string{"includeIf.onbranch:tasks.path", include})
	repo, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()
	for i := 0; i < 2; i++ {
		err := repo.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
			got, err := view.Config("tasktool.context")
			if err != nil || got != "first" {
				t.Fatalf("prospective configuration: %q %v", got, err)
			}
			return nil
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(include, []byte("[tasktool]\ncontext = changed\n"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	before := testutil.SnapshotTree(t, root)
	if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", map[string][]byte{"new.md": []byte("new\n")}); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("unborn preflight mutated source")
	}
}

func TestPreflightWorktreeLiteralPathParity(t *testing.T) {
	t.Parallel()
	cases := []string{
		"",
		"/",
		"/abs.txt",
		".",
		"..",
		"../escape.txt",
		"a/.",
		"a/..",
		"a/./b.txt",
		"a/../b.txt",
		"a//b.txt",
		"a/",
		".git",
		".GIT",
		".Git",
		"a/.git/config",
		"a/.GIT/hook",
		"a/.gIt",
		"a/b\x00c",
		".gitattributes",
		".gitignore",
		".github/workflows/ci.yml",
		"file.txt",
		"a/b/c/file.txt",
		"a/.git-keep/file.txt",
	}
	for _, path := range cases {
		want := literalPath(path)
		got := checkPreflightLiteralPathForTesting(path)
		if (want == nil) != (got == nil) {
			t.Fatalf("path %q: got %v, want %v", path, got, want)
		}
		if want != nil && got.Error() != want.Error() {
			t.Fatalf("path %q: got %q, want %q", path, got.Error(), want.Error())
		}
	}
}

func TestPreflightWorktreeIndexFiltersAndEncodings(t *testing.T) {
	t.Parallel()

	t.Run("smudge-precedes-process-with-exact-error", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		tip := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "sub/*.txt filter=My.Driver\n",
			"sub/file.txt":   "hello\n",
		})
		publish(t, repo, "refs/heads/tasks", tip, ID{})
		if err := repo.SetLocalConfig("filter.My.Driver.smudge", "must-not-run-smudge"); err != nil {
			t.Fatal(err)
		}
		if err := repo.SetLocalConfig("filter.My.Driver.process", "must-not-run-process"); err != nil {
			t.Fatal(err)
		}
		before := testutil.SnapshotTree(t, root)
		err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil)
		want := fmt.Sprintf("path %q requires external filter driver %q (smudge); tasktool does not execute external drivers; perform this operation with your normal Git workflow and retry (no filter bypass)", "sub/file.txt", "My.Driver")
		if err == nil || err.Error() != want {
			t.Fatalf("got %v, want %q", err, want)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
			t.Fatal("preflight mutated repository")
		}
	})

	t.Run("long-driver-name-process-exact-error", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		driver := strings.Repeat("driver", 30) // > 128 bytes to exercise heap key allocation
		tip := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "file.txt filter=" + driver + "\n",
			"file.txt":       "hello\n",
		})
		publish(t, repo, "refs/heads/tasks", tip, ID{})
		if err := repo.SetLocalConfig("filter."+driver+".process", "must-not-run"); err != nil {
			t.Fatal(err)
		}
		err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil)
		want := fmt.Sprintf("path %q requires external filter driver %q (process); tasktool does not execute external drivers; perform this operation with your normal Git workflow and retry (no filter bypass)", "file.txt", driver)
		if err == nil || err.Error() != want {
			t.Fatalf("got %v, want %q", err, want)
		}
	})

	t.Run("clean-only-empty-boolean-and-unconfigured-filters-allowed", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		tip := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": strings.Join([]string{
				"cleanonly.txt filter=cleanonly",
				"emptycmd.txt filter=emptycmd",
				"unused.txt filter=unused",
				"booltrue.txt filter",
				"boolfalse.txt -filter",
				"unset.txt !filter",
			}, "\n") + "\n",
			"cleanonly.txt": "a\n",
			"emptycmd.txt":  "b\n",
			"unused.txt":    "c\n",
			"booltrue.txt":  "d\n",
			"boolfalse.txt": "e\n",
			"unset.txt":     "f\n",
		})
		publish(t, repo, "refs/heads/tasks", tip, ID{})
		if err := repo.SetLocalConfig("filter.cleanonly.clean", "must-not-run"); err != nil {
			t.Fatal(err)
		}
		if err := repo.SetLocalConfig("filter.emptycmd.smudge", ""); err != nil {
			t.Fatal(err)
		}
		if err := repo.SetLocalConfig("filter.emptycmd.process", ""); err != nil {
			t.Fatal(err)
		}
		before := testutil.SnapshotTree(t, root)
		if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil); err != nil {
			t.Fatalf("unexpected rejection: %v", err)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
			t.Fatal("preflight mutated repository")
		}
	})

	t.Run("valueless-filter-config-treated-as-empty", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		tip := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "file.txt filter=valueless\n",
			"file.txt":       "hello\n",
		})
		publish(t, repo, "refs/heads/tasks", tip, ID{})
		cfgPath := filepath.Join(root, ".git", "config")
		existing := testutil.ReadFile(t, cfgPath)
		testutil.WriteFile(t, cfgPath, append(existing, []byte("\n[filter \"valueless\"]\n\tsmudge\n")...))
		// libgit2's git_config_get_string returns NULL for valueless boolean keys,
		// matching configuredCommand()'s C.GoString(nil) == "" behavior.
		if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil); err != nil {
			t.Fatalf("unexpected error for valueless filter key: %v", err)
		}
	})

	t.Run("executable-validated-and-symlink-skipped", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		attrsBlob, err := repo.WriteBlob([]byte("*.sh filter=custom\n*.link filter=custom working-tree-encoding=UTF-16LE\n"))
		if err != nil {
			t.Fatal(err)
		}
		execBlob, err := repo.WriteBlob([]byte("#!/bin/sh\n"))
		if err != nil {
			t.Fatal(err)
		}
		linkBlob, err := repo.WriteBlob([]byte("\xffinvalid-utf8-target"))
		if err != nil {
			t.Fatal(err)
		}
		// Symlink only: must be skipped even though attributes match both filter and encoding.
		linkTree, err := repo.EditTree(ID{}, []TreeEdit{
			{Path: ".gitattributes", ID: attrsBlob, Mode: 0100644},
			{Path: "bad.link", ID: linkBlob, Mode: 0120000},
		})
		if err != nil {
			t.Fatal(err)
		}
		linkTip, err := repo.WriteCommit(linkTree, nil, testSignature, testSignature, "symlink only\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/tasks", linkTip, ID{})
		if err := repo.SetLocalConfig("filter.custom.smudge", "must-not-run"); err != nil {
			t.Fatal(err)
		}
		if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil); err != nil {
			t.Fatalf("symlink should be skipped: %v", err)
		}

		// Executable blob (0100755): must be checked and rejected.
		execTree, err := repo.EditTree(linkTip, []TreeEdit{
			{Path: "run.sh", ID: execBlob, Mode: 0100755},
		})
		if err != nil {
			t.Fatal(err)
		}
		execTip, err := repo.WriteCommit(execTree, []ID{linkTip}, testSignature, testSignature, "add exec\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/tasks", execTip, linkTip)
		if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil); err == nil || !strings.Contains(err.Error(), "run.sh") || !strings.Contains(err.Error(), "external filter") {
			t.Fatalf("expected executable external filter error, got %v", err)
		}
	})

	t.Run("encoding-validation-states", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name    string
			attrs   string
			content string
			wantErr string
		}{
			{"valid-utf16le", "f.txt working-tree-encoding=UTF-16LE\n", "hello\n", ""},
			{"invalid-utf8-blob", "f.txt working-tree-encoding=UTF-16LE\n", "\xff", "working-tree-encoding"},
			{"utf8-bypass-invalid-bytes", "f.txt working-tree-encoding=UTF-8\n", "\xff", ""},
			{"utf8-mixed-case-bypass", "f.txt working-tree-encoding=uTf8\n", "\xff", ""},
			{"unset-bypass-invalid-bytes", "f.txt !working-tree-encoding\n", "\xff", ""},
			{"empty-blob-unknown-encoding", "f.txt working-tree-encoding=not-a-real-encoding\n", "", ""},
			{"nonempty-blob-unknown-encoding", "f.txt working-tree-encoding=not-a-real-encoding\n", "x", "does not support"},
			{"boolean-true-rejected", "f.txt working-tree-encoding\n", "x", "true/false and empty assignments"},
			{"boolean-false-rejected", "f.txt -working-tree-encoding\n", "x", "true/false and empty assignments"},
			{"empty-assignment-rejected", "f.txt working-tree-encoding=\n", "x", "true/false and empty assignments"},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				repo, _ := fixture(t, false)
				tip := commitFiles(t, repo, ID{}, map[string]string{
					".gitattributes": tc.attrs,
					"f.txt":          tc.content,
				})
				publish(t, repo, "refs/heads/tasks", tip, ID{})
				err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil)
				if tc.wantErr == "" {
					if err != nil {
						t.Fatalf("unexpected error: %v", err)
					}
					return
				}
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) || !strings.Contains(err.Error(), "f.txt") {
					t.Fatalf("got %v, want error containing %q and %q", err, tc.wantErr, "f.txt")
				}
			})
		}
	})

	t.Run("invalid-checkRoundtripEncoding-config", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		tip := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "f.txt working-tree-encoding=UTF-16LE\n",
			"f.txt":          "hello\n",
		})
		publish(t, repo, "refs/heads/tasks", tip, ID{})
		cfgPath := filepath.Join(root, ".git", "config")
		existing := testutil.ReadFile(t, cfgPath)
		testutil.WriteFile(t, cfgPath, append(existing, []byte("\n[core]\n\tcheckRoundtripEncoding\n")...))
		err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil)
		if err == nil || !strings.Contains(err.Error(), "core.checkRoundtripEncoding requires a value") {
			t.Fatalf("expected checkRoundtripEncoding config error, got %v", err)
		}
	})

	t.Run("subdir-gitattributes-applied", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		tip := commitFiles(t, repo, ID{}, map[string]string{
			"plain.txt":          "\xff",
			"sub/.gitattributes": "*.txt working-tree-encoding=UTF-16LE\n",
			"sub/bad.txt":        "\xff",
		})
		publish(t, repo, "refs/heads/tasks", tip, ID{})
		err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", nil)
		if err == nil || !strings.Contains(err.Error(), "sub/bad.txt") || !strings.Contains(err.Error(), "working-tree-encoding") {
			t.Fatalf("expected subdir encoding error for sub/bad.txt, got %v", err)
		}
	})
}
