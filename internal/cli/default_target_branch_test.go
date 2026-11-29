package cli

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/process"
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
	binary, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	capture := filepath.Join(t.TempDir(), "capture.json")
	visual := "'" + strings.ReplaceAll(binary, "'", "'\\''") + "'"
	runEdit := func(content string, args ...string) error {
		env := withEnv(nil,
			"TASK_TEST_EDITOR_HELPER=1",
			"TASK_TEST_CAPTURE="+capture,
			"VISUAL="+visual,
			"TASK_TEST_CONTENT="+content,
		)
		_, _, err := uiTerminalEnv(t, root, env, args...)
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
	ptyMaster, ptySlave, err := testutil.OpenPTY()
	if err != nil {
		t.Fatal(err)
	}
	defer testutil.ClosePTY(ptyMaster, ptySlave)
	var piErr bytes.Buffer
	err = Run(context.Background(), root, []string{"pi", "1"}, IO{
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
	setRef(t, repo, mainRef, mainTip, git.ID{})
	fixtureRemoveWorktree(t, repo, mainWt.Paths.WorkDir)

	otherWt, err := createCheckout(repo, "topic-other-", masterTip, "")
	if err != nil {
		t.Fatal(err)
	}
	otherTip := commitImplementation(t, otherWt.Paths.WorkDir, "other.txt", "on other\n")
	fixtureRemoveWorktree(t, repo, otherWt.Paths.WorkDir)

	// DEMO-1 (Topic: main) checks main, not master; orphaned branches for
	// unrecorded task 99 fall back to default_target_branch (master).
	setRef(t, repo, "refs/heads/task/demo-1-in-main", mainTip, git.ID{})
	setRef(t, repo, "refs/heads/task/demo-1-not-in-main", otherTip, git.ID{})
	setRef(t, repo, "refs/heads/task/demo-99-in-master", masterTip, git.ID{})
	setRef(t, repo, "refs/heads/task/demo-99-only-in-main", mainTip, git.ID{})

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
	systemGit(t, root, "symbolic-ref", "refs/heads/trunk", "refs/heads/master")
	if _, _, err := invoke(root, "", "init"); err == nil || !strings.Contains(err.Error(), "trunk must be a direct branch to verify task history independence") {
		t.Fatalf("symbolic default_target_branch: %v", err)
	}
}
