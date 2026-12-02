package main

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"runtime"
	"strings"
	"testing"
	"time"
)

func shouldSkipNestedDarwinSandbox(goos string, getenv func(string) string, exitCode int, output string) bool {
	if goos != "darwin" || getenv("CI") != "" || getenv("NONO_CAP_FILE") == "" {
		return false
	}
	if exitCode != denyExecSetupExitCode {
		return false
	}
	return strings.Contains(output, "cannot establish test exec denial: Operation not permitted")
}

func TestShouldSkipNestedDarwinSandbox(t *testing.T) {
	t.Parallel()
	const nestedPermErr = "sandbox initialization failed: Operation not permitted\ncannot establish test exec denial: Operation not permitted\n"
	env := func(values map[string]string) func(string) string {
		return func(key string) string { return values[key] }
	}
	for _, tc := range []struct {
		name     string
		goos     string
		env      map[string]string
		exitCode int
		output   string
		want     bool
	}{
		{
			name:     "darwin inside nono outside CI",
			goos:     "darwin",
			env:      map[string]string{"NONO_CAP_FILE": "/tmp/.nono.json"},
			exitCode: denyExecSetupExitCode,
			output:   nestedPermErr,
			want:     true,
		},
		{
			name:     "fail closed in CI",
			goos:     "darwin",
			env:      map[string]string{"CI": "true", "NONO_CAP_FILE": "/tmp/.nono.json"},
			exitCode: denyExecSetupExitCode,
			output:   nestedPermErr,
			want:     false,
		},
		{
			name:     "fail closed on unsandboxed darwin host",
			goos:     "darwin",
			env:      nil,
			exitCode: denyExecSetupExitCode,
			output:   nestedPermErr,
			want:     false,
		},
		{
			name:     "fail closed on linux",
			goos:     "linux",
			env:      map[string]string{"NONO_CAP_FILE": "/tmp/.nono.json"},
			exitCode: denyExecSetupExitCode,
			output:   nestedPermErr,
			want:     false,
		},
		{
			name:     "fail closed on positive control exit code",
			goos:     "darwin",
			env:      map[string]string{"NONO_CAP_FILE": "/tmp/.nono.json"},
			exitCode: 78,
			output:   nestedPermErr,
			want:     false,
		},
		{
			name:     "fail closed on other sandbox error",
			goos:     "darwin",
			env:      map[string]string{"NONO_CAP_FILE": "/tmp/.nono.json"},
			exitCode: denyExecSetupExitCode,
			output:   "cannot establish test exec denial: syntax error\n",
			want:     false,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			if got := shouldSkipNestedDarwinSandbox(tc.goos, env(tc.env), tc.exitCode, tc.output); got != tc.want {
				t.Fatalf("shouldSkipNestedDarwinSandbox() = %v, want %v", got, tc.want)
			}
		})
	}
}

func TestNativeLifecycleWithOSExecutionDenied(t *testing.T) {
	t.Parallel()
	root, _ := seedRepo(t)
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	commands := [][]string{
		{"init"},
		{"create", "No subprocess", "--body", "native execution"},
		{"list", "all", "--json"}, {"show", "1", "--raw"},
		{"comment", "1", "--body", "no interpreter"},
		{"status", "--json"},
		{"close", "1", "--body", "fixture closed"},
		{"check"},
	}
	for i, args := range commands {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		command := exec.CommandContext(ctx, executable, args...)
		command.Dir = root
		command.Env = append(os.Environ(), "TASK_TEST_MAIN_HELPER=1", "TASK_TEST_DENY_EXEC=1")
		output, err := command.CombinedOutput()
		cancel()
		if err != nil {
			var exitErr *exec.ExitError
			if i == 0 && errors.As(err, &exitErr) && shouldSkipNestedDarwinSandbox(runtime.GOOS, os.Getenv, exitErr.ExitCode(), string(output)) {
				t.Skipf("nested macOS Seatbelt sandbox_init is denied inside nono: %s", strings.TrimSpace(string(output)))
			}
			// This check is required on CI and unsandboxed hosts, not a silent unsupported-host skip.
			t.Fatalf("OS-denied %v: %v\n%s", args, err, output)
		}
		if strings.Contains(string(output), "positive control failed") {
			t.Fatal(string(output))
		}
	}
}
