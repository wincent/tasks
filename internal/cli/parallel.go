package cli

import (
	"context"
	"errors"
	"fmt"
	"os/exec"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

const parallelTerminateGrace = 5 * time.Second

type parallelWorker interface {
	Launch() detachedLaunch
	Wait() error
	Terminate(grace time.Duration) error
}

type parallelLauncher func(context.Context, detachedRequest) (parallelWorker, error)

type nativeParallelWorker struct {
	launch detachedLaunch
	pid    int

	done    chan struct{}
	waitErr error

	mu     sync.Mutex
	reaped bool
}

func newNativeParallelWorker(launch detachedLaunch, cmd *exec.Cmd) *nativeParallelWorker {
	w := &nativeParallelWorker{
		launch: launch,
		pid:    cmd.Process.Pid,
		done:   make(chan struct{}),
	}
	go func() {
		err := cmd.Wait()
		if err != nil {
			code := waitExitCode(cmd, err)
			if code == 0 {
				code = 1
			}
			w.waitErr = &exitError{Code: code, Err: err}
		}
		w.mu.Lock()
		w.reaped = true
		w.mu.Unlock()
		close(w.done)
	}()
	return w
}

func (w *nativeParallelWorker) Launch() detachedLaunch {
	return w.launch
}

func (w *nativeParallelWorker) Wait() error {
	<-w.done
	return w.waitErr
}

func (w *nativeParallelWorker) Terminate(grace time.Duration) error {
	w.mu.Lock()
	alreadyReaped := w.reaped
	w.mu.Unlock()
	if alreadyReaped {
		<-w.done
		return w.waitErr
	}
	_ = syscall.Kill(-w.pid, syscall.SIGTERM)
	timer := time.NewTimer(grace)
	defer timer.Stop()
	select {
	case <-w.done:
		return w.waitErr
	case <-timer.C:
		w.mu.Lock()
		alreadyReaped = w.reaped
		w.mu.Unlock()
		if !alreadyReaped {
			_ = syscall.Kill(-w.pid, syscall.SIGKILL)
		}
		<-w.done
		return w.waitErr
	}
}

func launchParallelNative(ctx context.Context, req detachedRequest) (parallelWorker, error) {
	launch, cmd, err := startWorkerNative(ctx, req, false)
	if err != nil {
		return nil, err
	}
	return newNativeParallelWorker(launch, cmd), nil
}

func terminateWorkers(workers []parallelWorker, grace time.Duration) {
	var wg sync.WaitGroup
	for _, w := range workers {
		if w == nil {
			continue
		}
		wg.Add(1)
		go func(worker parallelWorker) {
			defer wg.Done()
			_ = worker.Terminate(grace)
		}(w)
	}
	wg.Wait()
}

type finalParallelTask struct {
	title  string
	status string
	reason string
}

func inspectFinalParallelTasks(repo *git.Repository, directory string, prefix store.Prefix, numbers []int) map[int]finalParallelTask {
	results := make(map[int]finalParallelTask, len(numbers))
	if tasks, err := store.Inspect(repo, prefix); err == nil {
		defer tasks.Close()
		for _, n := range numbers {
			task, readErr := tasks.ReadWorking(n)
			if readErr != nil {
				continue
			}
			st, statusErr := store.Status(task.Content)
			if statusErr != nil {
				st = ""
			}
			results[n] = finalParallelTask{
				title:  task.Title,
				status: st,
			}
		}
	}
	for _, n := range numbers {
		record, readErr := readTaskSession(directory, n)
		if readErr == nil && record != nil && record.Reason != "" {
			entry := results[n]
			entry.reason = record.Reason
			results[n] = entry
		}
	}
	return results
}

func launchParallelForeground(ctx context.Context, cwd string, repo *git.Repository, a arguments, opts launchOptions, streams IO) error {
	numbers := a.numbers()
	titles, err := prevalidateParallelLaunch(ctx, repo, a, numbers, streams)
	if err != nil {
		return err
	}
	paths, err := a.repositoryPaths(repo)
	if err != nil {
		return err
	}
	directory := stateDirectory(paths)

	var status *terminal.ProgramStatus
	if opts.terminalStatus {
		status = terminal.NewProgramStatus(streams.Out, streams.getenv("TMUX"), streams.getenv("TERM"))
		defer status.ClearIfActive()
	}
	status.Working()

	launcher := streams.launchParallel
	if launcher == nil {
		launcher = launchParallelNative
	}
	env := streams.environ()

	type launchOutcome struct {
		worker parallelWorker
		err    error
	}
	outcomes := make([]launchOutcome, len(numbers))
	var launchWG sync.WaitGroup
	for i, n := range numbers {
		reqArgs, err := detachedArgs(cwd, a, []int{n})
		if err != nil {
			outcomes[i].err = err
			continue
		}
		launchWG.Add(1)
		go func(idx int, args []string) {
			defer launchWG.Done()
			worker, err := launcher(ctx, detachedRequest{
				Directory:   cwd,
				Args:        args,
				Environment: env,
			})
			if err == nil && worker != nil && ctx.Err() != nil {
				_ = worker.Terminate(parallelTerminateGrace)
				outcomes[idx] = launchOutcome{err: ctx.Err()}
				return
			}
			outcomes[idx] = launchOutcome{worker: worker, err: err}
		}(i, reqArgs)
	}
	launchWG.Wait()

	started := make([]parallelWorker, len(numbers))
	launchedScope := make(map[int]struct{}, len(numbers))
	startedCount := 0
	for i, res := range outcomes {
		if res.err == nil && res.worker != nil {
			started[i] = res.worker
			launchedScope[numbers[i]] = struct{}{}
			startedCount++
		}
	}

	if ctx.Err() != nil {
		terminateWorkers(started, parallelTerminateGrace)
		status.Finish(ctx, ctx.Err())
		return ctx.Err()
	}

	if startedCount == 0 {
		var errs []error
		for i, res := range outcomes {
			if res.err != nil {
				errs = append(errs, prefixTaskError(a.prefix.ID(numbers[i]), res.err))
			}
		}
		batchErr := errors.Join(errs...)
		status.Finish(ctx, batchErr)
		return batchErr
	}

	waitErrs := make([]error, len(numbers))
	workersDone := make(chan struct{})
	var waitWG sync.WaitGroup
	for i, worker := range started {
		if worker == nil {
			continue
		}
		waitWG.Add(1)
		go func(idx int, w parallelWorker) {
			defer waitWG.Done()
			waitErrs[idx] = w.Wait()
		}(i, worker)
	}
	go func() {
		waitWG.Wait()
		close(workersDone)
	}()

	interactiveWatch := terminal.IsTerminal(streams.In) && terminal.IsTerminal(streams.Out) && streams.getenv("TERM") != "dumb"
	var watchErr error
	if interactiveWatch {
		clock := systemWatchClock()
		if streams.watchClock != nil {
			clock = *streams.watchClock
		}
		inspector := store.NewInspector(repo)
		watchErr = watchStatusWithOptions(ctx, directory, inspector, a.prefix, streams, clock, nil, watchOptions{
			scope: launchedScope,
			done:  workersDone,
		})
		inspector.Close()
	}

	select {
	case <-workersDone:
	case <-ctx.Done():
	}
	if ctx.Err() != nil {
		terminateWorkers(started, parallelTerminateGrace)
		<-workersDone
		status.Finish(ctx, ctx.Err())
		return ctx.Err()
	}

	finalStates := inspectFinalParallelTasks(repo, directory, a.prefix, numbers)
	p := streams.presentation(streams.Out)
	var batchErrs []error
	if watchErr != nil && !errors.Is(watchErr, context.Canceled) {
		batchErrs = append(batchErrs, watchErr)
	}
	for i, n := range numbers {
		id := a.prefix.ID(n)
		final := finalStates[n]
		title := final.title
		if started[i] != nil && started[i].Launch().Title != "" {
			title = started[i].Launch().Title
		}
		if title == "" {
			title = titles[n]
		}
		if outcomes[i].err != nil {
			fmt.Fprintf(streams.Out, "%s  %s  %s\n", p.paint(id, "4"), p.paint("failed", "31"), p.paint(title, "3"))
			fmt.Fprintf(streams.Out, "  %s\n", p.text(outcomes[i].err.Error()))
			batchErrs = append(batchErrs, prefixTaskError(id, outcomes[i].err))
			continue
		}

		info := started[i].Launch()
		waitErr := waitErrs[i]
		if waitErr != nil || final.status == "blocked" {
			displayStatus := p.paint("failed", "31")
			outcomeWord := "failed"
			if final.status == "blocked" {
				displayStatus = p.status("blocked")
				outcomeWord = "blocked"
			}
			fmt.Fprintf(streams.Out, "%s  %s  %s\n", p.paint(id, "4"), displayStatus, p.paint(title, "3"))
			if info.Log != "" {
				fmt.Fprintf(streams.Out, "  Log: %s\n", p.inline(info.Log))
			}
			if final.reason != "" {
				for idx, line := range strings.Split(p.text(final.reason), "\n") {
					if idx == 0 {
						fmt.Fprintf(streams.Out, "  %s\n", line)
					} else {
						fmt.Fprintln(streams.Out, line)
					}
				}
			}
			switch {
			case waitErr != nil && info.Log != "":
				batchErrs = append(batchErrs, fmt.Errorf("%s %s (log: %s): %w", id, outcomeWord, info.Log, waitErr))
			case waitErr != nil:
				batchErrs = append(batchErrs, fmt.Errorf("%s %s: %w", id, outcomeWord, waitErr))
			case info.Log != "":
				batchErrs = append(batchErrs, fmt.Errorf("%s needs attention (log: %s)", id, info.Log))
			default:
				batchErrs = append(batchErrs, fmt.Errorf("%s needs attention", id))
			}
			continue
		}

		displayStatus := final.status
		if displayStatus != "merged" && displayStatus != "done" && displayStatus != "closed" {
			displayStatus = "done"
		}
		fmt.Fprintf(streams.Out, "%s  %s  %s\n", p.paint(id, "4"), p.status(displayStatus), p.paint(title, "3"))
	}

	batchErr := errors.Join(batchErrs...)
	status.Finish(ctx, batchErr)
	return batchErr
}
