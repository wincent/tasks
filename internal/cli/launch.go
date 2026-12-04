package cli

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

type exitError struct {
	Code int
	Err  error
}

func (err *exitError) Error() string {
	if err.Err != nil {
		return err.Err.Error()
	}
	return fmt.Sprintf("Pi exited with status %d", err.Code)
}
func (err *exitError) Unwrap() error { return err.Err }
func ExitCode(err error) int {
	var usage *usageError
	if errors.As(err, &usage) {
		return 2
	}
	var exit *exitError
	if errors.As(err, &exit) && exit.Code != 0 {
		if exit.Code < 0 {
			return 128 - exit.Code
		}
		return exit.Code
	}
	return 1
}

func readTask(ctx context.Context, repo *git.Repository, prefix store.Prefix, n int) (task store.Task, defaultTarget destination, err error) {
	err = withMetadata(ctx, repo, func(session *store.Session) error {
		tasks, err := session.Preview(prefix)
		if err != nil {
			return err
		}
		defer tasks.Close()
		head, err := tasks.Head()
		if err != nil {
			return err
		}
		defaultTarget, err = defaultTargetAt(tasks, head.ID)
		if err != nil {
			return err
		}
		task, err = tasks.ReadWorking(n)
		return err
	})
	return task, defaultTarget, err
}

func setResult(ctx context.Context, repo *git.Repository, prefix store.Prefix, n int, status, note string) error {
	return setResultForTopic(ctx, repo, prefix, n, status, note, "")
}

func setResultForTopic(ctx context.Context, repo *git.Repository, prefix store.Prefix, n int, status, note string, topic destination) error {
	return withMetadata(ctx, repo, func(session *store.Session) error {
		_, err := updateTask(session, prefix, n, status, "Run result", note, "record "+status+" for", topic)
		return err
	})
}

func launchTask(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
	interactive := a.action == "pi"
	if interactive && (!terminal.IsTerminal(streams.In) || !terminal.IsTerminal(streams.Out)) {
		return errors.New("`tasks pi` requires a terminal; use `tasks run` for headless work")
	}
	if _, supplied := a.values["--worktree"]; supplied && a.value("--worktree") == "" {
		return errors.New("--worktree requires a nonempty path")
	}
	opts, err := resolveLaunchOptions(a, streams)
	if err != nil {
		return err
	}
	return launchTaskWithOptions(ctx, cwd, repo, a, opts, streams)
}

func launchTaskWithOptions(ctx context.Context, cwd string, repo *git.Repository, a arguments, opts launchOptions, streams IO) error {
	if a.flags["--background"] {
		return launchDetachedTasks(ctx, cwd, repo, a, streams)
	}
	if a.flags["--parallel"] && len(a.numbers()) > 1 {
		return launchParallelForeground(ctx, cwd, repo, a, opts, streams)
	}
	return launchTaskWithOptionsDetached(ctx, cwd, repo, a, opts, streams, nil)
}

func launchTaskWithOptionsDetached(ctx context.Context, cwd string, repo *git.Repository, a arguments, opts launchOptions, streams IO, detached *detachedRuntime) error {
	var status *terminal.ProgramStatus
	if a.action != "pi" && opts.terminalStatus {
		status = terminal.NewProgramStatus(streams.Out, streams.getenv("TMUX"), streams.getenv("TERM"))
		defer status.ClearIfActive()
	}
	var err error
	for i, n := range a.numbers() {
		taskArgs := a
		if i > 0 {
			taskArgs.localHistoryVerified = false
		}
		taskStreams := streams
		if detached != nil && detached.logFile != nil {
			taskStreams.Err = detached.logFile
		}
		if err = runLaunchTask(ctx, cwd, repo, taskArgs, n, opts.model, opts.hasModel, taskStreams, status, detached); err != nil {
			break
		}
	}
	status.Finish(ctx, err)
	return err
}

func runLaunchTask(ctx context.Context, cwd string, repo *git.Repository, a arguments, n int, model string, hasModel bool, streams IO, status *terminal.ProgramStatus, detached *detachedRuntime) error {
	prefix := a.prefix
	interactive := a.action == "pi"
	if err := a.requireLocalHistory(repo); err != nil {
		return err
	}
	if _, err := store.MetadataSignatures(repo); err != nil {
		return err
	}
	paths, err := a.repositoryPaths(repo)
	if err != nil {
		return err
	}
	directory, err := ensureOperationStateDirectory(stateDirectory(paths))
	if err != nil {
		return err
	}
	lock, err := taskLock(directory, prefix, n)
	if err != nil {
		return err
	}
	releaseLocks := true
	defer func() {
		finishLock(lock, releaseLocks)
	}()
	task, defaultTarget, err := readTask(ctx, repo, prefix, n)
	if err != nil {
		return err
	}
	task.Status, err = store.Status(task.Content)
	if err != nil {
		return err
	}
	target, err := taskDestination(task.Content, defaultTarget)
	if err != nil {
		return fmt.Errorf("%s: %w", task.ID(), err)
	}
	executable, err := streams.lookPath("pi")
	if err != nil {
		return errors.New("pi executable not found on PATH")
	}
	executable, err = filepath.Abs(executable)
	if err != nil {
		return err
	}
	saved, err := readTaskSession(directory, n)
	if err != nil {
		return err
	}
	source, err := findCheckout(repo, cwd, prefix, n, a.value("--worktree"), saved)
	if err != nil {
		return err
	}
	var previous git.Head
	if source.Paths.WorkDir == "" {
		previous, err = retainedBranch(repo, prefix, n, saved)
		if err != nil {
			return err
		}
	}
	fresh := source.Paths.WorkDir == "" && previous.Branch == "" && saved == nil
	base, err := launchDestination(ctx, repo, directory, target, defaultTarget, fresh)
	if err != nil {
		return err
	}
	openedLog := false
	ensureLog := func() error {
		if detached == nil || openedLog {
			return nil
		}
		file, err := detached.switchLog(runLogPath(directory, n))
		if err != nil {
			return err
		}
		streams.Err = file
		openedLog = true
		return nil
	}
	if source.Paths.WorkDir == "" {
		if previous.Branch != "" {
			// Resume the retained branch only if it has commits that
			// are not in the destination.
			merged, err := repo.IsAncestor(previous.ID, base)
			if err != nil {
				return err
			}
			if merged {
				previous = git.Head{}
			}
		}
		if previous.Branch != "" {
			base = previous.ID
		}
		status.Working()
		source, err = createCheckout(repo, branchStem(prefix, n)+"-", base, previous.Branch)
		if err != nil {
			return err
		}
		if err := ensureLog(); err != nil {
			return err
		}
		if err := checkoutHook(ctx, source, base, streams); err != nil {
			return launchBlocked(repo, directory, prefix, n, taskSession{Worktree: source.Paths.WorkDir, Branch: source.Head.Branch}, err)
		}
	}
	root := source.Paths.WorkDir
	if source.Name == "" {
		return fmt.Errorf("%s is the primary checkout; put the task branch in a linked worktree to run Pi", root)
	}
	// The Pi wrapper scopes the sandbox to its launch directory. Start it in the
	// repository container so it can reach Git data and legacy transcripts;
	// the session header still sets Pi's working directory to the task checkout.
	scope, err := resolvePath(filepath.Dir(filepath.Dir(directory)))
	if err != nil {
		return fmt.Errorf("resolve repository container: %w", err)
	}
	if !inside(root, scope) {
		return fmt.Errorf("task checkout %s is outside repository container %s; move the checkout into the container before launching Pi", root, scope)
	}
	record, err := prepareSession(directory, scope, root, source.Head.Branch, n, saved, streams)
	if err != nil {
		return err
	}
	runLock, err := state.TryLock(runLockPath(directory, n))
	if err != nil {
		return err
	}
	defer func() {
		finishLock(runLock, releaseLocks)
	}()
	if err := ensureLog(); err != nil {
		return err
	}
	loan, err := lock.Lend()
	if err != nil {
		return err
	}
	defer loan.Close()
	live, err := runLock.Lend()
	if err != nil {
		return err
	}
	defer live.Close()
	if err := setResult(ctx, repo, prefix, n, "active", ""); err != nil {
		return err
	}

	diagnostics := streams.presentation(streams.Err)
	prompt := launchPrompt(task, interactive, a.value("--prompt"))
	argv := []string{executable, "--session", record.SessionFile}
	progress := &piProgress{out: streams.Out, env: streams.Env}
	child := process.Command{Directory: scope, Environment: streams.environ(), Out: streams.Out, Err: streams.Err, ExtraFiles: []*os.File{loan, live}}
	if interactive {
		child.In = streams.In
	} else {
		argv = append(argv, "--mode", "json")
		child.Out, child.Group, child.RequireGroupExit = progress, true, true
	}
	if hasModel {
		argv = append(argv, "--model", model)
	}
	child.Args = append(argv, "--", prompt)
	runner := streams.Runner
	if runner == nil {
		runner = process.Native{}
	}
	record.startRun(streams.currentTime())
	if err := writeTaskSession(directory, n, record); err != nil {
		record.StartedAt = ""
		record.PID = 0
		return launchBlocked(repo, directory, prefix, n, record, err)
	}
	fmt.Fprintf(streams.Err, "%s\nTopic: %s\nCheckout: %s\nSession: %s\n",
		diagnostics.task(task.ID(), task.Title, ": "),
		diagnostics.inline(string(target)),
		diagnostics.inline(root),
		diagnostics.inline(record.SessionFile))
	if detached != nil && !detached.ready.sent {
		if err := detached.ready.reportSuccess(detachedLaunch{
			TaskID:   task.ID(),
			Title:    task.Title,
			Topic:    string(target),
			Checkout: root,
			Session:  record.SessionFile,
			Log:      detached.logPath,
			PID:      os.Getpid(),
		}); err != nil {
			record.finishRun(streams.currentTime())
			_ = writeTaskSession(directory, n, record)
			return launchBlocked(repo, directory, prefix, n, record, fmt.Errorf("handoff to launcher failed: %w", err))
		}
	}
	status.Working()
	releaseLocks = false
	result := runner.Run(ctx, child)
	// Only force-unlock after launch when RequireGroupExit confirmed the entire
	// process group exited without cancellation or pending pipe teardown.
	releaseLocks = !interactive && ctx.Err() == nil && !errors.Is(result.Err, process.ErrGroupStillRunning) && !errors.Is(result.Err, exec.ErrWaitDelay)
	record.finishRun(streams.currentTime())
	_ = writeTaskSession(directory, n, record)
	live.Close()
	finishLock(runLock, releaseLocks)
	switch {
	case ctx.Err() != nil:
		return launchBlocked(repo, directory, prefix, n, record, fmt.Errorf("Pi interrupted: %w", ctx.Err()))
	case result.Code != 0 || result.Err != nil:
		return launchBlocked(repo, directory, prefix, n, record, &exitError{Code: result.Code, Err: result.Err})
	case progress.failure != "":
		return launchBlocked(repo, directory, prefix, n, record, errors.New(progress.failure))
	case needsAttention(progress.summary):
		return launchBlocked(repo, directory, prefix, n, record, errors.New(progress.summary))
	}

	opened, summary, err := openCheckout(source)
	if err != nil {
		return launchBlocked(repo, directory, prefix, n, record, err)
	}
	defer opened.Close()
	if summary.HeadErr != nil {
		return launchBlocked(repo, directory, prefix, n, record, summary.HeadErr)
	}
	head := summary.Head
	if head.Branch != source.Head.Branch {
		return launchBlocked(repo, directory, prefix, n, record, errors.New("Pi changed the task branch; switch back to the task branch and inspect the checkout"))
	}
	record.Summary = shortResult(progress.summary)
	if err := requireClean(opened); err != nil {
		return launchBlocked(repo, directory, prefix, n, record, err)
	}
	if err := writeTaskSession(directory, n, record); err != nil {
		return launchBlocked(repo, directory, prefix, n, record, err)
	}
	base, err = target.tip(repo, defaultTarget)
	if err != nil {
		return launchBlocked(repo, directory, prefix, n, record, err)
	}
	included, err := repo.IsAncestor(head.ID, base)
	if err != nil {
		return launchBlocked(repo, directory, prefix, n, record, err)
	}
	p := streams.presentation(streams.Out)
	if included && head.ID == source.Head.ID {
		if interactive {
			switch task.Status {
			case "open", "blocked", "active":
				return launchBlocked(repo, directory, prefix, n, record, errors.New("Pi exited without implementation commits; run again to continue, or close if no changes are needed"))
			case "merged", "done":
				if err := setResult(ctx, repo, prefix, n, task.Status, ""); err != nil {
					return err
				}
				p.printTaskHeadline(task, "ℹ️", "", " "+p.paint("remains "+task.Status+" without new changes", "1;36")+".")
				fmt.Fprintf(streams.Out, "Checkout: %s; session: %s\n", p.inline(root), p.inline(record.SessionFile))
				return nil
			}
		}
		note := record.Summary
		if note == "" {
			note = "Pi exited successfully without new implementation changes."
		} else {
			note = safeRunResultNote(note)
		}
		if err := setResult(ctx, repo, prefix, n, "closed", note); err != nil {
			return err
		}
		p.printTaskHeadline(task, "✅", "", " "+p.paint("closed without changes", "1;32")+".")
		fmt.Fprintf(streams.Out, "Checkout: %s; session: %s\n", p.inline(root), p.inline(record.SessionFile))
		return nil
	}
	if interactive || a.flags["--no-merge"] {
		if err := setResult(ctx, repo, prefix, n, "done", ""); err != nil {
			return err
		}
		p.printTaskHeadline(task, "✅", "", " "+p.paint("ready for review", "1;32")+".")
		fmt.Fprintf(streams.Out, "Checkout: %s; session: %s\n", p.inline(root), p.inline(record.SessionFile))
		return nil
	}
	return mergeWork(ctx, repo, directory, cwd, prefix, n, root, target, streams)
}

func safeRunResultNote(note string) string {
	if !store.HasMergeConflict(note) {
		return note
	}
	return fenceMarkdownBlock(note)
}

func fenceMarkdownBlock(text string) string {
	width := 3
	run := 0
	for i := 0; i < len(text); i++ {
		if text[i] == '`' {
			run++
			if run >= width {
				width = run + 1
			}
		} else {
			run = 0
		}
	}
	fence := strings.Repeat("`", width)
	return fence + "text\n" + text + "\n" + fence
}

func finishLock(lock *state.Lock, release bool) {
	if release {
		_ = lock.Release()
		return
	}
	_ = lock.Close()
}

func launchPrompt(task store.Task, interactive bool, hint string) string {
	var prompt string
	if interactive {
		prompt = fmt.Sprintf("Read %s at %q. Work only in this checkout on the current task branch, and do not edit the task file directly. Ask if anything is unclear or needs a decision; otherwise implement the task, run proportionate checks, and commit your changes before exiting. Do not merge; `tasks` handles task status and merging.", task.ID(), task.Path)
	} else {
		prompt = fmt.Sprintf("Read %s at %q. Work only in this checkout on the current task branch, and do not edit the task file directly. Implement the task, run proportionate checks, commit your changes, and summarize what changed and which checks ran. If no changes are needed, explain why. If you cannot finish, start your final response with '%s' and explain what remains. Do not merge; `tasks` handles task status and merging.", task.ID(), task.Path, attentionLabel)
	}
	if hint != "" {
		prompt += "\n\nAdditional instructions for this run:\n" + hint
	}
	return prompt
}

func launchBlocked(repo *git.Repository, directory string, prefix store.Prefix, n int, record taskSession, cause error) error {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	record.Reason = shortResult(cause.Error())
	return errors.Join(fmt.Errorf("%s needs attention: %w\nCheckout: %s; session: %s\nContinue with `tasks run %d`", prefix.ID(n), cause, record.Worktree, record.SessionFile, n),
		writeTaskSession(directory, n, record), setResult(ctx, repo, prefix, n, "blocked", ""))
}

func checkoutHook(ctx context.Context, source checkout, base git.ID, streams IO) error {
	repo, _, err := openCheckout(source)
	if err != nil {
		return err
	}
	defer repo.Close()
	return hook(ctx, repo, "post-checkout", []string{(git.ID{}).String(), base.String(), "1"}, streams)
}
