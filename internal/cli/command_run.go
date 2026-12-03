package cli

import (
	"context"
	"errors"
	"math"

	"github.com/wincent/tasks/internal/git"
)

func init() {
	commands.register(commandSpec{
		name: "run", min: 1, max: math.MaxInt, numberedAll: true,
		options: map[string]optionKind{
			"--background": flagOption,
			"--parallel":   flagOption,
			"--worktree":   valueOption,
			"--no-merge":   flagOption,
			"--prompt":     valueOption,
			"--model":      valueOption,
		},
		validate: func(a arguments) error {
			if a.flags["--parallel"] && !a.flags["--background"] && len(a.positional) > 1 {
				return errors.New("--parallel cannot be used without --background")
			}
			if len(a.positional) > 1 {
				if a.flags["--no-merge"] && !a.flags["--parallel"] {
					return errors.New("--no-merge cannot be used with multiple task numbers; use `--topic BRANCH` on the tasks for serial work on a branch")
				}
				if len(a.values["--worktree"]) > 0 {
					return errors.New("--worktree cannot be used with multiple task numbers")
				}
			}
			return nil
		},
		usage: "NUMBER [NUMBER ...] [--background] [--parallel] [--no-merge]\n" +
			"                 [--model MODEL] [--prompt TEXT] [--worktree PATH]",
		summary: "Run Pi non-interactively and merge into the recorded topic.",
		details: "Uses a separate checkout and resumes the saved Pi session when available.\n" +
			"If interrupted, run the same task again to continue. Fresh checkouts\n" +
			"start from the recorded topic (default_target_branch, or main by default).\n" +
			"A successful run merges clean, committed work there without pushing.\n\n" +
			"When given multiple task numbers, runs them in order one at a time with a\n" +
			"separate Pi session for each, stopping at the first task that needs attention.\n" +
			"Use `--background` to detach and monitor with `tasks status` or `tasks tail`.\n" +
			"Add `--parallel` with `--background` to launch each task in its own worker.\n\n" +
			"Options:\n" +
			"  --background     Detach from the terminal and run in the background.\n" +
			"  --parallel       Launch multiple tasks concurrently (requires --background).\n" +
			modelHelp +
			"  --no-merge       Keep the work for review. Use `tasks merge NUMBER` later.\n" +
			"                   Single task or `--parallel` only; use `--topic BRANCH`\n" +
			"                   for serial work.\n" +
			promptHelp +
			worktreeHelp +
			"\n                   Single task only.",
		run: func(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
			return launchTask(ctx, cwd, repo, a, streams)
		},
	})
}
