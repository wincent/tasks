package cli

import (
	"bytes"
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/testutil"
)

func TestMergeHeadlinesUseDestinationWidth(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	run(t, wf.root, "create", "界界界 Review the feature", "--body", "requirements")
	if out, err := wf.invokePi(context.Background(), wf.root, func(_ context.Context, child process.Command) process.Result {
		commitImplementation(t, piWorktree(t, child), "feature.txt", "done\n")
		return process.Result{}
	}, "run", "1", "--no-merge"); err != nil {
		t.Fatalf("prepare merge: %v\n%s", err, out)
	}

	out, readOut := testutil.CapturePTY(t, 50)
	diagnostic, readDiagnostic := testutil.CapturePTY(t, 47)
	if err := Run(context.Background(), wf.root, []string{"merge", "1"}, IO{Out: out, Err: diagnostic, Env: testutil.EnvWithOverrides(wf.env, "TERM=xterm", "NO_COLOR=")}); err != nil {
		t.Fatal(err)
	}
	wantProgress := "🔄 \x1b[1;36mMerging\x1b[0m \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3m界界…\x1b[0m) into local main...\n"
	if got := readDiagnostic(); got != wantProgress {
		t.Errorf("merge progress = %q; want %q", got, wantProgress)
	}
	wantResult := "✅ \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3m界界界 Rev…\x1b[0m) \x1b[1;32mmerged into local main.\x1b[0m\n"
	if got := readOut(); got != wantResult {
		t.Errorf("merge result = %q; want %q", got, wantResult)
	}
}

func TestMergeConflictPresentation(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	commitImplementation(t, wf.root, "conflict", "base\n")
	run(t, wf.root, "create", "Conflict", "--body", "requirements")
	var worktree string
	if out, err := wf.invokePi(context.Background(), wf.root, func(_ context.Context, child process.Command) process.Result {
		worktree = piWorktree(t, child)
		commitImplementation(t, worktree, "conflict", "task\n")
		commitImplementation(t, wf.root, "conflict", "main\n")
		return process.Result{}
	}, "run", "1", "--no-merge"); err != nil {
		t.Fatalf("prepare conflict: %v\n%s", err, out)
	}

	for _, tc := range []struct {
		name, term, noColor string
		terminal, styled    bool
	}{
		{"styled terminal", "xterm", "", true, true},
		{"no color", "xterm", "1", true, false},
		{"dumb terminal", "dumb", "", true, false},
		{"non-terminal", "xterm", "", false, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			env := testutil.EnvWithOverrides(wf.env, "TERM="+tc.term, "NO_COLOR="+tc.noColor)
			var gotOut, gotErr string
			var err error
			if tc.terminal {
				out, readOut := testutil.CapturePTY(t, 120)
				diagnostic, readDiagnostic := testutil.CapturePTY(t, 120)
				err = Run(context.Background(), wf.root, []string{"merge", "1"}, IO{Out: out, Err: diagnostic, Env: env})
				gotOut, gotErr = readOut(), readDiagnostic()
			} else {
				var out, diagnostic bytes.Buffer
				err = Run(context.Background(), wf.root, []string{"merge", "1"}, IO{Out: &out, Err: &diagnostic, Env: env})
				gotOut, gotErr = out.String(), diagnostic.String()
			}
			if err == nil || ExitCode(err) != 1 {
				t.Fatalf("merge error = %v (code %d), want exit 1", err, ExitCode(err))
			}
			if gotOut != "" {
				t.Errorf("stdout = %q; want empty", gotOut)
			}
			var wantProgress, wantConflict string
			if tc.styled {
				wantProgress = "🔄 \x1b[1;36mMerging\x1b[0m \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3mConflict\x1b[0m) into local main...\n"
				wantConflict = fmt.Sprintf("🚫 EXAMPLE-1 needs attention: \x1b[4mmerge conflict; main is unchanged\x1b[0m. In %s, merge main, resolve and commit, then retry with `tasks merge 1`.\n", worktree)
			} else {
				wantProgress = "Merging EXAMPLE-1 (Conflict) into local main...\n"
				wantConflict = fmt.Sprintf("EXAMPLE-1 needs attention: merge conflict; main is unchanged. In %s, merge main, resolve and commit, then retry with `tasks merge 1`.\n", worktree)
			}
			if want := wantProgress + wantConflict; gotErr != want {
				t.Errorf("stderr =\n%q\nwant:\n%q", gotErr, want)
			}
			var extra bytes.Buffer
			WriteError(&extra, err)
			if extra.Len() != 0 {
				t.Errorf("WriteError wrote %q; want empty", extra.String())
			}
		})
	}
}

func TestEllipsizeTaskTitle(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		title string
		width int
		want  string
	}{
		{"Title", 0, ""},
		{"Title", 1, "…"},
		{"Title", 5, "Title"},
		{"One two", 5, "One…"},
		{"👩‍💻 test", 2, "…"},
		{"👩‍💻 test", 3, "👩‍💻…"},
		{"e\u0301 test", 2, "e\u0301…"},
	} {
		if got := ellipsize(tc.title, tc.width); got != tc.want {
			t.Errorf("ellipsize(%q, %d) = %q; want %q", tc.title, tc.width, got, tc.want)
		}
	}
}

func TestCreateConfirmationOnTerminal(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	next := 0
	for _, tc := range []struct {
		name, term, noColor, want string
	}{
		{"styled", "xterm", "", "✅ \x1b[1;32mCreated:\x1b[0m \x1b[4;32mEXAMPLE-%d\x1b[0m \x1b[3;32mTask title\x1b[0m\n"},
		{"no color", "xterm", "1", "Created: EXAMPLE-%d Task title\n"},
		{"dumb terminal", "dumb", "", "Created: EXAMPLE-%d Task title\n"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			next++
			env := testutil.EnvWithOverrides(nil, "TERM="+tc.term, "NO_COLOR="+tc.noColor)
			want := fmt.Sprintf(tc.want, next)
			got, diagnostic, err := outputTerminalEnv(t, root, env, "create", "Task title", "--body", "details")
			if err != nil || diagnostic != "" || got != want {
				t.Fatalf("create = %q, %q, %v; want %q", got, diagnostic, err, want)
			}
		})
	}
	t.Run("non-terminal", func(t *testing.T) {
		next++
		// A script gets a usable path, not terminal presentation.
		got := run(t, root, "create", "Scripted", "--body", "details")
		path := strings.TrimSuffix(got, "\n")
		wantName := fmt.Sprintf("EXAMPLE-%d Scripted.md", next)
		if !filepath.IsAbs(path) || filepath.Base(path) != wantName {
			t.Fatalf("create did not print an absolute task path: %q", got)
		}
		if _, err := os.Stat(path); err != nil {
			t.Fatal(err)
		}
	})
}

func TestInteractiveCreateDoesNotPrintPreEditorBanner(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	ef.setEnv("TASK_TEST_EDITOR_MODE=write", "TERM=xterm", "NO_COLOR=")
	got, diagnostic, err := captureTerminalEnv(t, ef.root, true, ef.env, "create", "From editor")
	want := "editor output\n✅ \x1b[1;32mCreated:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mFrom editor\x1b[0m\n"
	if err != nil || diagnostic != "" || got != want {
		t.Fatalf("create = %q, %q, %v; want %q", got, diagnostic, err, want)
	}
}

func TestTaskMutationConfirmations(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	run(t, ef.root, "create", "Task title", "--body", "description")
	ef.setEnv("TASK_TEST_EDITOR_MODE=empty", "TERM=xterm", "NO_COLOR=")
	for _, tc := range []struct {
		args         []string
		confirmation string
	}{
		{[]string{"edit", "1"}, "ℹ️ \x1b[1;36mUnchanged:\x1b[0m \x1b[4;36mEXAMPLE-1\x1b[0m \x1b[3;36mTask title\x1b[0m\n"},
		{[]string{"comment", "1", "--body", "note"}, "✅ \x1b[1;32mCommented on:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mTask title\x1b[0m\n"},
		{[]string{"close", "1", "--body", "done"}, "✅ \x1b[1;32mClosed:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mTask title\x1b[0m\n"},
	} {
		got, diagnostic, err := captureTerminalEnv(t, ef.root, true, ef.env, tc.args...)
		if err != nil || !strings.HasSuffix(got, tc.confirmation) {
			t.Fatalf("%v = %q, %q, %v; want confirmation %q", tc.args, got, diagnostic, err, tc.confirmation)
		}
	}
}

func TestTaskStatusPresentation(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	path := strings.TrimSuffix(run(t, root, "create", "Needs input", "--body", "details"), "\n")
	content := strings.Replace(run(t, root, "show", "1", "--raw"), "Status: open", "Status: blocked", 1)
	if err := os.WriteFile(path, []byte(content), 0600); err != nil {
		t.Fatal(err)
	}
	env := testutil.EnvWithOverrides(nil, "TERM=xterm", "NO_COLOR=")

	want := "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[33mblocked\x1b[0m  \x1b[3mNeeds input\x1b[0m\n"
	wantJSON := run(t, root, "status", "--json")
	for _, name := range []string{"status", "st"} {
		t.Run(name, func(t *testing.T) {
			got, diagnostic, err := outputTerminalEnv(t, root, env, name)
			if err != nil || diagnostic != "" || got != want {
				t.Fatalf("terminal output = %q, %q, %v; want %q", got, diagnostic, err, want)
			}
			if got := run(t, root, name); got != "EXAMPLE-1  blocked  Needs input\n" {
				t.Fatalf("plain output = %q", got)
			}
			got, diagnostic, err = outputTerminalEnv(t, root, env, name, "--json")
			if err != nil || diagnostic != "" || got != wantJSON {
				t.Fatalf("terminal JSON = %q, %q, %v; want %q", got, diagnostic, err, wantJSON)
			}
			if got := run(t, root, name, "--json"); got != wantJSON {
				t.Fatalf("plain JSON = %q; want %q", got, wantJSON)
			}
		})
	}
}

func TestTerminalSanitizationAcrossStatusListingCleanupAndLaunch(t *testing.T) {
	t.Parallel()

	t.Run("status and verbose listing", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		path := strings.TrimSpace(run(t, root, "create", "Session controls", "--body", "details"))
		content := strings.Replace(run(t, root, "show", "1", "--raw"), "Status: open", "Status: blocked", 1)
		if err := os.WriteFile(path, []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		dir := stateDirectory(paths)
		dirtyWorktree := filepath.Join(root, "wt-\x1b]52;c;ZGF0YQ==\x07\u009b31m1\x1b[0m")
		dirtySession := filepath.Join(root, "sess-\x1b]0;title\x1b\x1b\\\u009d0;x\u009c.jsonl")
		dirtyReason := "failed \x1b[31m\x1bPtmux;\x1b\x1b]0;t\x07\x1b\\\rnow\nline \u009b32mtwo\u009b0m"
		if err := writeTaskSession(dir, 1, taskSession{
			Worktree:    dirtyWorktree,
			SessionFile: dirtySession,
			Reason:      dirtyReason,
		}); err != nil {
			t.Fatal(err)
		}

		env := testutil.EnvWithOverrides(nil, "TERM=dumb")
		// Interactive TTY sanitizes status output.
		gotStatus, diag, err := outputTerminalEnv(t, root, env, "status")
		if err != nil || diag != "" {
			t.Fatalf("status tty = %q, %q, %v", gotStatus, diag, err)
		}
		wantStatus := "EXAMPLE-1  blocked  Session controls\n" +
			"  Checkout: " + filepath.Join(root, "wt-1") + "\n" +
			"  Session: " + filepath.Join(root, "sess-.jsonl") + "\n" +
			"  failed now\nline two\n"
		if gotStatus != wantStatus {
			t.Fatalf("status tty =\n%q\nwant:\n%q", gotStatus, wantStatus)
		}
		// Piped status preserves raw bytes.
		pipedStatus := run(t, root, "status")
		if !strings.Contains(pipedStatus, dirtyWorktree) || !strings.Contains(pipedStatus, dirtySession) || !strings.Contains(pipedStatus, dirtyReason) {
			t.Fatalf("piped status altered fields: %q", pipedStatus)
		}
		// JSON on TTY preserves machine-readable values.
		jsonStatus, diag, err := outputTerminalEnv(t, root, env, "status", "--json")
		if err != nil || diag != "" || jsonStatus != run(t, root, "status", "--json") {
			t.Fatalf("status --json tty = %q, %q, %v", jsonStatus, diag, err)
		}

		// Interactive TTY sanitizes verbose listing worktree and session fields.
		gotList, diag, err := outputTerminalEnv(t, root, env, "list", "all", "--verbose")
		if err != nil || diag != "" {
			t.Fatalf("list --verbose tty = %q, %q, %v", gotList, diag, err)
		}
		wantList := "EXAMPLE-1  blocked  Session controls (M)\n" +
			"  Worktree: wt-1; Pi session: " + filepath.Join(root, "sess-.jsonl") + "\n"
		if gotList != wantList {
			t.Fatalf("list --verbose tty =\n%q\nwant:\n%q", gotList, wantList)
		}
		// Piped verbose listing preserves raw bytes.
		pipedList := run(t, root, "list", "all", "--verbose")
		if !strings.Contains(pipedList, "wt-\x1b]52;c;ZGF0YQ==\x07\u009b31m1\x1b[0m") || !strings.Contains(pipedList, dirtySession) {
			t.Fatalf("piped list --verbose altered fields: %q", pipedList)
		}
		// JSON on TTY preserves machine-readable values.
		jsonList, diag, err := outputTerminalEnv(t, root, env, "list", "all", "--verbose", "--json")
		if err != nil || diag != "" || jsonList != run(t, root, "list", "all", "--verbose", "--json") {
			t.Fatalf("list --verbose --json tty = %q, %q, %v", jsonList, diag, err)
		}
	})

	t.Run("cleanup", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Cleanup escape", "--body", "details")
		head, err := repo.Head()
		if err != nil {
			t.Fatal(err)
		}
		dirtyCheckout := filepath.Join(root, ".agent-worktrees", "wt-\x1b]52;c;ZGF0YQ==\x07\u009b31m1\x1b[0m")
		fixtureAddBranchWorktree(t, repo, "task/example-1-1", dirtyCheckout, head.ID.String())
		// Put a nested .git directory with an escape sequence in its name so Keep prints an error with escapes too.
		nested := filepath.Join(dirtyCheckout, "sub-\x1b]0;evil\x1b\x1b\\dir", ".git")
		if err := os.MkdirAll(nested, 0755); err != nil {
			t.Fatal(err)
		}

		env := testutil.EnvWithOverrides(nil, "TERM=dumb")
		gotTTY, _, err := outputTerminalEnv(t, root, env, "cleanup", "1")
		if err != nil {
			t.Fatal(err)
		}
		if strings.ContainsAny(gotTTY, "\x1b\x07\u009b") {
			t.Fatalf("cleanup tty leaked escape/control bytes: %q", gotTTY)
		}
		if !strings.Contains(gotTTY, "Keep "+filepath.Join(root, ".agent-worktrees", "wt-1")+": nested Git repository at "+filepath.Join(root, ".agent-worktrees", "wt-1", "sub-dir")) {
			t.Fatalf("cleanup tty unexpected output: %q", gotTTY)
		}
		piped := run(t, root, "cleanup", "1")
		if !strings.Contains(piped, dirtyCheckout) {
			t.Fatalf("piped cleanup altered checkout path: %q", piped)
		}
	})

	t.Run("launch diagnostics and completion", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Launch escape", "--body", "details")
		head, err := wf.repo.Head()
		if err != nil {
			t.Fatal(err)
		}
		dirtyCheckout := filepath.Join(wf.root, ".agent-worktrees", "wt-\x1b]52;c;ZGF0YQ==\x07\u009b31m1\x1b[0m")
		fixtureAddBranchWorktree(t, wf.repo, "task/example-1-1", dirtyCheckout, head.ID.String())

		out, readOut := testutil.CapturePTY(t, 120)
		diag, readDiag := testutil.CapturePTY(t, 120)
		runner := piFixture(func(_ context.Context, child process.Command) process.Result {
			commitImplementation(t, piWorktree(t, child), "change.txt", "ok\n")
			return process.Result{}
		})
		err = Run(context.Background(), wf.root, []string{"run", "1", "--worktree", dirtyCheckout, "--no-merge"}, IO{
			Out:    out,
			Err:    diag,
			Runner: runner,
			Env:    testutil.EnvWithOverrides(wf.env, "TERM=dumb"),
		})
		gotOut, gotErr := readOut(), readDiag()
		if err != nil {
			t.Fatalf("run failed: %v\nout=%q\nerr=%q", err, gotOut, gotErr)
		}
		for label, text := range map[string]string{"stdout": gotOut, "stderr": gotErr} {
			if strings.ContainsAny(text, "\x1b\x07\u009b") {
				t.Fatalf("launch %s on tty leaked escape/control bytes: %q", label, text)
			}
		}
		cleanCheckout := filepath.Join(wf.root, ".agent-worktrees", "wt-1")
		if !strings.Contains(gotErr, "Checkout: "+cleanCheckout+"\n") {
			t.Fatalf("launch stderr missing sanitized checkout: %q", gotErr)
		}
		if !strings.Contains(gotOut, "Checkout: "+cleanCheckout+"; session: ") {
			t.Fatalf("launch stdout missing sanitized checkout: %q", gotOut)
		}
	})
}

func TestMergeSSHRevocationDiagnosticSanitizesTTY(t *testing.T) {
	t.Parallel()
	const sshArmor = "-----BEGIN SSH SIGNATURE-----\nc2ln\n-----END SSH SIGNATURE-----\n"
	dirtyRevocation := "missing-\x1b[31mred\x1b[0m-\x1b]52;c;ZGF0YQ==\x07\x1bPtmux;\x1b\x1b]0;t\x07\x1b\\\u009b32mgreen\u009b0m\u009d0;evil\u009c\rfile"
	cleanRevocation := "missing-red-greenfile"

	for _, interactive := range []bool{true, false} {
		name := "piped"
		if interactive {
			name = "tty"
		}
		t.Run(name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			run(t, root, "create", "Signed merge", "--body", "requirements")
			worktree := filepath.Join(filepath.Dir(root), "task")
			fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
			testutil.WriteFile(t, filepath.Join(worktree, "signed.txt"), []byte("signed\n"))
			wtRepo := openFixtureRepo(t, worktree)
			head := fixtureHead(t, wtRepo)
			gittest.StageFiles(t, wtRepo, "signed.txt")
			tree, err := wtRepo.IndexTree()
			if err != nil {
				t.Fatal(err)
			}
			actors, err := wtRepo.Signatures()
			if err != nil {
				t.Fatal(err)
			}
			payload, err := wtRepo.CommitBuffer(tree, []git.ID{head.ID}, actors.Author, actors.Committer, "signed commit\n")
			if err != nil {
				t.Fatal(err)
			}
			id, err := wtRepo.WriteSignedCommit(payload, []byte(sshArmor))
			if err != nil {
				t.Fatal(err)
			}
			gittest.PublishRef(t, wtRepo, head.Branch, id, head.ID)

			for key, value := range map[string]string{
				"merge.verifySignatures":     "true",
				"gpg.format":                 "ssh",
				"gpg.ssh.allowedSignersFile": "allowed",
				"gpg.ssh.revocationFile":     dirtyRevocation,
			} {
				setFixtureConfig(t, repo, key, value)
			}

			sshRunner := piFixture(func(_ context.Context, c process.Command) process.Result {
				if len(c.Args) >= 3 && c.Args[1] == "-Y" {
					switch c.Args[2] {
					case "find-principals":
						fmt.Fprintln(c.Out, "signer@example.invalid")
						return process.Result{}
					case "verify":
						fmt.Fprintln(c.Out, "Good \"git\" signature for signer@example.invalid with ED25519 key SHA256:fixture")
						return process.Result{}
					}
				}
				t.Fatalf("unexpected process command: %q", c.Args)
				return process.Result{Code: 1}
			})

			env := testutil.EnvWithOverrides(nil, "TERM=dumb")
			var gotErr string
			if interactive {
				out, readOut := testutil.CapturePTY(t, 120)
				diag, readDiag := testutil.CapturePTY(t, 120)
				err = Run(context.Background(), root, []string{"merge", "1"}, IO{Out: out, Err: diag, Runner: sshRunner, Env: env})
				_ = readOut()
				gotErr = readDiag()
			} else {
				var out, diag bytes.Buffer
				err = Run(context.Background(), root, []string{"merge", "1"}, IO{Out: &out, Err: &diag, Runner: sshRunner, Env: env})
				gotErr = diag.String()
			}
			if err != nil {
				t.Fatalf("merge failed: %v\nstderr=%q", err, gotErr)
			}
			if interactive {
				if strings.ContainsAny(gotErr, "\x1b\x07\u009b\u009d\u009c") {
					t.Fatalf("merge tty stderr leaked escape/control bytes: %q", gotErr)
				}
				want := "warning: ssh signing revocation file configured but not found: " + cleanRevocation + "\n"
				if !strings.Contains(gotErr, want) {
					t.Fatalf("merge tty stderr = %q; want substring %q", gotErr, want)
				}
			} else {
				want := "warning: ssh signing revocation file configured but not found: " + dirtyRevocation + "\n"
				if !strings.Contains(gotErr, want) {
					t.Fatalf("merge piped stderr = %q; want substring %q", gotErr, want)
				}
			}
		})
	}
}
