package git

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func assertCheckoutSummariesMatch(t *testing.T, label string, got, want CheckoutSummary) {
	t.Helper()
	if got.Paths != want.Paths {
		t.Fatalf("%s Paths = %+v, want %+v", label, got.Paths, want.Paths)
	}
	if (got.HeadErr == nil) != (want.HeadErr == nil) {
		t.Fatalf("%s HeadErr = %v, want %v", label, got.HeadErr, want.HeadErr)
	}
	if got.HeadErr != nil {
		if got.HeadErr.Error() != want.HeadErr.Error() {
			t.Fatalf("%s HeadErr = %q, want %q", label, got.HeadErr.Error(), want.HeadErr.Error())
		}
		return
	}
	if got.Head != want.Head {
		t.Fatalf("%s Head = %+v, want %+v", label, got.Head, want.Head)
	}
}

func TestInspectCheckoutMatchesOpenCheckout(t *testing.T) {
	t.Parallel()

	t.Run("ordinary-linked-detached-unborn-and-bad-head", func(t *testing.T) {
		t.Parallel()
		r, root := fixture(t, false)
		first := commit(t, r, "first")
		second := commit(t, r, "second", first)
		publish(t, r, "refs/heads/main", first, ID{})
		publish(t, r, "refs/heads/linked-a", second, ID{})
		publish(t, r, "refs/heads/linked-b", first, ID{})
		publish(t, r, "refs/heads/linked-bad", first, ID{})

		parent, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		wtA := filepath.Join(parent, "wt-a")
		wtB := filepath.Join(parent, "wt-b")
		wtBad := filepath.Join(parent, "wt-bad")
		if err := r.AddWorktree("wt-a", wtA, "refs/heads/linked-a"); err != nil {
			t.Fatal(err)
		}
		if err := r.AddWorktree("wt-b", wtB, "refs/heads/linked-b"); err != nil {
			t.Fatal(err)
		}
		if err := r.AddWorktree("wt-bad", wtBad, "refs/heads/linked-bad"); err != nil {
			t.Fatal(err)
		}

		// Detach wt-b HEAD.
		wtBOpened, wtBSummary, err := OpenCheckout(wtB)
		if err != nil {
			t.Fatal(err)
		}
		wtBOpened.Close()
		writeFile(t, filepath.Join(wtBSummary.Paths.GitDir, "HEAD"), []byte(first.String()+"\n"))

		// Corrupt wt-bad HEAD so HeadErr is populated alongside valid Paths.
		wtBadOpened, wtBadSummary, err := OpenCheckout(wtBad)
		if err != nil {
			t.Fatal(err)
		}
		wtBadOpened.Close()
		writeFile(t, filepath.Join(wtBadSummary.Paths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))

		// Unborn repository.
		unbornRepo, unbornRoot := fixture(t, false)
		unbornRepo.Close()

		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		targets := []string{root, paths.CommonDir, wtA, wtB, wtBad, unbornRoot}
		want := make([]CheckoutSummary, len(targets))
		for i, target := range targets {
			opened, summary, err := OpenCheckout(target)
			if err != nil {
				t.Fatalf("OpenCheckout(%s): %v", target, err)
			}
			opened.Close()
			want[i] = summary

			got, err := InspectCheckout(target)
			if err != nil {
				t.Fatalf("InspectCheckout(%s): %v", target, err)
			}
			assertCheckoutSummariesMatch(t, "InspectCheckout("+target+")", got, summary)
		}

		batched, err := r.InspectCheckouts(targets)
		if err != nil {
			t.Fatalf("InspectCheckouts: %v", err)
		}
		if len(batched) != len(want) {
			t.Fatalf("len(InspectCheckouts) = %d, want %d", len(batched), len(want))
		}
		for i := range targets {
			assertCheckoutSummariesMatch(t, "InspectCheckouts["+targets[i]+"]", batched[i], want[i])
		}

		// Empty batch succeeds on an open handle and fails on a closed handle.
		empty, err := r.InspectCheckouts(nil)
		if err != nil || len(empty) != 0 {
			t.Fatalf("InspectCheckouts(nil) = (%+v, %v), want (nil, nil)", empty, err)
		}
		closedRepo, err := Open(root)
		if err != nil {
			t.Fatal(err)
		}
		closedRepo.Close()
		if _, err := closedRepo.InspectCheckouts(nil); !errors.Is(err, ErrClosed) {
			t.Fatalf("closed InspectCheckouts(nil) = %v, want ErrClosed", err)
		}
		if _, err := closedRepo.InspectCheckouts([]string{root}); !errors.Is(err, ErrClosed) {
			t.Fatalf("closed InspectCheckouts([root]) = %v, want ErrClosed", err)
		}
	})

	t.Run("bare-in-dot-git-and-separate-git-dir", func(t *testing.T) {
		t.Parallel()
		container, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		gitDir := filepath.Join(container, ".git")
		bare, err := Init(gitDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		defer bare.Close()
		first := commit(t, bare, "first")
		publish(t, bare, "refs/heads/main", first, ID{})
		mainWorktree := filepath.Join(container, "main")
		if err := bare.AddWorktree("main", mainWorktree, "refs/heads/main"); err != nil {
			t.Fatal(err)
		}
		// Corrupt bare HEAD to verify Bare=true and Paths still match OpenCheckout.
		writeFile(t, filepath.Join(gitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))

		sepBase, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		sepGit := filepath.Join(sepBase, "separate-git")
		sepWork := filepath.Join(sepBase, "checkout")
		sep, err := Init(sepGit, sepWork, false)
		if err != nil {
			t.Fatal(err)
		}
		defer sep.Close()
		sepCommit := commit(t, sep, "sep")
		publish(t, sep, "refs/heads/main", sepCommit, ID{})

		targets := []string{gitDir, mainWorktree, sepGit, sepWork}
		batched, err := bare.InspectCheckouts(targets)
		if err != nil {
			t.Fatalf("InspectCheckouts: %v", err)
		}
		for i, target := range targets {
			opened, want, err := OpenCheckout(target)
			if err != nil {
				t.Fatalf("OpenCheckout(%s): %v", target, err)
			}
			opened.Close()
			got, err := InspectCheckout(target)
			if err != nil {
				t.Fatalf("InspectCheckout(%s): %v", target, err)
			}
			assertCheckoutSummariesMatch(t, "InspectCheckout("+target+")", got, want)
			assertCheckoutSummariesMatch(t, "InspectCheckouts["+target+"]", batched[i], want)
		}
	})
}

func TestInspectCheckoutSkipsOverlayAndSharesPreOpenCapture(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		"xdg/git/config": "[tasktool]\n\txdg = loaded\n",
		".gitconfig":     "[safe]\n\tbareRepository = all\n[tasktool]\n\tglobal = loaded\n",
	}) {
		return
	}
	if err := initialize(); err != nil {
		t.Fatal(err)
	}

	home := os.Getenv("HOME")
	globalConfig := filepath.Join(home, ".gitconfig")
	globalUnconditional := filepath.Join(home, "unconditional.cfg")
	globalBranchInc := filepath.Join(home, "branch-inc.cfg")
	writeCommandInclude(t, globalUnconditional, "[tasktool]\n\tunconditional = yes\n")
	writeCommandInclude(t, globalBranchInc, "[tasktool]\n\tbranchinc = matched\n")
	writeCommandInclude(t, globalConfig,
		"[safe]\n\tbareRepository = all\n"+
			"[include]\n\tpath = "+globalUnconditional+"\n"+
			"[includeIf \"onbranch:wt*\"]\n\tpath = "+globalBranchInc+"\n"+
			"[tasktool]\n\tglobal = loaded\n",
	)

	var baseline configurationWork
	cfg, _, err := prepareEnvironmentConfigurationWithPreOpen(&baseline)
	if err != nil {
		t.Fatal(err)
	}
	cfg.close()
	if baseline.locations != 1 || baseline.reads < 3 || baseline.captures != baseline.reads {
		t.Fatalf("unexpected single-capture baseline: %+v", baseline)
	}

	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{"file.txt": "line\n"})
	publish(t, repo, "refs/heads/main", tip, ID{})
	parent, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	var wtPaths []string
	for _, name := range []string{"wt1", "wt2", "wt3"} {
		publish(t, repo, "refs/heads/"+name, tip, ID{})
		wtDir := filepath.Join(parent, name)
		if err := repo.AddWorktree(name, wtDir, "refs/heads/"+name); err != nil {
			t.Fatal(err)
		}
		wtPaths = append(wtPaths, wtDir)
	}

	// Single InspectCheckout: one pre-open location capture, zero overlay assemblies.
	var singleWork configurationWork
	single, err := inspectCheckoutWithWork(root, &singleWork)
	if err != nil {
		t.Fatalf("inspectCheckoutWithWork(root): %v", err)
	}
	if singleWork.locations != 1 || singleWork.assemblies != 0 || singleWork.nativeRecords != 0 {
		t.Fatalf("single InspectCheckout work = %+v, want locations=1 assemblies=0 nativeRecords=0", singleWork)
	}
	if singleWork.reads != baseline.reads || singleWork.captures != baseline.captures {
		t.Fatalf("single InspectCheckout reads/captures = (%d, %d), want (%d, %d)", singleWork.reads, singleWork.captures, baseline.reads, baseline.captures)
	}
	if single.Head.Branch != "refs/heads/main" || single.Head.ID != tip || single.HeadErr != nil {
		t.Fatalf("single InspectCheckout summary = %+v", single)
	}

	// Batched InspectCheckouts across primary + 3 worktrees (all matching
	// onbranch:wt*): one shared pre-open capture, conditional include read only
	// once across all 3 matching worktrees, and zero overlay assemblies.
	allPaths := append([]string{root}, wtPaths...)
	var batchWork configurationWork
	summaries, err := repo.inspectCheckoutsWithWork(allPaths, &batchWork)
	if err != nil {
		t.Fatalf("inspectCheckoutsWithWork: %v", err)
	}
	if len(summaries) != len(allPaths) {
		t.Fatalf("len(summaries) = %d, want %d", len(summaries), len(allPaths))
	}
	if batchWork.locations != 1 || batchWork.assemblies != 0 || batchWork.nativeRecords != 0 {
		t.Fatalf("batched InspectCheckouts work = %+v, want locations=1 assemblies=0 nativeRecords=0", batchWork)
	}
	if batchWork.reads != baseline.reads+1 || batchWork.captures != baseline.captures+1 {
		t.Fatalf("batched InspectCheckouts reads/captures = (%d, %d), want (%d, %d)", batchWork.reads, batchWork.captures, baseline.reads+1, baseline.captures+1)
	}
	for i, target := range allPaths {
		opened, want, err := OpenCheckout(target)
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		assertCheckoutSummariesMatch(t, "batched["+target+"]", summaries[i], want)
	}

	// Warm InspectCheckout / InspectCheckouts must hit the shared parse cache
	// without creating temporary parser inputs.
	t.Run("warm-hits-shared-parse-cache", func(t *testing.T) {
		t.Setenv("TMPDIR", filepath.Join(t.TempDir(), "nonexistent"))
		if _, err := InspectCheckout(wtPaths[0]); err != nil {
			t.Fatalf("warm InspectCheckout failed without TMPDIR: %v", err)
		}
		if _, err := repo.InspectCheckouts(allPaths); err != nil {
			t.Fatalf("warm InspectCheckouts failed without TMPDIR: %v", err)
		}
	})
}

func TestInspectCheckoutEnforcesOwnershipSafety(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		".gitconfig": "[tasktool]\n\tbase = yes\n",
	}) {
		return
	}
	if err := initialize(); err != nil {
		t.Fatal(err)
	}

	home := os.Getenv("HOME")
	globalConfig := filepath.Join(home, ".gitconfig")
	baseGlobal := "[tasktool]\n\tbase = yes\n"

	repo, root := fixture(t, false)
	tip := commit(t, repo, "first")
	publish(t, repo, "refs/heads/main", tip, ID{})
	publish(t, repo, "refs/heads/wt1", tip, ID{})
	publish(t, repo, "refs/heads/wt2", tip, ID{})

	parent, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	wt1 := filepath.Join(parent, "wt1")
	wt2 := filepath.Join(parent, "wt2")
	if err := repo.AddWorktree("wt1", wt1, "refs/heads/wt1"); err != nil {
		t.Fatal(err)
	}
	if err := repo.AddWorktree("wt2", wt2, "refs/heads/wt2"); err != nil {
		t.Fatal(err)
	}
	rootPaths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	resolvedRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		t.Fatal(err)
	}
	resolvedWt2, err := filepath.EvalSymlinks(wt2)
	if err != nil {
		t.Fatal(err)
	}
	resolvedCommon, err := filepath.EvalSymlinks(rootPaths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}

	withFakeUnowned := func(t *testing.T, unowned func(path string) bool) {
		t.Helper()
		original := repositoryPathOwnedByCurrentUser
		repositoryPathOwnedByCurrentUser = func(path string) (bool, error) {
			if unowned(path) {
				return false, nil
			}
			return original(path)
		}
		t.Cleanup(func() { repositoryPathOwnedByCurrentUser = original })
	}

	assertOwnershipRejected := func(t *testing.T, path string, batch []string) {
		t.Helper()
		opened, _, openErr := OpenCheckout(path)
		if opened != nil {
			opened.Close()
		}
		if !HasCode(openErr, errOwnerCode) {
			t.Fatalf("OpenCheckout(%s) = %v, want GIT_EOWNER", path, openErr)
		}
		if _, err := InspectCheckout(path); !HasCode(err, errOwnerCode) {
			t.Fatalf("InspectCheckout(%s) = %v, want GIT_EOWNER", path, err)
		}
		if _, err := repo.InspectCheckouts(batch); !HasCode(err, errOwnerCode) {
			t.Fatalf("InspectCheckouts(%v) = %v, want GIT_EOWNER", batch, err)
		}
	}

	t.Run("foreign-owned-primary", func(t *testing.T) {
		withFakeUnowned(t, func(path string) bool {
			return path == resolvedRoot || strings.HasPrefix(path, resolvedRoot+string(filepath.Separator))
		})
		assertOwnershipRejected(t, root, []string{root})
	})

	t.Run("foreign-owned-linked-worktree-in-batch", func(t *testing.T) {
		withFakeUnowned(t, func(path string) bool {
			return path == resolvedWt2 || strings.HasPrefix(path, resolvedWt2+string(filepath.Separator))
		})
		assertOwnershipRejected(t, wt2, []string{wt1, wt2})

		// Allowing wt2 via global safe.directory admits both OpenCheckout and InspectCheckout(s).
		writeCommandInclude(t, globalConfig, baseGlobal+"[safe]\n\tdirectory = "+resolvedWt2+"\n")
		defer writeCommandInclude(t, globalConfig, baseGlobal)
		if _, err := InspectCheckout(wt2); err != nil {
			t.Fatalf("InspectCheckout(wt2) with safe.directory failed: %v", err)
		}
		if _, err := repo.InspectCheckouts([]string{wt1, wt2}); err != nil {
			t.Fatalf("InspectCheckouts([wt1, wt2]) with safe.directory failed: %v", err)
		}
	})

	t.Run("foreign-owned-commondir-target", func(t *testing.T) {
		withFakeUnowned(t, func(path string) bool {
			return path == resolvedCommon
		})
		assertOwnershipRejected(t, wt1, []string{wt1})
	})

	t.Run("foreign-owned-dotgit-symlink", func(t *testing.T) {
		symBase, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		targetGitDir := filepath.Join(symBase, "real.git")
		bare, err := Init(targetGitDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		bare.Close()
		workDir := filepath.Join(symBase, "work")
		if err := os.Mkdir(workDir, 0755); err != nil {
			t.Fatal(err)
		}
		dotGit := filepath.Join(workDir, ".git")
		if err := os.Symlink(targetGitDir, dotGit); err != nil {
			t.Fatal(err)
		}
		withFakeUnowned(t, func(path string) bool {
			return filepath.Clean(path) == filepath.Clean(dotGit)
		})
		assertOwnershipRejected(t, workDir, []string{wt1, workDir})
	})

	t.Run("command-scope-safe-directory-rejected", func(t *testing.T) {
		injectConfiguration(t, [2]string{"safe.directory", "*"})
		_, _, openErr := OpenCheckout(wt1)
		_, inspectErr := InspectCheckout(wt1)
		_, batchErr := repo.InspectCheckouts([]string{wt1})
		if openErr == nil || inspectErr == nil || batchErr == nil {
			t.Fatalf("expected command-scope safe.directory rejection: open=%v inspect=%v batch=%v", openErr, inspectErr, batchErr)
		}
		if inspectErr.Error() != openErr.Error() || batchErr.Error() != openErr.Error() {
			t.Fatalf("error mismatch: open=%q inspect=%q batch=%q", openErr, inspectErr, batchErr)
		}
	})

	t.Run("hasconfig-conditional-safe-directory-rejected", func(t *testing.T) {
		condInc := filepath.Join(home, "cond-safe.cfg")
		writeCommandInclude(t, condInc, "[safe]\n\tdirectory = *\n")
		writeCommandInclude(t, globalConfig, baseGlobal+"[includeIf \"hasconfig:remote.*.url:https://example.invalid/*\"]\n\tpath = "+condInc+"\n")
		defer writeCommandInclude(t, globalConfig, baseGlobal)

		_, _, openErr := OpenCheckout(wt1)
		_, inspectErr := InspectCheckout(wt1)
		_, batchErr := repo.InspectCheckouts([]string{wt1})
		if openErr == nil || inspectErr == nil || batchErr == nil {
			t.Fatalf("expected conditional safe.directory rejection: open=%v inspect=%v batch=%v", openErr, inspectErr, batchErr)
		}
		if inspectErr.Error() != openErr.Error() || batchErr.Error() != openErr.Error() {
			t.Fatalf("error mismatch: open=%q inspect=%q batch=%q", openErr, inspectErr, batchErr)
		}
	})
}

func TestInspectCheckoutEnforcesBareDiscoveryPolicy(t *testing.T) {
	repo, root := fixture(t, false)
	tip := commit(t, repo, "first")
	publish(t, repo, "refs/heads/main", tip, ID{})

	bareBase, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	explicitBare := filepath.Join(bareBase, "repo.git")
	bare, err := Init(explicitBare, "", true)
	if err != nil {
		t.Fatal(err)
	}
	bare.Close()

	implicitContainer, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	implicitDotGit := filepath.Join(implicitContainer, ".git")
	implicitBare, err := Init(implicitDotGit, "", true)
	if err != nil {
		t.Fatal(err)
	}
	implicitBare.Close()

	injectConfiguration(t, [2]string{"safe.bareRepository", "explicit"})

	// Non-implicit bare repository must be rejected identically to OpenCheckout.
	opened, _, openErr := OpenCheckout(explicitBare)
	if opened != nil {
		opened.Close()
	}
	if openErr == nil || !strings.Contains(openErr.Error(), "safe.bareRepository is 'explicit'") {
		t.Fatalf("OpenCheckout(explicitBare) = %v, want safe.bareRepository rejection", openErr)
	}
	if _, err := InspectCheckout(explicitBare); err == nil || err.Error() != openErr.Error() {
		t.Fatalf("InspectCheckout(explicitBare) = %v, want %q", err, openErr.Error())
	}
	if _, err := repo.InspectCheckouts([]string{root, explicitBare}); err == nil || err.Error() != openErr.Error() {
		t.Fatalf("InspectCheckouts([root, explicitBare]) = %v, want %q", err, openErr.Error())
	}

	// Implicit .git bare directory and ordinary checkout remain allowed.
	for _, allowed := range []string{root, implicitDotGit} {
		opened, want, err := OpenCheckout(allowed)
		if err != nil {
			t.Fatalf("OpenCheckout(%s): %v", allowed, err)
		}
		opened.Close()
		got, err := InspectCheckout(allowed)
		if err != nil {
			t.Fatalf("InspectCheckout(%s): %v", allowed, err)
		}
		assertCheckoutSummariesMatch(t, "InspectCheckout("+allowed+")", got, want)
	}
	if _, err := repo.InspectCheckouts([]string{root, implicitDotGit}); err != nil {
		t.Fatalf("InspectCheckouts([root, implicitDotGit]) failed: %v", err)
	}
}

func TestInspectCheckoutEnforcesFormatAndSymlinkSafety(t *testing.T) {
	host, hostRoot := fixture(t, false)
	tip := commit(t, host, "first")
	publish(t, host, "refs/heads/main", tip, ID{})

	assertRejectedSameAsOpen := func(t *testing.T, target string, wantSubstring string) {
		t.Helper()
		opened, _, openErr := OpenCheckout(target)
		if opened != nil {
			opened.Close()
		}
		if openErr == nil || !strings.Contains(openErr.Error(), wantSubstring) {
			t.Fatalf("OpenCheckout(%s) = %v, want substring %q", target, openErr, wantSubstring)
		}
		if _, err := InspectCheckout(target); err == nil || err.Error() != openErr.Error() {
			t.Fatalf("InspectCheckout(%s) = %v, want %q", target, err, openErr.Error())
		}
		if _, err := host.InspectCheckouts([]string{hostRoot, target}); err == nil || err.Error() != openErr.Error() {
			t.Fatalf("InspectCheckouts([hostRoot, %s]) = %v, want %q", target, err, openErr.Error())
		}
	}

	t.Run("sha256-object-format", func(t *testing.T) {
		r, root := fixture(t, false)
		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		r.Close()
		writeFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"))
		assertRejectedSameAsOpen(t, root, "SHA-256")
	})

	t.Run("reftable-ref-storage", func(t *testing.T) {
		r, root := fixture(t, false)
		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		r.Close()
		writeFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefstorage = reftable\n"))
		assertRejectedSameAsOpen(t, root, "reftable")
	})

	t.Run("symlinked-commondir-config", func(t *testing.T) {
		r, root := fixture(t, false)
		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		r.Close()
		outside := filepath.Join(t.TempDir(), "outside-config")
		writeFile(t, outside, []byte("[core]\n\trepositoryformatversion = 0\n"))
		configPath := filepath.Join(paths.CommonDir, "config")
		if err := os.Remove(configPath); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outside, configPath); err != nil {
			t.Fatal(err)
		}
		assertRejectedSameAsOpen(t, root, "cannot read repository format configuration")
	})

	t.Run("symlinked-commondir-file", func(t *testing.T) {
		r, _ := fixture(t, false)
		first := commit(t, r, "first")
		publish(t, r, "refs/heads/main", first, ID{})
		publish(t, r, "refs/heads/wt", first, ID{})
		wtDir := filepath.Join(t.TempDir(), "wt")
		if err := r.AddWorktree("wt", wtDir, "refs/heads/wt"); err != nil {
			t.Fatal(err)
		}
		wtOpened, wtSummary, err := OpenCheckout(wtDir)
		if err != nil {
			t.Fatal(err)
		}
		wtOpened.Close()
		outside := filepath.Join(t.TempDir(), "commondir-target")
		writeFile(t, outside, []byte(wtSummary.Paths.CommonDir+"\n"))
		commondirFile := filepath.Join(wtSummary.Paths.GitDir, "commondir")
		if err := os.Remove(commondirFile); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outside, commondirFile); err != nil {
			t.Fatal(err)
		}
		assertRejectedSameAsOpen(t, wtDir, "cannot read repository common directory")
	})

	t.Run("symlinked-head", func(t *testing.T) {
		r, root := fixture(t, false)
		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		r.Close()
		outside := filepath.Join(t.TempDir(), "head-target")
		writeFile(t, outside, []byte("ref: refs/heads/main\n"))
		headPath := filepath.Join(paths.GitDir, "HEAD")
		if err := os.Remove(headPath); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outside, headPath); err != nil {
			t.Fatal(err)
		}
		assertRejectedSameAsOpen(t, root, "cannot read Git ownership include branch context")
	})

	t.Run("symlinked-config-worktree", func(t *testing.T) {
		for _, enabled := range []bool{false, true} {
			name := "disabled"
			if enabled {
				name = "enabled"
			}
			t.Run(name, func(t *testing.T) {
				r, root := fixture(t, false)
				paths, err := r.Paths()
				if err != nil {
					t.Fatal(err)
				}
				r.Close()
				configPath := filepath.Join(paths.CommonDir, "config")
				base, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				extra := "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = false\n"
				if enabled {
					extra = "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n"
				}
				writeFile(t, configPath, append(append([]byte{}, base...), []byte(extra)...))

				outside := filepath.Join(t.TempDir(), "wt-target")
				writeFile(t, outside, []byte("[tasktool]\n\tk = v\n"))
				wtConfig := filepath.Join(paths.GitDir, "config.worktree")
				if err := os.Symlink(outside, wtConfig); err != nil {
					t.Fatal(err)
				}
				assertRejectedSameAsOpen(t, root, "cannot read ordinary Git configuration")
			})
		}
	})

	t.Run("symlinked-config-worktree-preincluded-by-sibling-worktree", func(t *testing.T) {
		r, _ := fixture(t, false)
		first := commit(t, r, "first")
		publish(t, r, "refs/heads/main", first, ID{})
		publish(t, r, "refs/heads/wt1", first, ID{})
		publish(t, r, "refs/heads/wt2", first, ID{})
		parent, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		wt1 := filepath.Join(parent, "wt1")
		wt2 := filepath.Join(parent, "wt2")
		if err := r.AddWorktree("wt1", wt1, "refs/heads/wt1"); err != nil {
			t.Fatal(err)
		}
		if err := r.AddWorktree("wt2", wt2, "refs/heads/wt2"); err != nil {
			t.Fatal(err)
		}
		wt1Summary, err := InspectCheckout(wt1)
		if err != nil {
			t.Fatal(err)
		}
		wt2Summary, err := InspectCheckout(wt2)
		if err != nil {
			t.Fatal(err)
		}
		configPath := filepath.Join(wt1Summary.Paths.CommonDir, "config")
		base, err := os.ReadFile(configPath)
		if err != nil {
			t.Fatal(err)
		}
		writeFile(t, configPath, append(append([]byte{}, base...), []byte("\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n")...))

		outside := filepath.Join(t.TempDir(), "secret-wt2-target")
		writeFile(t, outside, []byte("[tasktool]\n\tk = v\n"))
		wt2Config := filepath.Join(wt2Summary.Paths.GitDir, "config.worktree")
		if err := os.Symlink(outside, wt2Config); err != nil {
			t.Fatal(err)
		}
		// wt1's config.worktree includes wt2's symlinked config.worktree via a
		// regular include (which follows symlinks) before wt2 is inspected in
		// the same batch; wt2 must still reject the symlinked config.worktree.
		writeFile(t, filepath.Join(wt1Summary.Paths.GitDir, "config.worktree"), []byte("[include]\n\tpath = "+wt2Config+"\n"))

		if _, err := r.InspectCheckouts([]string{wt1, wt2}); err == nil || err.Error() != "cannot read ordinary Git configuration" {
			t.Fatalf("InspectCheckouts([wt1, wt2]) = %v, want regular-file rejection", err)
		}
	})

	t.Run("post-open-gitdir-mismatch", func(t *testing.T) {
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
		original := beforeOpenRepositoryHook
		t.Cleanup(func() { beforeOpenRepositoryHook = original })
		beforeOpenRepositoryHook = func(p, _ string) error {
			if filepath.Clean(p) == filepath.Clean(workdir) {
				return os.WriteFile(dotGit, []byte("gitdir: "+gitDirB+"\n"), 0600)
			}
			return nil
		}

		writeFile(t, dotGit, []byte("gitdir: "+gitDirA+"\n"))
		if _, err := InspectCheckout(workdir); err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("InspectCheckout after gitfile redirect = %v, want mismatch error", err)
		}

		writeFile(t, dotGit, []byte("gitdir: "+gitDirA+"\n"))
		if _, err := host.InspectCheckouts([]string{hostRoot, workdir}); err == nil || !strings.Contains(err.Error(), "opened repository changed during discovery") {
			t.Fatalf("InspectCheckouts after gitfile redirect = %v, want mismatch error", err)
		}
	})

	t.Run("disallowed-environment-override", func(t *testing.T) {
		t.Setenv("GIT_DIR", hostRoot)
		assertRejectedSameAsOpen(t, hostRoot, "GIT_DIR")
	})
}
