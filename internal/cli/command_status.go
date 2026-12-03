package cli

import (
	"context"
	"errors"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

func init() {
	status := commandSpec{
		name: "status", autoCorrect: allowCorrection, min: 0, max: 0,
		options: map[string]optionKind{"--json": flagOption, "--watch": flagOption},
		validate: func(a arguments) error {
			if a.flags["--json"] && a.flags["--watch"] {
				return errors.New("--json and --watch are mutually exclusive")
			}
			return nil
		},
		usage:   "[--json|--watch]",
		summary: "Show running agents, merges and tasks that need attention.",
		details: `Options:
  --json   Print the status report as JSON.
  --watch  Watch status continuously in an interactive terminal.

Press Ctrl-C to stop watching.`,
		run: statusCommand,
	}
	commands.register(status)

	status.name = "st"
	status.alias = true
	status.summary = "Alias for `tasks status`."
	commands.register(status)
}

func statusCommand(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
	if a.flags["--watch"] {
		if !terminal.IsTerminal(streams.In) || !terminal.IsTerminal(streams.Out) || streams.getenv("TERM") == "dumb" {
			return errors.New("`tasks status --watch` requires an interactive terminal")
		}
		terminalStatus, err := resolveTerminalStatus(streams)
		if err != nil {
			return err
		}
		if err := a.requireLocalHistory(repo); err != nil {
			return err
		}
		paths, err := a.repositoryPaths(repo)
		if err != nil {
			return err
		}
		inspector := store.NewInspector(repo)
		defer inspector.Close()
		var programStatus *terminal.ProgramStatus
		if terminalStatus {
			programStatus = terminal.NewProgramStatus(streams.Out, streams.getenv("TMUX"), streams.getenv("TERM"))
		}
		return watchStatus(ctx, stateDirectory(paths), inspector, a.prefix, streams, systemWatchClock(), programStatus)
	}
	return withTasks(func(ctx context.Context, cwd string, a arguments, streams IO, invocation storeInvocation, tasks *store.Store) error {
		return statusTask(invocation.directory, tasks, a, streams)
	})(ctx, cwd, repo, a, streams)
}
