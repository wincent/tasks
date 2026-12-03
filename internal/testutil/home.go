package testutil

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"
)

const (
	isolatedHomeEnv      = "TASKS_TEST_HOME_ISOLATED"
	globalConfigChildEnv = "TASKS_TEST_GLOBAL_CONFIG_CHILD"
)

// sanitizedGitEnvKeys and sanitizedGitEnvPrefixes define the shared Git
// environment sanitization list cleared by RunWithIsolatedHome and
// RunWithGlobalGitConfig so ambient developer Git settings cannot leak into
// tests.
var (
	sanitizedGitEnvKeys = []string{
		"GIT_CONFIG_GLOBAL",
		"GIT_CONFIG_SYSTEM",
		"GIT_CONFIG_NOSYSTEM",
		"GIT_CONFIG",
		"GIT_CONFIG_COUNT",
		"GIT_CONFIG_PARAMETERS",
		"GIT_DIR",
		"GIT_WORK_TREE",
		"GIT_COMMON_DIR",
		"GIT_INDEX_FILE",
		"GIT_NAMESPACE",
		"GIT_OBJECT_DIRECTORY",
		"GIT_ALTERNATE_OBJECT_DIRECTORIES",
		"GIT_CEILING_DIRECTORIES",
		"GIT_DISCOVERY_ACROSS_FILESYSTEM",
		"GIT_TEMPLATE_DIR",
		"GIT_ATTR_NOSYSTEM",
		"GIT_REPLACE_REF_BASE",
		"GIT_NO_REPLACE_OBJECTS",
	}
	sanitizedGitEnvPrefixes = []string{
		"GIT_CONFIG_KEY_",
		"GIT_CONFIG_VALUE_",
		"GIT_AUTHOR_",
		"GIT_COMMITTER_",
	}
)

type savedEnvVar struct {
	key   string
	value string
	ok    bool
}

func isSanitizedGitEnvKey(key string) bool {
	if slices.Contains(sanitizedGitEnvKeys, key) {
		return true
	}
	for _, prefix := range sanitizedGitEnvPrefixes {
		if strings.HasPrefix(key, prefix) {
			return true
		}
	}
	return false
}

func saveEnvVar(key string) savedEnvVar {
	value, ok := os.LookupEnv(key)
	return savedEnvVar{key: key, value: value, ok: ok}
}

func restoreEnvVars(saved []savedEnvVar) {
	for i := len(saved) - 1; i >= 0; i-- {
		entry := saved[i]
		if entry.ok {
			_ = os.Setenv(entry.key, entry.value)
		} else {
			_ = os.Unsetenv(entry.key)
		}
	}
}

// RunWithIsolatedHome keeps tests from loading personal Git configuration or
// inheriting ambient Git environment overrides. Call it from TestMain before
// libgit2 caches its config search paths.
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

	var saved []savedEnvVar
	seen := make(map[string]struct{})
	saveOnce := func(key string) {
		if _, exists := seen[key]; exists {
			return
		}
		seen[key] = struct{}{}
		saved = append(saved, saveEnvVar(key))
	}
	defer func() {
		restoreEnvVars(saved)
	}()

	for _, entry := range os.Environ() {
		key, _, ok := strings.Cut(entry, "=")
		if !ok || !isSanitizedGitEnvKey(key) {
			continue
		}
		saveOnce(key)
		if err := os.Unsetenv(key); err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
	}

	for _, setting := range [][2]string{{"HOME", home}, {"XDG_CONFIG_HOME", home}, {isolatedHomeEnv, "1"}} {
		saveOnce(setting[0])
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
	overrides := make([]string, 0, len(sanitizedGitEnvKeys)+4)
	overrides = append(overrides, sanitizedGitEnvKeys...)
	overrides = append(overrides,
		"HOME="+home,
		"XDG_CONFIG_HOME="+filepath.Join(home, "xdg"),
		isolatedHomeEnv+"=1",
		globalConfigChildEnv+"="+t.Name(),
	)
	command.Env = EnvWithOverrides(
		dropEnvPrefixes(os.Environ(), sanitizedGitEnvPrefixes...),
		overrides...,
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
