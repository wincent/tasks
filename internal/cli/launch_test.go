package cli

import (
	"context"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestLaunchModelOverride(t *testing.T) {
	t.Parallel()
	const model = "openai-codex/gpt-6.2-sol:high"
	for _, command := range []string{"run", "go", "pi"} {
		t.Run(command, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			root := wf.root
			models := []string{model, "openai-codex/gpt-6.2-sol:low", ""}
			if command == "go" {
				models = []string{model, ""} // Each launch creates a new task.
			} else {
				run(t, root, "create", "Model override", "--body", "requirements")
			}
			streams := IO{Env: wf.env}
			if command == "pi" {
				master, slave, err := testutil.OpenPTY()
				if err != nil {
					t.Fatal(err)
				}
				defer testutil.ClosePTY(master, slave)
				go io.Copy(io.Discard, master)
				streams.In, streams.Out = slave, slave
			}
			var session string
			for i, override := range models {
				target := "1"
				if command == "go" {
					target = fmt.Sprintf("Model override %d", i+1)
				}
				args := []string{command, target}
				if override != "" {
					args = append(args, "--model", override)
				}
				streams.Runner = piFixture(func(_ context.Context, child process.Command) process.Result {
					piWorktree(t, child)
					if i == 0 || command == "go" {
						session = child.Args[2]
					}
					want := []string{"--session", session}
					if command != "pi" {
						want = append(want, "--mode", "json")
					}
					if override != "" {
						want = append(want, "--model", override)
					}
					want = append(want, "--")
					if got := child.Args[1 : len(child.Args)-1]; !slices.Equal(got, want) {
						t.Fatalf("%q: Pi options = %q, want %q", args, got, want)
					}
					return process.Result{Code: 17}
				})
				if err := Run(context.Background(), root, args, streams); err == nil || ExitCode(err) != 17 {
					t.Fatalf("%q: expected Pi exit status 17, got %v", args, err)
				}
			}
		})
	}
}

func TestLaunchModelAliases(t *testing.T) {
	t.Parallel()
	const configYAML = `models:
  aliases:
    sol: openai-codex/gpt-6.2-sol
`
	cases := []struct {
		flag string
		want string
	}{
		{"sol:high", "openai-codex/gpt-6.2-sol:high"},
		{"openai-codex/gpt-6.2-sol:medium", "openai-codex/gpt-6.2-sol:medium"},
	}

	for _, command := range []string{"run", "pi", "go"} {
		t.Run(command, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			root := wf.root
			xdg := t.TempDir()
			cfgPath := filepath.Join(xdg, "tasks", "config.yml")
			if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
				t.Fatal(err)
			}
			writeSafetyFile(t, cfgPath, configYAML)
			env := withEnv(wf.env, "XDG_CONFIG_HOME="+xdg)

			if command != "go" {
				run(t, root, "create", "Model aliases", "--body", "requirements")
			}

			streams := IO{Env: env}
			if command == "pi" {
				master, slave, err := testutil.OpenPTY()
				if err != nil {
					t.Fatal(err)
				}
				defer testutil.ClosePTY(master, slave)
				go io.Copy(io.Discard, master)
				streams.In, streams.Out = slave, slave
			}

			for i, tc := range cases {
				target := "1"
				if command == "go" {
					target = fmt.Sprintf("Model alias %d", i+1)
				}
				args := []string{command, target, "--model", tc.flag}
				var gotModel string
				streams.Runner = piFixture(func(_ context.Context, child process.Command) process.Result {
					piWorktree(t, child)
					idx := slices.Index(child.Args, "--model")
					if idx < 0 || idx+1 >= len(child.Args) {
						t.Fatalf("%q: missing --model in Pi args %q", args, child.Args)
					}
					gotModel = child.Args[idx+1]
					return process.Result{Code: 17}
				})
				if err := Run(context.Background(), root, args, streams); err == nil || ExitCode(err) != 17 {
					t.Fatalf("%q: expected Pi exit status 17, got %v", args, err)
				}
				if gotModel != tc.want {
					t.Fatalf("%q: Pi received --model %q, want %q", args, gotModel, tc.want)
				}
			}
		})
	}
}

func TestNonLaunchCommandsIgnoreInvalidConfig(t *testing.T) {
	t.Parallel()
	const invalidYAML = "models:\n\taliases:\n    sol: bad\n"

	wf := taskWorkflowFixture(t)
	root := wf.root
	cfgPath := filepath.Join(wf.home, ".config", "tasks", "config.yml")
	if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
		t.Fatal(err)
	}
	writeSafetyFile(t, cfgPath, invalidYAML)

	run(t, root, "create", "Non-launch config", "--body", "requirements")
	env := withEnv(wf.env, "TASKS_TERMINAL_STATUS=bogus")

	for _, cmd := range [][]string{
		{"list"},
		{"check"},
		{"show", "1"},
		{"comment", "1", "--body", "note"},
	} {
		if err := Run(context.Background(), root, cmd, IO{Env: env}); err != nil {
			t.Fatalf("%q failed with invalid config.yml / TASKS_TERMINAL_STATUS: %v", cmd, err)
		}
	}
}

func TestLaunchInvalidConfigOrEnvFailsBeforeMutatingState(t *testing.T) {
	t.Parallel()
	const invalidYAML = "models:\n  unknown: bad\n"

	cases := []struct {
		name       string
		configYAML string
		envUpdates []string
		extraArgs  []string
		wantErrs   []string
	}{
		{
			name:       "invalid-config",
			configYAML: invalidYAML,
			wantErrs:   []string{"invalid config", "line 2:"},
		},
		{
			name:       "invalid-config-with-model",
			configYAML: invalidYAML,
			extraArgs:  []string{"--model", "sol"},
			wantErrs:   []string{"invalid config", "line 2:"},
		},
		{
			name:       "invalid-terminal-status-env",
			envUpdates: []string{"TASKS_TERMINAL_STATUS=flase"},
			wantErrs:   []string{"TASKS_TERMINAL_STATUS", `"flase"`},
		},
	}

	for _, command := range []string{"run", "pi", "go"} {
		for _, tc := range cases {
			t.Run(command+"/"+tc.name, func(t *testing.T) {
				t.Parallel()
				wf := taskWorkflowFixture(t)
				repo, root := wf.repo, wf.root
				if tc.configYAML != "" {
					cfgPath := filepath.Join(wf.home, ".config", "tasks", "config.yml")
					if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
						t.Fatal(err)
					}
					writeSafetyFile(t, cfgPath, tc.configYAML)
				}

				if command != "go" {
					run(t, root, "create", "No mutation", "--body", "requirements")
				}
				beforeTasks := fixtureRevision(t, repo, store.Branch)

				streams := IO{
					Env: withEnv(wf.env, tc.envUpdates...),
					Runner: piFixture(func(context.Context, process.Command) process.Result {
						t.Fatalf("Pi should not be launched for %s", tc.name)
						return process.Result{}
					}),
				}
				if command == "pi" {
					master, slave, err := testutil.OpenPTY()
					if err != nil {
						t.Fatal(err)
					}
					defer testutil.ClosePTY(master, slave)
					go io.Copy(io.Discard, master)
					streams.In, streams.Out = slave, slave
				}

				target := "1"
				if command == "go" {
					target = "Should not be created"
				}
				args := append([]string{command, target}, tc.extraArgs...)
				err := Run(context.Background(), root, args, streams)
				if err == nil || ExitCode(err) != 1 {
					t.Fatalf("%v (%s): got error %v (exit %d), want exit 1 error", args, tc.name, err, ExitCode(err))
				}
				for _, want := range tc.wantErrs {
					if !strings.Contains(err.Error(), want) {
						t.Fatalf("%v (%s): got error %q, want substring %q", args, tc.name, err.Error(), want)
					}
				}

				if afterTasks := fixtureRevision(t, repo, store.Branch); afterTasks != beforeTasks {
					t.Fatalf("%s mutated task history despite %s", command, tc.name)
				}
				if command != "go" {
					assertStatus(t, root, "open")
				}
				if _, err := os.Stat(filepath.Join(root, ".agent-worktrees")); !os.IsNotExist(err) {
					t.Fatalf("%s created worktree directory despite %s: %v", command, tc.name, err)
				}
				if command == "go" {
					if _, err := os.Stat(filepath.Join(root, ".git", "tasks")); !os.IsNotExist(err) {
						t.Fatalf("%s created task state directory despite %s: %v", command, tc.name, err)
					}
				} else {
					if record, err := readTaskSession(filepath.Join(root, ".git", "tasks"), 1); err != nil || record != nil {
						t.Fatalf("%s wrote task session despite %s: %+v, %v", command, tc.name, record, err)
					}
				}
				if _, err := os.Stat(filepath.Join(wf.home, ".pi")); !os.IsNotExist(err) {
					t.Fatalf("%s created Pi session directory despite %s: %v", command, tc.name, err)
				}
			})
		}
	}
}
