package git

import (
	"bytes"
	"errors"
	"math"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func validateRepositoryFormat(gitdir string, configuration *environmentConfiguration) error {
	dir := filepath.Clean(gitdir)
	if abs, err := filepath.Abs(dir); err == nil {
		dir = abs
	}
	if resolved, err := evalRepositorySymlinks(dir); err == nil {
		dir = resolved
	}
	_, _, _, err := inspectResolvedRepositoryFormat(dir, nil, configuration, nil)
	return err
}

func withUnownedPathCheck(t *testing.T, unowned func(path string) (bool, error)) {
	t.Helper()
	original := repositoryPathOwnedByCurrentUser
	repositoryPathOwnedByCurrentUser = func(path string) (bool, error) {
		deny, err := unowned(path)
		if err != nil {
			return false, err
		}
		if deny {
			return false, nil
		}
		return original(path)
	}
	t.Cleanup(func() { repositoryPathOwnedByCurrentUser = original })
}

func withUnownedPaths(t *testing.T, roots ...string) {
	t.Helper()
	resolvedRoots := make([]string, len(roots))
	for i, root := range roots {
		resolved, err := filepath.EvalSymlinks(root)
		if err != nil {
			t.Fatal(err)
		}
		resolvedRoots[i] = filepath.Clean(resolved)
	}
	withUnownedPathCheck(t, func(path string) (bool, error) {
		resolved, err := filepath.EvalSymlinks(path)
		if err != nil {
			return false, err
		}
		resolved = filepath.Clean(resolved)
		for _, unowned := range resolvedRoots {
			if resolved == unowned || strings.HasPrefix(resolved, unowned+string(filepath.Separator)) {
				return true, nil
			}
		}
		return false, nil
	})
}

func withUnownedExactPaths(t *testing.T, paths ...string) {
	t.Helper()
	cleaned := make([]string, len(paths))
	for i, path := range paths {
		cleaned[i] = filepath.Clean(path)
	}
	withUnownedPathCheck(t, func(path string) (bool, error) {
		clean := filepath.Clean(path)
		for _, unowned := range cleaned {
			if clean == unowned {
				return true, nil
			}
		}
		return false, nil
	})
}

func TestReadBoundedRegularFileRejectsSymlinkFIFOAndOversized(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "regular")
	testutil.WriteFile(t, regular, []byte("hello"))
	got, info, err := readBoundedRegularFile(regular, 16)
	if err != nil || string(got) != "hello" || info == nil || !info.Mode().IsRegular() {
		t.Fatalf("regular file: %q info=%v err=%v", got, info, err)
	}
	statInfo, err := os.Stat(regular)
	if err != nil {
		t.Fatal(err)
	}
	if !os.SameFile(statInfo, info) {
		t.Fatalf("regular file FileInfo does not match stat")
	}

	if _, _, err := readBoundedRegularFile(filepath.Join(dir, "missing"), 16); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing file: %v", err)
	}

	link := filepath.Join(dir, "link")
	if err := os.Symlink(regular, link); err != nil {
		t.Fatal(err)
	}
	if _, _, err := readBoundedRegularFile(link, 16); err == nil || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("symlink accepted or treated as missing: %v", err)
	}

	dangling := filepath.Join(dir, "dangling")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	if _, _, err := readBoundedRegularFile(dangling, 16); err == nil || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("dangling symlink accepted or treated as missing: %v", err)
	}

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	if _, _, err := readBoundedRegularFile(fifo, 16); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("fifo: %v", err)
	}

	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if _, _, err := readBoundedRegularFile(subdir, 16); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("directory: %v", err)
	}

	oversized := filepath.Join(dir, "oversized")
	testutil.WriteFile(t, oversized, []byte("12345678901234567"))
	if _, _, err := readBoundedRegularFile(oversized, 16); !errors.Is(err, errFileTooLarge) {
		t.Fatalf("oversized: %v", err)
	}
}

type errReader struct {
	data []byte
	err  error
}

func (r *errReader) Read(p []byte) (int, error) {
	n := copy(p, r.data)
	r.data = r.data[n:]
	return n, r.err
}

func TestReadBoundedRegularFilePreallocationAndLimits(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	// Empty file: exact limit (0), generous limit, and negative limit.
	empty := filepath.Join(dir, "empty")
	testutil.WriteFile(t, empty, nil)
	for _, maxBytes := range []int64{0, 16} {
		got, info, err := readBoundedRegularFile(empty, maxBytes)
		if err != nil {
			t.Fatalf("empty (max=%d): %v", maxBytes, err)
		}
		if len(got) != 0 || cap(got) != 1 || info == nil || info.Size() != 0 {
			t.Fatalf("empty (max=%d): len=%d cap=%d info=%v", maxBytes, len(got), cap(got), info)
		}
	}
	if _, _, err := readBoundedRegularFile(empty, -1); !errors.Is(err, errFileTooLarge) {
		t.Fatalf("empty (max=-1) = %v, want errFileTooLarge", err)
	}

	// Files larger than 512 bytes: under limit, exact limit, and over limit.
	for _, tc := range []struct {
		name string
		size int
	}{
		{name: "over-512", size: 513},
		{name: "large-4k", size: 4096},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			content := bytes.Repeat([]byte("0123456789abcdef"), (tc.size/16)+1)[:tc.size]
			path := filepath.Join(dir, tc.name)
			testutil.WriteFile(t, path, content)

			// Under limit: preallocated to size+1.
			got, info, err := readBoundedRegularFile(path, int64(tc.size)+1024)
			if err != nil {
				t.Fatalf("under limit: %v", err)
			}
			if !bytes.Equal(got, content) || cap(got) != tc.size+1 || info.Size() != int64(tc.size) {
				t.Fatalf("under limit: len=%d cap=%d infoSize=%d, want len=%d cap=%d", len(got), cap(got), info.Size(), tc.size, tc.size+1)
			}

			// Exact limit: preallocated to maxBytes+1 and succeeds.
			got, info, err = readBoundedRegularFile(path, int64(tc.size))
			if err != nil {
				t.Fatalf("exact limit: %v", err)
			}
			if !bytes.Equal(got, content) || cap(got) != tc.size+1 || info.Size() != int64(tc.size) {
				t.Fatalf("exact limit: len=%d cap=%d infoSize=%d, want len=%d cap=%d", len(got), cap(got), info.Size(), tc.size, tc.size+1)
			}

			// Over limit by 1 byte: rejected.
			if _, _, err := readBoundedRegularFile(path, int64(tc.size)-1); !errors.Is(err, errFileTooLarge) {
				t.Fatalf("over limit = %v, want errFileTooLarge", err)
			}
		})
	}

	// Concurrent growth after fstat: succeeds up to exact limit, rejects over limit.
	growingExact := filepath.Join(dir, "growing-exact")
	initial := bytes.Repeat([]byte("a"), 128)
	testutil.WriteFile(t, growingExact, initial)
	fExact, staleExact, err := openRegularFile(growingExact)
	if err != nil {
		t.Fatal(err)
	}
	defer fExact.Close()
	grownExact := append(append([]byte(nil), initial...), bytes.Repeat([]byte("b"), 1920)...) // 2048 bytes
	testutil.WriteFile(t, growingExact, grownExact)
	got, err := readBoundedPreallocated(fExact, staleExact.Size(), int64(len(grownExact)))
	if err != nil {
		t.Fatalf("concurrent growth to exact limit: %v", err)
	}
	if !bytes.Equal(got, grownExact) {
		t.Fatalf("concurrent growth to exact limit: got len=%d, want %d", len(got), len(grownExact))
	}

	growingOver := filepath.Join(dir, "growing-over")
	testutil.WriteFile(t, growingOver, initial)
	fOver, staleOver, err := openRegularFile(growingOver)
	if err != nil {
		t.Fatal(err)
	}
	defer fOver.Close()
	grownOver := append(append([]byte(nil), grownExact...), 'c') // 2049 bytes
	testutil.WriteFile(t, growingOver, grownOver)
	if _, err := readBoundedPreallocated(fOver, staleOver.Size(), int64(len(grownExact))); !errors.Is(err, errFileTooLarge) {
		t.Fatalf("concurrent growth over limit = %v, want errFileTooLarge", err)
	}

	// Capacity clamping and overflow edge cases in readBoundedPreallocated.
	for _, tc := range []struct {
		name     string
		content  []byte
		sizeHint int64
		maxBytes int64
		wantCap  int
		wantErr  error
	}{
		{name: "empty-zero-limit", content: nil, sizeHint: 0, maxBytes: 0, wantCap: 1},
		{name: "grew-past-zero-limit", content: []byte("x"), sizeHint: 0, maxBytes: 0, wantErr: errFileTooLarge},
		{name: "hint-clamped-to-max", content: bytes.Repeat([]byte("k"), 64), sizeHint: 10000, maxBytes: 64, wantCap: 65},
		{name: "negative-hint-clamped-to-max", content: []byte("0123456789"), sizeHint: -1, maxBytes: 16, wantCap: 17},
		{name: "negative-hint-large-max", content: []byte("0123456789"), sizeHint: -1, maxBytes: 4096, wantCap: 512},
		{name: "max-int-hint-max-int64-limit", content: []byte("overflow-guard"), sizeHint: math.MaxInt, maxBytes: math.MaxInt64, wantCap: 512},
		{name: "max-int-hint-small-limit", content: []byte("overflow-guard"), sizeHint: math.MaxInt, maxBytes: 16, wantCap: 17},
		{name: "negative-limit", content: nil, sizeHint: 0, maxBytes: -1, wantErr: errFileTooLarge},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := readBoundedPreallocated(bytes.NewReader(tc.content), tc.sizeHint, tc.maxBytes)
			if tc.wantErr != nil {
				if !errors.Is(err, tc.wantErr) {
					t.Fatalf("readBoundedPreallocated(%s) = %v, want %v", tc.name, err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("readBoundedPreallocated(%s): %v", tc.name, err)
			}
			if !bytes.Equal(got, tc.content) {
				t.Fatalf("readBoundedPreallocated(%s): got %d bytes, want %d bytes", tc.name, len(got), len(tc.content))
			}
			if tc.wantCap > 0 && cap(got) != tc.wantCap {
				t.Fatalf("readBoundedPreallocated(%s): cap=%d, want %d", tc.name, cap(got), tc.wantCap)
			}
		})
	}

	readErr := errors.New("synthetic read error")
	if _, err := readBoundedPreallocated(&errReader{data: []byte("partial"), err: readErr}, 16, 16); !errors.Is(err, readErr) {
		t.Fatalf("readBoundedPreallocated(error) = %v, want %v", err, readErr)
	}
}

func TestReadConfigurationFilePreallocationAndLimits(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	for _, tc := range []struct {
		name string
		size int
	}{
		{name: "empty", size: 0},
		{name: "small", size: 32},
		{name: "over-512", size: 1024},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			content := bytes.Repeat([]byte("#"), tc.size)
			path := filepath.Join(dir, tc.name+".cfg")
			testutil.WriteFile(t, path, content)
			f, info, err := openConfigurationFile(path, true)
			if err != nil {
				t.Fatal(err)
			}
			defer f.Close()
			got, err := readConfigurationFile(f, info)
			if err != nil {
				t.Fatalf("readConfigurationFile(%s): %v", tc.name, err)
			}
			if !bytes.Equal(got, content) || cap(got) != tc.size+1 {
				t.Fatalf("readConfigurationFile(%s): len=%d cap=%d, want len=%d cap=%d", tc.name, len(got), cap(got), tc.size, tc.size+1)
			}
		})
	}

	// Non-regular FileInfo is rejected.
	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	dirFile, err := os.Open(subdir)
	if err != nil {
		t.Fatal(err)
	}
	defer dirFile.Close()
	dirInfo, err := dirFile.Stat()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := readConfigurationFile(dirFile, dirInfo); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("readConfigurationFile(dir) = %v, want errNotRegularFile", err)
	}

	// Exact maxRepositoryConfigBytes succeeds; +1 byte is rejected before reading.
	exactPath := filepath.Join(dir, "exact.cfg")
	exactFile, err := os.Create(exactPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := exactFile.Truncate(maxRepositoryConfigBytes); err != nil {
		exactFile.Close()
		t.Fatal(err)
	}
	if err := exactFile.Close(); err != nil {
		t.Fatal(err)
	}
	fExact, exactInfo, err := openConfigurationFile(exactPath, true)
	if err != nil {
		t.Fatal(err)
	}
	defer fExact.Close()
	gotExact, err := readConfigurationFile(fExact, exactInfo)
	if err != nil {
		t.Fatalf("readConfigurationFile(exact max): %v", err)
	}
	if len(gotExact) != maxRepositoryConfigBytes || cap(gotExact) != maxRepositoryConfigBytes+1 {
		t.Fatalf("readConfigurationFile(exact max): len=%d cap=%d, want %d/%d", len(gotExact), cap(gotExact), maxRepositoryConfigBytes, maxRepositoryConfigBytes+1)
	}

	overPath := filepath.Join(dir, "over.cfg")
	overFile, err := os.Create(overPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := overFile.Truncate(maxRepositoryConfigBytes + 1); err != nil {
		overFile.Close()
		t.Fatal(err)
	}
	if err := overFile.Close(); err != nil {
		t.Fatal(err)
	}
	fOver, overInfo, err := openConfigurationFile(overPath, true)
	if err != nil {
		t.Fatal(err)
	}
	defer fOver.Close()
	if _, err := readConfigurationFile(fOver, overInfo); !errors.Is(err, errFileTooLarge) {
		t.Fatalf("readConfigurationFile(over max) = %v, want errFileTooLarge", err)
	}

	// Concurrent growth after fstat: within max succeeds, past max fails with errFileTooLarge.
	growingPath := filepath.Join(dir, "growing.cfg")
	initial := bytes.Repeat([]byte("a"), 128)
	testutil.WriteFile(t, growingPath, initial)
	fGrow, staleGrow, err := openConfigurationFile(growingPath, true)
	if err != nil {
		t.Fatal(err)
	}
	defer fGrow.Close()
	grown := append(append([]byte(nil), initial...), bytes.Repeat([]byte("b"), 4096)...)
	testutil.WriteFile(t, growingPath, grown)
	gotGrown, err := readConfigurationFile(fGrow, staleGrow)
	if err != nil {
		t.Fatalf("readConfigurationFile(concurrent growth within limit): %v", err)
	}
	if !bytes.Equal(gotGrown, grown) {
		t.Fatalf("readConfigurationFile(concurrent growth within limit): len=%d, want %d", len(gotGrown), len(grown))
	}

	growingOverPath := filepath.Join(dir, "growing-over.cfg")
	testutil.WriteFile(t, growingOverPath, initial)
	fGrowOver, staleGrowOver, err := openConfigurationFile(growingOverPath, true)
	if err != nil {
		t.Fatal(err)
	}
	defer fGrowOver.Close()
	if err := os.Truncate(growingOverPath, maxRepositoryConfigBytes+1); err != nil {
		t.Fatal(err)
	}
	if _, err := readConfigurationFile(fGrowOver, staleGrowOver); !errors.Is(err, errFileTooLarge) {
		t.Fatalf("readConfigurationFile(concurrent growth over limit) = %v, want errFileTooLarge", err)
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
				testutil.WriteFile(t, target, []byte("ref: refs/heads/secret-branch\n"))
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
		testutil.WriteFile(t, secret, []byte("[secret-malformed-outside-content\n"))

		configText := "[core]\n\trepositoryformatversion = 1\n" +
			"[include]\n\tpath = " + fifo + "\n" +
			"[include]\n\tpath = " + secret + "\n" +
			"[includeIf \"gitdir:./\"]\n\tpath = " + fifo + "\n" +
			"[extensions]\n\tobjectformat = sha256\n"
		testutil.WriteFile(t, filepath.Join(paths.CommonDir, "config"), []byte(configText))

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
			testutil.WriteFile(t, secretTarget, []byte("[secret-content\n"))

			headPath := filepath.Join(paths.GitDir, "HEAD")
			configPath := filepath.Join(paths.CommonDir, "config")
			commondirPath := filepath.Join(paths.GitDir, "commondir")

			var want string
			switch mode {
			case "head-symlink":
				validHead := filepath.Join(outside, "secret-head-target")
				testutil.WriteFile(t, validHead, []byte("ref: refs/heads/secret-branch\n"))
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
				// discovery succeeds and the format check enforces O_NOFOLLOW.
				validCommon := filepath.Join(outside, "secret-commondir")
				testutil.WriteFile(t, validCommon, []byte(paths.CommonDir+"\n"))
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
				testutil.WriteFile(t, configPath, []byte("[secret-malformed-header"))
				want = "cannot parse repository format configuration"
			case "valueless-extension":
				testutil.WriteFile(t, configPath, []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat\n"))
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
				testutil.WriteFile(t, commondirPath, []byte("   \n"))
			}

			err = validateRepositoryFormat(paths.GitDir, &environmentConfiguration{})
			if err == nil || err.Error() != "cannot read repository common directory" {
				t.Fatalf("mode %s: got %v, want common directory error", mode, err)
			}
		})
	}
}

func TestCommondirEscapeToForeignOwnedDirectoryRejected(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		"xdg/git/config": "[safe]\n\tdirectory = *\n",
		".gitconfig":     "[safe]\n\tdirectory =\n[tasktool]\nfixture = true\n",
	}) {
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
					writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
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
					testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(target))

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
	for _, tc := range []struct {
		name       string
		viaSymlink bool
	}{{"direct", false}, {"symlink", true}} {
		t.Run("commondir-escape-"+tc.name, func(t *testing.T) {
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
			testutil.WriteFile(t, filepath.Join(foreignPaths.CommonDir, "config"), []byte("[include]\n\tpath = "+fifo+"\n"))

			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			repo.Close()

			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
			target := foreignPaths.CommonDir + "\n"
			if tc.viaSymlink {
				link := filepath.Join(paths.GitDir, "escape-link")
				if err := os.Symlink(foreignPaths.CommonDir, link); err != nil {
					t.Fatal(err)
				}
				target = link + "\n"
			}
			testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(target))

			withUnownedPaths(t, foreignRoot)
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if !HasCode(err, errOwnerCode) {
				t.Fatalf("end-to-end commondir escape viaSymlink=%v: expected GIT_EOWNER, got %v", tc.viaSymlink, err)
			}
		})
	}

	// Non-ASCII whitespace (e.g. U+00A0, U+3000) is preserved by libgit2's
	// git_str_rtrim when reading <gitdir>/commondir. Preflight must not strip
	// it onto a benign decoy path.
	for _, tc := range []struct {
		name      string
		entryName string
		payload   string
	}{
		{"nbsp-trailing", "safe\u00a0", "./safe\u00a0\n"},
		{"ideographic-space-trailing", "safe\u3000", "./safe\u3000\n"},
	} {
		t.Run("commondir-whitespace-foreign-"+tc.name, func(t *testing.T) {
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
			testutil.WriteFile(t, filepath.Join(foreignPaths.CommonDir, "config"), []byte("[include]\n\tpath = "+fifo+"\n"))

			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			repo.Close()

			decoy := filepath.Join(paths.GitDir, "safe")
			if err := os.MkdirAll(decoy, 0700); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(decoy, "config"), []byte("[core]\n\trepositoryformatversion = 0\n"))

			link := filepath.Join(paths.GitDir, tc.entryName)
			if err := os.Symlink(foreignPaths.CommonDir, link); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(tc.payload))

			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
			withUnownedPaths(t, foreignRoot)
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if !HasCode(err, errOwnerCode) {
				t.Fatalf("commondir whitespace escape (%s): expected GIT_EOWNER, got %v", tc.name, err)
			}
		})
	}

	t.Run("commondir-leading-ascii-space-not-trimmed-onto-decoy", func(t *testing.T) {
		foreignRepo, foreignRoot := fixture(t, false)
		foreignPaths, err := foreignRepo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		foreignRepo.Close()

		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		decoy := filepath.Join(paths.GitDir, "safe")
		if err := os.MkdirAll(decoy, 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(decoy, "config"), []byte("[core]\n\trepositoryformatversion = 0\n"))

		link := filepath.Join(paths.GitDir, " safe")
		if err := os.Symlink(foreignPaths.CommonDir, link); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(" safe\n"))

		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
		cfg, err := prepareEnvironmentConfiguration()
		if err != nil {
			t.Fatal(err)
		}
		defer cfg.close()

		withUnownedPaths(t, foreignRoot)
		if err := validateRepositoryFormat(paths.GitDir, cfg); !HasCode(err, errOwnerCode) {
			t.Fatalf("leading ASCII space in commondir: expected GIT_EOWNER, got %v", err)
		}
	})

	t.Run("commondir-nbsp-invalid-target-with-decoy", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		decoy := filepath.Join(paths.GitDir, "safe")
		if err := os.MkdirAll(decoy, 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(decoy, "config"), []byte("[core]\n\trepositoryformatversion = 0\n"))
		testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte("./safe\u00a0\n"))

		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
		cfg, err := prepareEnvironmentConfiguration()
		if err != nil {
			t.Fatal(err)
		}
		err = validateRepositoryFormat(paths.GitDir, cfg)
		cfg.close()
		if err == nil || err.Error() != "cannot validate repository common directory ownership" {
			t.Fatalf("validateRepositoryFormat NBSP missing target with decoy: got %v, want common directory ownership error", err)
		}

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil {
			t.Fatal("Open with NBSP missing commondir target unexpectedly succeeded")
		}
	})

	t.Run("commondir-nbsp-sha256-target-with-decoy", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		decoy := filepath.Join(paths.GitDir, "safe")
		if err := os.MkdirAll(decoy, 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(decoy, "config"), []byte("[core]\n\trepositoryformatversion = 0\n"))

		realTarget := filepath.Join(paths.GitDir, "safe\u00a0")
		targetRepo, err := Init(realTarget, "", true)
		if err != nil {
			t.Fatal(err)
		}
		targetRepo.Close()
		testutil.WriteFile(t, filepath.Join(realTarget, "config"), []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"))
		testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte("./safe\u00a0\n"))

		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "unsupported repository SHA-256 object format") {
			t.Fatalf("commondir NBSP sha256 target with decoy: got (%v, %v), want SHA-256 format rejection", opened, err)
		}
	})

	t.Run("commondir-nbsp-owned-target-with-trailing-ascii-whitespace", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		targetDir := filepath.Join(paths.GitDir, "safe\u00a0")
		commonRepo, err := Init(targetDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		commonRepo.Close()

		testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte("./safe\u00a0 \t\r\n\v\f"))
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+filepath.Dir(root)+"/*\n")
		opened, err := Open(root)
		if err != nil {
			t.Fatalf("valid owned NBSP commondir with trailing ASCII whitespace rejected: %v", err)
		}
		defer opened.Close()

		openedPaths, err := opened.Paths()
		if err != nil {
			t.Fatal(err)
		}
		wantCommon, err := filepath.EvalSymlinks(targetDir)
		if err != nil {
			t.Fatal(err)
		}
		gotCommon, err := filepath.EvalSymlinks(openedPaths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		if filepath.Clean(gotCommon) != filepath.Clean(wantCommon) {
			t.Fatalf("opened CommonDir = %q, want %q", gotCommon, wantCommon)
		}
	})
}

func TestGitfileOwnershipValidatedIndependently(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		"xdg/git/config": "[safe]\n\tdirectory = *\n",
		".gitconfig":     "[safe]\n\tdirectory =\n[tasktool]\nfixture = true\n",
	}) {
		return
	}

	globalConfig := filepath.Join(os.Getenv("HOME"), ".gitconfig")

	hasSharedParse := func(path string) bool {
		cleaned := filepath.Clean(path)
		resolved := cleaned
		if target, err := filepath.EvalSymlinks(path); err == nil {
			resolved = filepath.Clean(target)
		}
		sharedConfigurationParses.mu.Lock()
		defer sharedConfigurationParses.mu.Unlock()
		_, rawHit := sharedConfigurationParses.entries[cleaned]
		_, resolvedHit := sharedConfigurationParses.entries[resolved]
		return rawHit || resolvedHit
	}

	t.Run("allowed-workdir-cannot-authorize-foreign-gitdir", func(t *testing.T) {
		for _, mode := range []string{"separate-gitdir", "dotgit-gitdir", "gitfile-via-symlink", "dotgit-symlink"} {
			t.Run(mode, func(t *testing.T) {
				for _, workdirUnowned := range []bool{false, true} {
					sharedBase := t.TempDir()
					workdir := filepath.Join(sharedBase, "repo")
					if err := os.MkdirAll(workdir, 0700); err != nil {
						t.Fatal(err)
					}

					var foreignUnownedRoot, foreignGitDir, explicitGitDirSafeEntry string
					switch mode {
					case "dotgit-gitdir":
						foreignRepo, foreignRoot := fixture(t, false)
						foreignPaths, err := foreignRepo.Paths()
						if err != nil {
							t.Fatal(err)
						}
						foreignRepo.Close()
						foreignUnownedRoot = foreignRoot
						foreignGitDir = foreignPaths.GitDir
						explicitGitDirSafeEntry = foreignRoot
						testutil.WriteFile(t, filepath.Join(workdir, ".git"), []byte("gitdir: "+foreignGitDir+"\n"))
					case "separate-gitdir", "gitfile-via-symlink", "dotgit-symlink":
						foreignBase := t.TempDir()
						foreignGitDir = filepath.Join(foreignBase, "evil-gitdir")
						foreignRepo, err := Init(foreignGitDir, "", true)
						if err != nil {
							t.Fatal(err)
						}
						foreignRepo.Close()
						foreignUnownedRoot = foreignBase
						explicitGitDirSafeEntry = foreignGitDir
						switch mode {
						case "separate-gitdir":
							testutil.WriteFile(t, filepath.Join(workdir, ".git"), []byte("gitdir: "+foreignGitDir+"\n"))
						case "gitfile-via-symlink":
							link := filepath.Join(workdir, "escape-link")
							if err := os.Symlink(foreignGitDir, link); err != nil {
								t.Fatal(err)
							}
							testutil.WriteFile(t, filepath.Join(workdir, ".git"), []byte("gitdir: escape-link\n"))
						case "dotgit-symlink":
							if err := os.Symlink(foreignGitDir, filepath.Join(workdir, ".git")); err != nil {
								t.Fatal(err)
							}
						}
					}

					configPath := filepath.Join(foreignGitDir, "config")
					originalConfig, err := os.ReadFile(configPath)
					if err != nil {
						t.Fatal(err)
					}
					// Use an unseen unsupported-format config so any premature read
					// either changes the error away from GIT_EOWNER or warms the shared cache.
					testutil.WriteFile(t, configPath, []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"))

					unownedRoots := []string{foreignUnownedRoot}
					if workdirUnowned {
						unownedRoots = append(unownedRoots, workdir)
					}
					withUnownedPaths(t, unownedRoots...)

					for _, safeEntry := range []string{workdir, sharedBase + "/*"} {
						writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+safeEntry+"\n")
						sharedConfigurationParses.clear()
						opened, err := Open(workdir)
						if opened != nil {
							opened.Close()
						}
						if !HasCode(err, errOwnerCode) || strings.Contains(err.Error(), "SHA-256") {
							t.Fatalf("mode=%s workdirUnowned=%v safe=%q: expected GIT_EOWNER before foreign reads, got %v", mode, workdirUnowned, safeEntry, err)
						}
						if hasSharedParse(configPath) {
							t.Fatalf("mode=%s workdirUnowned=%v safe=%q: rejected foreign gitdir config entered shared parse cache", mode, workdirUnowned, safeEntry)
						}
					}

					// Explicitly permitting the foreign gitdir (or its parent when named .git) allows Open.
					testutil.WriteFile(t, configPath, originalConfig)
					writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+workdir+"\n\tdirectory = "+explicitGitDirSafeEntry+"\n")
					sharedConfigurationParses.clear()
					opened, err := Open(workdir)
					if err != nil {
						t.Fatalf("mode=%s workdirUnowned=%v: explicit gitdir safe.directory rejected: %v", mode, workdirUnowned, err)
					}
					opened.Close()
					if !hasSharedParse(configPath) {
						t.Fatalf("mode=%s workdirUnowned=%v: expected admitted gitdir config to populate shared parse cache", mode, workdirUnowned)
					}
				}
			})
		}
	})

	t.Run("allowed-gitdir-cannot-authorize-unowned-workdir", func(t *testing.T) {
		for _, mode := range []string{"owned-gitdir", "safe-separate-gitdir", "safe-dotgit-gitdir"} {
			t.Run(mode, func(t *testing.T) {
				foreignBase := t.TempDir()
				foreignWorkdir := filepath.Join(foreignBase, "workdir")
				if err := os.MkdirAll(foreignWorkdir, 0700); err != nil {
					t.Fatal(err)
				}

				var gitDir, safeGitDirEntry, safeGitDirWildcard string
				unownedRoots := []string{foreignBase}
				switch mode {
				case "owned-gitdir":
					ownedBase := t.TempDir()
					gitDir = filepath.Join(ownedBase, "gitdir")
					repo, err := Init(gitDir, foreignWorkdir, false)
					if err != nil {
						t.Fatal(err)
					}
					repo.Close()
					safeGitDirEntry = gitDir
					safeGitDirWildcard = ownedBase + "/*"
				case "safe-separate-gitdir":
					gitDirBase := t.TempDir()
					gitDir = filepath.Join(gitDirBase, "gitdir")
					repo, err := Init(gitDir, foreignWorkdir, false)
					if err != nil {
						t.Fatal(err)
					}
					repo.Close()
					unownedRoots = append(unownedRoots, gitDirBase)
					safeGitDirEntry = gitDir
					safeGitDirWildcard = gitDirBase + "/*"
				case "safe-dotgit-gitdir":
					repo, repoRoot := fixture(t, false)
					paths, err := repo.Paths()
					if err != nil {
						t.Fatal(err)
					}
					repo.Close()
					gitDir = paths.GitDir
					testutil.WriteFile(t, filepath.Join(foreignWorkdir, ".git"), []byte("gitdir: "+gitDir+"\n"))
					unownedRoots = append(unownedRoots, repoRoot)
					safeGitDirEntry = repoRoot
					safeGitDirWildcard = filepath.Dir(repoRoot) + "/*"
				}

				configPath := filepath.Join(gitDir, "config")
				originalConfig, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, configPath, append(append([]byte{}, originalConfig...), []byte("\n[tasktool]\n\tprobe = untouched\n")...))

				withUnownedPaths(t, unownedRoots...)

				for _, safeEntry := range []string{safeGitDirEntry, safeGitDirWildcard} {
					writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+safeEntry+"\n")
					sharedConfigurationParses.clear()
					opened, err := Open(foreignWorkdir)
					if opened != nil {
						opened.Close()
					}
					if !HasCode(err, errOwnerCode) {
						t.Fatalf("mode=%s safe=%q: expected GIT_EOWNER for unowned workdir, got %v", mode, safeEntry, err)
					}
					if hasSharedParse(configPath) {
						t.Fatalf("mode=%s safe=%q: rejected unowned workdir gitdir config entered shared parse cache", mode, safeEntry)
					}
				}

				// Explicitly permitting the unowned workdir as well allows Open.
				writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+safeGitDirEntry+"\n\tdirectory = "+foreignWorkdir+"\n")
				sharedConfigurationParses.clear()
				opened, err := Open(foreignWorkdir)
				if err != nil {
					t.Fatalf("mode=%s: explicit workdir+gitdir safe.directory rejected: %v", mode, err)
				}
				opened.Close()
				if !hasSharedParse(configPath) {
					t.Fatalf("mode=%s: expected admitted gitdir config to populate shared parse cache", mode)
				}
			})
		}
	})

	t.Run("embedded-dotgit-authorized-by-workdir-not-vice-versa", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		t.Run("both-unowned", func(t *testing.T) {
			withUnownedPaths(t, root)

			// Allowing only .git must not authorize an unowned workdir.
			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+paths.GitDir+"\n")
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if !HasCode(err, errOwnerCode) {
				t.Fatalf("safe.directory=.git admitted unowned workdir: %v", err)
			}

			// Allowing the workdir authorizes its standard embedded .git directory.
			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+root+"\n")
			opened, err = Open(root)
			if err != nil {
				t.Fatalf("safe.directory=workdir rejected embedded .git: %v", err)
			}
			opened.Close()
		})

		t.Run("owned-workdir-unowned-embedded-dotgit", func(t *testing.T) {
			withUnownedPaths(t, paths.GitDir)

			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n")
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if !HasCode(err, errOwnerCode) {
				t.Fatalf("unowned embedded .git admitted without safe.directory: %v", err)
			}

			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+root+"\n")
			opened, err = Open(root)
			if err != nil {
				t.Fatalf("safe.directory=workdir rejected unowned embedded .git: %v", err)
			}
			opened.Close()
		})
	})
}

func TestUnownedRepositoryRejectedBeforeUntrustedReadsAndIncludes(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		"xdg/git/config": "[safe]\n\tdirectory = *\n",
		".gitconfig":     "[safe]\n\tdirectory =\n[tasktool]\nfixture = true\n",
	}) {
		return
	}

	globalConfig := filepath.Join(os.Getenv("HOME"), ".gitconfig")

	for _, scenario := range []string{"config-include-fifo", "config-fifo", "head-symlink", "commondir-fifo", "sha256-format"} {
		t.Run(scenario, func(t *testing.T) {
			writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n[tasktool]\nfixture = true\n")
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
			testutil.WriteFile(t, secret, []byte("[secret-unowned-leak\n"))

			switch scenario {
			case "config-include-fifo":
				testutil.WriteFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[include]\n\tpath = "+fifo+"\n[include]\n\tpath = "+secret+"\n"))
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
				testutil.WriteFile(t, validHead, []byte("ref: refs/heads/main\n"))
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
				testutil.WriteFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"))
			}

			withUnownedPaths(t, root)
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
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n[tasktool]\nfixture = true\n")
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
		withUnownedPaths(t, root)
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

		withUnownedPaths(t, filepath.Dir(root))

		// Inherited lower-precedence wildcard allows unowned repository until reset.
		writeCommandInclude(t, globalConfig, "[tasktool]\nfixture = true\n")
		opened, err := Open(root)
		if err != nil {
			t.Fatalf("inherited wildcard safe.directory rejected: %v", err)
		}
		opened.Close()

		// Empty safe.directory in global config overrides an earlier wildcard from a lower-precedence file.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n")
		opened, err = Open(root)
		if opened != nil {
			opened.Close()
		}
		if !HasCode(err, errOwnerCode) {
			t.Fatalf("global reset of earlier wildcard did not reject: %v", err)
		}

		// Wildcard allows unowned repository.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = *\n")
		opened, err = Open(root)
		if err != nil {
			t.Fatalf("wildcard safe.directory rejected: %v", err)
		}
		opened.Close()

		// Empty safe.directory resets prior wildcard.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = *\n\tdirectory =\n")
		opened, err = Open(root)
		if opened != nil {
			opened.Close()
		}
		if !HasCode(err, errOwnerCode) {
			t.Fatalf("reset safe.directory did not reject: %v", err)
		}

		// Exact workdir path allows only that repository.
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+root+"\n")
		opened, err = Open(root)
		if err != nil {
			t.Fatalf("exact safe.directory rejected: %v", err)
		}
		opened.Close()

		withUnownedPaths(t, otherRoot)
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

func TestValidateRepositoryFormatUsesParseCache(t *testing.T) {
	injectConfiguration(t)
	t.Setenv("GIT_CONFIG_PARAMETERS", "")

	repo, root := fixture(t, false)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	repo.Close()

	configPath := filepath.Join(paths.CommonDir, "config")
	baseData, err := os.ReadFile(configPath)
	if err != nil {
		t.Fatal(err)
	}
	initialConfig := string(baseData) + "\n[tasktool]\n\tformatcache = initial\n"
	testutil.WriteFile(t, configPath, []byte(initialConfig))

	// First open after an unseen config parses .git/config once in
	// inspectResolvedRepositoryFormat and reuses that entry in effectiveRecords.
	sharedBefore := parseCacheCount(&sharedConfigurationParses)
	first, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	if got := parseCacheCount(&first.configuration.parsedFiles); got != 1 {
		first.Close()
		t.Fatalf("first open handle parse count = %d, want 1", got)
	}
	if got := parseCacheCount(&sharedConfigurationParses) - sharedBefore; got != 1 {
		first.Close()
		t.Fatalf("first open shared parse delta = %d, want 1", got)
	}
	if got, err := first.Config("tasktool.formatcache"); err != nil || got != "initial" {
		first.Close()
		t.Fatalf("tasktool.formatcache = %q, %v", got, err)
	}
	if got := parseCacheCount(&first.configuration.parsedFiles); got != 1 {
		first.Close()
		t.Fatalf("Config after first open triggered extra parse: %d", got)
	}
	first.Close()

	// Pre-create a linked commondir (pointing through a symlink) to confirm
	// commondir resolution hits the same cached config entry.
	linkedGitDir := filepath.Join(t.TempDir(), "linked-gitdir")
	if err := os.Mkdir(linkedGitDir, 0700); err != nil {
		t.Fatal(err)
	}
	commonLink := filepath.Join(linkedGitDir, "common-link")
	if err := os.Symlink(paths.CommonDir, commonLink); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(linkedGitDir, "commondir"), []byte("common-link\n"))

	// Repeated Open, OpenCheckout, and validateRepositoryFormat calls must hit
	// the shared parse cache without creating temporary parser inputs.
	nonexistentTmp := filepath.Join(t.TempDir(), "nonexistent")
	t.Run("repeated-open-and-open-checkout-hit-shared-cache", func(t *testing.T) {
		t.Setenv("TMPDIR", nonexistentTmp)

		opened, err := Open(root)
		if err != nil {
			t.Fatalf("warm Open failed without TMPDIR: %v", err)
		}
		if got := parseCacheCount(&opened.configuration.parsedFiles); got != 0 {
			opened.Close()
			t.Fatalf("warm Open parse count = %d, want 0", got)
		}
		if got, err := opened.Config("tasktool.formatcache"); err != nil || got != "initial" {
			opened.Close()
			t.Fatalf("warm Open config = %q, %v", got, err)
		}
		opened.Close()

		checkedOut, summary, err := OpenCheckout(root)
		if err != nil {
			t.Fatalf("warm OpenCheckout failed without TMPDIR: %v", err)
		}
		if summary.Paths.CommonDir != paths.CommonDir {
			checkedOut.Close()
			t.Fatalf("OpenCheckout CommonDir = %q, want %q", summary.Paths.CommonDir, paths.CommonDir)
		}
		if got := parseCacheCount(&checkedOut.configuration.parsedFiles); got != 0 {
			checkedOut.Close()
			t.Fatalf("warm OpenCheckout parse count = %d, want 0", got)
		}
		if got, err := checkedOut.Config("tasktool.formatcache"); err != nil || got != "initial" {
			checkedOut.Close()
			t.Fatalf("warm OpenCheckout config = %q, %v", got, err)
		}
		checkedOut.Close()

		cfg := &environmentConfiguration{parsedFiles: configurationParseCache{shared: &sharedConfigurationParses}}
		defer cfg.close()
		if err := validateRepositoryFormat(linkedGitDir, cfg); err != nil {
			t.Fatalf("warm symlinked commondir validateRepositoryFormat failed: %v", err)
		}
		if got := parseCacheCount(&cfg.parsedFiles); got != 0 {
			t.Fatalf("warm symlinked commondir parse count = %d, want 0", got)
		}
	})

	// Same-size, same-mtime content change invalidates the cache and parses once.
	info, err := os.Stat(configPath)
	if err != nil {
		t.Fatal(err)
	}
	updatedConfig := strings.Replace(initialConfig, "formatcache = initial", "formatcache = updated", 1)
	if len(updatedConfig) != len(initialConfig) {
		t.Fatal("test setup expected equal-length content replacement")
	}
	testutil.WriteFile(t, configPath, []byte(updatedConfig))
	if err := os.Chtimes(configPath, info.ModTime(), info.ModTime()); err != nil {
		t.Fatal(err)
	}
	afterEdit, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	if got := parseCacheCount(&afterEdit.configuration.parsedFiles); got != 1 {
		afterEdit.Close()
		t.Fatalf("same-size same-mtime edit parse count = %d, want 1", got)
	}
	if got, err := afterEdit.Config("tasktool.formatcache"); err != nil || got != "updated" {
		afterEdit.Close()
		t.Fatalf("same-size same-mtime edit value = %q, %v", got, err)
	}
	afterEdit.Close()

	// Same-bytes, same-mtime inode replacement invalidates the cache and parses once.
	info, err = os.Stat(configPath)
	if err != nil {
		t.Fatal(err)
	}
	replacement := filepath.Join(paths.CommonDir, "config.replacement")
	testutil.WriteFile(t, replacement, []byte(updatedConfig))
	if err := os.Chtimes(replacement, info.ModTime(), info.ModTime()); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, configPath); err != nil {
		t.Fatal(err)
	}
	afterRename, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	if got := parseCacheCount(&afterRename.configuration.parsedFiles); got != 1 {
		afterRename.Close()
		t.Fatalf("inode replacement parse count = %d, want 1", got)
	}
	afterRename.Close()

	t.Run("re-warmed-after-inode-replacement", func(t *testing.T) {
		t.Setenv("TMPDIR", nonexistentTmp)
		reopened, _, err := OpenCheckout(root)
		if err != nil {
			t.Fatalf("OpenCheckout after inode replacement failed without TMPDIR: %v", err)
		}
		if got := parseCacheCount(&reopened.configuration.parsedFiles); got != 0 {
			reopened.Close()
			t.Fatalf("re-warmed OpenCheckout parse count = %d, want 0", got)
		}
		reopened.Close()
	})

	// Same-size, same-mtime switch to an unsupported format extension is caught
	// immediately by inspectResolvedRepositoryFormat rather than serving stale cache.
	sha1Config := "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha1  \n"
	sha256Config := "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"
	if len(sha1Config) != len(sha256Config) {
		t.Fatal("test setup expected equal-length format configs")
	}
	testutil.WriteFile(t, configPath, []byte(sha1Config))
	warmSha1, err := Open(root)
	if err != nil {
		t.Fatalf("valid sha1 format rejected: %v", err)
	}
	warmSha1.Close()
	info, err = os.Stat(configPath)
	if err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, configPath, []byte(sha256Config))
	if err := os.Chtimes(configPath, info.ModTime(), info.ModTime()); err != nil {
		t.Fatal(err)
	}
	if rejected, err := Open(root); err == nil || !strings.Contains(err.Error(), "SHA-256") {
		if rejected != nil {
			rejected.Close()
		}
		t.Fatalf("same-size same-mtime sha256 switch was not rejected: %v", err)
	}

	// Replacing a cached config with a symlink still enforces regular-file safety.
	outsideTarget := filepath.Join(t.TempDir(), "outside-config")
	testutil.WriteFile(t, outsideTarget, []byte(sha1Config))
	if err := os.Remove(configPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outsideTarget, configPath); err != nil {
		t.Fatal(err)
	}
	if rejected, err := Open(root); err == nil || !strings.Contains(err.Error(), "cannot read repository format configuration") {
		if rejected != nil {
			rejected.Close()
		}
		t.Fatalf("symlink config after cache warm was not rejected: %v", err)
	}
}

func writeOversizedSparseFile(t *testing.T, path string, size int64) {
	t.Helper()
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := f.Truncate(size); err != nil {
		f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestValidateRepositoryFormatPreflightsUnsafeIncludesAndWorktreeConfig(t *testing.T) {
	t.Parallel()

	t.Run("local-includes", func(t *testing.T) {
		t.Parallel()
		for _, mode := range []string{
			"include-fifo",
			"include-dev-zero",
			"include-directory",
			"include-oversized",
			"include-symlink-to-fifo",
			"include-symlink-to-dev-zero",
			"include-symlink-to-oversized",
			"includeif-gitdir-dot-slash-fifo",
			"includeif-onbranch-fifo",
			"nested-include-fifo",
		} {
			t.Run(mode, func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t, false)
				paths, err := repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				repo.Close()

				configPath := filepath.Join(paths.CommonDir, "config")
				base, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}

				var snippet string
				switch mode {
				case "include-fifo":
					fifo := filepath.Join(paths.CommonDir, "secret-trap.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					snippet = "[include]\n\tpath = ./secret-trap.fifo\n"
				case "include-dev-zero":
					snippet = "[include]\n\tpath = /dev/zero\n"
				case "include-directory":
					dir := filepath.Join(paths.CommonDir, "secret-dir")
					if err := os.Mkdir(dir, 0700); err != nil {
						t.Fatal(err)
					}
					snippet = "[include]\n\tpath = ./secret-dir\n"
				case "include-oversized":
					oversized := filepath.Join(paths.CommonDir, "secret-oversized.cfg")
					writeOversizedSparseFile(t, oversized, maxRepositoryConfigBytes+1)
					snippet = "[include]\n\tpath = ./secret-oversized.cfg\n"
				case "include-symlink-to-fifo":
					fifo := filepath.Join(t.TempDir(), "secret-trap.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					link := filepath.Join(paths.CommonDir, "secret-link")
					if err := os.Symlink(fifo, link); err != nil {
						t.Fatal(err)
					}
					snippet = "[include]\n\tpath = ./secret-link\n"
				case "include-symlink-to-dev-zero":
					link := filepath.Join(paths.CommonDir, "secret-link-zero")
					if err := os.Symlink("/dev/zero", link); err != nil {
						t.Fatal(err)
					}
					snippet = "[include]\n\tpath = ./secret-link-zero\n"
				case "include-symlink-to-oversized":
					oversized := filepath.Join(t.TempDir(), "secret-oversized.cfg")
					writeOversizedSparseFile(t, oversized, maxRepositoryConfigBytes+1)
					link := filepath.Join(paths.CommonDir, "secret-link-oversized")
					if err := os.Symlink(oversized, link); err != nil {
						t.Fatal(err)
					}
					snippet = "[include]\n\tpath = ./secret-link-oversized\n"
				case "includeif-gitdir-dot-slash-fifo":
					fifo := filepath.Join(paths.CommonDir, "secret-gitdir.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					snippet = "[includeIf \"gitdir:./\"]\n\tpath = ./secret-gitdir.fifo\n"
				case "includeif-onbranch-fifo":
					fifo := filepath.Join(paths.CommonDir, "secret-branch.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					snippet = "[includeIf \"onbranch:main\"]\n\tpath = ./secret-branch.fifo\n"
				case "nested-include-fifo":
					fifo := filepath.Join(paths.CommonDir, "secret-nested.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, filepath.Join(paths.CommonDir, "mid.cfg"), []byte("[include]\n\tpath = ./secret-nested.fifo\n"))
					snippet = "[include]\n\tpath = ./mid.cfg\n"
				}
				testutil.WriteFile(t, configPath, append(append([]byte{}, base...), []byte("\n"+snippet)...))

				opened, err := Open(root)
				if opened != nil {
					opened.Close()
				}
				if err == nil || err.Error() != "cannot read ordinary Git configuration" || strings.Contains(err.Error(), "secret") {
					t.Fatalf("mode %s: got %v, want redacted ordinary config read error", mode, err)
				}
			})
		}

		// Symlink includes pointing to valid regular files remain supported.
		t.Run("include-symlink-to-regular-allowed", func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			repo.Close()

			target := filepath.Join(t.TempDir(), "regular.cfg")
			testutil.WriteFile(t, target, []byte("[tasktool]\n\tsymlinkinclude = ok\n"))
			link := filepath.Join(paths.CommonDir, "ok-link.cfg")
			if err := os.Symlink(target, link); err != nil {
				t.Fatal(err)
			}
			configPath := filepath.Join(paths.CommonDir, "config")
			base, err := os.ReadFile(configPath)
			if err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, configPath, append(append([]byte{}, base...), []byte("\n[include]\n\tpath = ./ok-link.cfg\n")...))

			opened, err := Open(root)
			if err != nil {
				t.Fatalf("valid symlink include rejected: %v", err)
			}
			defer opened.Close()
			if got, err := opened.Config("tasktool.symlinkinclude"); err != nil || got != "ok" {
				t.Fatalf("tasktool.symlinkinclude = %q, %v; want %q", got, err, "ok")
			}
		})
	})

	t.Run("config-worktree", func(t *testing.T) {
		t.Parallel()
		for _, mode := range []string{
			"fifo-enabled",
			"symlink-enabled",
			"dangling-symlink-enabled",
			"symlink-dev-zero-enabled",
			"directory-enabled",
			"oversized-enabled",
			"include-fifo-enabled",
			"include-dev-zero-enabled",
			"include-oversized-enabled",
			"fifo-disabled",
			"symlink-disabled",
			"oversized-disabled",
			"include-fifo-hidden-by-hasconfig",
			"symlink-pre-included-by-local",
		} {
			t.Run(mode, func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t, false)
				paths, err := repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				repo.Close()

				configPath := filepath.Join(paths.CommonDir, "config")
				base, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				worktreePath := filepath.Join(paths.GitDir, "config.worktree")

				enableWorktree := !strings.HasSuffix(mode, "-disabled")
				var extraConfig string
				if enableWorktree {
					extraConfig = "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n"
				} else {
					extraConfig = "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = false\n"
				}

				switch mode {
				case "fifo-enabled", "fifo-disabled":
					if err := syscall.Mkfifo(worktreePath, 0600); err != nil {
						t.Fatal(err)
					}
				case "symlink-enabled", "symlink-disabled", "symlink-pre-included-by-local":
					target := filepath.Join(t.TempDir(), "secret-worktree.cfg")
					testutil.WriteFile(t, target, []byte("[tasktool]\n\tworktree = symlinked\n"))
					if err := os.Symlink(target, worktreePath); err != nil {
						t.Fatal(err)
					}
					if mode == "symlink-pre-included-by-local" {
						extraConfig += "[include]\n\tpath = ./config.worktree\n"
					}
				case "dangling-symlink-enabled":
					if err := os.Symlink(filepath.Join(t.TempDir(), "secret-absent"), worktreePath); err != nil {
						t.Fatal(err)
					}
				case "symlink-dev-zero-enabled":
					if err := os.Symlink("/dev/zero", worktreePath); err != nil {
						t.Fatal(err)
					}
				case "directory-enabled":
					if err := os.Mkdir(worktreePath, 0700); err != nil {
						t.Fatal(err)
					}
				case "oversized-enabled", "oversized-disabled":
					writeOversizedSparseFile(t, worktreePath, maxRepositoryConfigBytes+1)
				case "include-fifo-enabled":
					fifo := filepath.Join(paths.GitDir, "secret-wt.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, worktreePath, []byte("[include]\n\tpath = ./secret-wt.fifo\n"))
				case "include-dev-zero-enabled":
					testutil.WriteFile(t, worktreePath, []byte("[include]\n\tpath = /dev/zero\n"))
				case "include-oversized-enabled":
					oversized := filepath.Join(paths.GitDir, "secret-wt-oversized.cfg")
					writeOversizedSparseFile(t, oversized, maxRepositoryConfigBytes+1)
					testutil.WriteFile(t, worktreePath, []byte("[include]\n\tpath = ./secret-wt-oversized.cfg\n"))
				case "include-fifo-hidden-by-hasconfig":
					// Even if a hasconfig include disables extensions.worktreeConfig,
					// libgit2 ignores hasconfig during open and would still read
					// config.worktree; preflight must still check it.
					fifo := filepath.Join(paths.GitDir, "secret-wt-hidden.fifo")
					if err := syscall.Mkfifo(fifo, 0600); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, filepath.Join(paths.CommonDir, "disable.cfg"), []byte("[extensions]\n\tworktreeConfig = false\n"))
					extraConfig += "[remote \"origin\"]\n\turl = https://host/repo\n[includeIf \"hasconfig:remote.*.url:https://host/**\"]\n\tpath = ./disable.cfg\n"
					testutil.WriteFile(t, worktreePath, []byte("[include]\n\tpath = ./secret-wt-hidden.fifo\n"))
				}
				testutil.WriteFile(t, configPath, append(append([]byte{}, base...), []byte(extraConfig)...))

				opened, err := Open(root)
				if opened != nil {
					opened.Close()
				}
				if err == nil || err.Error() != "cannot read ordinary Git configuration" || strings.Contains(err.Error(), "secret") {
					t.Fatalf("mode %s: got %v, want redacted ordinary config read error", mode, err)
				}
			})
		}

		t.Run("linked-worktree-config-fifo", func(t *testing.T) {
			t.Parallel()
			repo, _ := fixture(t, false)
			tip := commitFiles(t, repo, ID{}, map[string]string{"file.txt": "line\n"})
			publish(t, repo, "refs/heads/wtbranch", tip, ID{})
			wtDir := filepath.Join(t.TempDir(), "wt")
			if err := repo.AddWorktree("wt", wtDir, "refs/heads/wtbranch"); err != nil {
				t.Fatal(err)
			}
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			if err := repo.SetLocalConfig("core.repositoryformatversion", "1"); err != nil {
				t.Fatal(err)
			}
			if err := repo.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
				t.Fatal(err)
			}
			repo.Close()

			wtConfig := filepath.Join(paths.CommonDir, "worktrees", "wt", "config.worktree")
			if err := syscall.Mkfifo(wtConfig, 0600); err != nil {
				t.Fatal(err)
			}
			opened, err := Open(wtDir)
			if opened != nil {
				opened.Close()
			}
			if err == nil || err.Error() != "cannot read ordinary Git configuration" {
				t.Fatalf("linked worktree FIFO config.worktree: got %v", err)
			}
		})
	})

	t.Run("post-open-apply-and-witness-invalidation", func(t *testing.T) {
		t.Parallel()
		for _, mode := range []string{
			"worktree-replaced-by-same-bytes-symlink",
			"worktree-replaced-by-fifo",
			"worktree-replaced-by-oversized",
			"local-config-replaced-by-same-bytes-symlink",
			"include-replaced-by-fifo",
			"include-replaced-by-dev-zero-symlink",
			"include-replaced-by-oversized",
		} {
			t.Run(mode, func(t *testing.T) {
				t.Parallel()
				repo, _ := fixture(t, false)
				paths, err := repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				incPath := filepath.Join(paths.CommonDir, "inc.cfg")
				testutil.WriteFile(t, incPath, []byte("[tasktool]\n\tinc = initial\n"))
				worktreePath := filepath.Join(paths.GitDir, "config.worktree")
				worktreeData := []byte("[tasktool]\n\twt = initial\n")
				testutil.WriteFile(t, worktreePath, worktreeData)
				if err := repo.SetLocalConfig("include.path", incPath); err != nil {
					t.Fatal(err)
				}
				if err := repo.SetLocalConfig("core.repositoryformatversion", "1"); err != nil {
					t.Fatal(err)
				}
				if err := repo.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
					t.Fatal(err)
				}
				// Warm witness cache on the live handle.
				if got, err := repo.Config("tasktool.wt"); err != nil || got != "initial" {
					t.Fatalf("warm worktree config: %q %v", got, err)
				}
				if got, err := repo.Config("tasktool.inc"); err != nil || got != "initial" {
					t.Fatalf("warm include config: %q %v", got, err)
				}

				switch mode {
				case "worktree-replaced-by-same-bytes-symlink":
					target := filepath.Join(t.TempDir(), "wt-target")
					testutil.WriteFile(t, target, worktreeData)
					if err := os.Remove(worktreePath); err != nil {
						t.Fatal(err)
					}
					if err := os.Symlink(target, worktreePath); err != nil {
						t.Fatal(err)
					}
				case "worktree-replaced-by-fifo":
					if err := os.Remove(worktreePath); err != nil {
						t.Fatal(err)
					}
					if err := syscall.Mkfifo(worktreePath, 0600); err != nil {
						t.Fatal(err)
					}
				case "worktree-replaced-by-oversized":
					writeOversizedSparseFile(t, worktreePath, maxRepositoryConfigBytes+1)
				case "local-config-replaced-by-same-bytes-symlink":
					configPath := filepath.Join(paths.CommonDir, "config")
					raw, err := os.ReadFile(configPath)
					if err != nil {
						t.Fatal(err)
					}
					target := filepath.Join(t.TempDir(), "config-target")
					testutil.WriteFile(t, target, raw)
					if err := os.Remove(configPath); err != nil {
						t.Fatal(err)
					}
					if err := os.Symlink(target, configPath); err != nil {
						t.Fatal(err)
					}
				case "include-replaced-by-fifo":
					if err := os.Remove(incPath); err != nil {
						t.Fatal(err)
					}
					if err := syscall.Mkfifo(incPath, 0600); err != nil {
						t.Fatal(err)
					}
				case "include-replaced-by-dev-zero-symlink":
					if err := os.Remove(incPath); err != nil {
						t.Fatal(err)
					}
					if err := os.Symlink("/dev/zero", incPath); err != nil {
						t.Fatal(err)
					}
				case "include-replaced-by-oversized":
					writeOversizedSparseFile(t, incPath, maxRepositoryConfigBytes+1)
				}

				if _, err := repo.Config("tasktool.wt"); err == nil || err.Error() != "cannot read ordinary Git configuration" {
					t.Fatalf("mode %s: got %v, want redacted ordinary config read error", mode, err)
				}
			})
		}
	})
}

func TestDotGitSymlinkOwnershipValidatedWithLstat(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		"xdg/git/config": "[safe]\n\tdirectory = *\n",
		".gitconfig":     "[safe]\n\tdirectory =\n[tasktool]\nfixture = true\n",
	}) {
		return
	}

	globalConfig := filepath.Join(os.Getenv("HOME"), ".gitconfig")

	t.Run("pathOwnedByCurrentUser-uses-lstat", func(t *testing.T) {
		dangling := filepath.Join(t.TempDir(), "dangling-dotgit")
		if err := os.Symlink(filepath.Join(t.TempDir(), "nonexistent-target"), dangling); err != nil {
			t.Fatal(err)
		}
		owned, err := pathOwnedByCurrentUser(dangling)
		if err != nil || !owned {
			t.Fatalf("pathOwnedByCurrentUser(dangling symlink) = (%v, %v), want (true, nil)", owned, err)
		}
	})

	t.Run("foreign-owned-dotgit-symlink-to-owned-gitdir", func(t *testing.T) {
		workdir := filepath.Join(t.TempDir(), "workdir")
		if err := os.MkdirAll(workdir, 0700); err != nil {
			t.Fatal(err)
		}
		targetGitDir := filepath.Join(t.TempDir(), "owned-gitdir")
		targetRepo, err := Init(targetGitDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		targetRepo.Close()

		dotGit := filepath.Join(workdir, ".git")
		if err := os.Symlink(targetGitDir, dotGit); err != nil {
			t.Fatal(err)
		}

		resolvedWorkDir, err := filepath.EvalSymlinks(workdir)
		if err != nil {
			t.Fatal(err)
		}
		expectedDotGit := filepath.Join(filepath.Clean(resolvedWorkDir), ".git")

		withUnownedExactPaths(t, expectedDotGit)

		configPath := filepath.Join(targetGitDir, "config")
		originalConfig, err := os.ReadFile(configPath)
		if err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, configPath, []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"))

		// Without safe.directory, and even when only targetGitDir is marked safe,
		// a foreign-owned .git symlink must be rejected before reading config.
		for _, safeEntry := range []string{"", targetGitDir} {
			cfg := "[safe]\n\tdirectory =\n"
			if safeEntry != "" {
				cfg += "\tdirectory = " + safeEntry + "\n"
			}
			writeCommandInclude(t, globalConfig, cfg)
			sharedConfigurationParses.clear()
			opened, err := Open(workdir)
			if opened != nil {
				opened.Close()
			}
			if !HasCode(err, errOwnerCode) || strings.Contains(err.Error(), "SHA-256") {
				t.Fatalf("safe.directory=%q: expected GIT_EOWNER for foreign-owned .git symlink, got %v", safeEntry, err)
			}
		}

		// Explicitly permitting workdir in safe.directory allows Open.
		testutil.WriteFile(t, configPath, originalConfig)
		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+workdir+"\n")
		opened, err := Open(workdir)
		if err != nil {
			t.Fatalf("safe.directory=workdir rejected foreign-owned .git symlink: %v", err)
		}
		opened.Close()
	})

	t.Run("owned-dotgit-symlink-to-foreign-gitfile", func(t *testing.T) {
		workdir := filepath.Join(t.TempDir(), "workdir")
		if err := os.MkdirAll(workdir, 0700); err != nil {
			t.Fatal(err)
		}
		targetGitDir := filepath.Join(t.TempDir(), "owned-gitdir")
		targetRepo, err := Init(targetGitDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		targetRepo.Close()

		gitfile := filepath.Join(t.TempDir(), ".git")
		testutil.WriteFile(t, gitfile, []byte("gitdir: "+targetGitDir+"\n"))
		dotGit := filepath.Join(workdir, ".git")
		if err := os.Symlink(gitfile, dotGit); err != nil {
			t.Fatal(err)
		}

		resolvedGitfile, err := filepath.EvalSymlinks(gitfile)
		if err != nil {
			t.Fatal(err)
		}
		resolvedGitfile = filepath.Clean(resolvedGitfile)

		withUnownedExactPaths(t, resolvedGitfile)

		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n")
		opened, err := Open(workdir)
		if opened != nil {
			opened.Close()
		}
		if !HasCode(err, errOwnerCode) {
			t.Fatalf("expected GIT_EOWNER for symlinked foreign gitfile, got %v", err)
		}

		writeCommandInclude(t, globalConfig, "[safe]\n\tdirectory =\n\tdirectory = "+workdir+"\n")
		opened, err = Open(workdir)
		if err != nil {
			t.Fatalf("safe.directory=workdir rejected symlinked foreign gitfile: %v", err)
		}
		opened.Close()
	})
}

func TestOpenRejectsPostOpenGitDirMismatch(t *testing.T) {
	t.Run("gitfile-redirected-before-open", func(t *testing.T) {
		workdir := filepath.Join(t.TempDir(), "workdir")
		if err := os.MkdirAll(workdir, 0700); err != nil {
			t.Fatal(err)
		}
		gitDirA := filepath.Join(t.TempDir(), "gitdir-a")
		repoA, err := Init(gitDirA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		gitDirB := filepath.Join(t.TempDir(), "gitdir-b")
		repoB, err := Init(gitDirB, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoB.Close()

		dotGit := filepath.Join(workdir, ".git")
		testutil.WriteFile(t, dotGit, []byte("gitdir: "+gitDirA+"\n"))

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			return os.WriteFile(dotGit, []byte("gitdir: "+gitDirB+"\n"), 0600)
		}

		opened, err := Open(workdir)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after gitfile redirect: got (%v, %v), want mismatch error", opened, err)
		}

		testutil.WriteFile(t, dotGit, []byte("gitdir: "+gitDirA+"\n"))
		opened, _, err = OpenCheckout(workdir)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("OpenCheckout after gitfile redirect: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("dotgit-symlink-redirected-before-open", func(t *testing.T) {
		workdir := filepath.Join(t.TempDir(), "workdir")
		if err := os.MkdirAll(workdir, 0700); err != nil {
			t.Fatal(err)
		}
		gitDirA := filepath.Join(t.TempDir(), "gitdir-a")
		repoA, err := Init(gitDirA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		gitDirB := filepath.Join(t.TempDir(), "gitdir-b")
		repoB, err := Init(gitDirB, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoB.Close()

		dotGit := filepath.Join(workdir, ".git")
		if err := os.Symlink(gitDirA, dotGit); err != nil {
			t.Fatal(err)
		}

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			replacement := filepath.Join(workdir, ".git.swap")
			if err := os.Symlink(gitDirB, replacement); err != nil {
				return err
			}
			return os.Rename(replacement, dotGit)
		}

		opened, err := Open(workdir)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after symlink redirect: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("same-path-inode-replaced-before-open", func(t *testing.T) {
		repoA, rootA := fixture(t, false)
		repoA.Close()
		repoB, rootB := fixture(t, false)
		repoB.Close()

		gitDirA := filepath.Join(rootA, ".git")
		gitDirB := filepath.Join(rootB, ".git")
		backup := filepath.Join(rootA, ".git.orig")

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			if err := os.Rename(gitDirA, backup); err != nil {
				return err
			}
			return os.Rename(gitDirB, gitDirA)
		}

		opened, err := Open(rootA)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after same-path inode swap: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("same-inode-canonical-path-moved-before-open", func(t *testing.T) {
		workdir := filepath.Join(t.TempDir(), "workdir")
		if err := os.MkdirAll(workdir, 0700); err != nil {
			t.Fatal(err)
		}
		base := t.TempDir()
		gitDirA := filepath.Join(base, "gitdir-a")
		gitDirMoved := filepath.Join(base, "gitdir-moved")
		repoA, err := Init(gitDirA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		dotGit := filepath.Join(workdir, ".git")
		if err := os.Symlink(gitDirA, dotGit); err != nil {
			t.Fatal(err)
		}

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			if err := os.Rename(gitDirA, gitDirMoved); err != nil {
				return err
			}
			replacement := filepath.Join(workdir, ".git.swap")
			if err := os.Symlink(gitDirMoved, replacement); err != nil {
				return err
			}
			return os.Rename(replacement, dotGit)
		}

		opened, err := Open(workdir)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after moving gitdir path: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("commondir-created-before-open", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		otherCommon := filepath.Join(t.TempDir(), "other-common")
		otherRepo, err := Init(otherCommon, "", true)
		if err != nil {
			t.Fatal(err)
		}
		otherRepo.Close()

		commondirFile := filepath.Join(paths.GitDir, "commondir")
		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			return os.WriteFile(commondirFile, []byte(otherCommon+"\n"), 0600)
		}

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after commondir creation: got (%v, %v), want mismatch error", opened, err)
		}

		if err := os.Remove(commondirFile); err != nil {
			t.Fatal(err)
		}
		opened, _, err = OpenCheckout(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("OpenCheckout after commondir creation: got (%v, %v), want mismatch error", opened, err)
		}

		if err := os.Remove(commondirFile); err != nil {
			t.Fatal(err)
		}
		if _, err := InspectCheckout(root); err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("InspectCheckout after commondir creation: got %v, want mismatch error", err)
		}
	})

	t.Run("commondir-rewritten-before-open", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		commonA := filepath.Join(t.TempDir(), "common-a")
		repoA, err := Init(commonA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		commonB := filepath.Join(t.TempDir(), "common-b")
		repoB, err := Init(commonB, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoB.Close()

		commondirFile := filepath.Join(paths.GitDir, "commondir")
		testutil.WriteFile(t, commondirFile, []byte(commonA+"\n"))

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			return os.WriteFile(commondirFile, []byte(commonB+"\n"), 0600)
		}

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after commondir rewrite: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("commondir-symlink-swapped-before-open", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		commonA := filepath.Join(t.TempDir(), "common-a")
		repoA, err := Init(commonA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		commonB := filepath.Join(t.TempDir(), "common-b")
		repoB, err := Init(commonB, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoB.Close()

		link := filepath.Join(paths.GitDir, "common-link")
		if err := os.Symlink(commonA, link); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte("./common-link\n"))

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			replacement := filepath.Join(paths.GitDir, "common-link.swap")
			if err := os.Symlink(commonB, replacement); err != nil {
				return err
			}
			return os.Rename(replacement, link)
		}

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after commondir symlink swap: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("commondir-removed-before-open", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		commonA := filepath.Join(t.TempDir(), "common-a")
		repoA, err := Init(commonA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		commondirFile := filepath.Join(paths.GitDir, "commondir")
		testutil.WriteFile(t, commondirFile, []byte(commonA+"\n"))

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			return os.Remove(commondirFile)
		}

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after commondir removal: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("commondir-same-path-inode-replaced-before-open", func(t *testing.T) {
		repo, root := fixture(t, false)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()

		base := t.TempDir()
		commonA := filepath.Join(base, "common-a")
		repoA, err := Init(commonA, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoA.Close()

		commonB := filepath.Join(base, "common-b")
		repoB, err := Init(commonB, "", true)
		if err != nil {
			t.Fatal(err)
		}
		repoB.Close()

		backup := filepath.Join(base, "common-a.orig")
		testutil.WriteFile(t, filepath.Join(paths.GitDir, "commondir"), []byte(commonA+"\n"))

		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(string, string) error {
			if err := os.Rename(commonA, backup); err != nil {
				return err
			}
			return os.Rename(commonB, commonA)
		}

		opened, err := Open(root)
		if opened != nil {
			opened.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("Open after commondir inode swap: got (%v, %v), want mismatch error", opened, err)
		}
	})

	t.Run("verifyOpenedRepositoryGitDir-edge-cases", func(t *testing.T) {
		dir := t.TempDir()
		validated, info, err := repositoryGitDirIdentity(dir)
		if err != nil {
			t.Fatal(err)
		}
		if err := verifyOpenedRepositoryGitDir(validated, info, dir); err != nil {
			t.Fatalf("matching dir rejected: %v", err)
		}
		if err := verifyOpenedRepositoryGitDir(validated, info, ""); err == nil {
			t.Fatal("empty openedGitDir was not rejected")
		}
		if err := verifyOpenedRepositoryGitDir(validated, info, filepath.Join(dir, "missing")); err == nil {
			t.Fatal("missing openedGitDir was not rejected")
		}
	})
}
