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
		options: map[string]optionKind{"--worktree": valueOption, "--no-merge": flagOption, "--prompt": valueOption, "--model": valueOption},
		validate: func(a arguments) error {
			if len(a.positional) > 1 {
				if a.flags["--no-merge"] {
					return errors.New("--no-merge cannot be used with multiple task numbers; use `--topic BRANCH` on the tasks for serial work on a branch")
				}
				if len(a.values["--worktree"]) > 0 {
					return errors.New("--worktree cannot be used with multiple task numbers")
				}
			}
			return nil
		},
		usage: "NUMBER [NUMBER ...] [--no-merge] [--model MODEL]\n" +
			"                 [--prompt TEXT] [--worktree PATH]",
		summary: "Run Pi non-interactively and merge into the recorded topic.",
		details: "Uses a separate checkout and resumes the saved Pi session when available.\n" +
			"If interrupted, run the same task again to continue. Pi must be on PATH.\n" +
			"Fresh checkouts start from the recorded topic (default_target_branch, or main\n" +
			"by default). A successful run merges clean, committed work there without\n" +
			"pushing.\n\n" +
			"When given multiple task numbers, runs them in order one at a time with a\n" +
			"separate Pi session for each, stopping at the first task that needs attention.\n\n" +
			"Options:\n" + modelHelp +
			"  --no-merge       Keep the work for review. Use `tasks merge NUMBER` later.\n" +
			"                   Single task only; use `--topic BRANCH` for serial work.\n" +
			promptHelp +
			worktreeHelp +
			"\n                   Single task only." +
			terminalStatusHelp,
		run: func(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
			return launchTask(ctx, cwd, repo, a, streams)
		},
	})
}
