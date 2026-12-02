package cli

import (
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestTopicCreationIsDeferredUntilRun(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	run(t, root, "init")
	worktrees, err := repo.Worktrees()
	if err != nil {
		t.Fatal(err)
	}
	branches := fixtureBranchNames(t, repo)
	// A same-named remote-tracking ref must not provide the base.
	writeFixtureLooseRef(t, repo, "refs/remotes/origin/feature/export", fixtureRevision(t, repo, mainRef))
	run(t, root, "create", "Export", "--topic", "feature/export", "--body", "Export CSV.")
	if got := run(t, root, "show", "1", "--raw"); !strings.Contains(got, "\nStatus: open\nTopic: feature/export\n\n") {
		t.Fatal(got)
	}
	if after, err := repo.Worktrees(); err != nil || !slices.Equal(after, worktrees) || !slices.Equal(fixtureBranchNames(t, repo), branches) {
		t.Fatal("filing created an implementation branch or checkout")
	}
	main := commitImplementation(t, root, "new-base.txt", "new local main\n")
	fixtureCreateAndSwitchBranch(t, repo, "other", "main^")
	other := commitImplementation(t, root, "other.txt", "caller branch\n")
	var implementation git.ID
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree := piWorktree(t, child)
		if fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD") != main || fixtureRevision(t, repo, "refs/heads/feature/export") != main {
			t.Fatal("topic and worktree must start at the latest local main")
		}
		implementation = commitImplementation(t, worktree, "export.txt", "done\n")
		return process.Result{}
	}, "run", "1")
	if err != nil || !strings.Contains(out, "Topic: feature/export\n") || !strings.Contains(out, "merged into local feature/export.\n") {
		t.Fatalf("%v\n%s", err, out)
	}
	assertTaskStatus(t, root, 1, "merged")
	if fixtureRevision(t, repo, "feature/export") != implementation || fixtureRevision(t, repo, mainRef) != main || fixtureRevision(t, repo, "HEAD") != other {
		t.Fatal("run must update only the recorded topic, not main or the caller")
	}
}

func TestGoUsesExistingTopicAndUpdatesItsCheckout(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	main := fixtureRevision(t, repo, mainRef)
	topicDir := filepath.Join(t.TempDir(), "topic")
	fixtureAddBranchWorktree(t, repo, "delivery", topicDir, "main")
	topic := commitImplementation(t, topicDir, ".tasks.yml", "prefix: DIFFERENT\n")
	var topicAdvance, implementation git.ID
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree := piWorktree(t, child)
		if got := fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD"); got != topic {
			t.Fatalf("started at %s, want existing topic %s", got, topic)
		}
		if got := run(t, topicDir, "show", "EXAMPLE-1", "--raw"); !strings.Contains(got, "\nStatus: active\nTopic: delivery\n") {
			t.Fatal(got)
		}
		implementation = commitImplementation(t, worktree, "delivery.txt", "done\n")
		topicAdvance = commitImplementation(t, topicDir, "meanwhile.txt", "topic moved\n")
		return process.Result{}
	}, "go", "Deliver", "--topic=delivery")
	if err != nil || !strings.Contains(out, "merged into local delivery.\n") {
		t.Fatalf("%v\n%s", err, out)
	}
	if got := fixtureParents(t, openFixtureRepo(t, topicDir), "HEAD"); !slices.Equal(got, []git.ID{topicAdvance, implementation}) {
		t.Fatalf("wrong topic merge parents: %v", got)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(topicDir, "delivery.txt"))); got != "done\n" {
		t.Fatal(got)
	}
	if fixtureRevision(t, repo, mainRef) != main {
		t.Fatal("topic merge changed main ref")
	}
	assertFixtureClean(t, root)
}

func TestRerunMergedTopicTaskStartsAtCurrentTopicTip(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	main := fixtureRevision(t, repo, mainRef)
	fixtureCreateAndSwitchBranch(t, repo, "delivery", "HEAD")
	setFixtureConfig(t, repo, "merge.ff", "only")
	run(t, root, "create", "Deliver", "--topic", "delivery", "--body", "Topic only.")

	var worktree, branch string
	var first git.ID
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree = piWorktree(t, child)
		branch = fixtureHead(t, openFixtureRepo(t, worktree)).Branch
		first = commitImplementation(t, worktree, "first.txt", "first run\n")
		return process.Result{}
	}, "run", "1")
	if err != nil || fixtureRevision(t, repo, "delivery") != first {
		t.Fatalf("first run did not merge: %v\n%s", err, out)
	}
	if _, err := os.Stat(worktree); !os.IsNotExist(err) {
		t.Fatalf("checkout retained after merge: %v", err)
	}
	topic := commitImplementation(t, root, "meanwhile.txt", "delivery advanced\n")

	var second git.ID
	out, err = wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree := piWorktree(t, child)
		if head := fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD"); head != topic {
			t.Fatalf("rerun started at %s, want current topic tip %s", head, topic)
		}
		second = commitImplementation(t, worktree, "second.txt", "second run\n")
		return process.Result{}
	}, "run", "1")
	if err != nil || fixtureRevision(t, repo, "delivery") != second {
		t.Fatalf("rerun did not fast-forward delivery: %v\n%s", err, out)
	}
	assertTaskStatus(t, root, 1, "merged")
	if fixtureRevision(t, repo, branch) != first || fixtureRevision(t, repo, mainRef) != main {
		t.Fatal("rerun changed the old task branch or main")
	}
}

func TestTopicReviewResumeAndExplicitMerge(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	main := fixtureRevision(t, repo, mainRef)
	topicDir := filepath.Join(t.TempDir(), "topic")
	fixtureAddBranchWorktree(t, repo, "review", topicDir, "main")
	topicRepo := openFixtureRepo(t, topicDir)
	topic := commitImplementation(t, topicDir, "review.txt", "topic base\n")
	run(t, root, "create", "Review me", "--topic", "review", "--body", "Review before merging.")
	var worktree, branch string
	var implementation git.ID
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree = piWorktree(t, child)
		branch = fixtureHead(t, openFixtureRepo(t, worktree)).Branch
		implementation = commitImplementation(t, worktree, "feature.txt", "done\n")
		return process.Result{}
	}, "run", "1", "--no-merge")
	if err != nil || !strings.Contains(out, "ready for review") || fixtureRevision(t, topicRepo, "HEAD") != topic {
		t.Fatalf("review run must not merge: %v\n%s", err, out)
	}
	for _, retained := range []bool{false, true} {
		if retained {
			fixtureRemoveWorktree(t, repo, worktree)
		}
		out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			current := piWorktree(t, child)
			head := fixtureHead(t, openFixtureRepo(t, current))
			if (!retained && current != worktree) || head.Branch != branch || head.ID != implementation {
				t.Fatal("did not resume existing task branch or checkout")
			}
			worktree = current
			return process.Result{}
		}, "run", "1", "--no-merge")
		if err != nil {
			t.Fatalf("%v\n%s", err, out)
		}
	}
	unsaved := filepath.Join(topicDir, "unsaved.txt")
	testutil.WriteFile(t, unsaved, []byte("keep\n"))
	fails(t, root, "worktree is dirty: review", "merge", "1")
	if fixtureRevision(t, topicRepo, "HEAD") != topic || string(testutil.ReadFile(t, unsaved)) != "keep\n" {
		t.Fatal("failed merge modified the topic")
	}
	if err := os.Remove(unsaved); err != nil {
		t.Fatal(err)
	}
	if out := run(t, root, "merge", "1"); !strings.Contains(out, "merged into local review.\n") {
		t.Fatal(out)
	}
	if fixtureRevision(t, topicRepo, "HEAD") != implementation || fixtureRevision(t, repo, mainRef) != main {
		t.Fatal("explicit merge must update only the topic")
	}
}

func TestUncheckedOutTopicEnforcesSignaturePolicy(t *testing.T) {
	t.Parallel()
	tests := []struct {
		name, policy, failure string
	}{
		{"signing", "[merge]\nff = false\n[commit]\ngpgSign = true\n[gpg]\nformat = openpgp\n[gpg \"openpgp\"]\nprogram = ./topic-signer\n", "topic signer refused"},
		{"verification", "[merge]\nverifySignatures = true\n", "verify incoming commit signature"},
		{"invalid policy", "[merge]\nverifySignatures = invalid\n", "merge.verifysignatures"},
		{"ignore caller policy", "[merge]\nverifySignatures = false\n", ""},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			repo, root := wf.repo, wf.root
			const topic = "release/delivery"
			run(t, root, "create", "Deliver", "--topic", topic, "--body", "Topic only.")
			base := fixtureRevision(t, repo, mainRef)
			gittest.PublishRef(t, repo, "refs/heads/"+topic, base, git.ID{})
			source := filepath.Join(t.TempDir(), "task")
			fixtureAddBranchWorktree(t, repo, "task/example-1", source, topic)
			implementation := commitImplementation(t, source, "delivery.txt", "done\n")

			common := filepath.Join(root, ".git")
			if test.name == "signing" {
				if err := os.WriteFile(filepath.Join(common, "topic-signer"), []byte("#!/bin/sh\necho 'topic signer refused' >&2\nexit 1\n"), 0700); err != nil {
					t.Fatal(err)
				}
			}
			testutil.WriteFile(t, filepath.Join(common, "topic-policy"), []byte(test.policy))
			if err := repo.SetLocalConfig("includeIf.onbranch:release/.path", "topic-policy"); err != nil {
				t.Fatal(err)
			}
			if test.failure == "" {
				setFixtureConfig(t, repo, "extensions.worktreeConfig", "true")
				// Exercise a worktree config written by Git itself.
				testutil.RunGit(t, source, "config", "--worktree", "merge.verifySignatures", "true")
				run(t, source, "merge", "1")
				if got := fixtureRevision(t, repo, topic); got != implementation {
					t.Fatalf("expected %s to fast-forward to %s, got %s", topic, implementation, got)
				}
				return
			}
			fails(t, source, test.failure, "merge", "1")
			if got := fixtureRevision(t, repo, topic); got != base {
				t.Fatalf("merge moved %s from %s to %s despite its policy", topic, base, got)
			}
			assertTaskStatus(t, root, 1, "blocked")
		})
	}
}

func TestTopicMergeResolvesSignaturesInDestinationContext(t *testing.T) {
	t.Parallel()
	tests := []struct {
		name       string
		topic      string
		checkedOut bool
		ff         bool
		sign       bool
		wantActor  string
	}{
		{name: "onbranch-ff", topic: "release/delivery", checkedOut: false, ff: true, wantActor: "Release Actor <release@example.invalid>"},
		{name: "onbranch-no-ff", topic: "release/delivery", checkedOut: false, ff: false, wantActor: "Release Actor <release@example.invalid>"},
		{name: "onbranch-no-ff-signed", topic: "release/delivery", checkedOut: false, ff: false, sign: true, wantActor: "Release Actor <release@example.invalid>"},
		{name: "worktree-ff", topic: "delivery", checkedOut: true, ff: true, wantActor: "Topic Worktree <worktree@example.invalid>"},
		{name: "worktree-no-ff", topic: "delivery", checkedOut: true, ff: false, wantActor: "Topic Worktree <worktree@example.invalid>"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			repo, root := wf.repo, wf.root
			setFixtureConfig(t, repo, "core.logAllRefUpdates", "true")
			run(t, root, "create", "Deliver", "--topic", tc.topic, "--body", "Topic only.")
			base := fixtureRevision(t, repo, mainRef)
			gittest.PublishRef(t, repo, "refs/heads/"+tc.topic, base, git.ID{})

			source := filepath.Join(t.TempDir(), "task")
			fixtureAddBranchWorktree(t, repo, "task/example-1", source, tc.topic)
			implementation := commitImplementation(t, source, "delivery.txt", "done\n")

			common := fixturePaths(t, repo).CommonDir
			setFixtureConfig(t, repo, "extensions.worktreeConfig", "true")
			// Give the caller checkout a distinct worktree identity and remove the
			// shared identity so any accidental fallback to caller or detached
			// scratch worktree configuration fails or records the wrong actor.
			writeFixtureWorktreeConfig(t, source, "[user]\n\tname = Caller Actor\n\temail = caller@example.invalid\n")
			unsetFixtureLocalConfig(t, repo, "user.name", "user.email")

			testutil.WriteFile(t, filepath.Join(common, "tasks-identity"), []byte("[user]\n\tname = Tasks Metadata\n\temail = tasks@example.invalid\n"))
			setFixtureConfig(t, repo, "includeIf.onbranch:tasks.path", "tasks-identity")

			var signerArgsPath string
			if tc.checkedOut {
				topicDir := filepath.Join(t.TempDir(), "topic")
				fixtureAddWorktree(t, repo, topicDir, tc.topic)
				topicConfig := "[user]\n\tname = Topic Worktree\n\temail = worktree@example.invalid\n"
				if !tc.ff {
					topicConfig += "[merge]\n\tff = false\n"
				}
				writeFixtureWorktreeConfig(t, topicDir, topicConfig)
			} else {
				var topicConfig strings.Builder
				topicConfig.WriteString("[user]\n\tname = Release Actor\n\temail = release@example.invalid\n")
				if !tc.ff {
					topicConfig.WriteString("[merge]\n\tff = false\n")
				}
				if tc.sign {
					signerArgsPath = filepath.Join(t.TempDir(), "signer-args.txt")
					signer := filepath.Join(common, "topic-signer")
					script := "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"" + signerArgsPath + "\"\nprintf '%s\\n' '-----BEGIN PGP SIGNATURE-----' 'fake' '-----END PGP SIGNATURE-----'\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0000000000000000000000000000000000000000\\n' >&2\n"
					if err := os.WriteFile(signer, []byte(script), 0700); err != nil {
						t.Fatal(err)
					}
					topicConfig.WriteString("[commit]\n\tgpgSign = true\n[gpg]\n\tformat = openpgp\n[gpg \"openpgp\"]\n\tprogram = ./topic-signer\n")
				}
				testutil.WriteFile(t, filepath.Join(common, "release-identity"), []byte(topicConfig.String()))
				setFixtureConfig(t, repo, "includeIf.onbranch:release/.path", "release-identity")
			}

			run(t, source, "merge", "1")
			assertTaskStatus(t, root, 1, "merged")

			tip := fixtureRevision(t, repo, tc.topic)
			if tc.ff {
				if tip != implementation {
					t.Fatalf("expected fast-forward to %s, got %s", implementation, tip)
				}
			} else {
				if tip == implementation {
					t.Fatalf("expected merge commit, got fast-forward to %s", tip)
				}
				if parents := fixtureParents(t, repo, tc.topic); !slices.Equal(parents, []git.ID{base, implementation}) {
					t.Fatalf("parents = %v, want [%s %s]", parents, base, implementation)
				}
				gotActors := testutil.RunGit(t, root, "log", "-1", "--format=%an <%ae>|%cn <%ce>", tip.String())
				wantActors := tc.wantActor + "|" + tc.wantActor
				if gotActors != wantActors {
					t.Fatalf("merge commit actors = %q, want %q", gotActors, wantActors)
				}
				if tc.sign {
					signerArgs := string(testutil.ReadFile(t, signerArgsPath))
					if !strings.Contains(signerArgs, "\n-bsau\n"+tc.wantActor+"\n") {
						t.Fatalf("signer did not receive destination default key %q:\n%s", tc.wantActor, signerArgs)
					}
				}
			}

			reflogPath := filepath.Join(common, "logs", "refs", "heads", filepath.FromSlash(tc.topic))
			reflog := string(testutil.ReadFile(t, reflogPath))
			lines := strings.Split(strings.TrimSpace(reflog), "\n")
			last := lines[len(lines)-1]
			if !strings.Contains(last, tc.wantActor) || !strings.HasSuffix(last, "\ttask merge") {
				t.Fatalf("reflog last line = %q, want actor %q with task merge", last, tc.wantActor)
			}
			if strings.Contains(last, "Caller Actor") || strings.Contains(last, "Tasks Metadata") {
				t.Fatalf("reflog leaked non-destination actor: %q", last)
			}
		})
	}
}

func TestTopicCleanupUsesEachRecordedDestination(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	main := fixtureRevision(t, repo, mainRef)
	run(t, root, "create", "Topic work", "--topic", "delivery", "--body", "Topic only.")
	run(t, root, "create", "Default work", "--topic", "main", "--body", "Use main.")
	if got := run(t, root, "show", "2", "--raw"); strings.Contains(got, "\nTopic:") {
		t.Fatal(got)
	}
	gittest.PublishRef(t, repo, "refs/heads/delivery", main, git.ID{})
	worktree := filepath.Join(filepath.Dir(root), "task")
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "delivery")
	implementation := commitImplementation(t, worktree, "topic-only.txt", "not in main\n")
	gittest.PublishRef(t, repo, "refs/heads/task/example-2", implementation, git.ID{})
	tree := fixtureRootTree(t, repo, implementation)
	who, err := repo.Signatures()
	if err != nil {
		t.Fatal(err)
	}
	rewritten, err := repo.WriteCommit(tree, []git.ID{main}, who.Author, who.Committer, "integrate the task via a different commit\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, "refs/heads/delivery", rewritten, main)

	for _, args := range [][]string{{"cleanup"}, {"cleanup", "--apply"}} {
		out := run(t, root, args...)
		action := "Would remove"
		if len(args) == 2 {
			action = "Removed"
		}
		for _, want := range []string{action + " " + worktree, action + " branch task/example-1", "Keep branch task/example-2: branch is not merged into local main"} {
			if !strings.Contains(out, want+"\n") {
				t.Fatalf("missing %q in:\n%s", want, out)
			}
		}
	}
	if _, err := os.Stat(worktree); !os.IsNotExist(err) {
		t.Fatalf("topic checkout not removed: %v", err)
	}
	if fixtureHasBranch(t, repo, "task/example-1") || fixtureRevision(t, repo, mainRef) != main || fixtureRevision(t, repo, "delivery") != rewritten {
		t.Fatal("cleanup removed the wrong branch or changed a destination")
	}
}

func TestMissingTopicKeepsExistingWork(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	run(t, root, "create", "Restore topic", "--topic", "missing", "--body", "Do not fall back to main.")
	worktree := filepath.Join(t.TempDir(), "task")
	// The task tip is in main. Falling back would allow both merge and cleanup.
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
	for _, retained := range []bool{false, true} {
		if retained {
			fixtureRemoveWorktree(t, repo, worktree)
		}
		out, err := wf.invokePi(context.Background(), root, func(context.Context, process.Command) process.Result {
			t.Fatal("Pi launched with a missing topic")
			return process.Result{}
		}, "run", "1")
		if err == nil || !strings.Contains(err.Error(), `recorded topic "missing" is missing`) {
			t.Fatalf("%v\n%s", err, out)
		}
		fails(t, root, `recorded topic "missing" is missing`, "merge", "1")
		if out := run(t, root, "cleanup", "1", "--apply"); strings.Contains(out, "Removed") || !strings.Contains(out, `Keep branch task/example-1: recorded topic "missing" is missing`) {
			t.Fatal(out)
		}
		if !fixtureHasBranch(t, repo, "task/example-1") || fixtureHasBranch(t, repo, "missing") {
			t.Fatal("lost the task branch or created the missing topic")
		}
	}
}

func TestPiCreatesTopicWithoutMerging(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	run(t, root, "create", "Interactive", "--topic", "interactive", "--body", "Write the implementation.")
	main := commitImplementation(t, root, "new-base.txt", "latest main\n")
	slave, _ := testutil.CapturePTY(t, 0)
	var worktree string
	err := Run(context.Background(), root, []string{"pi", "1"}, IO{In: slave, Out: slave, Env: wf.env, Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
		worktree = piWorktree(t, child)
		if fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD") != main {
			t.Fatal("Pi did not start from the new topic")
		}
		commitImplementation(t, worktree, "interactive.txt", "done\n")
		return process.Result{}
	})})
	if err != nil {
		t.Fatal(err)
	}
	assertTaskStatus(t, root, 1, "done")
	if fixtureRevision(t, repo, "interactive") != main || fixtureRevision(t, repo, mainRef) != main {
		t.Fatal("interactive run merged implementation work")
	}
	testutil.ReadFile(t, filepath.Join(worktree, "interactive.txt"))
}

func TestTopicEditRespectsTaskLock(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	repo, root := ef.repo, ef.root
	run(t, root, "create", "Retarget me", "--topic", "before", "--body", "Original")
	original := run(t, root, "show", "1", "--raw")
	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()

	revised := strings.Replace(original, "Topic: before", "Topic: after", 1)
	ef.setEnv("TASK_TEST_CONTENT=" + revised)
	if _, err := ef.runTerminal(t, root, "edit", "1"); err == nil || !strings.Contains(err.Error(), "change topic: EXAMPLE-1 already has a running") {
		t.Fatalf("retarget under task lock: %v", err)
	}
	if got := run(t, root, "show", "1", "--raw"); got != original {
		t.Fatalf("blocked edit changed task: %s", got)
	}
	ef.setEnv("TASK_TEST_CONTENT=" + strings.Replace(original, "Original", "Revised body", 1))
	if _, err := ef.runTerminal(t, root, "edit", "1"); err != nil {
		t.Fatalf("body-only edit unexpectedly blocked: %v", err)
	}
	lock.Close()
	ef.setEnv("TASK_TEST_CONTENT=" + revised)
	if _, err := ef.runTerminal(t, root, "edit", "1"); err != nil {
		t.Fatalf("retarget after releasing lock: %v", err)
	}
	if got := run(t, root, "show", "1", "--raw"); got != revised {
		t.Fatalf("retarget did not publish: %s", got)
	}
}

func TestMergeRechecksTopicAfterPreMergeHook(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	ticket := strings.TrimSpace(run(t, root, "create", "Merge me", "--topic", "before", "--body", "Original"))
	gittest.PublishRef(t, repo, "refs/heads/after", fixtureRevision(t, repo, mainRef), git.ID{})
	fixtureCreateAndSwitchBranch(t, repo, "before", "HEAD")
	before := commitImplementation(t, root, "destination.txt", "destination change\n")
	fixtureSwitchBranch(t, repo, "main")
	worktree := filepath.Join(t.TempDir(), "task")
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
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
			// Simulate a direct Git edit, outside the tasks lock protocol.
			testutil.WriteFile(t, ticket, []byte(strings.Replace(string(testutil.ReadFile(t, ticket)), "Topic: before", "Topic: after", 1)))
			commitFixtureFiles(t, filepath.Dir(ticket), "retarget task", filepath.Base(ticket))
			return process.Result{}
		}),
	})
	if !called || err == nil || !strings.Contains(err.Error(), `topic changed from "before" to "after"`) {
		t.Fatalf("merge did not reject the changed topic: %v (hook called: %v)", err, called)
	}
	if got := fixtureRevision(t, repo, "before"); got != before {
		t.Fatalf("old destination moved: %s", got)
	}
	if got := fixtureRevision(t, repo, "after"); got != fixtureRevision(t, repo, mainRef) {
		t.Fatalf("new destination moved: %s", got)
	}
	if err := setResultForTopic(context.Background(), repo, "EXAMPLE", "main", 1, "merged", "", "before"); err == nil || !strings.Contains(err.Error(), "topic changed") {
		t.Fatalf("could record merged on a different topic: %v", err)
	}
	assertTaskStatus(t, root, 1, "open")
}

func TestMergePublicationRejectsRawCommitAfterConfirmation(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	repo, root := fixture(t)
	ticket := strings.TrimSpace(run(t, root, "create", "Merge me", "--topic", "before", "--body", "Original"))
	gittest.PublishRef(t, repo, "refs/heads/before", fixtureRevision(t, repo, mainRef), git.ID{})
	base, err := destination("before").tip(repo, "main")
	if err != nil {
		t.Fatal(err)
	}
	source, err := createCheckout(repo, "example-1-", base, "")
	if err != nil {
		t.Fatal(err)
	}
	commitImplementation(t, source.Paths.WorkDir, "feature.txt", "task change\n")
	ref, err := repo.Reference(source.Head.Branch)
	if err != nil {
		t.Fatal(err)
	}
	source.Head.ID = ref.ID
	actor, err := repo.CommitterSignature()
	if err != nil {
		t.Fatal(err)
	}
	metadata, err := confirmMergeDestination(ctx, repo, "EXAMPLE", "main", 1, "before")
	if err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, ticket, []byte(strings.Replace(string(testutil.ReadFile(t, ticket)), "Topic: before", "Topic: after", 1)))
	commitFixtureFiles(t, filepath.Dir(ticket), "retarget after confirmation", filepath.Base(ticket))
	tx, err := prepareMergePublication(repo, "before", source.Head.ID, base, metadata, source.Head, actor)
	if tx != nil {
		tx.Close()
	}
	var changed *git.ChangedError
	if !errors.As(err, &changed) || changed.Name != store.Branch || changed.Expected != metadata {
		t.Fatalf("expected rejection of stale metadata, got %v", err)
	}
	if tip, err := destination("before").tip(repo, "main"); err != nil || tip != base {
		t.Fatalf("old destination moved: %s, %v", tip, err)
	}
}

func TestRecordingMergeResultRejectsRawCommitAfterRead(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	ticket := strings.TrimSpace(run(t, root, "create", "Merge me", "--topic", "before", "--body", "Original"))
	session, err := store.Begin(context.Background(), repo)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	tasks, err := session.Preview("EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()
	head, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}
	task, err := tasks.ReadWorking(1)
	if err != nil {
		t.Fatal(err)
	}
	if err := requireTaskDestination(task, "main", "before"); err != nil {
		t.Fatal(err)
	}
	result, err := store.WithStatus(task.Content, "merged")
	if err != nil {
		t.Fatal(err)
	}

	// A raw Git commit can retarget the task after the result check but
	// before the conditional write, bypassing the metadata session lock.
	retargeted := strings.Replace(task.Content, "Topic: before", "Topic: after", 1)
	testutil.WriteFile(t, ticket, []byte(retargeted))
	metadata := filepath.Dir(ticket)
	commitFixtureFiles(t, metadata, "retarget after reading task", filepath.Base(ticket))
	tasksRepo := openFixtureRepo(t, metadata)
	after := fixtureRevision(t, tasksRepo, "HEAD")
	if _, err := writeTask(session, tasks, head.ID, filepath.Base(ticket), result, "record merged for "+task.ID()); err == nil || !strings.Contains(err.Error(), "tasks ref differs from caller expectation") {
		t.Fatalf("expected stale merge result to be rejected, got %v", err)
	}
	if got := fixtureRevision(t, tasksRepo, "HEAD"); got != after {
		t.Errorf("metadata ref moved from %s to %s", after, got)
	}
	if got := string(testutil.ReadFile(t, ticket)); got != retargeted {
		t.Errorf("stale merge result changed retargeted task: %s", got)
	}
}

func TestTopicOptionRejectsTaskNamespace(t *testing.T) {
	t.Parallel()
	for _, topic := range []string{"task/example-2", "Task/other-1-build", "task/nested/branch"} {
		for _, args := range [][]string{{"go", "Title"}, {"create", "Title"}} {
			if _, err := parse(append(args, "--topic", topic)); err == nil || !strings.Contains(err.Error(), "reserved task/") {
				t.Errorf("%s accepted %q: %v", args[0], topic, err)
			}
		}
	}
}

func TestTopicOptionRejectsNonBranchValues(t *testing.T) {
	t.Parallel()
	for _, value := range []string{
		"", "HEAD", "main^", "-name", "@{-1}", "refs/heads/topic", "one two", "line\nbreak", "tasks",
		"topic\a", "topic\x1b[31m", "topic\x7f", "topic\u0080", "topic\u0085", "topic\u009b31m", "topic\u009d0;title\u009c",
	} {
		for _, args := range [][]string{{"go", "Title"}, {"create", "Title", "--body", "Description"}} {
			if _, err := parse(append(args, "--topic="+value)); err == nil || !strings.Contains(err.Error(), "local implementation branch name") {
				t.Errorf("%s accepted %q: %v", args[0], value, err)
			}
		}
	}
}

func TestDestinationTipExactCasingPackedAndSlashBranches(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	mainTip := fixtureRevision(t, repo, mainRef)
	paths := fixturePaths(t, repo)

	// Create loose slash-containing branches with distinct parent directories
	// (on case-insensitive filesystems, creating feature/ then Feature/ would
	// reuse the lowercase directory) and a symbolic alias.
	gittest.PublishRef(t, repo, "refs/heads/feature/auth", mainTip, git.ID{})
	gittest.PublishRef(t, repo, "refs/heads/Topic/Mixed", mainTip, git.ID{})
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "heads", "alias"), []byte("ref: refs/heads/main\n"))

	// Add packed-only slash-containing branch refs without loose files.
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "packed-refs"), []byte("# pack-refs with: peeled fully-peeled sorted\n"+
		mainTip.String()+" refs/heads/release/v1/auth\n"+
		mainTip.String()+" refs/heads/Release/V2/Auth\n"))

	// Exact-case loose and packed slash-containing branches resolve cleanly.
	for _, branch := range []destination{"main", "feature/auth", "Topic/Mixed", "release/v1/auth", "Release/V2/Auth"} {
		got, err := branch.tip(repo, "main")
		if err != nil || got != mainTip {
			t.Fatalf("destination(%q).tip = %s, %v; want %s", branch, got, err, mainTip)
		}
	}

	// Symbolic destination branch is rejected.
	if _, err := destination("alias").tip(repo, "main"); err == nil || !strings.Contains(err.Error(), "is a symbolic ref") {
		t.Fatalf("symbolic destination tip: %v", err)
	}

	// Wrong-case packed-only branch is always treated as missing.
	if _, err := destination("release/V1/auth").tip(repo, "main"); !git.HasCode(err, git.NotFound) || !strings.Contains(err.Error(), `recorded topic "release/V1/auth" is missing`) {
		t.Fatalf("wrong-case packed topic tip: %v", err)
	}

	// Cleanup works against a packed-only slash-containing topic branch.
	run(t, root, "create", "Packed topic", "--topic", "release/v1/auth", "--body", "Packed destination.")
	gittest.PublishRef(t, repo, "refs/heads/task/example-1", mainTip, git.ID{})
	if out := run(t, root, "cleanup", "1", "--apply"); !strings.Contains(out, "Removed branch task/example-1\n") {
		t.Fatalf("cleanup against packed slash topic:\n%s", out)
	}
	if fixtureHasBranch(t, repo, "task/example-1") {
		t.Fatal("task/example-1 was not removed against packed slash topic")
	}

	// Case-mismatch on a loose slash-containing branch (directory, leaf, and both).
	_, statErr := os.Lstat(filepath.Join(paths.CommonDir, "refs", "heads", "topic", "mixed"))
	caseInsensitive := statErr == nil

	for _, mismatched := range []destination{"topic/mixed", "Topic/mixed", "topic/Mixed"} {
		_, err := mismatched.tip(repo, "main")
		if caseInsensitive {
			want := `local branch "` + string(mismatched) + `" changed or does not match the exact branch name`
			if err == nil || git.HasCode(err, git.NotFound) || !strings.Contains(err.Error(), want) {
				t.Fatalf("case-mismatched loose tip %q on case-insensitive FS: %v", mismatched, err)
			}
		} else {
			if !git.HasCode(err, git.NotFound) || !strings.Contains(err.Error(), `recorded topic "`+string(mismatched)+`" is missing`) {
				t.Fatalf("case-mismatched loose tip %q on case-sensitive FS: %v", mismatched, err)
			}
		}
	}
	if caseInsensitive {
		// launchDestination must not treat a case-mismatched loose ref as NotFound
		// and overwrite Topic/Mixed.
		stateDir, err := operationState(repo)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := launchDestination(context.Background(), repo, stateDir, "topic/mixed", "main", true); err == nil || !strings.Contains(err.Error(), "does not match the exact branch name") {
			t.Fatalf("launchDestination with case-mismatched loose branch: %v", err)
		}
		// cleanup --apply must keep a task branch targeting a case-mismatched topic.
		run(t, root, "create", "Case mismatch", "--topic", "topic/mixed", "--body", "Mismatch.")
		gittest.PublishRef(t, repo, "refs/heads/task/example-2", mainTip, git.ID{})
		out := run(t, root, "cleanup", "2", "--apply")
		if strings.Contains(out, "Removed branch task/example-2") || !strings.Contains(out, `does not match the exact branch name`) {
			t.Fatalf("cleanup did not preserve task branch on case mismatch:\n%s", out)
		}
		if !fixtureHasBranch(t, repo, "task/example-2") {
			t.Fatal("cleanup deleted task branch despite destination case mismatch")
		}
	}
}
