package testutil

import (
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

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
	if got := os.Getenv("GIT_CONFIG_COUNT"); got != "0" {
		t.Fatalf("GIT_CONFIG_COUNT = %q; want 0", got)
	}
	if got, ok := os.LookupEnv("GIT_CONFIG_PARAMETERS"); !ok || got != "" {
		t.Fatalf("GIT_CONFIG_PARAMETERS = %q (%v); want empty set value", got, ok)
	}
	for _, entry := range os.Environ() {
		key, _, _ := strings.Cut(entry, "=")
		if strings.HasPrefix(key, "GIT_CONFIG_KEY_") || strings.HasPrefix(key, "GIT_CONFIG_VALUE_") {
			t.Fatalf("unexpected inherited git config env entry: %q", entry)
		}
	}

	globalBytes, err := os.ReadFile(filepath.Join(home, ".gitconfig"))
	if err != nil || string(globalBytes) != "[test]\n\tkey = global\n" {
		t.Fatalf(".gitconfig = %q, %v", string(globalBytes), err)
	}
	xdgBytes, err := os.ReadFile(filepath.Join(xdg, "git", "config"))
	if err != nil || string(xdgBytes) != "[test]\n\txdg = true\n" {
		t.Fatalf("xdg/git/config = %q, %v", string(xdgBytes), err)
	}
}
