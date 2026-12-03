package testutil

import (
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestMain(m *testing.M) {
	os.Exit(RunWithIsolatedHome(m.Run))
}

func ambientGitEnv() [][2]string {
	return [][2]string{
		{"GIT_CONFIG_GLOBAL", "/tmp/ambient-global"},
		{"GIT_CONFIG_SYSTEM", "/tmp/ambient-system"},
		{"GIT_CONFIG_NOSYSTEM", "1"},
		{"GIT_CONFIG", "/tmp/ambient-config"},
		{"GIT_CONFIG_COUNT", "1"},
		{"GIT_CONFIG_PARAMETERS", "unclosed"},
		{"GIT_CONFIG_KEY_0", "user.name"},
		{"GIT_CONFIG_VALUE_0", "Ambient"},
		{"GIT_DIR", "/tmp/nonexistent"},
		{"GIT_WORK_TREE", "/tmp/nonexistent-wt"},
		{"GIT_COMMON_DIR", "/tmp/nonexistent-common"},
		{"GIT_INDEX_FILE", "/tmp/nonexistent-index"},
		{"GIT_NAMESPACE", "ambient"},
		{"GIT_OBJECT_DIRECTORY", "/tmp/nonexistent-objects"},
		{"GIT_ALTERNATE_OBJECT_DIRECTORIES", "/tmp/nonexistent-alt"},
		{"GIT_CEILING_DIRECTORIES", "/tmp"},
		{"GIT_DISCOVERY_ACROSS_FILESYSTEM", "1"},
		{"GIT_TEMPLATE_DIR", "/tmp/nonexistent-template-dir"},
		{"GIT_ATTR_NOSYSTEM", "1"},
		{"GIT_REPLACE_REF_BASE", "refs/ambient-replace/"},
		{"GIT_NO_REPLACE_OBJECTS", "1"},
		{"GIT_AUTHOR_NAME", "Ambient"},
		{"GIT_AUTHOR_EMAIL", "ambient@example.invalid"},
		{"GIT_AUTHOR_DATE", "1700000000 +0000"},
		{"GIT_COMMITTER_NAME", "Ambient"},
		{"GIT_COMMITTER_EMAIL", "ambient@example.invalid"},
		{"GIT_COMMITTER_DATE", "1700000000 +0000"},
	}
}

func assertNoSanitizedGitEnv(t *testing.T) {
	t.Helper()
	for _, key := range sanitizedGitEnvKeys {
		if value, ok := os.LookupEnv(key); ok {
			t.Fatalf("expected %s to be unset, got %q", key, value)
		}
	}
	for _, entry := range os.Environ() {
		key, _, _ := strings.Cut(entry, "=")
		if isSanitizedGitEnvKey(key) {
			t.Fatalf("unexpected inherited sanitized git env entry: %q", entry)
		}
	}
}

func TestEnvWithOverrides(t *testing.T) {
	t.Parallel()

	t.Run("sets replaces unsets and preserves base", func(t *testing.T) {
		t.Parallel()
		base := []string{"KEEP=1", "REPLACE=old", "DROP=bye", "EMPTY_SET=nonempty"}
		original := slices.Clone(base)

		got := EnvWithOverrides(base, "REPLACE=new", "DROP", "EMPTY_SET=", "ADDED=a=b", "MISSING")
		want := []string{"KEEP=1", "REPLACE=new", "EMPTY_SET=", "ADDED=a=b"}
		if !slices.Equal(got, want) {
			t.Fatalf("EnvWithOverrides = %#v; want %#v", got, want)
		}
		if !slices.Equal(base, original) {
			t.Fatalf("base slice was mutated: got %#v; want %#v", base, original)
		}
	})

	t.Run("handles duplicates and ordered overrides", func(t *testing.T) {
		t.Parallel()
		base := []string{"DUP=1", "OTHER=ok", "DUP=2", "RM=a", "RM=b"}

		got := EnvWithOverrides(base,
			"DUP=3",
			"DUP=4",
			"RM",
			"FLIP=first",
			"FLIP",
			"READD",
			"READD=back",
		)
		want := []string{"OTHER=ok", "DUP=4", "READD=back"}
		if !slices.Equal(got, want) {
			t.Fatalf("EnvWithOverrides = %#v; want %#v", got, want)
		}
	})

	t.Run("empty non-nil base does not inherit os.Environ", func(t *testing.T) {
		t.Parallel()
		got := EnvWithOverrides([]string{}, "ONLY=here")
		want := []string{"ONLY=here"}
		if !slices.Equal(got, want) {
			t.Fatalf("EnvWithOverrides([]string{}, ...) = %#v; want %#v", got, want)
		}
	})

	t.Run("nil base inherits os.Environ", func(t *testing.T) {
		t.Parallel()
		env := os.Environ()
		if len(env) == 0 {
			t.Skip("os.Environ() is empty")
		}
		sampleKey, _, ok := strings.Cut(env[0], "=")
		if !ok || sampleKey == "" {
			t.Fatalf("unexpected os.Environ()[0]: %q", env[0])
		}

		got := EnvWithOverrides(nil, sampleKey, "TASKS_TESTUTIL_INHERIT=1")
		if slices.ContainsFunc(got, func(entry string) bool {
			k, _, _ := strings.Cut(entry, "=")
			return k == sampleKey
		}) {
			t.Fatalf("expected %q to be unset when base is nil", sampleKey)
		}
		if !slices.Contains(got, "TASKS_TESTUTIL_INHERIT=1") {
			t.Fatalf("expected added override in result when base is nil")
		}
	})

	t.Run("omits malformed entries and ignores empty keys", func(t *testing.T) {
		t.Parallel()
		base := []string{"GOOD=1", "NO_EQUALS", "=empty", "ALSO_GOOD=2"}
		got := EnvWithOverrides(base, "", "=ignored", "ADDED=3")
		want := []string{"GOOD=1", "ALSO_GOOD=2", "ADDED=3"}
		if !slices.Equal(got, want) {
			t.Fatalf("EnvWithOverrides = %#v; want %#v", got, want)
		}
	})
}

func TestDropEnvPrefixes(t *testing.T) {
	t.Parallel()
	base := []string{
		"HOME=/tmp/home",
		"GIT_CONFIG_KEY_0=user.name",
		"GIT_CONFIG_VALUE_0=Alice",
		"GIT_CONFIG_COUNT=1",
		"NO_EQUALS",
	}
	got := dropEnvPrefixes(base, "GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_")
	want := []string{"HOME=/tmp/home", "GIT_CONFIG_COUNT=1"}
	if !slices.Equal(got, want) {
		t.Fatalf("dropEnvPrefixes = %#v; want %#v", got, want)
	}
}

func TestRunWithIsolatedHome(t *testing.T) {
	t.Run("isolates home sanitizes ambient Git env and restores on exit", func(t *testing.T) {
		origHome := t.TempDir()
		origXDG := filepath.Join(origHome, "orig-xdg")
		t.Setenv("HOME", origHome)
		t.Setenv("XDG_CONFIG_HOME", origXDG)
		t.Setenv(isolatedHomeEnv, "")
		if err := os.Unsetenv(isolatedHomeEnv); err != nil {
			t.Fatal(err)
		}
		t.Setenv("TASKS_TESTUTIL_PRESERVE", "keep")

		ambient := ambientGitEnv()
		for _, pair := range ambient {
			t.Setenv(pair[0], pair[1])
		}

		var isolatedHome string
		code := RunWithIsolatedHome(func() int {
			isolatedHome = os.Getenv("HOME")
			if isolatedHome == "" || isolatedHome == origHome {
				t.Errorf("isolated HOME = %q; want fresh temp dir distinct from %q", isolatedHome, origHome)
			}
			if got := os.Getenv("XDG_CONFIG_HOME"); got != isolatedHome {
				t.Errorf("isolated XDG_CONFIG_HOME = %q; want %q", got, isolatedHome)
			}
			if got := os.Getenv(isolatedHomeEnv); got != "1" {
				t.Errorf("%s = %q; want 1", isolatedHomeEnv, got)
			}
			if got := os.Getenv("TASKS_TESTUTIL_PRESERVE"); got != "keep" {
				t.Errorf("TASKS_TESTUTIL_PRESERVE = %q; want keep", got)
			}
			for _, pair := range ambient {
				if value, ok := os.LookupEnv(pair[0]); ok {
					t.Errorf("ambient %s leaked into RunWithIsolatedHome: %q", pair[0], value)
				}
			}
			assertNoSanitizedGitEnv(t)
			return 42
		})

		if code != 42 {
			t.Fatalf("RunWithIsolatedHome returned %d; want 42", code)
		}
		if _, err := os.Stat(isolatedHome); !os.IsNotExist(err) {
			t.Fatalf("isolated home %q was not removed: %v", isolatedHome, err)
		}
		if got := os.Getenv("HOME"); got != origHome {
			t.Fatalf("HOME after exit = %q; want restored %q", got, origHome)
		}
		if got := os.Getenv("XDG_CONFIG_HOME"); got != origXDG {
			t.Fatalf("XDG_CONFIG_HOME after exit = %q; want restored %q", got, origXDG)
		}
		if got, ok := os.LookupEnv(isolatedHomeEnv); ok {
			t.Fatalf("%s after exit = %q (%v); want unset", isolatedHomeEnv, got, ok)
		}
		for _, pair := range ambient {
			if got, ok := os.LookupEnv(pair[0]); !ok || got != pair[1] {
				t.Fatalf("%s after exit = %q (%v); want restored %q", pair[0], got, ok, pair[1])
			}
		}
	})

	t.Run("skips re-isolation when already isolated", func(t *testing.T) {
		origHome := t.TempDir()
		t.Setenv("HOME", origHome)
		t.Setenv(isolatedHomeEnv, "1")
		t.Setenv("GIT_AUTHOR_NAME", "Explicit")

		code := RunWithIsolatedHome(func() int {
			if got := os.Getenv("HOME"); got != origHome {
				t.Errorf("HOME = %q; want preserved %q", got, origHome)
			}
			if got := os.Getenv("GIT_AUTHOR_NAME"); got != "Explicit" {
				t.Errorf("GIT_AUTHOR_NAME = %q; want preserved Explicit", got)
			}
			return 7
		})
		if code != 7 {
			t.Fatalf("RunWithIsolatedHome returned %d; want 7", code)
		}
	})
}

func TestRunWithGlobalGitConfig(t *testing.T) {
	if RunWithGlobalGitConfig(t, map[string]string{
		".gitconfig":     "[test]\n\tkey = global\n",
		"xdg/git/config": "[test]\n\txdg = true\n",
	}) {
		return
	}

	// Verify the child executes sequentially (so t.Setenv is permitted).
	t.Setenv("TASKS_TESTUTIL_CHILD_SETENV", "1")

	home := os.Getenv("HOME")
	xdg := os.Getenv("XDG_CONFIG_HOME")
	if home == "" || xdg != filepath.Join(home, "xdg") {
		t.Fatalf("unexpected HOME=%q XDG_CONFIG_HOME=%q", home, xdg)
	}
	assertNoSanitizedGitEnv(t)

	globalBytes, err := os.ReadFile(filepath.Join(home, ".gitconfig"))
	if err != nil || string(globalBytes) != "[test]\n\tkey = global\n" {
		t.Fatalf(".gitconfig = %q, %v", string(globalBytes), err)
	}
	xdgBytes, err := os.ReadFile(filepath.Join(xdg, "git", "config"))
	if err != nil || string(xdgBytes) != "[test]\n\txdg = true\n" {
		t.Fatalf("xdg/git/config = %q, %v", string(xdgBytes), err)
	}
}

func TestRunWithGlobalGitConfigSanitizesAmbientGitEnv(t *testing.T) {
	t.Parallel()

	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	ambient := ambientGitEnv()
	overrides := make([]string, 0, len(ambient)+1)
	for _, pair := range ambient {
		overrides = append(overrides, pair[0]+"="+pair[1])
	}
	// Mark the intermediate test binary as already isolated so TestMain leaves
	// the ambient Git variables intact and RunWithGlobalGitConfig itself must
	// sanitize them before launching the child process.
	overrides = append(overrides, isolatedHomeEnv+"=1")

	cmd := exec.CommandContext(t.Context(), executable, "-test.run=^TestRunWithGlobalGitConfig$")
	cmd.Env = EnvWithOverrides(os.Environ(), overrides...)
	if output, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("TestRunWithGlobalGitConfig with ambient Git env: %v\n%s", err, output)
	}
}
