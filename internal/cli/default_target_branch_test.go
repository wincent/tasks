package cli

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

const masterRef = "refs/heads/master"

func defaultMasterFixture(t *testing.T) workflowFixture {
	t.Helper()
	wf := taskWorkflowFixtureWith(t, "master", "prefix: DEMO\ndefault_target_branch: master\n")
	if fixtureHasBranch(t, wf.repo, "main") {
		t.Fatal("fixture unexpectedly has refs/heads/main")
	}
	if got := strings.TrimSpace(run(t, wf.root, "init")); got != filepath.Join(wf.root, "tasks") {
		t.Fatalf("init: %q", got)
	}
	return wf
}

func TestDefaultTargetBranchCreateAndEditTopicLock(t *testing.T) {
	t.Parallel()
	wf := defaultMasterFixture(t)
	repo, root := wf.repo, wf.root

	// Omitted --topic and --topic master both omit Topic:; --topic main writes
	// Topic: main as a custom topic branch.
	run(t, root, "create", "Default work", "--body", "Lands on master.")
	run(t, root, "create", "Explicit default", "--topic", "master", "--body", "Also lands on master.")
	run(t, root, "create", "Main topic", "--topic", "main", "--body", "Uses main as custom topic.")

	for _, id := range []string{"DEMO-1", "DEMO-2"} {
		raw := run(t, root, "show", id, "--raw")
		if strings.Contains(raw, "Topic:") {
			t.Fatalf("%s should omit Topic: line:\n%s", id, raw)
		}
	}
	if raw := run(t, root, "show", "DEMO-3", "--raw"); !strings.Contains(raw, "\nStatus: open\nTopic: main\n") {
		t.Fatalf("DEMO-3 should record Topic: main:\n%s", raw)
	}

	// Changing DEMO-2 from default (master) to Topic: main requires the task
	// lock; writing Topic: master (same effective destination) does not.
	_, _, baseEnv := editorEnv(t)
	runEdit := func(content string, args ...string) error {
		_, _, err := uiTerminalEnv(t, root, testutil.EnvWithOverrides(baseEnv, "TASK_TEST_CONTENT="+content), args...)
		return err
	}
	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock2, err := taskLock(directory, "DEMO", 2)
	if err != nil {
		t.Fatal(err)
	}
	if err := runEdit("# DEMO-2: Explicit default\n\nStatus: open\nTopic: main\n\n## Description\n\nRetargeted.\n", "edit", "2"); err == nil || !strings.Contains(err.Error(), "change topic:") {
		lock2.Close()
		t.Fatalf("edit changing default master to Topic: main while locked: %v", err)
	}
	if err := runEdit("# DEMO-2: Explicit default\n\nStatus: open\nTopic: master\n\n## Description\n\nExplicit master.\n", "edit", "2"); err != nil {
		lock2.Close()
		t.Fatalf("edit keeping destination master while locked: %v", err)
	}
	lock2.Close()
	if err := runEdit("# DEMO-2: Explicit default\n\nStatus: open\nTopic: main\n\n## Description\n\nRetargeted to main.\n", "edit", "2"); err != nil {
		t.Fatalf("edit retargeting to Topic: main: %v", err)
	}
	if raw := run(t, root, "show", "2", "--raw"); !strings.Contains(raw, "\nTopic: main\n") {
		t.Fatalf("DEMO-2 after edit:\n%s", raw)
	}
}

func TestDefaultTargetBranchRunMergesIntoConfiguredBranch(t *testing.T) {
	t.Parallel()
	wf := defaultMasterFixture(t)
	repo, root := wf.repo, wf.root

	run(t, root, "create", "Default work", "--body", "Lands on master.")
	masterTip := commitImplementation(t, root, "base.txt", "from master\n")
	var demo1Commit git.ID
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		wt := piWorktree(t, child)
		if head := fixtureRevision(t, openFixtureRepo(t, wt), "HEAD"); head != masterTip {
			t.Fatalf("DEMO-1 started at %s, want master %s", head, masterTip)
		}
		demo1Commit = commitImplementation(t, wt, "demo1.txt", "on master\n")
		return process.Result{}
	}, "run", "1")
	if err != nil || !strings.Contains(out, "Topic: master\n") || !strings.Contains(out, "DEMO-1 (Default work) merged into local master.\n") {
		t.Fatalf("run 1: %v\n%s", err, out)
	}
	if got := fixtureRevision(t, repo, masterRef); got != demo1Commit {
		t.Fatalf("master = %s, want %s", got, demo1Commit)
	}
	if fixtureHasBranch(t, repo, "main") {
		t.Fatal("running default-target task created main")
	}
}

func TestDefaultTargetBranchPiAndMergeCustomMainTopic(t *testing.T) {
	t.Parallel()
	wf := defaultMasterFixture(t)
	repo, root := wf.repo, wf.root

	run(t, root, "create", "Main topic", "--topic", "main", "--body", "Uses main as custom topic.")
	masterTip := commitImplementation(t, root, "base.txt", "from master\n")

	// Interactive `tasks pi` auto-creates refs/heads/main from master without
	// merging; then `tasks merge` merges into local main.
	var demoCommit git.ID
	ptySlave, _ := testutil.CapturePTY(t, 0)
	var piErr bytes.Buffer
	err := Run(context.Background(), root, []string{"pi", "1"}, IO{
		In: ptySlave, Out: ptySlave, Err: &piErr, Env: wf.env,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			wt := piWorktree(t, child)
			if head := fixtureRevision(t, openFixtureRepo(t, wt), "HEAD"); head != masterTip {
				t.Fatalf("DEMO-1 started at %s, want master %s", head, masterTip)
			}
			demoCommit = commitImplementation(t, wt, "main-only.txt", "on main topic\n")
			return process.Result{}
		}),
	})
	if err != nil || !strings.Contains(piErr.String(), "Topic: main\n") {
		t.Fatalf("pi 1: %v\n%s", err, piErr.String())
	}
	if got := fixtureRevision(t, repo, mainRef); got != masterTip {
		t.Fatalf("auto-created topic main = %s, want master %s", got, masterTip)
	}
	if got := fixtureRevision(t, repo, masterRef); got != masterTip {
		t.Fatalf("pi 1 moved master to %s", got)
	}

	mergeOut := run(t, root, "merge", "1")
	if !strings.Contains(mergeOut, "DEMO-1 (Main topic) merged into local main.\n") {
		t.Fatalf("merge 1: %s", mergeOut)
	}
	if got := fixtureRevision(t, repo, mainRef); got != demoCommit {
		t.Fatalf("main = %s, want %s", got, demoCommit)
	}
	if got := fixtureRevision(t, repo, masterRef); got != masterTip {
		t.Fatalf("merge 1 into Topic: main moved master to %s", got)
	}
}

func TestDefaultTargetBranchGoCreatesCustomTopicFromDefault(t *testing.T) {
	t.Parallel()
	wf := defaultMasterFixture(t)
	repo, root := wf.repo, wf.root

	masterTip := commitImplementation(t, root, "base.txt", "from master\n")
	var autoCommit git.ID
	goOut, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		wt := piWorktree(t, child)
		if head := fixtureRevision(t, openFixtureRepo(t, wt), "HEAD"); head != masterTip {
			t.Fatalf("DEMO-1 started at %s, want master %s", head, masterTip)
		}
		autoCommit = commitImplementation(t, wt, "auto.txt", "auto topic\n")
		return process.Result{}
	}, "go", "Auto topic", "--topic", "feature/auto")
	if err != nil || !strings.Contains(goOut, "DEMO-1 (Auto topic) merged into local feature/auto.\n") {
		t.Fatalf("go --topic feature/auto: %v\n%s", err, goOut)
	}
	if got := fixtureRevision(t, repo, "refs/heads/feature/auto"); got != autoCommit {
		t.Fatalf("feature/auto = %s, want %s", got, autoCommit)
	}
	if got := fixtureRevision(t, repo, masterRef); got != masterTip {
		t.Fatalf("go --topic feature/auto moved master to %s", got)
	}
}

func TestDefaultTargetBranchCleanupUsesConfiguredDefaultAndTaskTopic(t *testing.T) {
	t.Parallel()
	wf := defaultMasterFixture(t)
	repo, root := wf.repo, wf.root

	run(t, root, "create", "Main topic", "--topic", "main", "--body", "Uses main as custom topic.")
	masterTip := commitImplementation(t, root, "base.txt", "from master\n")

	// Create distinct topic commits on main and feature/other (both ahead of master).
	mainWt, err := createCheckout(repo, "topic-main-", masterTip, "")
	if err != nil {
		t.Fatal(err)
	}
	mainTip := commitImplementation(t, mainWt.Paths.WorkDir, "main.txt", "on main\n")
	gittest.PublishRef(t, repo, mainRef, mainTip, git.ID{})
	fixtureRemoveWorktree(t, repo, mainWt.Paths.WorkDir)

	otherWt, err := createCheckout(repo, "topic-other-", masterTip, "")
	if err != nil {
		t.Fatal(err)
	}
	otherTip := commitImplementation(t, otherWt.Paths.WorkDir, "other.txt", "on other\n")
	fixtureRemoveWorktree(t, repo, otherWt.Paths.WorkDir)

	// DEMO-1 (Topic: main) checks main, not master; orphaned branches for
	// unrecorded task 99 fall back to default_target_branch (master).
	gittest.PublishRef(t, repo, "refs/heads/task/demo-1-in-main", mainTip, git.ID{})
	gittest.PublishRef(t, repo, "refs/heads/task/demo-1-not-in-main", otherTip, git.ID{})
	gittest.PublishRef(t, repo, "refs/heads/task/demo-99-in-master", masterTip, git.ID{})
	gittest.PublishRef(t, repo, "refs/heads/task/demo-99-only-in-main", mainTip, git.ID{})

	for _, apply := range []bool{false, true} {
		args, action := []string{"cleanup"}, "Would remove"
		if apply {
			args, action = append(args, "--apply"), "Removed"
		}
		cleanupOut := run(t, root, args...)
		for _, want := range []string{
			action + " branch task/demo-1-in-main",
			"Keep branch task/demo-1-not-in-main: branch is not merged into local main",
			action + " branch task/demo-99-in-master",
			"Keep branch task/demo-99-only-in-main: branch is not merged into local master",
		} {
			if !strings.Contains(cleanupOut, want+"\n") {
				t.Fatalf("%v missing %q in:\n%s", args, want, cleanupOut)
			}
		}
	}
	if fixtureHasBranch(t, repo, "task/demo-1-in-main") || fixtureHasBranch(t, repo, "task/demo-99-in-master") {
		t.Fatal("cleanup --apply did not remove eligible branches")
	}
	if !fixtureHasBranch(t, repo, "task/demo-1-not-in-main") || !fixtureHasBranch(t, repo, "task/demo-99-only-in-main") {
		t.Fatal("cleanup --apply removed unmerged branches")
	}
}

func TestDefaultTargetBranchMissingRefusedAndSymbolicRejected(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixtureWith(t, "master", "prefix: DEMO\ndefault_target_branch: trunk\n")
	repo, root := wf.repo, wf.root

	// Missing trunk is tolerated by init and create.
	if got := strings.TrimSpace(run(t, root, "init")); got != filepath.Join(root, "tasks") {
		t.Fatalf("init with missing trunk: %q", got)
	}
	run(t, root, "create", "Needs trunk", "--body", "Default target is missing.")
	run(t, root, "create", "Custom from missing trunk", "--topic", "feat/x", "--body", "Needs trunk as base.")

	// Launching DEMO-1 refuses to auto-create default_target_branch (trunk).
	if _, err := wf.invokePi(context.Background(), root, func(_ context.Context, _ process.Command) process.Result {
		t.Fatal("Pi ran when default_target_branch was missing")
		return process.Result{}
	}, "run", "1"); err == nil || !strings.Contains(err.Error(), "read local trunk") {
		t.Fatalf("run 1 with missing trunk: %v", err)
	}
	if fixtureHasBranch(t, repo, "trunk") {
		t.Fatal("auto-created missing default_target_branch trunk")
	}

	// Launching DEMO-2 refuses to create topic feat/x when trunk is missing.
	if _, err := wf.invokePi(context.Background(), root, func(_ context.Context, _ process.Command) process.Result {
		t.Fatal("Pi ran when default_target_branch base was missing")
		return process.Result{}
	}, "run", "2"); err == nil || !strings.Contains(err.Error(), "read local trunk") {
		t.Fatalf("run 2 with missing trunk: %v", err)
	}
	if fixtureHasBranch(t, repo, "feat/x") {
		t.Fatal("created topic branch without default_target_branch")
	}

	// Symbolic default_target_branch is rejected by init / store verification.
	writeFixtureSymbolicRef(t, repo, "refs/heads/trunk", "refs/heads/master")
	if _, _, err := invoke(root, "", "init"); err == nil || !strings.Contains(err.Error(), "trunk must be a direct branch to verify task history independence") {
		t.Fatalf("symbolic default_target_branch: %v", err)
	}
}

func TestDefaultTargetBranchChangeDuringRunRejectsMerge(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root

	run(t, root, "create", "Default target run", "--body", "Targets default branch.")
	initial := fixtureRevision(t, repo, mainRef)
	gittest.PublishRef(t, repo, masterRef, initial, git.ID{})

	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		wt := piWorktree(t, child)
		commitImplementation(t, wt, "work.txt", "implemented\n")
		// Change default_target_branch on refs/heads/tasks while Pi is running.
		commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
		return process.Result{}
	}, "run", "1")
	if err == nil || !strings.Contains(err.Error(), `topic changed during the run from "main" to "master"`) {
		t.Fatalf("run 1 did not reject retargeted default_target_branch: %v\n%s", err, out)
	}
	if got := fixtureRevision(t, repo, mainRef); got != initial {
		t.Fatalf("main moved to %s, want %s", got, initial)
	}
	if got := fixtureRevision(t, repo, masterRef); got != initial {
		t.Fatalf("master moved to %s, want %s", got, initial)
	}
	assertTaskStatus(t, root, 1, "active")
}

func TestDefaultTargetBranchChangeWhileWaitingOnMergeLock(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)

	run(t, root, "create", "Default target merge lock", "--body", "Targets default branch.")
	initial := fixtureRevision(t, repo, mainRef)
	gittest.PublishRef(t, repo, masterRef, initial, git.ID{})
	worktree := filepath.Join(t.TempDir(), "task")
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
	commitImplementation(t, worktree, "feature.txt", "task change\n")

	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	mergeLock, err := state.Acquire(context.Background(), filepath.Join(directory, "merge.lock"))
	if err != nil {
		t.Fatal(err)
	}
	defer mergeLock.Close()

	done := make(chan error, 1)
	go func() {
		done <- Run(context.Background(), root, []string{"merge", "1"}, IO{Out: io.Discard, Err: io.Discard})
	}()

	// Wait until `tasks merge 1` has loaded startup config, taken the task lock,
	// and blocked waiting on merge.lock.
	deadline := time.Now().Add(5 * time.Second)
	for {
		held, err := lockHeld(taskLockPath(directory, "EXAMPLE", 1))
		if err != nil {
			t.Fatal(err)
		}
		if held {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for merge to acquire task lock")
		}
		time.Sleep(5 * time.Millisecond)
	}

	// Update default_target_branch while merge is waiting on merge.lock, then release it.
	commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
	if err := mergeLock.Close(); err != nil {
		t.Fatal(err)
	}

	err = <-done
	if err == nil || !strings.Contains(err.Error(), `topic changed from "main" to "master"`) {
		t.Fatalf("merge did not reject default_target_branch change while waiting on merge.lock: %v", err)
	}
	if got := fixtureRevision(t, repo, mainRef); got != initial {
		t.Fatalf("main moved to %s, want %s", got, initial)
	}
	if got := fixtureRevision(t, repo, masterRef); got != initial {
		t.Fatalf("master moved to %s, want %s", got, initial)
	}
	assertTaskStatus(t, root, 1, "open")
}

func TestDefaultTargetBranchChangeDuringPreMergeHook(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)

	run(t, root, "create", "Default target hook", "--body", "Targets default branch.")
	base := fixtureRevision(t, repo, mainRef)
	gittest.PublishRef(t, repo, masterRef, base, git.ID{})
	mainTip := commitImplementation(t, root, "destination.txt", "destination change\n")
	worktree := filepath.Join(t.TempDir(), "task")
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, base.String())
	commitImplementation(t, worktree, "feature.txt", "task change\n")

	hooks := t.TempDir()
	setFixtureConfig(t, repo, "core.hooksPath", hooks)
	if err := os.WriteFile(filepath.Join(hooks, "pre-merge-commit"), []byte("#!/bin/sh\nexit 0\n"), 0700); err != nil {
		t.Fatal(err)
	}
	var called bool
	err := Run(context.Background(), root, []string{"merge", "1"}, IO{
		Out: io.Discard, Err: io.Discard,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			if filepath.Base(child.Args[0]) != "pre-merge-commit" {
				t.Fatalf("unexpected command: %q", child.Args)
			}
			called = true
			commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
			return process.Result{}
		}),
	})
	if !called || err == nil || !strings.Contains(err.Error(), `topic changed from "main" to "master"`) {
		t.Fatalf("merge did not reject default_target_branch change in pre-merge-commit: %v (hook called: %v)", err, called)
	}
	if got := fixtureRevision(t, repo, mainRef); got != mainTip {
		t.Fatalf("main moved to %s, want %s", got, mainTip)
	}
	if got := fixtureRevision(t, repo, masterRef); got != base {
		t.Fatalf("master moved to %s, want %s", got, base)
	}
	if err := setResultForTopic(context.Background(), repo, "EXAMPLE", 1, "merged", "", "main"); err == nil || !strings.Contains(err.Error(), `topic changed from "main" to "master"`) {
		t.Fatalf("setResultForTopic allowed marking merged after default_target_branch change: %v", err)
	}
	assertTaskStatus(t, root, 1, "open")
}

func TestDefaultTargetBranchChangeDuringCleanupApplyAndPreview(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)

	run(t, root, "create", "Default target task", "--body", "Targets default branch.")
	base := fixtureRevision(t, repo, mainRef)
	gittest.PublishRef(t, repo, masterRef, base, git.ID{})
	mainOnly := commitImplementation(t, root, "main-only.txt", "only on main\n")

	// Both task 1 (ticket without Topic:) and task 99 (orphaned branch without a
	// ticket) are merged into main, but NOT merged into master.
	const taskBranch = "task/example-1"
	const orphanBranch = "task/example-99"
	gittest.PublishRef(t, repo, "refs/heads/"+taskBranch, mainOnly, git.ID{})
	gittest.PublishRef(t, repo, "refs/heads/"+orphanBranch, mainOnly, git.ID{})

	// Simulate an apply pass started while default_target_branch is main.
	applyPass := &cleanupPass{repo: repo, prefix: "EXAMPLE", apply: true}
	defer applyPass.close()

	for _, n := range []int{1, 99} {
		target, err := applyPass.destinationForApply(n)
		if err != nil || target.destination != "main" || target.defaultTarget != "main" {
			t.Fatalf("initial destinationForApply(%d) = %+v, %v; want main", n, target, err)
		}
	}

	// Change default_target_branch to master mid-pass; destinationForApply must
	// reload from the fresh pinned refs/heads/tasks commit for both tickets
	// without Topic: and orphaned branches.
	masterMeta := commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
	for _, tc := range []struct {
		n      int
		branch string
	}{
		{1, taskBranch},
		{99, orphanBranch},
	} {
		target, err := applyPass.destinationForApply(tc.n)
		if err != nil || target.destination != "master" || target.defaultTarget != "master" || target.metadata != masterMeta {
			t.Fatalf("post-update destinationForApply(%d) = %+v, %v; want master at %s", tc.n, target, err, masterMeta)
		}
		err = cleanMergedBranch(repo, "refs/heads/"+tc.branch, git.Reference{ID: mainOnly}, nil, "EXAMPLE", target, true, applyPass)
		if err == nil || !strings.Contains(err.Error(), "branch is not merged into local master") {
			t.Fatalf("cleanMergedBranch(%s) = %v; want unmerged against master", tc.branch, err)
		}
		if !fixtureHasBranch(t, repo, tc.branch) {
			t.Fatalf("%s was deleted despite not being merged into updated default_target_branch", tc.branch)
		}
	}

	// Preview pass must likewise resolve default_target_branch at the pinned
	// refs/heads/tasks commit for both tickets without Topic: and orphaned branches.
	previewPass := &cleanupPass{repo: repo, prefix: "EXAMPLE"}
	defer previewPass.close()
	previewPass.setPreviewCandidates(nil, []string{"refs/heads/" + taskBranch, "refs/heads/" + orphanBranch}, func(n int) bool { return n != 0 })
	for _, n := range []int{1, 99} {
		target, err := previewPass.destination(n)
		if err != nil || target.destination != "master" || target.defaultTarget != "master" || target.metadata != masterMeta {
			t.Fatalf("preview destination(%d) = %+v, %v; want master at %s", n, target, err, masterMeta)
		}
	}

	// Changing default_target_branch AFTER destination selection must be rejected
	// by the metadata ref precondition for both worktree and branch removals.
	commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: main\n")
	wtPath := filepath.Join(t.TempDir(), "task-1")
	fixtureAddWorktree(t, repo, wtPath, taskBranch)
	entry, err := findCheckout(repo, root, "EXAMPLE", 1, wtPath, nil)
	if err != nil {
		t.Fatal(err)
	}
	target1, err := cleanupDestination(repo, "EXAMPLE", 1)
	if err != nil || target1.destination != "main" {
		t.Fatalf("cleanupDestination(1) = %+v, %v; want main", target1, err)
	}
	target99, err := cleanupDestination(repo, "EXAMPLE", 99)
	if err != nil || target99.destination != "main" {
		t.Fatalf("cleanupDestination(99) = %+v, %v; want main", target99, err)
	}
	commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")

	var changed *git.ChangedError
	if err := cleanMergedWithPreview(repo, entry, root, "EXAMPLE", target1, true, nil); !errors.As(err, &changed) || changed.Name != store.Branch || changed.Expected != target1.metadata {
		t.Fatalf("cleanMergedWithPreview after default_target_branch change = %v; want stale metadata rejection", err)
	}
	if _, err := os.Stat(wtPath); err != nil {
		t.Fatalf("worktree %s was removed after stale metadata: %v", wtPath, err)
	}
	changed = nil
	if err := cleanMergedBranch(repo, "refs/heads/"+orphanBranch, git.Reference{ID: mainOnly}, nil, "EXAMPLE", target99, true, nil); !errors.As(err, &changed) || changed.Name != store.Branch || changed.Expected != target99.metadata {
		t.Fatalf("cleanMergedBranch after default_target_branch change = %v; want stale metadata rejection", err)
	}
	if !fixtureHasBranch(t, repo, orphanBranch) {
		t.Fatalf("%s was removed after stale metadata", orphanBranch)
	}
}

func runInteractiveWithMidEditHook(t *testing.T, root string, baseEnv []string, content string, hook func(), args ...string) (string, string, error) {
	t.Helper()
	syncDir := t.TempDir()
	readyFile := filepath.Join(syncDir, "ready")
	proceedFile := filepath.Join(syncDir, "proceed")
	env := testutil.EnvWithOverrides(baseEnv,
		"TASK_TEST_EDITOR_MODE=wait-proceed",
		"TASK_TEST_READY_FILE="+readyFile,
		"TASK_TEST_PROCEED_FILE="+proceedFile,
		"TASK_TEST_CONTENT="+content,
	)
	type result struct {
		out, diag string
		err       error
	}
	done := make(chan result, 1)
	go func() {
		out, diag, err := uiTerminalEnv(t, root, env, args...)
		done <- result{out: out, diag: diag, err: err}
	}()
	deadline := time.Now().Add(5 * time.Second)
	for {
		if _, err := os.Stat(readyFile); err == nil {
			break
		}
		select {
		case res := <-done:
			return res.out, res.diag, res.err
		default:
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for editor ready on %v", args)
		}
		time.Sleep(5 * time.Millisecond)
	}
	hook()
	testutil.WriteFile(t, proceedFile, []byte("go\n"))
	res := <-done
	return res.out, res.diag, res.err
}

func TestDefaultTargetBranchChangeDuringCreateEditor(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	gittest.PublishRef(t, repo, masterRef, fixtureRevision(t, repo, mainRef), git.ID{})
	_, _, baseEnv := editorEnv(t)

	// Start `tasks create --topic main` when default_target_branch is main, then
	// switch default_target_branch to master while the body editor is open.
	// Because main is no longer the default at the pinned commit, Topic: main must be recorded.
	_, _, err := runInteractiveWithMidEditHook(t, root, baseEnv, "Body for main topic.\n", func() {
		commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
	}, "create", "Explicit main after retarget", "--topic", "main")
	if err != nil {
		t.Fatalf("create --topic main: %v", err)
	}
	if raw := run(t, root, "show", "1", "--raw"); !strings.Contains(raw, "\nStatus: open\nTopic: main\n") {
		t.Fatalf("EXAMPLE-1 should record Topic: main after default changed to master:\n%s", raw)
	}

	// Reset default_target_branch to main, then start `tasks create --topic master`
	// and switch default_target_branch to master while the body editor is open.
	// Because master IS the default at the pinned commit, Topic: must be omitted.
	commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: main\n")
	_, _, err = runInteractiveWithMidEditHook(t, root, baseEnv, "Body for new default.\n", func() {
		commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
	}, "create", "Matches new default", "--topic", "master")
	if err != nil {
		t.Fatalf("create --topic master: %v", err)
	}
	if raw := run(t, root, "show", "2", "--raw"); strings.Contains(raw, "Topic:") {
		t.Fatalf("EXAMPLE-2 should omit Topic: after default changed to master:\n%s", raw)
	}
}

func TestDefaultTargetBranchChangeDuringEditEditor(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	gittest.PublishRef(t, repo, masterRef, fixtureRevision(t, repo, mainRef), git.ID{})
	run(t, root, "create", "Editable task", "--body", "Original body.")
	_, _, baseEnv := editorEnv(t)

	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock1, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

	// Start `tasks edit 1` when default_target_branch is main (ticket omits Topic:).
	// While the editor is open and task 1 is locked, switch default_target_branch
	// to master. Adding Topic: main now changes the effective destination from
	// master to main and must be blocked by the task lock.
	_, _, err = runInteractiveWithMidEditHook(t, root, baseEnv, "# EXAMPLE-1: Editable task\n\nStatus: open\nTopic: main\n\n## Description\n\nRetargeted to main.\n", func() {
		commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
	}, "edit", "1")
	if err == nil || !strings.Contains(err.Error(), "change topic:") {
		t.Fatalf("edit adding Topic: main after default changed to master while locked: %v", err)
	}

	// Reset default_target_branch to main, then start `tasks edit 1` again while
	// task 1 is locked and switch default_target_branch to master mid-edit.
	// Adding Topic: master matches the pinned default (master), so it is not a
	// topic change and succeeds even while locked.
	commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: main\n")
	_, _, err = runInteractiveWithMidEditHook(t, root, baseEnv, "# EXAMPLE-1: Editable task\n\nStatus: open\nTopic: master\n\n## Description\n\nExplicit master.\n", func() {
		commitTasksConfig(t, repo, "prefix: EXAMPLE\ndefault_target_branch: master\n")
	}, "edit", "1")
	if err != nil {
		t.Fatalf("edit adding Topic: master matching new default while locked: %v", err)
	}
	if raw := run(t, root, "show", "1", "--raw"); !strings.Contains(raw, "\nTopic: master\n") {
		t.Fatalf("EXAMPLE-1 after edit:\n%s", raw)
	}

	// Releasing the lock allows retargeting to Topic: main.
	if err := lock1.Close(); err != nil {
		t.Fatal(err)
	}
	_, _, err = uiTerminalEnv(t, root, testutil.EnvWithOverrides(baseEnv,
		"TASK_TEST_CONTENT=# EXAMPLE-1: Editable task\n\nStatus: open\nTopic: main\n\n## Description\n\nNow on main.\n",
	), "edit", "1")
	if err != nil {
		t.Fatalf("edit retargeting to Topic: main after unlocking: %v", err)
	}
	if raw := run(t, root, "show", "1", "--raw"); !strings.Contains(raw, "\nTopic: main\n") {
		t.Fatalf("EXAMPLE-1 after unlocking edit:\n%s", raw)
	}
}
