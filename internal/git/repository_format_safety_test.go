package git

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
)

func TestReadBoundedRegularFileRejectsSymlinkFIFOAndOversized(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "regular")
	writeFile(t, regular, []byte("hello"))
	got, err := readBoundedRegularFile(regular, 16)
	if err != nil || string(got) != "hello" {
		t.Fatalf("regular file: %q %v", got, err)
	}

	if _, err := readBoundedRegularFile(filepath.Join(dir, "missing"), 16); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing file: %v", err)
	}

	link := filepath.Join(dir, "link")
	if err := os.Symlink(regular, link); err != nil {
		t.Fatal(err)
	}
	if _, err := readBoundedRegularFile(link, 16); err == nil || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("symlink accepted or treated as missing: %v", err)
	}

	dangling := filepath.Join(dir, "dangling")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	if _, err := readBoundedRegularFile(dangling, 16); err == nil || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("dangling symlink accepted or treated as missing: %v", err)
	}

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := readBoundedRegularFile(fifo, 16); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("fifo: %v", err)
	}

	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := readBoundedRegularFile(subdir, 16); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("directory: %v", err)
	}

	oversized := filepath.Join(dir, "oversized")
	writeFile(t, oversized, []byte("12345678901234567"))
	if _, err := readBoundedRegularFile(oversized, 16); !errors.Is(err, errFileTooLarge) {
		t.Fatalf("oversized: %v", err)
	}
}

func TestConfigurationAdmissionContextRejectsUnsafeHEAD(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"symlink", "fifo", "oversized", "directory"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			dir := t.TempDir()
			gitdir := filepath.Join(dir, "gitdir")
			if err := os.Mkdir(gitdir, 0700); err != nil {
				t.Fatal(err)
			}
			headPath := filepath.Join(gitdir, "HEAD")
			switch mode {
			case "symlink":
				target := filepath.Join(dir, "secret-branch-target")
				writeFile(t, target, []byte("ref: refs/heads/secret-branch\n"))
				if err := os.Symlink(target, headPath); err != nil {
					t.Fatal(err)
				}
			case "fifo":
				if err := syscall.Mkfifo(headPath, 0600); err != nil {
					t.Fatal(err)
				}
			case "oversized":
				f, err := os.Create(headPath)
				if err != nil {
					t.Fatal(err)
				}
				if err := f.Truncate(maxAdmissionHeadBytes + 1); err != nil {
					f.Close()
					t.Fatal(err)
				}
				if err := f.Close(); err != nil {
					t.Fatal(err)
				}
			case "directory":
				if err := os.Mkdir(headPath, 0700); err != nil {
					t.Fatal(err)
				}
			}
			_, err := configurationAdmissionContext(gitdir, "")
			if err == nil {
				t.Fatal("accepted unsafe HEAD")
			}
			if err.Error() != "cannot read Git ownership include branch context" || strings.Contains(err.Error(), "secret") {
				t.Fatalf("unexpected or unredacted error: %v", err)
			}
		})
	}
}

func TestValidateRepositoryFormatDoesNotFollowIncludesOrUnsafeFiles(t *testing.T) {
	t.Parallel()

	t.Run("include-fifo-and-malformed-not-followed", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		outside := t.TempDir()
		fifo := filepath.Join(outside, "trap.fifo")
		if err := syscall.Mkfifo(fifo, 0600); err != nil {
			t.Fatal(err)
		}
		secret := filepath.Join(outside, "secret-outside-file")
		writeFile(t, secret, []byte("[secret-malformed-outside-content\n"))

		configText := "[core]\n\trepositoryformatversion = 1\n" +
			"[include]\n\tpath = " + fifo + "\n" +
			"[include]\n\tpath = " + secret + "\n" +
			"[includeIf \"gitdir:./\"]\n\tpath = " + fifo + "\n" +
			"[extensions]\n\tobjectformat = sha256\n"
		writeFile(t, filepath.Join(paths.CommonDir, "config"), []byte(configText))

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "SHA-256") || strings.Contains(err.Error(), "secret") {
			t.Fatalf("unexpected format rejection: %v", err)
		}
	})

	for _, mode := range []string{"head-symlink", "config-symlink", "config-fifo", "config-oversized", "commondir-symlink", "commondir-fifo", "malformed-config", "valueless-extension"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			repo.Close()

			outside := t.TempDir()
			secretTarget := filepath.Join(outside, "secret-target")
			writeFile(t, secretTarget, []byte("[secret-content\n"))

			headPath := filepath.Join(paths.GitDir, "HEAD")
			configPath := filepath.Join(paths.CommonDir, "config")
			commondirPath := filepath.Join(paths.GitDir, "commondir")

			var want string
			switch mode {
			case "head-symlink":
				validHead := filepath.Join(outside, "secret-head-target")
				writeFile(t, validHead, []byte("ref: refs/heads/secret-branch\n"))
				if err := os.Remove(headPath); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(validHead, headPath); err != nil {
					t.Fatal(err)
				}
				want = "cannot read Git ownership include branch context"
			case "config-symlink":
				if err := os.Remove(configPath); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(secretTarget, configPath); err != nil {
					t.Fatal(err)
				}
				want = "cannot read repository format configuration"
			case "config-fifo":
				if err := os.Remove(configPath); err != nil {
					t.Fatal(err)
				}
				if err := syscall.Mkfifo(configPath, 0600); err != nil {
					t.Fatal(err)
				}
				want = "cannot read repository format configuration"
			case "config-oversized":
				f, err := os.Create(configPath)
				if err != nil {
					t.Fatal(err)
				}
				if err := f.Truncate(maxRepositoryConfigBytes + 1); err != nil {
					f.Close()
					t.Fatal(err)
				}
				if err := f.Close(); err != nil {
					t.Fatal(err)
				}
				want = "cannot read repository format configuration"
			case "commondir-symlink":
				// Point the symlink at a valid commondir payload so native
				// discovery succeeds and validateRepositoryFormat enforces O_NOFOLLOW.
				validCommon := filepath.Join(outside, "secret-commondir")
				writeFile(t, validCommon, []byte(paths.CommonDir+"\n"))
				if err := os.Symlink(validCommon, commondirPath); err != nil {
					t.Fatal(err)
				}
				want = "cannot read repository common directory"
			case "commondir-fifo":
				if err := syscall.Mkfifo(commondirPath, 0600); err != nil {
					t.Fatal(err)
				}
				want = "cannot read repository common directory"
			case "malformed-config":
				writeFile(t, configPath, []byte("[secret-malformed-header"))
				want = "cannot parse repository format configuration"
			case "valueless-extension":
				writeFile(t, configPath, []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat\n"))
				want = "SHA-256"
			}

			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if err == nil || !strings.Contains(err.Error(), want) || strings.Contains(err.Error(), "secret") {
				t.Fatalf("mode %s: got %v, want substring %q without secret leak", mode, err, want)
			}
		})
	}

	for _, mode := range []string{"commondir-oversized", "commondir-empty"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			repo, _ := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			repo.Close()

			commondirPath := filepath.Join(paths.GitDir, "commondir")
			switch mode {
			case "commondir-oversized":
				f, err := os.Create(commondirPath)
				if err != nil {
					t.Fatal(err)
				}
				if err := f.Truncate(maxCommondirBytes + 1); err != nil {
					f.Close()
					t.Fatal(err)
				}
				if err := f.Close(); err != nil {
					t.Fatal(err)
				}
			case "commondir-empty":
				writeFile(t, commondirPath, []byte("   \n"))
			}

			err = validateRepositoryFormat(paths.GitDir, &environmentConfiguration{})
			if err == nil || err.Error() != "cannot read repository common directory" {
				t.Fatalf("mode %s: got %v, want common directory error", mode, err)
			}
		})
	}
}

func TestCommondirEscapeToForeignOwnedDirectoryRejected(t *testing.T) {
	if os.Getenv("TASKTOOL_COMMONDIR_ESCAPE_CHILD") != "1" {
		home := t.TempDir()
		writeCommandInclude(t, filepath.Join(home, ".gitconfig"), "[tasktool]\nfixture = true\n")
		t.Setenv("HOME", home)
		t.Setenv("XDG_CONFIG_HOME", filepath.Join(home, "xdg"))
		t.Setenv("TASKTOOL_COMMONDIR_ESCAPE_CHILD", "1")
		injectConfiguration(t)
		t.Setenv("GIT_CONFIG_PARAMETERS", "")
		command := exec.Command(os.Args[0], "-test.run=^TestCommondirEscapeToForeignOwnedDirectoryRejected$")
		if output, err := command.CombinedOutput(); err != nil {
			t.Fatalf("commondir escape child: %v\n%s", err, output)
		}
		return
	}

	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	globalConfig := filepath.Join(os.Getenv("HOME"), ".gitconfig")

	// Direct check against a real OS foreign-owned directory (/etc) when non-root.
	if os.Geteuid() != 0 {
		if info, err := os.Stat("/etc"); err == nil {
			if stat, ok := info.Sys().(*syscall.Stat_t); ok && int(stat.Uid) != os.Geteuid() {
				for _, viaSymlink := range []bool{false, true} {
					repo, root := fixture(t, false)
					paths, err := repo.Paths()
					if err != nil {
						t.Fatal(err)
					}
					repo.Close()

					// Even allowing root/* in safe.directory must not authorize a
					// commondir escape to /etc (directly or via symlink).
					writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory = "+filepath.Dir(root)+"/*\n")
					cfg, err := prepareEnvironmentConfiguration()
					if err != nil {
						t.Fatal(err)
					}

					target := "/etc\n"
					if viaSymlink {
						link := filepath.Join(paths.GitDir, "escape-link")
						if err := os.Symlink("/etc", link); err != nil {
							cfg.close()
							t.Fatal(err)
						}
						target = "escape-link\n"
					}
					writeFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(target))

					err = validateRepositoryFormat(paths.GitDir, cfg)
					cfg.close()
					if !HasCode(err, errOwnerCode) {
						t.Fatalf("real /etc viaSymlink=%v: expected GIT_EOWNER, got %v", viaSymlink, err)
					}
				}
			}
		}
	}

	// End-to-end Open check where commondir points to a valid Git directory
	// (so native discovery succeeds) that is owned by another user and contains
	// a trap FIFO include in its config.
	for _, viaSymlink := range []bool{false, true} {
		foreignRepo, foreignRoot := fixture(t, false)
		foreignPaths, err := foreignRepo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		foreignRepo.Close()

		fifo := filepath.Join(t.TempDir(), "trap.fifo")
		if err := syscall.Mkfifo(fifo, 0600); err != nil {
			t.Fatal(err)
		}
		writeFile(t, filepath.Join(foreignPaths.CommonDir, "config"), []byte("[include]\n\tpath = "+fifo+"\n"))

		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory = "+filepath.Dir(root)+"/*\n")
		target := foreignPaths.CommonDir + "\n"
		if viaSymlink {
			link := filepath.Join(paths.GitDir, "escape-link")
			if err := os.Symlink(foreignPaths.CommonDir, link); err != nil {
				t.Fatal(err)
			}
			target = link + "\n"
		}
		writeFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(target))

		resolvedForeign, err := filepath.EvalSymlinks(foreignRoot)
		if err != nil {
			t.Fatal(err)
		}
		original := repositoryPathOwnedByCurrentUser
		repositoryPathOwnedByCurrentUser = func(path string) (bool, error) {
			resolved, err := filepath.EvalSymlinks(path)
			if err != nil {
				return false, err
			}
			if resolved == resolvedForeign || strings.HasPrefix(resolved, resolvedForeign+string(filepath.Separator)) {
				return false, nil
			}
			return original(path)
		}
		opened, err := Open(root)
		repositoryPathOwnedByCurrentUser = original
		if opened != nil {
			opened.Close()
		}
		if !HasCode(err, errOwnerCode) {
			t.Fatalf("end-to-end commondir escape viaSymlink=%v: expected GIT_EOWNER, got %v", viaSymlink, err)
		}
	}
}

func TestUnownedRepositoryRejectedBeforeUntrustedReadsAndIncludes(t *testing.T) {
	if os.Getenv("TASKTOOL_UNOWNED_PREOPEN_CHILD") != "1" {
		home := t.TempDir()
		writeCommandInclude(t, filepath.Join(home, ".gitconfig"), "[tasktool]\nfixture = true\n")
		t.Setenv("HOME", home)
		t.Setenv("XDG_CONFIG_HOME", filepath.Join(home, "xdg"))
		t.Setenv("TASKTOOL_UNOWNED_PREOPEN_CHILD", "1")
		injectConfiguration(t)
		t.Setenv("GIT_CONFIG_PARAMETERS", "")
		command := exec.Command(os.Args[0], "-test.run=^TestUnownedRepositoryRejectedBeforeUntrustedReadsAndIncludes$")
		if output, err := command.CombinedOutput(); err != nil {
			t.Fatalf("unowned preopen child: %v\n%s", err, output)
		}
		return
	}

	globalConfig := filepath.Join(os.Getenv("HOME"), ".gitconfig")

	withUnowned := func(t *testing.T, unownedRoot string) {
		t.Helper()
		resolvedUnowned, err := filepath.EvalSymlinks(unownedRoot)
		if err != nil {
			t.Fatal(err)
		}
		original := repositoryPathOwnedByCurrentUser
		repositoryPathOwnedByCurrentUser = func(path string) (bool, error) {
			resolved, err := filepath.EvalSymlinks(path)
			if err != nil {
				return false, err
			}
			if resolved == resolvedUnowned || strings.HasPrefix(resolved, resolvedUnowned+string(filepath.Separator)) {
				return false, nil
			}
			return original(path)
		}
		t.Cleanup(func() { repositoryPathOwnedByCurrentUser = original })
	}

	for _, scenario := range []string{"config-include-fifo", "config-fifo", "head-symlink", "commondir-fifo", "sha256-format"} {
		t.Run(scenario, func(t *testing.T) {
			writeCommandInclude(t, globalConfig, "[tasktool]\nfixture = true\n")
			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			repo.Close()

			outside := t.TempDir()
			fifo := filepath.Join(outside, "trap.fifo")
			if err := syscall.Mkfifo(fifo, 0600); err != nil {
				t.Fatal(err)
			}
			secret := filepath.Join(outside, "secret-outside")
			writeFile(t, secret, []byte("[secret-unowned-leak\n"))

			switch scenario {
			case "config-include-fifo":
				writeFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[include]\n\tpath = "+fifo+"\n[include]\n\tpath = "+secret+"\n"))
			case "config-fifo":
				configPath := filepath.Join(paths.CommonDir, "config")
				if err := os.Remove(configPath); err != nil {
					t.Fatal(err)
				}
				if err := syscall.Mkfifo(configPath, 0600); err != nil {
					t.Fatal(err)
				}
			case "head-symlink":
				validHead := filepath.Join(outside, "secret-head")
				writeFile(t, validHead, []byte("ref: refs/heads/main\n"))
				headPath := filepath.Join(paths.GitDir, "HEAD")
				if err := os.Remove(headPath); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(validHead, headPath); err != nil {
					t.Fatal(err)
				}
			case "commondir-fifo":
				if err := syscall.Mkfifo(filepath.Join(paths.GitDir, "commondir"), 0600); err != nil {
					t.Fatal(err)
				}
			case "sha256-format":
				writeFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"))
			}

			withUnowned(t, root)
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if !HasCode(err, errOwnerCode) || strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), "SHA-256") {
				t.Fatalf("scenario %s: expected GIT_EOWNER before untrusted reads, got %v", scenario, err)
			}
		})
	}

	t.Run("head-fifo-does-not-block", func(t *testing.T) {
		writeCommandInclude(t, globalConfig, "[tasktool]\nfixture = true\n")
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		headPath := filepath.Join(paths.GitDir, "HEAD")
		if err := os.Remove(headPath); err != nil {
			t.Fatal(err)
		}
		if err := syscall.Mkfifo(headPath, 0600); err != nil {
			t.Fatal(err)
		}
		withUnowned(t, root)
		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil {
			t.Fatal("opened repository with FIFO HEAD")
		}
	})

	t.Run("safe-directory-allowance-and-reset", func(t *testing.T) {
		repo, root := fixture(t, false)
		repo.Close()
		other, otherRoot := fixture(t, false)
		other.Close()

		withUnowned(t, filepath.Dir(root))

		// Wildcard allows unowned repository.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory = *\n")
		opened, err := Open(root)
		if err != nil {
			t.Fatalf("wildcard safe.directory rejected: %v", err)
		}
		opened.Close()

		// Empty safe.directory resets prior wildcard.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory = *\n\tdirectory =\n")
		opened, err = Open(root)
		if opened != nil {
			opened.Close()
		}
		if !HasCode(err, errOwnerCode) {
			t.Fatalf("reset safe.directory did not reject: %v", err)
		}

		// Exact workdir path allows only that repository.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory = "+root+"\n")
		opened, err = Open(root)
		if err != nil {
			t.Fatalf("exact safe.directory rejected: %v", err)
		}
		opened.Close()

		withUnowned(t, otherRoot)
		opened, err = Open(otherRoot)
		if opened != nil {
			opened.Close()
		}
		if !HasCode(err, errOwnerCode) {
			t.Fatalf("unrelated unowned repository admitted: %v", err)
		}
	})
}

func TestSafeDirectoryAllowsRules(t *testing.T) {
	t.Parallel()
	str := func(s string) *string { return &s }

	dir := t.TempDir()
	repo := filepath.Join(dir, "repo")
	sibling := filepath.Join(dir, "repo2")
	if err := os.MkdirAll(repo, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(sibling, 0700); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name      string
		values    []*string
		candidate string
		want      bool
	}{
		{"empty-config", nil, repo, false},
		{"valueless", []*string{nil}, repo, false},
		{"wildcard", []*string{str("*")}, repo, true},
		{"wildcard-then-reset", []*string{str("*"), str("")}, repo, false},
		{"reset-then-match", []*string{str("*"), str(""), str(repo)}, repo, true},
		{"exact-trailing-slash", []*string{str(repo + "/")}, repo, true},
		{"prefix-token", []*string{str("%(prefix)" + repo)}, repo, true},
		{"dir-wildcard-match", []*string{str(dir + "/*")}, repo, true},
		{"dir-wildcard-no-sibling-collision", []*string{str(repo + "/*")}, sibling, false},
		{"different-path", []*string{str(sibling)}, repo, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			if got := safeDirectoryAllows(tc.values, tc.candidate); got != tc.want {
				t.Fatalf("safeDirectoryAllows(%s) = %v, want %v", tc.name, got, tc.want)
			}
		})
	}
}
