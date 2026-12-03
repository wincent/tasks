package git

import (
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"
)

func writeCommandInclude(t *testing.T, path, contents string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(contents), 0600); err != nil {
		t.Fatal(err)
	}
}

func quoteConfigurationFile(value string) string {
	return "\"" + strings.NewReplacer("\\", "\\\\", "\"", "\\\"", "\n", "\\n", "\t", "\\t", "\b", "\\b").Replace(value) + "\""
}

func TestCommandIncludePathContext(t *testing.T) {
	t.Parallel()
	for _, value := range []string{"", "relative", "../relative", "~other/config"} {
		if _, err := commandIncludePath(&value); err == nil {
			t.Fatalf("accepted context-free relative path %q", value)
		}
	}
	if _, err := commandIncludePath(nil); err == nil {
		t.Fatal("accepted missing include value")
	}
	for _, value := range []string{"/absolute/config", "~/config"} {
		if got, err := commandIncludePath(&value); err != nil || got != value {
			t.Fatalf("include path %q: %q %v", value, got, err)
		}
	}
}

func TestConfigurationExpandPathPlainBytesAndTilde(t *testing.T) {
	t.Parallel()
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"", ".", "../relative/./path", "/absolute//path/../file", "line\nbreak\r\t", "middle~user/path", "./~/path", "\\plain", "\xffbytes"} {
		if got, err := configurationExpandPath(path); err != nil || got != path {
			t.Fatalf("plain path %q changed: %q %v", path, got, err)
		}
	}
	for _, path := range []string{"\x00", "plain\x00path", "~/\x00path", "~user\x00"} {
		if _, err := configurationExpandPath(path); err == nil || err.Error() != "Git argument contains NUL" {
			t.Fatalf("NUL path %q: %v", path, err)
		}
	}
	home, err := configurationExpandPath("~")
	if err != nil || !filepath.IsAbs(home) {
		t.Fatal("native home expansion failed", home, err)
	}
	if got, err := configurationExpandPath("~/file"); err != nil || got != filepath.Join(home, "file") {
		t.Fatal("native home-relative expansion changed", got, err)
	}
	for _, path := range []string{"~user", "~user/file", "~~", "~\\file"} {
		if _, err := configurationExpandPath(path); err == nil || !strings.Contains(err.Error(), "retrieving a homedir by name is not supported") {
			t.Fatalf("unsupported tilde path %q: %v", path, err)
		}
	}
}

func TestCommandIncludeFilePrecedenceAndIsolation(t *testing.T) {
	original, root := fixture(t, false)
	if err := original.SetLocalConfig("tasktool.value", "local"); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	included := filepath.Join(dir, "included")
	writeCommandInclude(t, filepath.Join(dir, "nested"), "[tasktool]\nvalue = nested\nempty =\n")
	writeCommandInclude(t, filepath.Join(dir, "branch"), "[tasktool]\nbranch = matched\n")
	writeCommandInclude(t, included, "[tasktool]\nvalue = included\n[include]\npath = nested\n[includeIf \"onbranch:main\"]\npath = branch\n")
	injectConfiguration(t, [2]string{"tasktool.value", "before"}, [2]string{"include.path", included})
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	opened, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer opened.Close()
	for key, want := range map[string]string{"tasktool.value": "nested", "tasktool.empty": "", "tasktool.branch": "matched", "include.path": "nested"} {
		if got, err := opened.Config(key); err != nil || got != want {
			t.Fatalf("%s: got %q %v, want %q", key, got, err, want)
		}
	}
	if got, err := original.Config("tasktool.value"); err != nil || got != "local" {
		t.Fatalf("other handle changed: %q %v", got, err)
	}
	t.Setenv("GIT_CONFIG_PARAMETERS", "'tasktool.value'='after'")
	later, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer later.Close()
	if got, err := later.Config("tasktool.value"); err != nil || got != "after" {
		t.Fatalf("parameters did not override included config: %q %v", got, err)
	}
	if got, err := opened.Config("tasktool.value"); err != nil || got != "nested" {
		t.Fatalf("existing handle changed: %q %v", got, err)
	}
}

func TestCommandIncludeParametersMissingFileAndMalformedFile(t *testing.T) {
	_, root := fixture(t, false)
	path := filepath.Join(t.TempDir(), "secret-config-name")
	injectConfiguration(t)
	t.Setenv("GIT_CONFIG_PARAMETERS", "'include.path'="+quoteConfigurationParameter(path))
	repo, err := Open(root)
	if err != nil {
		t.Fatal("missing include should be ignored", err)
	}
	repo.Close()
	writeCommandInclude(t, path, "[tasktool]\nvalue = from-parameters\n")
	repo, err = Open(root)
	if err != nil {
		t.Fatal(err)
	}
	if got, err := repo.Config("tasktool.value"); err != nil || got != "from-parameters" {
		t.Fatalf("parameter include: %q %v", got, err)
	}
	repo.Close()
	writeCommandInclude(t, path, "[secret-invalid-section\nsecret-value\n")
	created := filepath.Join(t.TempDir(), "not-created")
	if repo, err := Init(created, "", false); err == nil {
		repo.Close()
		t.Fatal("accepted malformed include")
	} else if strings.Contains(err.Error(), "secret") {
		t.Fatal("include diagnostic leaked contents or path", err)
	}
	if _, err := os.Stat(created); !os.IsNotExist(err) {
		t.Fatal("malformed unconditional include created repository", err)
	}
}

func TestGitConfigCommandFileDoesNotRedirectRepositoryConfig(t *testing.T) {
	original, root := fixture(t, false)
	if err := original.SetLocalConfig("tasktool.value", "local"); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "config-command-only")
	writeCommandInclude(t, path, "malformed and must not be read\n")
	for _, value := range []string{"", path} {
		t.Run(value, func(t *testing.T) {
			t.Setenv("GIT_CONFIG", value)
			repo, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			if got, err := repo.Config("tasktool.value"); err != nil || got != "local" {
				t.Fatalf("GIT_CONFIG affected ordinary configuration: %q %v", got, err)
			}
		})
	}
}

func TestCommandIncludeCrossTopologyCapture(t *testing.T) {
	_, root := fixture(t, false)
	for _, mutation := range []string{"edit", "delete", "replace", "empty", "missing", "alias"} {
		t.Run(mutation, func(t *testing.T) {
			dir := t.TempDir()
			top, leaf, later := filepath.Join(dir, "top"), filepath.Join(dir, "leaf"), filepath.Join(dir, "later")
			writeCommandInclude(t, top, "[tasktool]\nvalue = top-before\n[include]\npath = leaf\n[tasktool]\nvalue = top-after\n")
			leafData := "[tasktool]\nvalue = leaf\nenabled\nempty =\n[includeIf \"onbranch:tasks\"]\npath = branch\n"
			writeCommandInclude(t, filepath.Join(dir, "branch"), "[tasktool]\nvalue = branch\n")
			if mutation != "missing" {
				if mutation == "empty" {
					leafData = ""
				}
				writeCommandInclude(t, leaf, leafData)
			}
			target := leaf
			if mutation == "alias" {
				target = filepath.Join(dir, "alias")
				if err := os.Symlink(leaf, target); err != nil {
					t.Fatal(err)
				}
			}
			// A newly active file includes a previously captured leaf. The
			// native parser must never reopen that leaf via the later route.
			writeCommandInclude(t, later, "[tasktool]\nvalue = later-before\n[include]\npath = "+quoteConfigurationFile(target)+"\n[tasktool]\nvalue = later-after\n")
			injectConfiguration(t, [2]string{"include.path", top}, [2]string{"includeIf.onbranch:tasks.path", later})
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			repo, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			switch mutation {
			case "delete":
				if err := os.Remove(leaf); err != nil {
					t.Fatal(err)
				}
			case "replace":
				replacement := filepath.Join(dir, "replacement")
				writeCommandInclude(t, replacement, "[malformed")
				if err := os.Rename(replacement, leaf); err != nil {
					t.Fatal(err)
				}
			default:
				writeCommandInclude(t, leaf, "[malformed")
			}
			want := []configurationEntry{{"tasktool.value", "top-before"}}
			if mutation != "empty" && mutation != "missing" {
				want = append(want, configurationEntry{"tasktool.value", "leaf"}, configurationEntry{"tasktool.value", "branch"})
			}
			want = append(want, configurationEntry{"tasktool.value", "top-after"}, configurationEntry{"tasktool.value", "later-before"})
			if mutation != "empty" && mutation != "missing" {
				want = append(want, configurationEntry{"tasktool.value", "leaf"}, configurationEntry{"tasktool.value", "branch"})
			}
			want = append(want, configurationEntry{"tasktool.value", "later-after"})
			for attempt := 0; attempt < 2; attempt++ {
				err = repo.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
					got, err := view.configEntries("tasktool.value")
					if err != nil || !reflect.DeepEqual(got, want) {
						t.Fatalf("ordered capture: %#v %v; want %#v", got, err, want)
					}
					if mutation != "empty" && mutation != "missing" {
						if enabled, err := configBool(view, "tasktool.enabled"); err != nil || !enabled {
							t.Fatalf("nil value lost: %v %v", enabled, err)
						}
						if empty, err := view.Config("tasktool.empty"); err != nil || empty != "" {
							t.Fatalf("empty value lost: %q %v", empty, err)
						}
					}
					return nil
				})
				if err != nil {
					t.Fatal(err)
				}
				writeCommandInclude(t, later, "[malformed")
				writeCommandInclude(t, filepath.Join(dir, "branch"), "[malformed")
			}
		})
	}
}

func TestCommandIncludeMissingSymlinkCapture(t *testing.T) {
	_, root := fixture(t, false)
	dir := t.TempDir()
	target, alias := filepath.Join(dir, "target"), filepath.Join(dir, "alias")
	if err := os.Symlink(target, alias); err != nil {
		t.Fatal(err)
	}
	injectConfiguration(t, [2]string{"include.path", alias}, [2]string{"includeIf.onbranch:tasks.path", target})
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	repo, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()
	writeCommandInclude(t, target, "[malformed")
	if err := repo.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
		return nil
	}); err != nil {
		t.Fatal("reread captured missing alias target", err)
	}
}

func TestCommandIncludeNativeDepthBoundary(t *testing.T) {
	dir := t.TempDir()
	for i := 0; i < 10; i++ {
		data := "[tasktool]\nvalue = deepest\n"
		if i < 9 {
			data = "[include]\npath = " + fmt.Sprint(i+1) + "\n"
		}
		writeCommandInclude(t, filepath.Join(dir, fmt.Sprint(i)), data)
	}
	injectConfiguration(t, [2]string{"include.path", filepath.Join(dir, "0")})
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	prepared, err := prepareEnvironmentConfiguration()
	if err != nil {
		t.Fatal("native depth-nine leaf rejected", err)
	}
	prepared.close()
	writeCommandInclude(t, filepath.Join(dir, "9"), "[include]\npath = 10\n")
	writeCommandInclude(t, filepath.Join(dir, "10"), "[tasktool]\nvalue = too-deep\n")
	prepared, err = prepareEnvironmentConfiguration()
	if prepared != nil {
		prepared.close()
	}
	if err == nil || !strings.Contains(err.Error(), "nesting depth") {
		t.Fatalf("native depth-ten leaf accepted: %v", err)
	}
	// Cyclic include chains are rejected at the nesting depth limit.
	cycle := filepath.Join(dir, "cycle")
	writeCommandInclude(t, cycle, "[include]\npath = cycle\n")
	injectConfiguration(t, [2]string{"include.path", cycle})
	prepared, err = prepareEnvironmentConfiguration()
	if prepared != nil {
		prepared.close()
	}
	if err == nil || !strings.Contains(err.Error(), "nesting depth") {
		t.Fatalf("cyclic include accepted: %v", err)
	}
}

func TestConfigurationIncludeMaskPreservesLogicalLines(t *testing.T) {
	t.Parallel()
	input := "\xef\xbb\xbf[InClUdE]\npath = child\n[tasktool]\nvalue = \"first\\\n[include] second\"\n# [include]\n; [include]\ncontinued = first\\\n[include] second\n[includeIf \"onbranch:tasks\"]\npath = active\n[include.other]\npath = literal\n"
	got, prefix := configurationWithoutIncludes(input)
	want := strings.Replace(input, "[InClUdE]", "["+prefix+"]", 1)
	want = strings.Replace(want, "[include.other]", "["+prefix+".other]", 1)
	want = strings.Replace(want, `[includeIf "onbranch:tasks"]`, `[`+prefix+`If "onbranch:tasks"]`, 1)
	if got != want {
		t.Fatalf("mask changed non-header bytes:\n%q\nwant:\n%q", got, want)
	}
}

func TestConfigurationIncludeMaskSameLineHeaders(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name  string
		input string
		want  func(prefix string) string
	}{
		{
			name:  "adjacent headers",
			input: "[a][include]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a][" + p + "]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "spaced headers",
			input: "[a] [include]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a] [" + p + "]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "same-line includeIf",
			input: "[a]\t[includeIf \"onbranch:main\"]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a]\t[" + p + "If \"onbranch:main\"]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "same-line include and assignment",
			input: "[a] [include] path = ../pwn.cfg\n",
			want:  func(p string) string { return "[a] [" + p + "] path = ../pwn.cfg\n" },
		},
		{
			name:  "consecutive include headers",
			input: "[include][includeIf \"onbranch:main\"]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[" + p + "][" + p + "If \"onbranch:main\"]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "quoted subsection containing closing bracket",
			input: "[a \"sub]name\"][include]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a \"sub]name\"][" + p + "]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "quoted subsection containing closing bracket before includeIf",
			input: "[a \"sub]name\"] [includeIf \"onbranch:main\"]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a \"sub]name\"] [" + p + "If \"onbranch:main\"]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "quoted subsection ending with escaped backslash",
			input: "[a \"sub\\\\\"][include]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a \"sub\\\\\"][" + p + "]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "quoted subsection containing comment characters",
			input: "[a \"sub#1;2\"][include]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a \"sub#1;2\"][" + p + "]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "quoted subsection containing escaped quote and include",
			input: "[a \"sub\\\"][include]\"]\npath = ../pwn.cfg\n",
			want:  func(string) string { return "[a \"sub\\\"][include]\"]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "hash comment after section header",
			input: "[a] # [include]\npath = ../pwn.cfg\n",
			want:  func(string) string { return "[a] # [include]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "semicolon comment with bracket after section header",
			input: "[a] ; ] [include]\npath = ../pwn.cfg\n",
			want:  func(string) string { return "[a] ; ] [include]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "brackets in same-line value",
			input: "[a] key = [x][include]\n",
			want:  func(string) string { return "[a] key = [x][include]\n" },
		},
		{
			name:  "brackets in value on own line",
			input: "[a]\nkey = [x][include]\n",
			want:  func(string) string { return "[a]\nkey = [x][include]\n" },
		},
		{
			name:  "unclosed quote reset at unescaped newline",
			input: "[a]\nkey = \"unclosed\n[include]\npath = ../pwn.cfg\n",
			want:  func(p string) string { return "[a]\nkey = \"unclosed\n[" + p + "]\npath = ../pwn.cfg\n" },
		},
		{
			name:  "escaped newline continues quoted value",
			input: "[a]\nkey = \"continued\\\n[include]\"\n",
			want:  func(string) string { return "[a]\nkey = \"continued\\\n[include]\"\n" },
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, prefix := configurationWithoutIncludes(tc.input)
			if want := tc.want(prefix); got != want {
				t.Fatalf("got %q, want %q", got, want)
			}
		})
	}
}

func TestConfigurationSameLineIncludesDoNotResolveAgainstTmpDir(t *testing.T) {
	tmpParent := t.TempDir()
	tmpDir := filepath.Join(tmpParent, "tmp")
	if err := os.Mkdir(tmpDir, 0700); err != nil {
		t.Fatal(err)
	}
	writeCommandInclude(t, filepath.Join(tmpParent, "pwn.cfg"), "[injected]\nvalue = from-tmpdir\n[tasktool]\nvalue = from-tmpdir\n")
	writeCommandInclude(t, filepath.Join(tmpDir, "pwn.cfg"), "[injected]\nvalue = from-tmpdir\n[tasktool]\nvalue = from-tmpdir\n")
	t.Setenv("TMPDIR", tmpDir)
	injectConfiguration(t)
	t.Setenv("GIT_CONFIG_PARAMETERS", "")

	localCases := []struct {
		name           string
		snippet        string
		wantInclude    bool
		wantLiteralKey string
	}{
		{
			name:        "adjacent headers",
			snippet:     "[a][include]\npath = ../pwn.cfg\n",
			wantInclude: true,
		},
		{
			name:        "spaced includeIf",
			snippet:     "[a] [includeIf \"onbranch:main\"]\npath = ../pwn.cfg\n",
			wantInclude: true,
		},
		{
			name:        "quoted subsection with bracket",
			snippet:     "[a \"x]y\"][include]\npath = ../pwn.cfg\n",
			wantInclude: true,
		},
		{
			name:        "quoted subsection with comment chars",
			snippet:     "[a \"x#y;z\"][include]\npath = ../pwn.cfg\n",
			wantInclude: true,
		},
		{
			name:        "same-line include and path",
			snippet:     "[a] [include] path = ../pwn.cfg\n",
			wantInclude: true,
		},
		{
			name:           "hash comment after header",
			snippet:        "[a] # [include]\npath = ../pwn.cfg\n",
			wantLiteralKey: "a.path",
		},
		{
			name:           "semicolon comment with bracket after header",
			snippet:        "[a] ; ] [include]\npath = ../pwn.cfg\n",
			wantLiteralKey: "a.path",
		},
		{
			name:           "quoted subsection containing escaped quote and include",
			snippet:        "[a \"x\\\"][include]\"]\npath = ../pwn.cfg\n",
			wantLiteralKey: "a.x\"][include].path",
		},
	}

	for _, tc := range localCases {
		t.Run("local/"+tc.name, func(t *testing.T) {
			repo, root := fixture(t, false)
			repoInclude := filepath.Join(root, "pwn.cfg")
			writeCommandInclude(t, repoInclude, "[tasktool]\nvalue = from-repo\n")
			configPath := filepath.Join(root, ".git", "config")
			existing, err := os.ReadFile(configPath)
			if err != nil {
				t.Fatal(err)
			}
			writeCommandInclude(t, configPath, string(existing)+"\n"+tc.snippet)

			gotInjected, err := repo.configEntries("injected.value")
			if err != nil || len(gotInjected) != 0 {
				t.Fatalf("relative include resolved against TMPDIR: %#v %v", gotInjected, err)
			}
			if tc.wantInclude {
				gotValue, err := repo.Config("tasktool.value")
				if err != nil || gotValue != "from-repo" {
					t.Fatalf("tasktool.value: got %q %v, want %q", gotValue, err, "from-repo")
				}
				// Verify the included file was witnessed so cache freshness picks up edits.
				writeCommandInclude(t, repoInclude, "[tasktool]\nvalue = updated-repo\n")
				updated, err := repo.Config("tasktool.value")
				if err != nil || updated != "updated-repo" {
					t.Fatalf("witnessed include did not refresh: %q %v", updated, err)
				}
			} else {
				gotValues, err := repo.configEntries("tasktool.value")
				if err != nil || len(gotValues) != 0 {
					t.Fatalf("unexpected include expansion: tasktool.value=%#v %v", gotValues, err)
				}
				gotLiteral, err := repo.Config(tc.wantLiteralKey)
				if err != nil || gotLiteral != "../pwn.cfg" {
					t.Fatalf("%s: got %q %v, want %q", tc.wantLiteralKey, gotLiteral, err, "../pwn.cfg")
				}
			}
		})
	}

	t.Run("command-snapshot", func(t *testing.T) {
		_, root := fixture(t, false)
		dir := t.TempDir()
		sub := filepath.Join(dir, "sub")
		if err := os.Mkdir(sub, 0700); err != nil {
			t.Fatal(err)
		}
		top := filepath.Join(sub, "top.cfg")
		sibling := filepath.Join(dir, "pwn.cfg")
		writeCommandInclude(t, sibling, "[tasktool]\nvalue = from-command-snapshot\n")
		writeCommandInclude(t, top, "[a][include]\npath = ../pwn.cfg\n")
		injectConfiguration(t, [2]string{"include.path", top})
		t.Setenv("GIT_CONFIG_PARAMETERS", "")

		repo, err := Open(root)
		if err != nil {
			t.Fatal(err)
		}
		defer repo.Close()
		writeCommandInclude(t, sibling, "[malformed")

		if got, err := repo.configEntries("injected.value"); err != nil || len(got) != 0 {
			t.Fatalf("command include resolved against TMPDIR: %#v %v", got, err)
		}
		if got, err := repo.Config("tasktool.value"); err != nil || got != "from-command-snapshot" {
			t.Fatalf("command include snapshot: got %q %v, want %q", got, err, "from-command-snapshot")
		}
	})
}

func TestConfigurationParseIncludeRejectsNativeExpansion(t *testing.T) {
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	tmpDir := t.TempDir()
	writeCommandInclude(t, filepath.Join(tmpDir, "pwn.cfg"), "[injected]\nvalue = secret-from-tmpdir\n")
	t.Setenv("TMPDIR", tmpDir)

	origin := filepath.Join(tmpDir, "origin")
	input := "[include]\npath = pwn.cfg\n"

	overlay, err := configurationParseMaskedInclude(origin, input, "tasktool-frozen-include")
	if overlay != nil {
		t.Fatal("accepted native include expansion with non-nil overlay")
	}
	if err == nil {
		t.Fatal("accepted native include expansion with include_depth > 0")
	}
	if strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), tmpDir) {
		t.Fatalf("native include rejection leaked sensitive details: %v", err)
	}

	records, err := configurationParseMaskedFileRecords(origin, input, "tasktool-frozen-include")
	if len(records) != 0 {
		t.Fatalf("accepted native include expansion with records: %#v", records)
	}
	if err == nil {
		t.Fatal("accepted native include expansion in direct records parser with include_depth > 0")
	}
	if strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), tmpDir) {
		t.Fatalf("direct records native include rejection leaked sensitive details: %v", err)
	}
}

func TestConfigurationParseEmptyInputAndTempFileCleanup(t *testing.T) {
	if err := initialize(); err != nil {
		t.Fatal(err)
	}

	t.Run("empty-avoids-temp-file", func(t *testing.T) {
		dir := t.TempDir()
		emptyFile := filepath.Join(dir, "empty.cfg")
		writeCommandInclude(t, emptyFile, "")
		t.Setenv("TMPDIR", filepath.Join(dir, "nonexistent-tmpdir"))

		for _, input := range [][]byte{nil, {}} {
			if got, err := configurationParseFileRecords(emptyFile, input); err != nil || got != nil {
				t.Fatalf("configurationParseFileRecords(%v): got %#v, %v", input, got, err)
			}
		}
		if got, err := configurationParseMaskedFileRecords(emptyFile, "", "tasktool-frozen-include"); err != nil || got != nil {
			t.Fatalf("configurationParseMaskedFileRecords empty: got %#v, %v", got, err)
		}

		cfg := &environmentConfiguration{}
		defer cfg.close()
		if got, err := cfg.loadRecords(emptyFile); err != nil || len(got) != 0 {
			t.Fatalf("loadRecords from empty file on disk: got %#v, %v", got, err)
		}

		overlay, err := configurationParseMaskedInclude(emptyFile, "", "tasktool-frozen-include")
		if err != nil || overlay == nil {
			t.Fatalf("configurationParseMaskedInclude empty: got %v, %v", overlay, err)
		}
		maskedPath := filepath.Join(dir, "masked-empty.cfg")
		cfg.includes[maskedPath] = overlay
		if got, err := cfg.loadRecords(maskedPath); err != nil || len(got) != 0 {
			t.Fatalf("loadRecords from empty masked overlay: got %#v, %v", got, err)
		}

		var cache configurationParseCache
		if got, err := newConfigurationFileCapture(&cache).borrowRecords(emptyFile); err != nil || len(got) != 0 {
			t.Fatalf("borrowRecords from empty file on disk: got %#v, %v", got, err)
		}
	})

	t.Run("cleanup-and-parity", func(t *testing.T) {
		tmpDir := t.TempDir()
		t.Setenv("TMPDIR", tmpDir)
		dir := t.TempDir()
		validPath := filepath.Join(dir, "valid.cfg")
		malformedPath := filepath.Join(dir, "malformed.cfg")
		input := "[tasktool]\nimplicit\nempty =\nvalue = first\n[include]\npath = leaf\n[includeIf \"onbranch:main\"]\npath = branch\n"
		writeCommandInclude(t, validPath, input)
		writeCommandInclude(t, malformedPath, "[malformed\n")

		records, err := configurationParseFileRecords(validPath, []byte(input))
		if err != nil {
			t.Fatalf("configurationParseFileRecords valid: %v", err)
		}
		cfg := &environmentConfiguration{}
		defer cfg.close()
		overlayRecords, err := cfg.loadRecords(validPath)
		if err != nil {
			t.Fatalf("loadRecords valid: %v", err)
		}
		if !reflect.DeepEqual(records, overlayRecords) {
			t.Fatalf("direct records differ from overlay records:\ngot:  %#v\nwant: %#v", records, overlayRecords)
		}

		if _, err := configurationParseFileRecords(malformedPath, []byte("[malformed\n")); err == nil {
			t.Fatal("accepted malformed config in configurationParseFileRecords")
		}
		if _, err := cfg.loadRecords(malformedPath); err == nil {
			t.Fatal("accepted malformed config in loadRecords")
		}

		entries, err := os.ReadDir(tmpDir)
		if err != nil {
			t.Fatal(err)
		}
		if len(entries) != 0 {
			t.Fatalf("parser left temporary files in TMPDIR: %v", entries)
		}
	})
}

func TestCommandIncludeRejectsUnsafeNonRegularAndOversizedFiles(t *testing.T) {
	_, root := fixture(t, false)
	for _, mode := range []string{
		"fifo",
		"dev-zero",
		"directory",
		"oversized",
		"symlink-to-fifo",
		"symlink-to-dev-zero",
		"symlink-to-oversized",
		"nested-fifo",
		"parameters-fifo",
		"parameters-oversized",
	} {
		t.Run(mode, func(t *testing.T) {
			dir := t.TempDir()
			var includeTarget string
			viaParameters := false
			switch mode {
			case "fifo", "parameters-fifo":
				includeTarget = filepath.Join(dir, "secret-cmd.fifo")
				if err := syscall.Mkfifo(includeTarget, 0600); err != nil {
					t.Fatal(err)
				}
				viaParameters = mode == "parameters-fifo"
			case "dev-zero":
				includeTarget = "/dev/zero"
			case "directory":
				includeTarget = filepath.Join(dir, "secret-dir")
				if err := os.Mkdir(includeTarget, 0700); err != nil {
					t.Fatal(err)
				}
			case "oversized", "parameters-oversized":
				includeTarget = filepath.Join(dir, "secret-oversized.cfg")
				writeOversizedSparseFile(t, includeTarget, maxRepositoryConfigBytes+1)
				viaParameters = mode == "parameters-oversized"
			case "symlink-to-fifo":
				fifo := filepath.Join(dir, "secret-target.fifo")
				if err := syscall.Mkfifo(fifo, 0600); err != nil {
					t.Fatal(err)
				}
				includeTarget = filepath.Join(dir, "secret-link")
				if err := os.Symlink(fifo, includeTarget); err != nil {
					t.Fatal(err)
				}
			case "symlink-to-dev-zero":
				includeTarget = filepath.Join(dir, "secret-link-zero")
				if err := os.Symlink("/dev/zero", includeTarget); err != nil {
					t.Fatal(err)
				}
			case "symlink-to-oversized":
				oversized := filepath.Join(dir, "secret-oversized.cfg")
				writeOversizedSparseFile(t, oversized, maxRepositoryConfigBytes+1)
				includeTarget = filepath.Join(dir, "secret-link-oversized")
				if err := os.Symlink(oversized, includeTarget); err != nil {
					t.Fatal(err)
				}
			case "nested-fifo":
				fifo := filepath.Join(dir, "secret-nested.fifo")
				if err := syscall.Mkfifo(fifo, 0600); err != nil {
					t.Fatal(err)
				}
				includeTarget = filepath.Join(dir, "top.cfg")
				writeCommandInclude(t, includeTarget, "[include]\npath = secret-nested.fifo\n")
			}

			if viaParameters {
				injectConfiguration(t)
				t.Setenv("GIT_CONFIG_PARAMETERS", "'include.path'="+quoteConfigurationParameter(includeTarget))
			} else {
				injectConfiguration(t, [2]string{"include.path", includeTarget})
				t.Setenv("GIT_CONFIG_PARAMETERS", "")
			}

			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if err == nil || err.Error() != "cannot read command Git include" || strings.Contains(err.Error(), "secret") {
				t.Fatalf("Open mode %s: got %v, want redacted command include error", mode, err)
			}

			created := filepath.Join(t.TempDir(), "not-created")
			inited, err := Init(created, "", false)
			if inited != nil {
				inited.Close()
			}
			if err == nil || err.Error() != "cannot read command Git include" || strings.Contains(err.Error(), "secret") {
				t.Fatalf("Init mode %s: got %v, want redacted command include error", mode, err)
			}
			if _, statErr := os.Stat(created); !os.IsNotExist(statErr) {
				t.Fatalf("unsafe command include created repository: %v", statErr)
			}
		})
	}

	// Symlink command include pointing to a valid regular file remains supported.
	t.Run("symlink-to-regular-allowed", func(t *testing.T) {
		dir := t.TempDir()
		target := filepath.Join(dir, "regular.cfg")
		writeCommandInclude(t, target, "[tasktool]\nvalue = from-symlink\n")
		link := filepath.Join(dir, "alias.cfg")
		if err := os.Symlink(target, link); err != nil {
			t.Fatal(err)
		}
		injectConfiguration(t, [2]string{"include.path", link})
		t.Setenv("GIT_CONFIG_PARAMETERS", "")

		opened, err := Open(root)
		if err != nil {
			t.Fatalf("valid symlink command include rejected: %v", err)
		}
		defer opened.Close()
		if got, err := opened.Config("tasktool.value"); err != nil || got != "from-symlink" {
			t.Fatalf("tasktool.value = %q, %v; want %q", got, err, "from-symlink")
		}
	})
}

func TestConfigurationFileCaptureRejectsNonRegularAndOversized(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	oversized := filepath.Join(dir, "oversized.cfg")
	writeOversizedSparseFile(t, oversized, maxRepositoryConfigBytes+1)
	regular := filepath.Join(dir, "regular.cfg")
	writeCommandInclude(t, regular, "[tasktool]\nvalue = ok\n")
	linkRegular := filepath.Join(dir, "link-regular.cfg")
	if err := os.Symlink(regular, linkRegular); err != nil {
		t.Fatal(err)
	}
	linkFifo := filepath.Join(dir, "link-fifo.cfg")
	if err := os.Symlink(fifo, linkFifo); err != nil {
		t.Fatal(err)
	}
	linkZero := filepath.Join(dir, "link-zero.cfg")
	if err := os.Symlink("/dev/zero", linkZero); err != nil {
		t.Fatal(err)
	}
	linkOversized := filepath.Join(dir, "link-oversized.cfg")
	if err := os.Symlink(oversized, linkOversized); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(dir, "dangling.cfg")
	if err := os.Symlink(filepath.Join(dir, "absent.cfg"), dangling); err != nil {
		t.Fatal(err)
	}

	var cache configurationParseCache
	for _, path := range []string{fifo, "/dev/zero", subdir, oversized, linkFifo, linkZero, linkOversized} {
		if _, err := newConfigurationFileCapture(&cache).borrowRecords(path); err == nil || err.Error() != "cannot read ordinary Git configuration" {
			t.Fatalf("borrowRecords(%s): got %v, want read error", path, err)
		}
		if _, err := newConfigurationFileCapture(&cache).borrowRegularRecords(path); err == nil || err.Error() != "cannot read ordinary Git configuration" {
			t.Fatalf("borrowRegularRecords(%s): got %v, want read error", path, err)
		}
	}

	// Regular file at exact maxRepositoryConfigBytes bound is accepted.
	exact := filepath.Join(dir, "exact.cfg")
	prefix := "[tasktool]\nvalue = exact\n#"
	writeCommandInclude(t, exact, prefix+strings.Repeat("x", maxRepositoryConfigBytes-len(prefix)))
	if got, err := newConfigurationFileCapture(&cache).borrowRecords(exact); err != nil || len(got) != 1 || *got[0].value != "exact" {
		t.Fatalf("exact-bound config file failed: %#v %v", got, err)
	}

	// borrowRecords follows symlinks to regular files and treats dangling symlinks as missing,
	// whereas borrowRegularRecords rejects both unconditionally (even in the same capture).
	capture := newConfigurationFileCapture(&cache)
	if got, err := capture.borrowRecords(linkRegular); err != nil || len(got) != 1 || *got[0].value != "ok" {
		t.Fatalf("borrowRecords(linkRegular): %#v %v", got, err)
	}
	if _, err := capture.borrowRegularRecords(linkRegular); err == nil || err.Error() != "cannot read ordinary Git configuration" {
		t.Fatalf("borrowRegularRecords(linkRegular) after borrowRecords: got %v, want error", err)
	}
	if got, err := capture.borrowRecords(dangling); err != nil || len(got) != 0 {
		t.Fatalf("borrowRecords(dangling): %#v %v", got, err)
	}
	if _, err := capture.borrowRegularRecords(dangling); err == nil || err.Error() != "cannot read ordinary Git configuration" {
		t.Fatalf("borrowRegularRecords(dangling) after borrowRecords: got %v, want error", err)
	}
}

type nulConfigPayload struct {
	name    string
	content string
}

func nulConfigTargets(t *testing.T) (regular, fifo string) {
	t.Helper()
	dir := t.TempDir()
	regular = filepath.Join(dir, "secret-target.cfg")
	writeCommandInclude(t, regular, "[tasktool]\nvalue = secret-from-target\n")
	fifo = filepath.Join(dir, "secret-target.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	return regular, fifo
}

func nulConfigPayloads(target string) []nulConfigPayload {
	return []nulConfigPayload{
		{
			name:    "include-after-nul-backslash",
			content: "[a]\nk = x\x00\\\n[include]\n\tpath = " + target + "\n",
		},
		{
			name:    "includeIf-after-nul-backslash",
			content: "[a]\nk = x\x00\\\n[includeIf \"gitdir:**\"]\n\tpath = " + target + "\n",
		},
		{
			name:    "include-after-quoted-nul-backslash",
			content: "[a]\nk = \"x\x00\"\\\n[include]\n\tpath = " + target + "\n",
		},
		{
			name:    "include-after-nul-comment-backslash",
			content: "[a]\nk = x\x00 # comment\\\n[include]\n\tpath = " + target + "\n",
		},
		{
			name:    "includeIf-after-nul-backslash-crlf",
			content: "[a]\nk = x\x00\\\r\n[includeIf \"onbranch:main\"]\n\tpath = " + target + "\n",
		},
	}
}

func TestConfigurationParseRejectsNULBytes(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}

	regular, fifo := nulConfigTargets(t)
	for _, targetKind := range []struct {
		name string
		path string
	}{
		{name: "regular", path: regular},
		{name: "fifo", path: fifo},
	} {
		for _, tc := range nulConfigPayloads(targetKind.path)[:2] {
			t.Run("local-config/"+targetKind.name+"/"+tc.name, func(t *testing.T) {
				t.Parallel()
				_, root := fixture(t, false)
				configPath := filepath.Join(root, ".git", "config")
				existing, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				writeCommandInclude(t, configPath, string(existing)+"\n"+tc.content)

				opened, err := Open(root)
				if opened != nil {
					opened.Close()
				}
				if err == nil {
					t.Fatal("Open accepted NUL-bearing local config")
				}
				if strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), targetKind.path) {
					t.Fatalf("Open error leaked sensitive details: %v", err)
				}
			})

			t.Run("local-include/"+targetKind.name+"/"+tc.name, func(t *testing.T) {
				t.Parallel()
				_, root := fixture(t, false)
				incPath := filepath.Join(t.TempDir(), "secret-included.cfg")
				writeCommandInclude(t, incPath, tc.content)
				configPath := filepath.Join(root, ".git", "config")
				existing, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				writeCommandInclude(t, configPath, string(existing)+"\n[include]\n\tpath = "+incPath+"\n")

				opened, err := Open(root)
				if opened != nil {
					opened.Close()
				}
				if err == nil || err.Error() != errConfigurationContainsNUL.Error() {
					t.Fatalf("Open local include: got %v, want %v", err, errConfigurationContainsNUL)
				}
			})
		}
	}

	t.Run("post-open-refresh", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		configPath := filepath.Join(root, ".git", "config")
		existing, err := os.ReadFile(configPath)
		if err != nil {
			t.Fatal(err)
		}
		writeCommandInclude(t, configPath, string(existing)+"\n[a]\nk = x\x00\\\n[include]\n\tpath = "+fifo+"\n")

		if _, err := repo.Config("tasktool.value"); err == nil || err.Error() != errConfigurationContainsNUL.Error() {
			t.Fatalf("Config after NUL edit: got %v, want %v", err, errConfigurationContainsNUL)
		}
	})
}

func TestConfigurationParseRejectsNULBytesWithEnvironment(t *testing.T) {
	if err := initialize(); err != nil {
		t.Fatal(err)
	}

	t.Run("direct-parsers", func(t *testing.T) {
		regular, fifo := nulConfigTargets(t)
		origin := filepath.Join(t.TempDir(), "secret-origin.cfg")
		t.Setenv("TMPDIR", filepath.Join(t.TempDir(), "nonexistent-tmpdir"))
		for _, targetKind := range []struct {
			name string
			path string
		}{
			{name: "regular", path: regular},
			{name: "fifo", path: fifo},
		} {
			for _, tc := range nulConfigPayloads(targetKind.path) {
				t.Run(targetKind.name+"/"+tc.name, func(t *testing.T) {
					checkErr := func(label string, err error) {
						t.Helper()
						if err == nil || err.Error() != errConfigurationContainsNUL.Error() {
							t.Fatalf("%s: got %v, want %v", label, err, errConfigurationContainsNUL)
						}
						if strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), targetKind.path) {
							t.Fatalf("%s leaked sensitive details: %v", label, err)
						}
					}

					records, err := configurationParseFileRecords(origin, []byte(tc.content))
					if len(records) != 0 {
						t.Fatalf("configurationParseFileRecords returned records: %#v", records)
					}
					checkErr("configurationParseFileRecords", err)

					overlay, err := configurationParseInclude(origin, []byte(tc.content))
					if overlay != nil {
						t.Fatal("configurationParseInclude returned non-nil overlay")
					}
					checkErr("configurationParseInclude", err)

					records, err = configurationParseMaskedFileRecords(origin, tc.content, "tasktool-frozen-include")
					if len(records) != 0 {
						t.Fatalf("configurationParseMaskedFileRecords returned records: %#v", records)
					}
					checkErr("configurationParseMaskedFileRecords", err)

					overlay, err = configurationParseMaskedInclude(origin, tc.content, "tasktool-frozen-include")
					if overlay != nil {
						t.Fatal("configurationParseMaskedInclude returned non-nil overlay")
					}
					checkErr("configurationParseMaskedInclude", err)

					err = configurationParseMaskedEach(tc.content, "tasktool-frozen-include", nil)
					checkErr("configurationParseMaskedEach", err)
				})
			}
		}
	})

	t.Run("command-include", func(t *testing.T) {
		regular, fifo := nulConfigTargets(t)
		for _, targetKind := range []struct {
			name string
			path string
		}{
			{name: "regular", path: regular},
			{name: "fifo", path: fifo},
		} {
			for _, tc := range nulConfigPayloads(targetKind.path)[:2] {
				t.Run(targetKind.name+"/"+tc.name, func(t *testing.T) {
					_, root := fixture(t, false)
					cmdPath := filepath.Join(t.TempDir(), "secret-command.cfg")
					writeCommandInclude(t, cmdPath, tc.content)
					injectConfiguration(t, [2]string{"include.path", cmdPath})
					t.Setenv("GIT_CONFIG_PARAMETERS", "")

					opened, err := Open(root)
					if opened != nil {
						opened.Close()
					}
					if err == nil || err.Error() != errConfigurationContainsNUL.Error() {
						t.Fatalf("Open command include: got %v, want %v", err, errConfigurationContainsNUL)
					}
				})
			}
		}
	})
}

// writeIncludeBomb writes files for include depths 1..maxDepth where each
// internal level includes the next level fanout times, returning the level-1
// path so a depth-0 root including it stays within the depth-10 limit.
func writeIncludeBomb(t *testing.T, dir string, maxDepth, fanout int, section string) string {
	t.Helper()
	leaf := filepath.Join(dir, fmt.Sprintf("level-%d.cfg", maxDepth))
	writeCommandInclude(t, leaf, "[tasktool]\n\tvalue = bomb\n")
	for level := maxDepth - 1; level >= 1; level-- {
		next := fmt.Sprintf("level-%d.cfg", level+1)
		var b strings.Builder
		for i := 0; i < fanout; i++ {
			b.WriteString(section)
			b.WriteString("\n\tpath = ")
			b.WriteString(next)
			b.WriteByte('\n')
		}
		writeCommandInclude(t, filepath.Join(dir, fmt.Sprintf("level-%d.cfg", level)), b.String())
	}
	return filepath.Join(dir, "level-1.cfg")
}

func TestHasconfigEvaluationBoundsIncludeExpansionAndVisitedRecords(t *testing.T) {
	t.Run("high-fanout-depth-10-open-preflight", func(t *testing.T) {
		for _, tc := range []struct {
			name    string
			section string
		}{
			{name: "include", section: "[include]"},
			{name: "hasconfig", section: `[includeIf "hasconfig:remote.*.url:never"]`},
		} {
			t.Run(tc.name, func(t *testing.T) {
				_, root := fixture(t, false)
				bombDir := t.TempDir()
				entry := writeIncludeBomb(t, bombDir, 10, 10, tc.section)
				configPath := filepath.Join(root, ".git", "config")
				existing, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				var extra strings.Builder
				extra.Write(existing)
				extra.WriteByte('\n')
				for i := 0; i < 10; i++ {
					extra.WriteString(tc.section)
					extra.WriteString("\n\tpath = ")
					extra.WriteString(entry)
					extra.WriteByte('\n')
				}
				writeCommandInclude(t, configPath, extra.String())

				start := time.Now()
				opened, err := Open(root)
				elapsed := time.Since(start)
				if opened != nil {
					opened.Close()
				}
				if err == nil || err.Error() != "Git includes exceed the maximum expansion count" {
					t.Fatalf("Open %s bomb: got %v, want expansion limit error", tc.name, err)
				}
				if strings.Contains(err.Error(), bombDir) {
					t.Fatalf("Open %s bomb error leaked path: %v", tc.name, err)
				}
				if elapsed > 5*time.Second {
					t.Fatalf("Open %s bomb took too long: %v", tc.name, elapsed)
				}
			})
		}
	})

	t.Run("high-fanout-depth-10-command-include", func(t *testing.T) {
		_, root := fixture(t, false)
		bombDir := t.TempDir()
		entry := writeIncludeBomb(t, bombDir, 10, 10, "[include]")
		injectConfiguration(t, [2]string{"include.path", entry})
		t.Setenv("GIT_CONFIG_PARAMETERS", "")

		start := time.Now()
		opened, err := Open(root)
		elapsed := time.Since(start)
		if opened != nil {
			opened.Close()
		}
		if err == nil || err.Error() != "Git includes exceed the maximum expansion count" {
			t.Fatalf("Open command bomb: got %v, want expansion limit error", err)
		}
		if elapsed > 5*time.Second {
			t.Fatalf("Open command bomb took too long: %v", elapsed)
		}
	})

	t.Run("high-fanout-depth-10-effective-config-refresh", func(t *testing.T) {
		repo, root := fixture(t, false)
		bombDir := t.TempDir()
		entry := writeIncludeBomb(t, bombDir, 10, 10, "[include]")
		configPath := filepath.Join(root, ".git", "config")
		existing, err := os.ReadFile(configPath)
		if err != nil {
			t.Fatal(err)
		}
		writeCommandInclude(t, configPath, string(existing)+"\n[include]\n\tpath = "+entry+"\n")

		start := time.Now()
		_, err = repo.Config("tasktool.value")
		elapsed := time.Since(start)
		if err == nil || err.Error() != "Git includes exceed the maximum expansion count" {
			t.Fatalf("Config bomb refresh: got %v, want expansion limit error", err)
		}
		if elapsed > 5*time.Second {
			t.Fatalf("Config bomb refresh took too long: %v", elapsed)
		}
	})

	t.Run("synthetic-expansion-and-ownership-bounds", func(t *testing.T) {
		t.Parallel()
		// Depth-10 fanout-10 graph fails promptly in both validateOwnership and evaluate.
		levels := make([][]hasconfigRecord, 11)
		for level := 0; level < 10; level++ {
			next := fmt.Sprintf("/level-%d", level+1)
			recs := make([]hasconfigRecord, 10)
			for i := range recs {
				target := next
				recs[i] = hasconfigRecord{name: "include.path", value: &target}
			}
			levels[level] = recs
		}
		levels[10] = []hasconfigRecord{{name: "tasktool.leaf"}}

		for _, mode := range []string{"ownership", "evaluate"} {
			loads := 0
			source := hasconfigSource{
				records: levels[0],
				load: func(path string) ([]hasconfigRecord, error) {
					loads++
					var idx int
					if _, err := fmt.Sscanf(path, "/level-%d", &idx); err != nil {
						return nil, err
					}
					return levels[idx], nil
				},
			}
			var err error
			if mode == "ownership" {
				err = (&hasconfigEvaluation{}).validateOwnership([]hasconfigSource{source})
			} else {
				_, err = (&hasconfigEvaluation{}).evaluate([]hasconfigSource{source})
			}
			if err == nil || err.Error() != "Git includes exceed the maximum expansion count" {
				t.Fatalf("%s bomb: got %v, want expansion limit error", mode, err)
			}
			if loads != hasconfigMaxIncludeExpansions {
				t.Fatalf("%s bomb loaded %d times, want exactly %d", mode, loads, hasconfigMaxIncludeExpansions)
			}
		}

		// Exact expansion boundaries for single-pass ownership and two-pass evaluate.
		emptyTarget := "/empty"
		makeIncludes := func(n int) hasconfigSource {
			recs := make([]hasconfigRecord, n)
			for i := range recs {
				recs[i] = hasconfigRecord{name: "include.path", value: &emptyTarget}
			}
			return hasconfigSource{
				records: recs,
				load:    func(string) ([]hasconfigRecord, error) { return nil, nil },
			}
		}
		if err := (&hasconfigEvaluation{}).validateOwnership([]hasconfigSource{makeIncludes(hasconfigMaxIncludeExpansions)}); err != nil {
			t.Fatalf("validateOwnership at exact expansion bound failed: %v", err)
		}
		if err := (&hasconfigEvaluation{}).validateOwnership([]hasconfigSource{makeIncludes(hasconfigMaxIncludeExpansions + 1)}); err == nil || err.Error() != "Git includes exceed the maximum expansion count" {
			t.Fatalf("validateOwnership over expansion bound: got %v", err)
		}
		if _, err := (&hasconfigEvaluation{}).evaluate([]hasconfigSource{makeIncludes(hasconfigMaxIncludeExpansions / 2)}); err != nil {
			t.Fatalf("evaluate at exact expansion bound failed: %v", err)
		}
		if _, err := (&hasconfigEvaluation{}).evaluate([]hasconfigSource{makeIncludes(hasconfigMaxIncludeExpansions/2 + 1)}); err == nil || err.Error() != "Git includes exceed the maximum expansion count" {
			t.Fatalf("evaluate over expansion bound: got %v", err)
		}
	})

	t.Run("visited-records-bound", func(t *testing.T) {
		t.Parallel()
		// Low expansion count (200) multiplying a 1,000-record leaf exceeds the visited-records ceiling.
		leafPath := "/leaf"
		leaf := make([]hasconfigRecord, 1000)
		for i := range leaf {
			leaf[i] = hasconfigRecord{name: "tasktool.item"}
		}
		root := make([]hasconfigRecord, 200)
		for i := range root {
			root[i] = hasconfigRecord{name: "include.path", value: &leafPath}
		}
		source := hasconfigSource{
			records: root,
			load:    func(string) ([]hasconfigRecord, error) { return leaf, nil },
		}
		if err := (&hasconfigEvaluation{}).validateOwnership([]hasconfigSource{source}); err == nil || err.Error() != "Git configuration exceeds the maximum visited records" {
			t.Fatalf("validateOwnership visited-records bound: got %v", err)
		}
		if _, err := (&hasconfigEvaluation{}).evaluate([]hasconfigSource{source}); err == nil || err.Error() != "Git configuration exceeds the maximum visited records" {
			t.Fatalf("evaluate visited-records bound: got %v", err)
		}

		// Exact visited-records boundary in validateOwnership.
		exact := make([]hasconfigRecord, hasconfigMaxVisitedRecords)
		for i := range exact {
			exact[i] = hasconfigRecord{name: "tasktool.item"}
		}
		if err := (&hasconfigEvaluation{}).validateOwnership([]hasconfigSource{{records: exact}}); err != nil {
			t.Fatalf("validateOwnership at exact visited-records bound failed: %v", err)
		}
		over := append(exact, hasconfigRecord{name: "tasktool.item"})
		if err := (&hasconfigEvaluation{}).validateOwnership([]hasconfigSource{{records: over}}); err == nil || err.Error() != "Git configuration exceeds the maximum visited records" {
			t.Fatalf("validateOwnership over visited-records bound: got %v", err)
		}
	})
}
