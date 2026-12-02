package git

import (
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestCommandConditionsMatchWithoutReadingFalseTargets(t *testing.T) {
	cases := []struct {
		mode   string
		frozen bool
	}{
		{mode: "gitdir"},
		{mode: "gitdir-relative"},
		{mode: "gitdir-directory"},
		{mode: "gitdir-empty"},
		{mode: "gitdir-false"},
		{mode: "gitdir-insensitive"},
		{mode: "gitdir-insensitive-empty"},
		{mode: "branch"},
		{mode: "branch", frozen: true},
		{mode: "branch-directory"},
		{mode: "branch-empty"},
		{mode: "branch-empty", frozen: true},
		{mode: "branch-false"},
		{mode: "detached"},
		{mode: "detached", frozen: true},
		{mode: "non-head-symbolic"},
		{mode: "non-head-symbolic", frozen: true},
		{mode: "unknown"},
		{mode: "hasconfig"},
	}
	repo, root := fixture(t, false)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	headPath := filepath.Join(paths.GitDir, "HEAD")
	defaultHead, err := os.ReadFile(headPath)
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		name := tc.mode
		if tc.frozen {
			name += "-frozen"
		}
		t.Run(name, func(t *testing.T) {
			setHead := func(contents string) {
				t.Cleanup(func() {
					writeCommandInclude(t, headPath, string(defaultHead))
				})
				writeCommandInclude(t, headPath, contents)
			}
			condition, active := "", true
			switch tc.mode {
			case "gitdir":
				condition = "gitdir:" + filepath.Clean(paths.GitDir)
			case "gitdir-relative":
				condition = "gitdir:.git"
			case "gitdir-directory":
				condition = "gitdir:" + filepath.Dir(filepath.Clean(paths.GitDir)) + "/"
			case "gitdir-empty":
				condition = "gitdir:"
			case "gitdir-false":
				condition, active = "gitdir:/secret-nonmatching-repository/", false
			case "gitdir-insensitive":
				condition = "gitdir/i:" + strings.ToUpper(filepath.Clean(paths.GitDir))
			case "gitdir-insensitive-empty":
				condition = "gitdir/i:"
			case "branch":
				condition = "onbranch:m*"
			case "branch-directory":
				setHead("ref: refs/heads/feature/topic\n")
				condition = "onbranch:feature/"
			case "branch-empty":
				condition, active = "onbranch:", false
			case "branch-false":
				condition, active = "onbranch:not-main", false
			case "detached":
				setHead(strings.Repeat("1", 40) + "\n")
				condition, active = "onbranch:*", false
			case "non-head-symbolic":
				setHead("ref: refs/tags/not-a-branch\n")
				condition, active = "onbranch:*", false
			case "unknown":
				condition, active = "unknown:*", false
			case "hasconfig":
				// URL discovery validates even false hasconfig closures, unlike
				// branch/gitdir conditions that do not read false targets.
				condition, active = "hasconfig:remote.*.url:*", false
			}
			dir := t.TempDir()
			target := filepath.Join(dir, "target")
			contents := "[malformed secret target"
			if active {
				contents = "[tasktool]\ncondition = matched\n"
			}
			writeCommandInclude(t, target, contents)
			if tc.frozen {
				top := filepath.Join(dir, "top")
				writeCommandInclude(t, top, "[includeIf \""+condition+"\"]\npath = target\n")
				injectConfiguration(t, [2]string{"include.path", top})
			} else {
				injectConfiguration(t, [2]string{"includeIf." + condition + ".path", target})
			}
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			temp := t.TempDir()
			t.Setenv("TMPDIR", temp)
			opened, err := Open(root)
			if opened != nil {
				defer opened.Close()
			}
			if tc.mode == "hasconfig" {
				if err == nil || strings.Contains(err.Error(), "secret") {
					t.Fatalf("malformed false hasconfig target must fail without leaking content: %v", err)
				}
			} else {
				if err != nil {
					t.Fatal(err)
				}
				got, err := opened.Config("tasktool.condition")
				if active && (err != nil || got != "matched") || !active && !HasCode(err, NotFound) {
					t.Fatalf("active=%v: got %q, %v", active, got, err)
				}
			}
			if entries, err := os.ReadDir(temp); err != nil || len(entries) != 0 {
				t.Fatal("condition parser left temporary inputs", entries, err)
			}
		})
	}
}

func TestFrozenFileGitdirConditionRetainsOrigin(t *testing.T) {
	repo, _ := fixture(t, false)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	dir := filepath.Dir(paths.GitDir)
	top := filepath.Join(dir, "command-include")
	target := filepath.Join(dir, "conditional-values")
	writeCommandInclude(t, target, "[tasktool]\ncondition = matched\n")
	for _, prefix := range []string{"gitdir:", "gitdir/i:"} {
		t.Run(prefix, func(t *testing.T) {
			writeCommandInclude(t, top, "[includeIf \""+prefix+"./"+filepath.Base(paths.GitDir)+"\"]\npath = conditional-values\n")
			injectConfiguration(t, [2]string{"include.path", top})
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			prepared, err := prepareEnvironmentConfiguration()
			if err != nil {
				t.Fatal(err)
			}
			defer prepared.close()
			writeCommandInclude(t, top, "[malformed")
			if err := prepared.apply(repo.ptr); err != nil {
				t.Fatal(err)
			}
			view := preparedConfigurationView(repo, prepared)
			if got, err := view.Config("tasktool.condition"); err != nil || got != "matched" {
				t.Fatal("relative condition or target lost real origin", got, err)
			}
		})
	}
}

func TestCommandConditionalTargetsValidateOnlyWhenActive(t *testing.T) {
	_, root := fixture(t, false)
	for _, active := range []bool{false, true} {
		for _, target := range []string{"nil-old", "nil-new", "empty", "relative", "missing", "malformed", "home"} {
			t.Run(target+"-active="+map[bool]string{false: "false", true: "true"}[active], func(t *testing.T) {
				condition := "onbranch:not-main"
				if active {
					condition = "onbranch:main"
				}
				key := "includeIf." + condition + ".path"
				path := filepath.Join(t.TempDir(), "secret-target")
				parameter := quoteConfigurationParameter(key)
				wantError := active
				switch target {
				case "nil-old":
				case "nil-new":
					parameter += "="
				case "empty":
					parameter += "=''"
				case "relative":
					parameter += "='secret-relative-target'"
				case "missing":
					parameter += "=" + quoteConfigurationParameter(path)
					wantError = false
				case "malformed":
					writeCommandInclude(t, path, "[secret-invalid-section\nsecret-value")
					parameter += "=" + quoteConfigurationParameter(path)
				case "home":
					writeCommandInclude(t, path, "[tasktool]\nhome = matched\n")
					home, err := os.UserHomeDir()
					if err != nil {
						t.Fatal(err)
					}
					relative, err := filepath.Rel(home, path)
					if err != nil {
						t.Fatal(err)
					}
					parameter += "=" + quoteConfigurationParameter("~/"+relative)
					wantError = false
				}
				injectConfiguration(t)
				t.Setenv("GIT_CONFIG_PARAMETERS", parameter)
				opened, err := Open(root)
				if opened != nil {
					defer opened.Close()
				}
				if (err != nil) != wantError {
					t.Fatalf("want error=%v, got %v", wantError, err)
				}
				if err != nil && strings.Contains(err.Error(), "secret") {
					t.Fatal("conditional diagnostic leaked target or content", err)
				}
				if !active && (target == "nil-old" || target == "nil-new" || target == "empty") {
					if got, err := configBool(opened, key); err != nil || got != (target != "empty") {
						t.Fatal("inactive directive lost nil/empty distinction", got, err)
					}
				}
				if active && target == "home" {
					if got, err := opened.Config("tasktool.home"); err != nil || got != "matched" {
						t.Fatal("home-relative target was not parsed", got, err)
					}
				}
			})
		}
	}
}

func TestCommandConditionalRelativePatternHasNoSyntheticOrigin(t *testing.T) {
	_, root := fixture(t, false)
	for _, prefix := range []string{"gitdir:", "gitdir/i:"} {
		t.Run(prefix, func(t *testing.T) {
			injectConfiguration(t, [2]string{"includeIf." + prefix + "./secret-pattern.path", "/secret-target"})
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			if opened, err := Open(root); err == nil {
				opened.Close()
				t.Fatal("synthetic marker supplied command origin")
			} else if !strings.Contains(err.Error(), "no originating configuration file") || strings.Contains(err.Error(), "secret") {
				t.Fatal("wrong or unredacted origin diagnostic", err)
			}
		})
	}
}

func TestCommandConditionalOrderingOriginsAndIsolation(t *testing.T) {
	original, root := fixture(t, false)
	if err := original.SetLocalConfig("tasktool.value", "local"); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	target := filepath.Join(dir, "target")
	writeCommandInclude(t, target, "[tasktool]\nvalue = conditional\nimplicit\nempty =\n[include]\npath = nested\n[includeIf \"onbranch:main\"]\npath = branch\n")
	writeCommandInclude(t, filepath.Join(dir, "nested"), "[tasktool]\nvalue = nested\n")
	writeCommandInclude(t, filepath.Join(dir, "branch"), "[tasktool]\nvalue = branch\n")
	injectConfiguration(t, [2]string{"tasktool.value", "before"}, [2]string{"includeIf.onbranch:main.path", target}, [2]string{"tasktool.value", "after"})
	t.Setenv("GIT_CONFIG_PARAMETERS", quoteConfigurationParameter("includeIf.onbranch:main.path")+"="+quoteConfigurationParameter(target)+" 'tasktool.value'='parameters'")
	opened, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer opened.Close()
	entries, err := opened.configEntries("tasktool.value")
	want := []configurationEntry{
		{"tasktool.value", "local"}, {"tasktool.value", "before"},
		{"tasktool.value", "conditional"}, {"tasktool.value", "nested"}, {"tasktool.value", "branch"}, {"tasktool.value", "after"},
		{"tasktool.value", "conditional"}, {"tasktool.value", "nested"}, {"tasktool.value", "branch"}, {"tasktool.value", "parameters"},
	}
	if err != nil || !reflect.DeepEqual(entries, want) {
		t.Fatalf("conditional inline order: %#v, %v", entries, err)
	}
	for key, want := range map[string]bool{"tasktool.implicit": true, "tasktool.empty": false} {
		if got, err := configBool(opened, key); err != nil || got != want {
			t.Fatal("included nil and empty lost distinction", key, got, err)
		}
	}
	writeCommandInclude(t, target, "[malformed")
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	injectConfiguration(t)
	if got, err := opened.Config("tasktool.value"); err != nil || got != "parameters" {
		t.Fatal("applied handle reread target or environment", got, err)
	}
	if got, err := original.Config("tasktool.value"); err != nil || got != "local" {
		t.Fatal("command conditional changed existing handle", got, err)
	}
}

func TestCommandConditionalsDoNotEnterProtectedPolicy(t *testing.T) {
	repo, _ := fixture(t, false)
	t.Run("direct", func(t *testing.T) {
		target := filepath.Join(t.TempDir(), "conditional")
		writeCommandInclude(t, target, "[safe]\ndirectory = *\nbareRepository = all\n[tasktool]\ncondition = matched\n")
		injectConfiguration(t, [2]string{"safe.bareRepository", "explicit"})
		t.Setenv("GIT_CONFIG_PARAMETERS", "")
		baseline, err := prepareEnvironmentConfiguration()
		if err != nil {
			t.Fatal(err)
		}
		defer baseline.close()
		ownerBefore, err := baseline.protectedValues("safe.directory")
		if err != nil {
			t.Fatal(err)
		}
		injectConfiguration(t, [2]string{"safe.bareRepository", "explicit"}, [2]string{"includeIf.onbranch:main.path", target})
		prepared, err := prepareEnvironmentConfiguration()
		if err != nil {
			t.Fatal("repository-dependent ownership value rejected as unconditional", err)
		}
		defer prepared.close()
		if values, err := prepared.protectedValues("safe.directory"); err != nil || !reflect.DeepEqual(values, ownerBefore) {
			t.Fatal("conditional ownership value promoted to protected policy", values, err)
		}
		if values, err := prepared.protectedValues("safe.barerepository"); err != nil || len(values) == 0 || values[len(values)-1] == nil || *values[len(values)-1] != "explicit" {
			t.Fatal("conditional bare policy promoted to protected policy", values, err)
		}
		// The prepared directive is immutable even if command inputs change.
		injectConfiguration(t, [2]string{"includeIf.onbranch:main.path", "/secret-replacement"})
		if err := prepared.apply(repo.ptr); err != nil {
			t.Fatal(err)
		}
		view := preparedConfigurationView(repo, prepared)
		for key, want := range map[string]string{"safe.directory": "*", "safe.barerepository": "all", "tasktool.condition": "matched"} {
			if got, err := view.Config(key); err != nil || got != want {
				t.Fatal("ordinary conditional value missing", key, got, err)
			}
		}
	})

	t.Run("nested-include", func(t *testing.T) {
		dir := t.TempDir()
		top, nested := filepath.Join(dir, "top"), filepath.Join(dir, "nested")
		writeCommandInclude(t, top, "[include]\npath = nested\n[tasktool]\nvalue = after\n")
		writeCommandInclude(t, nested, "[includeIf \"onbranch:main\"]\npath = branch\n[includeIf \"onbranch:not-main\"]\npath = malformed\n")
		writeCommandInclude(t, filepath.Join(dir, "branch"), "[safe]\ndirectory =\n[tasktool]\nvalue = conditional\n")
		writeCommandInclude(t, filepath.Join(dir, "malformed"), "[malformed")
		injectConfiguration(t, [2]string{"include.path", top})
		t.Setenv("GIT_CONFIG_PARAMETERS", "")
		prepared, err := prepareEnvironmentConfiguration()
		if err != nil {
			t.Fatal("repo-dependent policy treated as protected", err)
		}
		defer prepared.close()
		// Retain the original real-file origin and directives, not their new text.
		writeCommandInclude(t, nested, "[safe]\ndirectory = *\n")
		if err := prepared.apply(repo.ptr); err != nil {
			t.Fatal(err)
		}
		view := preparedConfigurationView(repo, prepared)
		if got, err := view.Config("safe.directory"); err != nil || got != "" {
			t.Fatal("ordinary conditional config missing", got, err)
		}
		entries, err := view.configEntries("tasktool.value")
		want := []configurationEntry{{"tasktool.value", "conditional"}, {"tasktool.value", "after"}}
		if err != nil || !reflect.DeepEqual(entries, want) {
			t.Fatalf("conditional inline ordering: %#v %v", entries, err)
		}
	})
}

func TestCommandConditionalInitUsesRepositoryContext(t *testing.T) {
	target := filepath.Join(t.TempDir(), "target")
	writeCommandInclude(t, target, "[tasktool]\ncondition = matched\n")
	injectConfiguration(t, [2]string{"includeIf.onbranch:main.path", target})
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	path := filepath.Join(t.TempDir(), "new-repository")
	repo, err := Init(path, "", false)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()
	if got, err := repo.Config("tasktool.condition"); err != nil || got != "matched" {
		t.Fatal("initial unborn branch not supplied to command condition", got, err)
	}
}

func TestFrozenConditionalNilTargetValidation(t *testing.T) {
	repo, _ := fixture(t, false)
	for _, active := range []bool{false, true} {
		t.Run(map[bool]string{false: "inactive", true: "active"}[active], func(t *testing.T) {
			condition := "onbranch:not-main"
			if active {
				condition = "onbranch:main"
			}
			top := filepath.Join(t.TempDir(), "top")
			writeCommandInclude(t, top, "[includeIf \""+condition+"\"]\npath\n")
			injectConfiguration(t, [2]string{"include.path", top})
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			prepared, err := prepareEnvironmentConfiguration()
			if err != nil {
				t.Fatal("conditional nil target checked without repository context", err)
			}
			defer prepared.close()
			writeCommandInclude(t, top, "[malformed")
			err = prepared.apply(repo.ptr)
			if (err != nil) != active || err != nil && !strings.Contains(err.Error(), "requires a value") {
				t.Fatalf("active=%v: %v", active, err)
			}
		})
	}
}
