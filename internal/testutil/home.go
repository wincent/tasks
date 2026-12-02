package testutil

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

const (
	isolatedHomeEnv      = "TASKS_TEST_HOME_ISOLATED"
	globalConfigChildEnv = "TASKS_TEST_GLOBAL_CONFIG_CHILD"
)

// RunWithIsolatedHome keeps tests from loading personal Git configuration.
// Call it from TestMain before libgit2 caches its config search paths.
func RunWithIsolatedHome(run func() int) int {
	if os.Getenv(isolatedHomeEnv) == "1" {
		// Re-executed test binaries inherit the parent's isolated home or an
		// explicit fixture home for tests of global configuration discovery.
		return run()
	}

	home, err := os.MkdirTemp("", "tasks-test-home-")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	defer os.RemoveAll(home)

	for _, setting := range [][2]string{{"HOME", home}, {"XDG_CONFIG_HOME", home}, {isolatedHomeEnv, "1"}} {
		if err := os.Setenv(setting[0], setting[1]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
	}
	return run()
}

// RunWithGlobalGitConfig re-executes the current test in a fresh subprocess
// with HOME populated by files (relative paths under HOME, such as
// ".gitconfig"). Because libgit2 caches global config search paths at
// initialization, a fresh process ensures the fixture HOME is discovered
// without mutating process-global state.
//
// In the parent process, RunWithGlobalGitConfig calls t.Parallel() so the
// subprocess runs concurrently with other parallel tests, while the child
// process runs the single targeted test sequentially (so the test body may
// call t.Setenv or mutate package-global test hooks). Callers must invoke
// RunWithGlobalGitConfig before any non-parallel setup and must not call
// t.Parallel() beforehand. It returns true in the parent after the child
// succeeds, and false inside the child so the test body executes.
func RunWithGlobalGitConfig(t *testing.T, files map[string]string) bool {
	t.Helper()
	if os.Getenv(globalConfigChildEnv) == t.Name() {
		return false
	}
	t.Parallel()
	home := t.TempDir()
	for rel, content := range files {
		dst := filepath.Join(home, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(dst), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dst, []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
	}
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	parts := strings.Split(t.Name(), "/")
	for i, part := range parts {
		parts[i] = "^" + regexp.QuoteMeta(part) + "$"
	}
	command := exec.CommandContext(t.Context(), executable, "-test.run="+strings.Join(parts, "/"))
	command.Env = EnvWithOverrides(
		dropEnvPrefixes(os.Environ(), "GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"),
		"HOME="+home,
		"XDG_CONFIG_HOME="+filepath.Join(home, "xdg"),
		"GIT_CONFIG_COUNT=0",
		"GIT_CONFIG_PARAMETERS=",
		isolatedHomeEnv+"=1",
		globalConfigChildEnv+"="+t.Name(),
	)
	if output, err := command.CombinedOutput(); err != nil {
		t.Fatalf("%s subprocess: %v\n%s", t.Name(), err, output)
	}
	return true
}

// EnvWithOverrides returns a copy of base (or os.Environ() when base is nil)
// with overrides applied in order. Each override in "KEY=VALUE" form sets or
// replaces KEY (removing any prior occurrences in base); a bare "KEY" without
// "=" removes all occurrences of KEY. Base entries without "=" or with an
// empty key are omitted.
func EnvWithOverrides(base []string, overrides ...string) []string {
	if base == nil {
		base = os.Environ()
	}
	overrideKeys := make(map[string]struct{}, len(overrides))
	effective := make(map[string]string, len(overrides))
	order := make([]string, 0, len(overrides))
	for _, override := range overrides {
		key, value, hasValue := strings.Cut(override, "=")
		if key == "" {
			continue
		}
		if _, seen := overrideKeys[key]; !seen {
			overrideKeys[key] = struct{}{}
			order = append(order, key)
		}
		if hasValue {
			effective[key] = value
		} else {
			delete(effective, key)
		}
	}
	result := make([]string, 0, len(base)+len(effective))
	for _, entry := range base {
		key, _, ok := strings.Cut(entry, "=")
		if !ok || key == "" {
			continue
		}
		if _, overridden := overrideKeys[key]; overridden {
			continue
		}
		result = append(result, entry)
	}
	for _, key := range order {
		if value, ok := effective[key]; ok {
			result = append(result, key+"="+value)
		}
	}
	return result
}

func dropEnvPrefixes(base []string, prefixes ...string) []string {
	result := make([]string, 0, len(base))
	for _, entry := range base {
		key, _, ok := strings.Cut(entry, "=")
		if !ok || key == "" {
			continue
		}
		drop := false
		for _, prefix := range prefixes {
			if strings.HasPrefix(key, prefix) {
				drop = true
				break
			}
		}
		if !drop {
			result = append(result, entry)
		}
	}
	return result
}
