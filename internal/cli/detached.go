package cli

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
)

const detachedCommandName = "__run-detached"

const maxReadyMessageBytes = 64 * 1024

type detachedRequest struct {
	Directory   string
	Args        []string
	Environment []string
}

type detachedLaunch struct {
	TaskID   string `json:"task_id,omitempty"`
	Title    string `json:"title,omitempty"`
	Topic    string `json:"topic,omitempty"`
	Checkout string `json:"checkout,omitempty"`
	Session  string `json:"session,omitempty"`
	Log      string `json:"log,omitempty"`
	PID      int    `json:"pid,omitempty"`
}

type detachedLauncher func(context.Context, detachedRequest) (detachedLaunch, error)

type detachedReady struct {
	OK       bool           `json:"ok"`
	Launch   detachedLaunch `json:"launch,omitempty"`
	Error    string         `json:"error,omitempty"`
	ExitCode int            `json:"exit_code,omitempty"`
}

type readinessReporter struct {
	file *os.File
	sent bool
}

func (r *readinessReporter) reportSuccess(info detachedLaunch) error {
	if r == nil || r.sent || r.file == nil {
		return nil
	}
	r.sent = true
	data, err := json.Marshal(detachedReady{OK: true, Launch: info})
	if err != nil {
		_ = r.file.Close()
		r.file = nil
		return err
	}
	data = append(data, '\n')
	_, writeErr := r.file.Write(data)
	closeErr := r.file.Close()
	r.file = nil
	return errors.Join(writeErr, closeErr)
}

func (r *readinessReporter) reportError(err error) {
	if r == nil || r.sent || r.file == nil || err == nil {
		return
	}
	r.sent = true
	data, marshalErr := json.Marshal(detachedReady{
		OK:       false,
		Error:    err.Error(),
		ExitCode: ExitCode(err),
	})
	if marshalErr == nil {
		data = append(data, '\n')
		_, _ = r.file.Write(data)
	}
	_ = r.file.Close()
	r.file = nil
}

func (r *readinessReporter) close() {
	if r == nil || r.file == nil {
		return
	}
	_ = r.file.Close()
	r.file = nil
}

type detachedRuntime struct {
	ready       *readinessReporter
	logFile     *os.File
	logPath     string
	redirectFD2 bool
}

func (d *detachedRuntime) switchLog(path string) (*os.File, error) {
	file, err := state.OpenRegularTruncate(path, 0600)
	if err != nil {
		return nil, err
	}
	if d.redirectFD2 {
		if err := dupStderr(file); err != nil {
			file.Close()
			return nil, err
		}
	}
	if d.logFile != nil {
		_ = d.logFile.Close()
	}
	d.logFile = file
	d.logPath = path
	return file, nil
}

func (d *detachedRuntime) closeLog() {
	if d == nil || d.logFile == nil {
		return
	}
	_ = d.logFile.Close()
	d.logFile = nil
}

func runLogPath(directory string, n int) string {
	return filepath.Join(directory, fmt.Sprintf("run-%d.log", n))
}

func init() {
	commands.register(commandSpec{
		name:        detachedCommandName,
		hidden:      true,
		min:         1,
		max:         math.MaxInt,
		numberedAll: true,
		options: map[string]optionKind{
			"--ready-fd": valueOption,
			"--worktree": valueOption,
			"--no-merge": flagOption,
			"--prompt":   valueOption,
			"--model":    valueOption,
		},
		validate: func(a arguments) error {
			raw := a.value("--ready-fd")
			if raw == "" {
				return errors.New("--ready-fd is required")
			}
			fd, err := strconv.Atoi(raw)
			if err != nil || fd < 3 {
				return fmt.Errorf("invalid --ready-fd value: %s", raw)
			}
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
		run: runDetachedCommand,
	})
}

func detachedArgs(cwd string, a arguments, numbers []int) ([]string, error) {
	args := []string{detachedCommandName}
	if a.flags["--no-merge"] {
		args = append(args, "--no-merge")
	}
	if len(a.values["--model"]) > 0 {
		args = append(args, "--model="+a.value("--model"))
	}
	if len(a.values["--prompt"]) > 0 {
		args = append(args, "--prompt="+a.value("--prompt"))
	}
	if len(a.values["--worktree"]) > 0 {
		wt := a.value("--worktree")
		if !filepath.IsAbs(wt) {
			wt = filepath.Join(cwd, wt)
		}
		abs, err := filepath.Abs(wt)
		if err != nil {
			return nil, err
		}
		args = append(args, "--worktree="+abs)
	}
	for _, n := range numbers {
		args = append(args, strconv.Itoa(n))
	}
	return args, nil
}

func prevalidateParallelLaunch(ctx context.Context, repo *git.Repository, a arguments, numbers []int, streams IO) (map[int]string, error) {
	if err := a.requireLocalHistory(repo); err != nil {
		return nil, err
	}
	if _, err := store.MetadataSignatures(repo); err != nil {
		return nil, err
	}
	if _, err := streams.lookPath("pi"); err != nil {
		return nil, errors.New("pi executable not found on PATH")
	}
	titles := make(map[int]string, len(numbers))
	err := withMetadata(ctx, repo, func(session *store.Session) error {
		tasks, err := session.Preview(a.prefix)
		if err != nil {
			return err
		}
		defer tasks.Close()
		head, err := tasks.Head()
		if err != nil {
			return err
		}
		defaultTarget, err := defaultTargetAt(tasks, head.ID)
		if err != nil {
			return err
		}
		for _, n := range numbers {
			task, err := tasks.ReadWorking(n)
			if err != nil {
				return err
			}
			if _, err := store.Status(task.Content); err != nil {
				return err
			}
			if _, err := taskDestination(task.Content, defaultTarget); err != nil {
				return fmt.Errorf("%s: %w", task.ID(), err)
			}
			titles[n] = task.Title
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return titles, nil
}

func prefixTaskError(id string, err error) error {
	if err == nil || strings.HasPrefix(err.Error(), id) {
		return err
	}
	return fmt.Errorf("%s: %w", id, err)
}

func printDetachedLaunch(streams IO, info detachedLaunch) {
	p := streams.presentation(streams.Out)
	fmt.Fprintf(streams.Out, "%s\nTopic: %s\nCheckout: %s\nSession: %s\nLog: %s\nPID: %d\n",
		p.task(info.TaskID, info.Title, ": "),
		p.inline(info.Topic),
		p.inline(info.Checkout),
		p.inline(info.Session),
		p.inline(info.Log),
		info.PID)
}

func launchDetachedTasks(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
	numbers := a.numbers()
	parallel := a.flags["--parallel"]
	if parallel {
		if _, err := prevalidateParallelLaunch(ctx, repo, a, numbers, streams); err != nil {
			return err
		}
	}

	launcher := streams.launchDetached
	if launcher == nil {
		launcher = launchDetachedNative
	}
	env := streams.environ()

	if !parallel || len(numbers) == 1 {
		reqArgs, err := detachedArgs(cwd, a, numbers)
		if err != nil {
			return err
		}
		info, err := launcher(ctx, detachedRequest{
			Directory:   cwd,
			Args:        reqArgs,
			Environment: env,
		})
		if err != nil {
			return err
		}
		printDetachedLaunch(streams, info)
		return nil
	}

	type outcome struct {
		launch detachedLaunch
		err    error
	}
	outcomes := make([]outcome, len(numbers))
	var wg sync.WaitGroup
	for i, n := range numbers {
		reqArgs, err := detachedArgs(cwd, a, []int{n})
		if err != nil {
			outcomes[i].err = err
			continue
		}
		wg.Add(1)
		go func(idx int, args []string) {
			defer wg.Done()
			info, err := launcher(ctx, detachedRequest{
				Directory:   cwd,
				Args:        args,
				Environment: env,
			})
			outcomes[idx] = outcome{launch: info, err: err}
		}(i, reqArgs)
	}
	wg.Wait()

	printed := 0
	var errs []error
	for i, res := range outcomes {
		if res.err != nil {
			errs = append(errs, prefixTaskError(a.prefix.ID(numbers[i]), res.err))
			continue
		}
		if printed > 0 {
			fmt.Fprintln(streams.Out)
		}
		printDetachedLaunch(streams, res.launch)
		printed++
	}
	return errors.Join(errs...)
}

func detachedStartupError(code int, message string) error {
	if message == "" {
		message = "background worker failed to start"
	}
	err := errors.New(message)
	if code == 2 {
		return &usageError{err}
	}
	if code == 0 {
		code = 1
	}
	return &exitError{Code: code, Err: err}
}

func waitExitCode(cmd *exec.Cmd, waitErr error) int {
	if waitErr == nil {
		return 0
	}
	if cmd.ProcessState != nil {
		if status, ok := cmd.ProcessState.Sys().(syscall.WaitStatus); ok {
			if status.Signaled() {
				return 128 + int(status.Signal())
			}
			if code := status.ExitStatus(); code > 0 {
				return code
			}
		}
	}
	return 1
}

const startupCancelGrace = 2 * time.Second

func startWorkerNative(ctx context.Context, req detachedRequest, detach bool) (detachedLaunch, *exec.Cmd, error) {
	if err := ctx.Err(); err != nil {
		return detachedLaunch{}, nil, err
	}
	if len(req.Args) == 0 {
		return detachedLaunch{}, nil, errors.New("empty detached worker arguments")
	}
	executable, err := os.Executable()
	if err != nil {
		return detachedLaunch{}, nil, fmt.Errorf("locate tasks executable: %w", err)
	}
	devNull, err := os.OpenFile(os.DevNull, os.O_RDWR, 0)
	if err != nil {
		return detachedLaunch{}, nil, err
	}
	readyR, readyW, err := os.Pipe()
	if err != nil {
		devNull.Close()
		return detachedLaunch{}, nil, err
	}
	defer readyR.Close()

	args := make([]string, 0, len(req.Args)+1)
	args = append(args, req.Args[0], "--ready-fd=3")
	args = append(args, req.Args[1:]...)

	cmd := exec.Command(executable, args...)
	cmd.Dir = req.Directory
	cmd.Env = req.Environment
	cmd.Stdin = devNull
	cmd.Stdout = devNull
	cmd.Stderr = devNull
	cmd.ExtraFiles = []*os.File{readyW}
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}

	if err := cmd.Start(); err != nil {
		devNull.Close()
		readyW.Close()
		return detachedLaunch{}, nil, err
	}
	_ = devNull.Close()
	_ = readyW.Close()

	type readResult struct {
		data []byte
		err  error
	}
	readCh := make(chan readResult, 1)
	go func() {
		data, err := io.ReadAll(io.LimitReader(readyR, maxReadyMessageBytes))
		readCh <- readResult{data: data, err: err}
	}()

	select {
	case <-ctx.Done():
		_ = syscall.Kill(-cmd.Process.Pid, syscall.SIGTERM)
		waitDone := make(chan error, 1)
		go func() {
			waitDone <- cmd.Wait()
		}()
		timer := time.NewTimer(startupCancelGrace)
		defer timer.Stop()
		select {
		case <-waitDone:
		case <-timer.C:
			_ = syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
			<-waitDone
		}
		<-readCh
		return detachedLaunch{}, nil, ctx.Err()
	case res := <-readCh:
		var msg detachedReady
		if res.err == nil && len(res.data) > 0 && json.Unmarshal(res.data, &msg) == nil {
			if msg.OK {
				if detach {
					_ = cmd.Process.Release()
					return msg.Launch, nil, nil
				}
				return msg.Launch, cmd, nil
			}
			_ = cmd.Wait()
			return detachedLaunch{}, nil, detachedStartupError(msg.ExitCode, msg.Error)
		}
		waitErr := cmd.Wait()
		code := waitExitCode(cmd, waitErr)
		if code == 0 {
			code = 1
		}
		if res.err != nil {
			return detachedLaunch{}, nil, &exitError{Code: code, Err: fmt.Errorf("read background worker readiness: %w", res.err)}
		}
		if waitErr != nil {
			return detachedLaunch{}, nil, &exitError{Code: code, Err: fmt.Errorf("background worker exited before ready: %w", waitErr)}
		}
		return detachedLaunch{}, nil, &exitError{Code: code, Err: errors.New("background worker exited before ready")}
	}
}

func launchDetachedNative(ctx context.Context, req detachedRequest) (detachedLaunch, error) {
	launch, _, err := startWorkerNative(ctx, req, true)
	return launch, err
}

func runDetachedCommand(ctx context.Context, cwd string, _ *git.Repository, a arguments, streams IO) error {
	fd, err := strconv.Atoi(a.value("--ready-fd"))
	if err != nil || fd < 3 {
		return &usageError{fmt.Errorf("invalid --ready-fd value: %s", a.value("--ready-fd"))}
	}
	syscall.CloseOnExec(fd)
	readyFile := os.NewFile(uintptr(fd), "ready")
	if readyFile == nil {
		return errors.New("invalid readiness descriptor")
	}
	if _, err := readyFile.Stat(); err != nil {
		_ = readyFile.Close()
		return fmt.Errorf("invalid readiness descriptor: %w", err)
	}
	reporter := &readinessReporter{file: readyFile}
	defer reporter.close()

	detached := &detachedRuntime{
		ready:       reporter,
		redirectFD2: streams.Err == os.Stderr,
	}
	defer detached.closeLog()

	fail := func(err error) error {
		if err == nil {
			return nil
		}
		if !reporter.sent {
			reporter.reportError(err)
			return &reportedError{err}
		}
		if detached.logFile != nil {
			WriteError(detached.logFile, err)
			return &reportedError{err}
		}
		return err
	}

	repo, err := openRepositoryArguments(cwd, &a, false)
	if err != nil {
		return fail(err)
	}
	defer repo.Close()

	if _, supplied := a.values["--worktree"]; supplied && a.value("--worktree") == "" {
		return fail(errors.New("--worktree requires a nonempty path"))
	}
	opts, err := resolveLaunchOptions(a, streams)
	if err != nil {
		return fail(err)
	}

	return fail(launchTaskWithOptionsDetached(ctx, cwd, repo, a, opts, streams, detached))
}
