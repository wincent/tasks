package process

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	if mode := os.Getenv("TASK_TEST_PROCESS_HELPER"); mode != "" {
		switch mode {
		case "success":
			fmt.Fprintln(os.Stdout, "stdout diagnostic")
			fmt.Fprintln(os.Stderr, "stderr diagnostic")
			os.Exit(0)
		case "failure":
			os.Exit(7)
		case "signal":
			_ = syscall.Kill(os.Getpid(), syscall.SIGTERM)
			os.Exit(9)
		case "wait":
			time.Sleep(time.Hour)
		case "orphan-group":
			binary, err := os.Executable()
			if err != nil {
				os.Exit(11)
			}
			hold := os.NewFile(3, "hold")
			done := os.NewFile(4, "done")
			cmd := exec.Command(binary)
			cmd.Env = append(os.Environ(), "TASK_TEST_PROCESS_HELPER=wait-eof")
			cmd.ExtraFiles = []*os.File{hold, done}
			if err := cmd.Start(); err != nil {
				os.Exit(12)
			}
			os.Exit(0)
		case "wait-eof":
			hold := os.NewFile(3, "hold")
			done := os.NewFile(4, "done")
			_, _ = io.Copy(io.Discard, hold)
			_ = done.Close()
			os.Exit(0)
		}
		os.Exit(8)
	}
	os.Exit(m.Run())
}

func TestNativeProcessExitSignalsAndCancellation(t *testing.T) {
	t.Parallel()
	binary, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	for _, mode := range []string{"success", "failure", "signal", "wait"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			if mode == "wait" {
				ctx, cancel = context.WithTimeout(context.Background(), 100*time.Millisecond)
				defer cancel()
			}
			var out, diagnostic bytes.Buffer
			result := (Native{}).Run(ctx, Command{Args: []string{binary}, Environment: append(os.Environ(), "TASK_TEST_PROCESS_HELPER="+mode), Out: &out, Err: &diagnostic, Group: true, RequireGroupExit: true})
			want := map[string]int{"success": 0, "failure": 7, "signal": -int(syscall.SIGTERM), "wait": -int(syscall.SIGTERM)}[mode]
			if result.Code != want {
				t.Fatalf("%+v want %d", result, want)
			}
			if mode == "success" && (!strings.Contains(out.String(), "stdout diagnostic") || !strings.Contains(diagnostic.String(), "stderr diagnostic")) {
				t.Fatal(out.String(), diagnostic.String())
			}
		})
	}
}
func TestProcessErrorsKeepDiagnostics(t *testing.T) {
	t.Parallel()
	result := (Native{}).Run(context.Background(), Command{Args: []string{"/nonexistent/task-validator"}})
	if result.Code != 127 || result.Err == nil {
		t.Fatal(result)
	}
	err := Failure([]string{"tool", "argument with spaces"}, Result{Code: 7}, "actual stdout failure", "informational stderr")
	for _, value := range []string{"exit 7", "'argument with spaces'", "stdout:\nactual stdout failure", "stderr:\ninformational stderr"} {
		if !strings.Contains(err.Error(), value) {
			t.Fatal(err)
		}
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	result = (Native{}).Run(ctx, Command{Args: []string{"never-start"}})
	if !errors.Is(result.Err, context.Canceled) {
		t.Fatal(result)
	}
}

func TestNativeRequireGroupExitReturnsErrGroupStillRunning(t *testing.T) {
	t.Parallel()
	binary, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	holdR, holdW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	doneR, doneW, err := os.Pipe()
	if err != nil {
		holdR.Close()
		holdW.Close()
		t.Fatal(err)
	}
	t.Cleanup(func() {
		holdW.Close()
		doneR.Close()
	})

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	var out, diagnostic bytes.Buffer
	result := (Native{}).Run(ctx, Command{
		Args:             []string{binary},
		Environment:      append(os.Environ(), "TASK_TEST_PROCESS_HELPER=orphan-group"),
		Out:              &out,
		Err:              &diagnostic,
		ExtraFiles:       []*os.File{holdR, doneW},
		Group:            true,
		RequireGroupExit: true,
	})
	holdR.Close()
	doneW.Close()

	if result.Code != 1 || !errors.Is(result.Err, ErrGroupStillRunning) {
		t.Fatalf("RequireGroupExit with surviving grandchild = %+v, want code 1 with ErrGroupStillRunning", result)
	}

	if err := holdW.Close(); err != nil {
		t.Fatal(err)
	}
	if err := doneR.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := io.ReadAll(doneR); err != nil {
		t.Fatalf("grandchild did not exit after closing hold pipe: %v", err)
	}
}
