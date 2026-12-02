package git

import (
	"bytes"
	"compress/zlib"
	"crypto/sha1"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestDescribeChanges(t *testing.T) {
	t.Parallel()
	changes := []Change{
		{Path: "both", Status: IndexModified | WorktreeModified},
		{Path: "conflict", Status: Conflicted},
		{Path: "new", Status: WorktreeNew},
		{Path: "cache", Status: Ignored},
		{Path: "unreadable", Status: WorktreeUnreadable},
	}
	got := DescribeChanges(changes)
	for _, want := range []string{"1 staged (\"both\")", "1 unstaged (\"both\")", "1 conflicted (\"conflict\")", "1 untracked (\"new\")", "1 ignored (\"cache\")", "1 unreadable"} {
		if !strings.Contains(got, want) {
			t.Fatalf("missing %q: %s", want, got)
		}
	}
	if strings.Contains(got, " or ") || DescribeChanges(nil) != "" {
		t.Fatal(got)
	}
	many := []Change{}
	for i := 0; i < 8; i++ {
		many = append(many, Change{Path: fmt.Sprint(i), Status: WorktreeNew})
	}
	if got := DescribeChanges(many); !strings.Contains(got, "8 untracked") || !strings.Contains(got, "and 5 more") {
		t.Fatal(got)
	}
}

func TestHeadAndRevisionResolution(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	head, err := r.Head()
	if err != nil || head != (Head{Branch: "refs/heads/main"}) {
		t.Fatalf("unborn: %+v %v", head, err)
	}
	first := commit(t, r, "first")
	second := commit(t, r, "second", first)
	publish(t, r, "refs/heads/main", first, ID{})
	head, err = r.Head()
	if err != nil || head != (Head{Branch: "refs/heads/main", ID: first}) {
		t.Fatalf("attached: %+v %v", head, err)
	}
	publish(t, r, "refs/heads/main", second, first)
	head, err = r.Head()
	if err != nil || head.ID != second {
		t.Fatalf("stale head: %+v %v", head, err)
	}
	for expression, want := range map[string]ID{"HEAD": second, "HEAD^": first, "main~1": first, second.String(): second} {
		got, err := r.ResolveCommit(expression)
		if err != nil || got != want {
			t.Fatalf("%q: %s %v", expression, got, err)
		}
	}
	for _, expression := range []string{"--help", "HEAD:content.txt", "missing", "nul\x00suffix"} {
		if _, err := r.ResolveCommit(expression); err == nil {
			t.Fatalf("accepted %q", expression)
		}
	}
}

func writeLooseTag(t *testing.T, commonDir string, target ID, targetType, name string) ID {
	t.Helper()
	body := fmt.Sprintf("object %s\ntype %s\ntag %s\ntagger Test <test@example.invalid> 1700000000 +0000\n\nannotated tag\n", target, targetType, name)
	raw := append([]byte(fmt.Sprintf("tag %d\x00", len(body))), body...)
	id := ID(sha1.Sum(raw))
	hex := id.String()
	objectPath := filepath.Join(commonDir, "objects", hex[:2], hex[2:])
	if err := os.MkdirAll(filepath.Dir(objectPath), 0700); err != nil {
		t.Fatal(err)
	}
	var compressed bytes.Buffer
	zw := zlib.NewWriter(&compressed)
	if _, err := zw.Write(raw); err != nil {
		t.Fatal(err)
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, objectPath, compressed.Bytes())
	return id
}

func TestPeelCommit(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	blob, err := r.WriteBlob([]byte("hello\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{{Name: "hello.txt", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	commitID, err := r.WriteCommit(tree, nil, testSignature, testSignature, "commit\n")
	if err != nil {
		t.Fatal(err)
	}
	tagToCommit := writeLooseTag(t, paths.CommonDir, commitID, "commit", "v1")
	nestedTag := writeLooseTag(t, paths.CommonDir, tagToCommit, "tag", "v1-nested")
	tagToBlob := writeLooseTag(t, paths.CommonDir, blob, "blob", "blob-tag")

	for name, input := range map[string]ID{
		"commit":     commitID,
		"tag":        tagToCommit,
		"nested-tag": nestedTag,
	} {
		got, err := r.PeelCommit(input)
		if err != nil || got != commitID {
			t.Fatalf("PeelCommit(%s): got %s err=%v, want %s", name, got, err, commitID)
		}
	}

	for name, input := range map[string]ID{
		"blob":        blob,
		"tree":        tree,
		"tag-to-blob": tagToBlob,
	} {
		if _, err := r.PeelCommit(input); err == nil {
			t.Fatalf("PeelCommit(%s): expected error for non-commit", name)
		}
	}

	for name, input := range map[string]ID{
		"zero":    {},
		"missing": {1},
	} {
		if _, err := r.PeelCommit(input); !HasCode(err, NotFound) {
			t.Fatalf("PeelCommit(%s): got err=%v, want NotFound", name, err)
		}
	}

	closed, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	closed.Close()
	if _, err := closed.PeelCommit(commitID); !errors.Is(err, ErrClosed) {
		t.Fatalf("PeelCommit on closed repo: got %v, want ErrClosed", err)
	}
}

func TestHeadValidation(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"attached", "bare", "detached", "unborn", "nonbranch", "alias", "missing-object", "blob", "malformed", "missing", "configuration"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			r, _ := fixture(t, mode == "bare")
			tip := commit(t, r, "first")
			publish(t, r, "refs/heads/main", tip, ID{})
			paths, err := r.Paths()
			if err != nil {
				t.Fatal(err)
			}
			head := filepath.Join(paths.GitDir, "HEAD")
			want := Head{Branch: "refs/heads/main", ID: tip}
			switch mode {
			case "detached":
				testutil.WriteFile(t, head, []byte(tip.String()+"\n"))
				want = Head{ID: tip}
			case "unborn":
				testutil.WriteFile(t, head, []byte("ref: refs/heads/unborn\n"))
				want = Head{Branch: "refs/heads/unborn"}
			case "nonbranch":
				testutil.WriteFile(t, head, []byte("ref: refs/tags/not-a-branch\n"))
			case "alias":
				testutil.WriteFile(t, head, []byte("ref: refs/heads/alias\n"))
				testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "heads", "alias"), []byte("ref: refs/heads/main\n"))
			case "missing-object":
				testutil.WriteFile(t, head, []byte(strings.Repeat("1", 40)+"\n"))
			case "blob":
				blob, err := r.WriteBlob([]byte("not a commit"))
				if err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, head, []byte(blob.String()+"\n"))
			case "malformed":
				testutil.WriteFile(t, head, []byte("invalid HEAD\n"))
			case "missing":
				if err := os.Remove(head); err != nil {
					t.Fatal(err)
				}
			case "configuration":
				testutil.WriteFile(t, filepath.Join(paths.CommonDir, "config"), []byte("[invalid\n"))
			}
			got, err := r.Head()
			accepted := mode == "attached" || mode == "bare" || mode == "detached" || mode == "unborn"
			if (err == nil) != accepted || accepted && got != want {
				t.Fatalf("head: %+v %v; accepted=%v want=%+v", got, err, accepted, want)
			}
		})
	}
}

func TestFreshReferencesAndConfiguration(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	paths, _ := r.Paths()
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "heads", "alias"), []byte("ref: refs/heads/main\n"))
	refs, err := r.References("refs/heads/")
	if err != nil || len(refs) != 2 || refs["refs/heads/main"].ID != first || refs["refs/heads/alias"].Symbolic != "refs/heads/main" {
		t.Fatalf("references: %+v %v", refs, err)
	}
	second := commit(t, r, "second", first)
	publish(t, r, "refs/heads/main", second, first)
	refs, err = r.References("refs/heads/main")
	if err != nil || len(refs) != 1 || refs["refs/heads/main"].ID != second {
		t.Fatalf("stale refs: %+v %v", refs, err)
	}
	if _, err := r.Config("tasktool.missing"); !HasCode(err, NotFound) {
		t.Fatalf("missing key: %v", err)
	}
	for _, value := range []string{"first", "", "line\nbreak", "second"} {
		if err := r.SetLocalConfig("tasktool.value", value); err != nil {
			t.Fatal(err)
		}
		got, err := r.Config("tasktool.value")
		if err != nil || got != value {
			t.Fatalf("config %q: %q %v", value, got, err)
		}
	}
	other, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	if err := other.SetLocalConfig("tasktool.value", "external change"); err != nil {
		t.Fatal(err)
	}
	got, err := r.Config("tasktool.value")
	if err != nil || got != "external change" {
		t.Fatalf("stale config: %q %v", got, err)
	}
	if err := r.SetLocalConfig("tasktool.value", "nul\x00suffix"); err == nil {
		t.Fatal("accepted NUL")
	}
}

func TestConfiguredRemoteNamesNeedNoTransport(t *testing.T) {
	repo, _ := fixture(t, false)
	for key, value := range map[string]string{
		"remote.origin.url": "ssh://unresolvable-alias.invalid/project",
		"remote.backup.url": "https://unreachable.invalid/project",
		"credential.helper": "unsupported-helper",
	} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	for _, key := range []string{"GIT_SSH", "GIT_SSH_COMMAND", "GIT_ASKPASS", "SSH_ASKPASS"} {
		t.Setenv(key, "not-an-executable")
	}
	names, err := repo.Remotes()
	if err != nil || len(names) != 2 {
		t.Fatalf("names=%v error=%v", names, err)
	}
	seen := map[string]bool{}
	for _, name := range names {
		seen[name] = true
	}
	if !seen["origin"] || !seen["backup"] {
		t.Fatal(names)
	}
}

func TestReferencesGlobEscapingAndNamespaceFiltering(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	second := commit(t, r, "second", first)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}

	writeLooseRef := func(name, content string) {
		t.Helper()
		full := filepath.Join(paths.CommonDir, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(full), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, full, []byte(content+"\n"))
	}

	// Standard refs across multiple namespaces, plus valid branch names with ']'.
	publish(t, r, "refs/heads/main", first, ID{})
	publish(t, r, "refs/heads/main-extra", second, ID{})
	publish(t, r, "refs/heads/feat]1", first, ID{})
	publish(t, r, "refs/heads/feat]1-extra", second, ID{})
	publish(t, r, "refs/heads/dir]name/branch", first, ID{})
	publish(t, r, "refs/heads/Feature/branch", second, ID{})
	publish(t, r, "refs/heads/Upper", first, ID{})
	writeLooseRef("refs/tags/v1", first.String())
	writeLooseRef("refs/tags/main", second.String())
	writeLooseRef("refs/remotes/origin/main", second.String())
	writeLooseRef("refs/heads/alias", "ref: refs/heads/main")

	// Loose refs containing glob metacharacters alongside lookalikes that an
	// unescaped wildmatch glob would match.
	writeLooseRef("refs/heads/star*ref", first.String())
	writeLooseRef("refs/heads/starXref", second.String())
	writeLooseRef("refs/heads/q?ref", first.String())
	writeLooseRef("refs/heads/qXref", second.String())
	writeLooseRef("refs/heads/class[ab]ref", first.String())
	writeLooseRef("refs/heads/classaref", second.String())
	writeLooseRef("refs/heads/classbref", second.String())
	writeLooseRef("refs/heads/dir[1]/branch", first.String())
	writeLooseRef("refs/heads/dir1/branch", second.String())
	writeLooseRef("refs/heads/bs\\ref", first.String())
	writeLooseRef("refs/heads/bsref", second.String())

	// Packed refs across namespaces, including a metacharacter in the name.
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "packed-refs"), []byte(
		"# pack-refs with: peeled fully-peeled sorted\n"+
			first.String()+" refs/heads/packed]ref\n"+
			second.String()+" refs/heads/packed-other\n"+
			second.String()+" refs/remotes/origin/packed-remote\n"+
			first.String()+" refs/tags/packed-tag\n",
	))

	cases := []struct {
		prefix string
		want   map[string]Reference
	}{
		{
			prefix: "refs/heads/star*",
			want:   map[string]Reference{"refs/heads/star*ref": {ID: first}},
		},
		{
			prefix: "refs/heads/q?",
			want:   map[string]Reference{"refs/heads/q?ref": {ID: first}},
		},
		{
			prefix: "refs/heads/class[ab]",
			want:   map[string]Reference{"refs/heads/class[ab]ref": {ID: first}},
		},
		{
			prefix: "refs/heads/dir[1]/",
			want:   map[string]Reference{"refs/heads/dir[1]/branch": {ID: first}},
		},
		{
			prefix: "refs/heads/bs\\",
			want:   map[string]Reference{"refs/heads/bs\\ref": {ID: first}},
		},
		{
			prefix: "refs/heads/feat]",
			want: map[string]Reference{
				"refs/heads/feat]1":       {ID: first},
				"refs/heads/feat]1-extra": {ID: second},
			},
		},
		{
			prefix: "refs/heads/dir]name/",
			want:   map[string]Reference{"refs/heads/dir]name/branch": {ID: first}},
		},
		{
			prefix: "refs/heads/packed]",
			want:   map[string]Reference{"refs/heads/packed]ref": {ID: first}},
		},
		{
			prefix: "refs/heads/main",
			want: map[string]Reference{
				"refs/heads/main":       {ID: first},
				"refs/heads/main-extra": {ID: second},
			},
		},
		{
			prefix: "refs/heads/alias",
			want:   map[string]Reference{"refs/heads/alias": {Symbolic: "refs/heads/main"}},
		},
		{
			prefix: "refs/tags/",
			want: map[string]Reference{
				"refs/tags/v1":         {ID: first},
				"refs/tags/main":       {ID: second},
				"refs/tags/packed-tag": {ID: first},
			},
		},
		{
			prefix: "refs/remotes/",
			want: map[string]Reference{
				"refs/remotes/origin/main":          {ID: second},
				"refs/remotes/origin/packed-remote": {ID: second},
			},
		},
		{
			prefix: "refs/heads/Feature/branch",
			want:   map[string]Reference{"refs/heads/Feature/branch": {ID: second}},
		},
		{
			// Exact on-disk casing must be preserved even on case-insensitive filesystems.
			prefix: "refs/heads/feature/branch",
			want:   map[string]Reference{},
		},
		{
			prefix: "refs/heads/upper",
			want:   map[string]Reference{},
		},
		{
			prefix: "refs/HEADS/main",
			want:   map[string]Reference{},
		},
		{
			prefix: "refs/heads/nonexistent",
			want:   map[string]Reference{},
		},
		{
			prefix: "refs/heads/main\x00",
			want:   map[string]Reference{},
		},
	}

	for _, tc := range cases {
		got, err := r.References(tc.prefix)
		if err != nil {
			t.Fatalf("References(%q): %v", tc.prefix, err)
		}
		if !reflect.DeepEqual(got, tc.want) {
			t.Fatalf("References(%q) = %+v, want %+v", tc.prefix, got, tc.want)
		}
	}

	all, err := r.References("")
	if err != nil {
		t.Fatalf("References(%q): %v", "", err)
	}
	for _, mustContain := range []string{
		"refs/heads/main",
		"refs/heads/alias",
		"refs/heads/star*ref",
		"refs/heads/packed]ref",
		"refs/tags/v1",
		"refs/remotes/origin/main",
	} {
		if _, ok := all[mustContain]; !ok {
			t.Fatalf("References(\"\") missing %q in %+v", mustContain, all)
		}
	}
}

func TestReferenceExactMatchingPackedAndCaseSensitivity(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	second := commit(t, r, "second", first)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}

	writeLooseRef := func(name, content string) {
		t.Helper()
		full := filepath.Join(paths.CommonDir, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(full), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, full, []byte(content+"\n"))
	}

	publish(t, r, "refs/heads/main", first, ID{})
	publish(t, r, "refs/heads/Upper", first, ID{})
	publish(t, r, "refs/heads/Feature/Auth", second, ID{})
	publish(t, r, "refs/heads/team/area/sub", first, ID{})
	publish(t, r, "refs/heads/dir]name/branch", second, ID{})
	publish(t, r, "refs/heads/override/branch", second, ID{})
	writeLooseRef("refs/heads/Alias", "ref: refs/heads/main")
	writeLooseRef("refs/heads/Shadow/Branch", second.String())
	writeLooseRef("refs/heads/Shadow/Same", first.String())

	// Packed-only refs plus entries shadowed by loose refs.
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "packed-refs"), []byte(
		"# pack-refs with: peeled fully-peeled sorted\n"+
			first.String()+" refs/heads/Packed/Mixed/Case\n"+
			first.String()+" refs/heads/override/branch\n"+
			first.String()+" refs/heads/packed-main\n"+
			second.String()+" refs/heads/packed/feature/auth\n"+
			first.String()+" refs/heads/shadow/branch\n"+
			first.String()+" refs/heads/shadow/same\n",
	))

	// Exact matches for loose, symbolic, metacharacter, overridden, and packed-only refs.
	exactCases := map[string]Reference{
		"HEAD":                           {Symbolic: "refs/heads/main"},
		"refs/heads/main":                {ID: first},
		"refs/heads/Upper":               {ID: first},
		"refs/heads/Feature/Auth":        {ID: second},
		"refs/heads/team/area/sub":       {ID: first},
		"refs/heads/dir]name/branch":     {ID: second},
		"refs/heads/Alias":               {Symbolic: "refs/heads/main"},
		"refs/heads/override/branch":     {ID: second},
		"refs/heads/packed-main":         {ID: first},
		"refs/heads/packed/feature/auth": {ID: second},
		"refs/heads/Packed/Mixed/Case":   {ID: first},
	}
	for name, want := range exactCases {
		got, err := r.ReferenceExact(name)
		if err != nil || got != want {
			t.Fatalf("ReferenceExact(%q) = %+v, %v; want %+v", name, got, err, want)
		}
	}

	// Packed-only refs with wrong casing must be rejected as NotFound on all filesystems.
	for _, name := range []string{
		"refs/heads/PACKED-MAIN",
		"refs/heads/packed/Feature/auth",
		"refs/heads/packed/mixed/case",
		"refs/heads/nonexistent",
		"refs/heads/nonexistent/branch",
	} {
		if got, err := r.ReferenceExact(name); !HasCode(err, NotFound) {
			t.Fatalf("ReferenceExact(%q) = %+v, %v; want NotFound", name, got, err)
		}
	}

	// Detect whether the underlying filesystem folds case for loose refs.
	_, statErr := os.Lstat(filepath.Join(paths.CommonDir, "refs", "heads", "feature", "auth"))
	caseInsensitive := statErr == nil

	looseCaseMismatches := []string{
		"refs/heads/upper",
		"refs/heads/feature/auth",
		"refs/heads/Feature/auth",
		"refs/heads/feature/Auth",
		"refs/heads/alias",
		"refs/HEADS/main",
	}
	for _, name := range looseCaseMismatches {
		got, err := r.ReferenceExact(name)
		if caseInsensitive {
			if _, looseErr := r.Reference(name); looseErr != nil {
				t.Fatalf("expected case-insensitive Reference(%q) to resolve, got %v", name, looseErr)
			}
			if !errors.Is(err, ErrReferenceMismatch) || HasCode(err, NotFound) {
				t.Fatalf("ReferenceExact(%q) on case-insensitive FS = %+v, %v; want ErrReferenceMismatch", name, got, err)
			}
		} else {
			if !HasCode(err, NotFound) {
				t.Fatalf("ReferenceExact(%q) on case-sensitive FS = %+v, %v; want NotFound", name, got, err)
			}
		}
	}

	// Loose ref with different casing shadowing an exact packed ref:
	// case-insensitive FS opens the mismatched loose ref and must reject it
	// (even when both point to the same OID); case-sensitive FS resolves the
	// distinct exact packed ref cleanly.
	for _, tc := range []struct {
		name string
		want Reference
	}{
		{"refs/heads/shadow/branch", Reference{ID: first}},
		{"refs/heads/shadow/same", Reference{ID: first}},
	} {
		got, err := r.ReferenceExact(tc.name)
		if caseInsensitive {
			if !errors.Is(err, ErrReferenceMismatch) || HasCode(err, NotFound) {
				t.Fatalf("ReferenceExact(%q) with mismatched loose shadow = %+v, %v; want ErrReferenceMismatch", tc.name, got, err)
			}
		} else {
			if err != nil || got != tc.want {
				t.Fatalf("ReferenceExact(%q) on case-sensitive FS = %+v, %v; want %+v", tc.name, got, err, tc.want)
			}
		}
	}

	// Linked worktree handles must resolve shared refs under CommonDir and
	// per-worktree HEAD under GitDir.
	linkedDir := filepath.Join(t.TempDir(), "linked")
	publish(t, r, "refs/heads/linked/wt", first, ID{})
	if err := r.AddWorktree("linked", linkedDir, "refs/heads/linked/wt"); err != nil {
		t.Fatal(err)
	}
	linkedRepo, err := Open(linkedDir)
	if err != nil {
		t.Fatal(err)
	}
	defer linkedRepo.Close()
	if got, err := linkedRepo.ReferenceExact("HEAD"); err != nil || got != (Reference{Symbolic: "refs/heads/linked/wt"}) {
		t.Fatalf("linked ReferenceExact(HEAD) = %+v, %v", got, err)
	}
	if got, err := linkedRepo.ReferenceExact("refs/heads/Feature/Auth"); err != nil || got != (Reference{ID: second}) {
		t.Fatalf("linked ReferenceExact(refs/heads/Feature/Auth) = %+v, %v", got, err)
	}
	if got, err := linkedRepo.ReferenceExact("refs/heads/packed/feature/auth"); err != nil || got != (Reference{ID: second}) {
		t.Fatalf("linked ReferenceExact(packed) = %+v, %v", got, err)
	}
	if caseInsensitive {
		if _, err := linkedRepo.ReferenceExact("refs/heads/feature/auth"); !errors.Is(err, ErrReferenceMismatch) {
			t.Fatalf("linked ReferenceExact(refs/heads/feature/auth) = %v, want ErrReferenceMismatch", err)
		}
	}

	// Unrelated unreadable directories under refs/heads/ must not be walked.
	unrelated := filepath.Join(paths.CommonDir, "refs", "heads", "aa-unreadable")
	if err := os.MkdirAll(unrelated, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(unrelated, "branch"), []byte(first.String()+"\n"))
	if err := os.Chmod(unrelated, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(unrelated, 0700) })
	if _, err := os.ReadDir(unrelated); err != nil {
		if got, err := r.ReferenceExact("refs/heads/Feature/Auth"); err != nil || got != (Reference{ID: second}) {
			t.Fatalf("ReferenceExact loose walked unrelated dir: %+v, %v", got, err)
		}
		if got, err := r.ReferenceExact("refs/heads/packed/feature/auth"); err != nil || got != (Reference{ID: second}) {
			t.Fatalf("ReferenceExact packed walked unrelated dir: %+v, %v", got, err)
		}
	}

	// Invalid names and closed repositories fail cleanly.
	for _, bad := range []string{"", "refs/heads/main\x00", "refs/heads/../HEAD"} {
		if _, err := r.ReferenceExact(bad); err == nil {
			t.Fatalf("ReferenceExact(%q) unexpectedly succeeded", bad)
		}
	}
	closed, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	closed.Close()
	if _, err := closed.ReferenceExact("refs/heads/main"); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed ReferenceExact = %v, want ErrClosed", err)
	}
}

func BenchmarkReferenceExactSlashBranch(b *testing.B) {
	root := filepath.Join(b.TempDir(), "repository")
	r, err := Init(root, "", true)
	if err != nil {
		b.Fatal(err)
	}
	defer r.Close()
	blob, err := r.WriteBlob([]byte("bench\n"))
	if err != nil {
		b.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{{Name: "a.txt", ID: blob, Mode: 0100644}})
	if err != nil {
		b.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "bench\n")
	if err != nil {
		b.Fatal(err)
	}
	paths, err := r.Paths()
	if err != nil {
		b.Fatal(err)
	}
	oidLine := []byte(tip.String() + "\n")
	for i := range 200 {
		dir := filepath.Join(paths.CommonDir, "refs", "heads", fmt.Sprintf("ns-%03d", i))
		if err := os.MkdirAll(dir, 0700); err != nil {
			b.Fatal(err)
		}
		for j := range 5 {
			if err := os.WriteFile(filepath.Join(dir, fmt.Sprintf("branch-%d", j)), oidLine, 0600); err != nil {
				b.Fatal(err)
			}
		}
	}
	target := "refs/heads/ns-100/branch-2"
	b.Run("ReferenceExact", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			ref, err := r.ReferenceExact(target)
			if err != nil || ref.ID != tip {
				b.Fatalf("ReferenceExact: %+v %v", ref, err)
			}
		}
	})
	b.Run("Reference+References", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			ref, err := r.Reference(target)
			if err != nil || ref.ID != tip {
				b.Fatalf("Reference: %+v %v", ref, err)
			}
			refs, err := r.References(target)
			if err != nil || refs[target] != ref {
				b.Fatalf("References: %+v %v", refs, err)
			}
		}
	})
}

func TestMergeBasesAndHistoricalNames(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("task"))
	if err != nil {
		t.Fatal(err)
	}
	makeCommit := func(names []string, parents ...ID) ID {
		t.Helper()
		var entries []TreeEntry
		for _, name := range names {
			entries = append(entries, TreeEntry{Name: name, ID: blob, Mode: 0100644})
		}
		tree, err := r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		id, err := r.WriteCommit(tree, parents, testSignature, testSignature, "history\n")
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	first := makeCommit([]string{"EXAMPLE-1 old.md"})
	left := makeCommit([]string{"EXAMPLE-2 left.md"}, first)
	right := makeCommit([]string{"EXAMPLE-3 right.md"}, first)
	merge := makeCommit(nil, left, right)
	orphan := makeCommit([]string{"EXAMPLE-99 orphan.md"})
	paths, err := sortedHistoryPaths(r, []ID{merge, orphan, first}, "", 0)
	want := []string{"EXAMPLE-1 old.md", "EXAMPLE-2 left.md", "EXAMPLE-3 right.md", "EXAMPLE-99 orphan.md"}
	if err != nil || !reflect.DeepEqual(paths, want) {
		t.Fatalf("history: %v %v", paths, err)
	}
	for _, pair := range []struct {
		a, b ID
		want []ID
	}{
		{left, right, []ID{first}}, {merge, first, []ID{first}}, {orphan, first, nil}, {first, first, []ID{first}},
	} {
		got, err := r.MergeBases(pair.a, pair.b)
		if err != nil || !reflect.DeepEqual(got, pair.want) {
			t.Fatalf("bases: %v %v, want %v", got, err, pair.want)
		}
	}
	if _, err := r.MergeBases(ID{}, first); err == nil {
		t.Fatal("missing object treated as independent history")
	}
	if _, err := r.HistoryPathsUnsorted([]ID{{}}, "", 0); err == nil {
		t.Fatal("accepted missing history tip")
	}
	paths, err = r.HistoryPathsUnsorted(nil, "", 0)
	if err != nil || len(paths) != 0 {
		t.Fatalf("empty history: %v %v", paths, err)
	}
}

func sortedHistoryPaths(r *Repository, tips []ID, directory string, depth int) ([]string, error) {
	paths, err := r.HistoryPathsUnsorted(tips, directory, depth)
	if err != nil {
		return nil, err
	}
	sort.Strings(paths)
	return paths, nil
}

func TestHistoryPathsSubtreesAndDeduplication(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("task"))
	if err != nil {
		t.Fatal(err)
	}
	emptyTree, err := r.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	// Two archive buckets with identical contents share a subtree OID under
	// distinct prefixes; both prefixes must appear in the result.
	sharedBucket, err := r.WriteTree([]TreeEntry{
		{Name: "EXAMPLE-1 shared.md", ID: blob, Mode: 0100644},
		{Name: "nested", ID: emptyTree, Mode: 0040000},
	})
	if err != nil {
		t.Fatal(err)
	}
	deepLeaf, err := r.WriteTree([]TreeEntry{{Name: "too-deep.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	deepBucket, err := r.WriteTree([]TreeEntry{{Name: "sub", ID: deepLeaf, Mode: 0040000}})
	if err != nil {
		t.Fatal(err)
	}
	archiveTree, err := r.WriteTree([]TreeEntry{
		{Name: "0000", ID: sharedBucket, Mode: 0040000},
		{Name: "0001", ID: sharedBucket, Mode: 0040000},
		{Name: "0002", ID: deepBucket, Mode: 0040000},
		{Name: "README.md", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	otherSubtree, err := r.WriteTree([]TreeEntry{{Name: "ignored.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	// Commit 1: "archive" is a regular file, not a directory.
	tree1, err := r.WriteTree([]TreeEntry{
		{Name: "archive", ID: blob, Mode: 0100644},
		{Name: "EXAMPLE-10 a.md", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	c1, err := r.WriteCommit(tree1, nil, testSignature, testSignature, "file archive\n")
	if err != nil {
		t.Fatal(err)
	}
	// Commit 2: "archive" becomes a directory, plus an unrelated subtree.
	tree2, err := r.WriteTree([]TreeEntry{
		{Name: "archive", ID: archiveTree, Mode: 0040000},
		{Name: "other", ID: otherSubtree, Mode: 0040000},
		{Name: "EXAMPLE-10 a.md", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	c2, err := r.WriteCommit(tree2, []ID{c1}, testSignature, testSignature, "dir archive\n")
	if err != nil {
		t.Fatal(err)
	}
	// Commit 3: identical root tree OID to commit 2.
	c3, err := r.WriteCommit(tree2, []ID{c2}, testSignature, testSignature, "same root tree\n")
	if err != nil {
		t.Fatal(err)
	}
	// Commit 4: deleted file and different root tree reusing archiveTree.
	tree4, err := r.WriteTree([]TreeEntry{
		{Name: "archive", ID: archiveTree, Mode: 0040000},
		{Name: "EXAMPLE-11 b.md", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	c4, err := r.WriteCommit(tree4, []ID{c3}, testSignature, testSignature, "next\n")
	if err != nil {
		t.Fatal(err)
	}

	got, err := sortedHistoryPaths(r, []ID{c4}, "archive", 2)
	if err != nil {
		t.Fatal(err)
	}
	want := []string{
		"EXAMPLE-10 a.md",
		"EXAMPLE-11 b.md",
		"archive",
		"archive/0000",
		"archive/0000/EXAMPLE-1 shared.md",
		"archive/0000/nested",
		"archive/0001",
		"archive/0001/EXAMPLE-1 shared.md",
		"archive/0001/nested",
		"archive/0002",
		"archive/0002/sub",
		"archive/README.md",
		"other",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("depth 2:\ngot:  %v\nwant: %v", got, want)
	}

	gotDepth1, err := sortedHistoryPaths(r, []ID{c4}, "archive", 1)
	if err != nil {
		t.Fatal(err)
	}
	wantDepth1 := []string{
		"EXAMPLE-10 a.md",
		"EXAMPLE-11 b.md",
		"archive",
		"archive/0000",
		"archive/0001",
		"archive/0002",
		"archive/README.md",
		"other",
	}
	if !reflect.DeepEqual(gotDepth1, wantDepth1) {
		t.Fatalf("depth 1:\ngot:  %v\nwant: %v", gotDepth1, wantDepth1)
	}

	gotDepth0, err := sortedHistoryPaths(r, []ID{c4}, "archive", 0)
	if err != nil {
		t.Fatal(err)
	}
	wantDepth0 := []string{
		"EXAMPLE-10 a.md",
		"EXAMPLE-11 b.md",
		"archive",
		"other",
	}
	if !reflect.DeepEqual(gotDepth0, wantDepth0) {
		t.Fatalf("depth 0:\ngot:  %v\nwant: %v", gotDepth0, wantDepth0)
	}

	// Non-matching directory with NUL byte should behave like a non-match.
	gotNul, err := sortedHistoryPaths(r, []ID{c4}, "archive\x00", 2)
	if err != nil || !reflect.DeepEqual(gotNul, wantDepth0) {
		t.Fatalf("nul directory: %v %v", gotNul, err)
	}

	// Verify libgit2 error code and message are preserved on invalid tip.
	_, err = r.HistoryPathsUnsorted([]ID{{1}}, "archive", 2)
	var nativeErr *Error
	if !errors.As(err, &nativeErr) || nativeErr.Code != NotFound || nativeErr.Message == "" {
		t.Fatalf("invalid tip error: %#v", err)
	}
	if empty, err := r.HistoryPathsUnsorted(nil, "archive", 2); err != nil || len(empty) != 0 {
		t.Fatalf("unsorted empty tips: %v %v", empty, err)
	}
	if _, err := r.HistoryPathsUnsorted([]ID{{1}}, "archive", 2); !HasCode(err, NotFound) {
		t.Fatalf("unsorted invalid tip: %v", err)
	}
}

func TestHistoryPathsDiffEdgeCases(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	b1, err := r.WriteBlob([]byte("v1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("v2"))
	if err != nil {
		t.Fatal(err)
	}
	emptyTree, err := r.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	writeTree := func(entries ...TreeEntry) ID {
		t.Helper()
		id, err := r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	writeCommit := func(tree ID, parents ...ID) ID {
		t.Helper()
		id, err := r.WriteCommit(tree, parents, testSignature, testSignature, "diff test\n")
		if err != nil {
			t.Fatal(err)
		}
		return id
	}

	// Build a history exercising prefix/suffix diffs, insertions/deletions at
	// boundaries, mode-only and content-only changes, Git tree sort order
	// neighbors ("foo", "foo-bar", "foo/", "foo0"), empty intermediate commit,
	// archive file<->dir transitions in both directions, and evolving archive
	// buckets across merge branches.
	bucket0A := writeTree(
		TreeEntry{Name: "EXAMPLE-1 a.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "EXAMPLE-2 b.md", ID: b1, Mode: 0100644},
	)
	bucket0B := writeTree(
		TreeEntry{Name: "EXAMPLE-1 a.md", ID: b2, Mode: 0100755},
		TreeEntry{Name: "EXAMPLE-2 b.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "EXAMPLE-3 c.md", ID: b1, Mode: 0100644},
	)
	bucket1000 := writeTree(
		TreeEntry{Name: "EXAMPLE-1001 d.md", ID: b1, Mode: 0100644},
	)
	archA := writeTree(
		TreeEntry{Name: "0", ID: bucket0A, Mode: 0040000},
	)
	archB := writeTree(
		TreeEntry{Name: "0", ID: bucket0B, Mode: 0040000},
		TreeEntry{Name: "1000", ID: bucket1000, Mode: 0040000},
	)
	archC := writeTree(
		TreeEntry{Name: "0", ID: bucket0A, Mode: 0040000},
		TreeEntry{Name: "2000", ID: writeTree(TreeEntry{Name: "EXAMPLE-2001 e.md", ID: b1, Mode: 0100644}), Mode: 0040000},
	)
	fooDir := writeTree(TreeEntry{Name: "ignored.md", ID: b1, Mode: 0100644})

	c1 := writeCommit(writeTree(
		TreeEntry{Name: "EXAMPLE-10 root.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "archive", ID: archA, Mode: 0040000},
		TreeEntry{Name: "foo", ID: b1, Mode: 0100644},
		TreeEntry{Name: "foo-bar", ID: b1, Mode: 0100644},
		TreeEntry{Name: "zzz.md", ID: b1, Mode: 0100644},
	))
	// Transition archive from dir -> file, foo from file -> dir, insert at head/tail.
	c2 := writeCommit(writeTree(
		TreeEntry{Name: "000-first.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "EXAMPLE-10 root.md", ID: b2, Mode: 0100755},
		TreeEntry{Name: "archive", ID: b1, Mode: 0100644},
		TreeEntry{Name: "foo", ID: fooDir, Mode: 0040000},
		TreeEntry{Name: "foo0", ID: b1, Mode: 0100644},
	), c1)
	// Empty tree intermediate commit.
	cEmpty := writeCommit(emptyTree, c2)
	// Left branch: transition archive back to dir with evolved buckets.
	cLeft := writeCommit(writeTree(
		TreeEntry{Name: "EXAMPLE-10 root.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "EXAMPLE-11 left.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "archive", ID: archB, Mode: 0040000},
		TreeEntry{Name: "zzz.md", ID: b2, Mode: 0100644},
	), cEmpty)
	// Right branch: divergent archive buckets + high-byte UTF-8 name.
	cRight := writeCommit(writeTree(
		TreeEntry{Name: "EXAMPLE-10 root.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "EXAMPLE-12 café.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "archive", ID: archC, Mode: 0040000},
	), c1)
	cMerge := writeCommit(writeTree(
		TreeEntry{Name: "EXAMPLE-10 root.md", ID: b2, Mode: 0100644},
		TreeEntry{Name: "archive", ID: archB, Mode: 0040000},
		TreeEntry{Name: "tail-added.md", ID: b1, Mode: 0100644},
	), cLeft, cRight)

	got, err := sortedHistoryPaths(r, []ID{cMerge}, "archive", 2)
	if err != nil {
		t.Fatal(err)
	}
	want := []string{
		"000-first.md",
		"EXAMPLE-10 root.md",
		"EXAMPLE-11 left.md",
		"EXAMPLE-12 café.md",
		"archive",
		"archive/0",
		"archive/0/EXAMPLE-1 a.md",
		"archive/0/EXAMPLE-2 b.md",
		"archive/0/EXAMPLE-3 c.md",
		"archive/1000",
		"archive/1000/EXAMPLE-1001 d.md",
		"archive/2000",
		"archive/2000/EXAMPLE-2001 e.md",
		"foo",
		"foo-bar",
		"foo0",
		"tail-added.md",
		"zzz.md",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("HistoryPaths diff edge cases:\ngot:  %v\nwant: %v", got, want)
	}
}

func TestHistoryRecords(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("record"))
	if err != nil {
		t.Fatal(err)
	}
	writeTree := func(entries ...TreeEntry) ID {
		t.Helper()
		id, err := r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	e1 := TreeEntry{Name: "EXAMPLE-1 One.md", ID: blob, Mode: 0100644}
	e2 := TreeEntry{Name: "EXAMPLE-2 Two.md", ID: blob, Mode: 0100755}
	e3Root := TreeEntry{Name: "EXAMPLE-3 Three.md", ID: blob, Mode: 0100644}
	e4Symlink := TreeEntry{Name: "EXAMPLE-4 Link.md", ID: blob, Mode: 0120000}
	e5DupA := TreeEntry{Name: "EXAMPLE-5 A.md", ID: blob, Mode: 0100644}
	e5DupB := TreeEntry{Name: "EXAMPLE-5 B.md", ID: blob, Mode: 0100644}
	e10 := TreeEntry{Name: "EXAMPLE-10 Ten.md", ID: blob, Mode: 0100644}
	malformed := TreeEntry{Name: "EXAMPLE-1 Line\nbreak.md", ID: blob, Mode: 0100644}
	prefixDir := TreeEntry{Name: "EXAMPLE-1", ID: writeTree(), Mode: 0040000}

	bucket0 := writeTree(e2, e3Root, malformed)
	archive := writeTree(
		TreeEntry{Name: "0", ID: bucket0, Mode: 0040000},
		TreeEntry{Name: "1000", ID: blob, Mode: 0100644}, // obstructed bucket
	)
	root := writeTree(e1, e3Root, e4Symlink, e5DupA, e5DupB, e10, prefixDir, TreeEntry{Name: "archive", ID: archive, Mode: 0040000})

	reqs := []HistoryRecordRequest{
		{Bucket: "archive/0", Prefix: "EXAMPLE-1 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-2 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-3 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-4 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-5 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-10 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-99 "},
		{Bucket: "archive/1000", Prefix: "EXAMPLE-1001 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-1\x00 "},
		{Bucket: "archive/0", Prefix: "archive/"},
		{Bucket: "archive/0", Prefix: "EXAMPLE-1/"},
	}
	got, err := r.HistoryRecords(root, reqs)
	if err != nil {
		t.Fatalf("HistoryRecords: %v", err)
	}
	if len(got) != len(reqs) {
		t.Fatalf("len(got) = %d, want %d", len(got), len(reqs))
	}
	for i, req := range reqs {
		wantEntry, wantErr := r.HistoryRecord(root, req.Bucket, req.Prefix)
		if (got[i].Err == nil) != (wantErr == nil) {
			t.Fatalf("req[%d] %+v: err=%v, want %v", i, req, got[i].Err, wantErr)
		}
		if wantErr != nil {
			if got[i].Err.Error() != wantErr.Error() {
				t.Fatalf("req[%d] %+v: err=%q, want %q", i, req, got[i].Err, wantErr)
			}
			continue
		}
		if got[i].Entry != wantEntry {
			t.Fatalf("req[%d] %+v: entry=%+v, want %+v", i, req, got[i].Entry, wantEntry)
		}
	}

	// Root error precedes archive obstruction error.
	obstructedRoot := writeTree(e1, e4Symlink, TreeEntry{Name: "archive", ID: blob, Mode: 0100644})
	obsGot, err := r.HistoryRecords(obstructedRoot, []HistoryRecordRequest{
		{Bucket: "archive/0", Prefix: "EXAMPLE-4 "},
		{Bucket: "archive/0", Prefix: "EXAMPLE-1 "},
	})
	if err != nil {
		t.Fatal(err)
	}
	if obsGot[0].Err == nil || !strings.Contains(obsGot[0].Err.Error(), "not a regular committed record") {
		t.Fatalf("expected root mode error before archive obstruction, got %+v", obsGot[0])
	}
	if obsGot[1].Err == nil || !strings.Contains(obsGot[1].Err.Error(), "archive directory is obstructed") {
		t.Fatalf("expected archive obstruction error, got %+v", obsGot[1])
	}

	if empty, err := r.HistoryRecords(root, nil); err != nil || len(empty) != 0 {
		t.Fatalf("empty requests: %+v, %v", empty, err)
	}
	if _, err := r.HistoryRecords(ID{1}, reqs[:1]); err == nil {
		t.Fatal("accepted missing root tree")
	}
}

func TestHistoryRecordsSlabGrowth(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	b1, err := r.WriteBlob([]byte("record-1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("record-2"))
	if err != nil {
		t.Fatal(err)
	}
	writeTree := func(entries ...TreeEntry) ID {
		t.Helper()
		id, err := r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		return id
	}

	// Build enough long filenames in root and multiple archive buckets so the
	// packed C name slab grows across multiple realloc doublings (>4 KiB) and
	// is reused across root + archive bucket passes.
	longTitle := strings.Repeat("descriptive-ticket-title-", 3)
	var rootEntries, bucket0Entries, bucket1000Entries []TreeEntry
	var reqs []HistoryRecordRequest

	for i := 1; i <= 40; i++ {
		mode := uint32(0100644)
		id := b1
		if i%2 == 0 {
			mode = 0100755
			id = b2
		}
		rootEntries = append(rootEntries, TreeEntry{
			Name: fmt.Sprintf("EXAMPLE-%d %sroot-%02d.md", i, longTitle, i),
			ID:   id,
			Mode: mode,
		})
		reqs = append(reqs, HistoryRecordRequest{Bucket: "archive/0", Prefix: fmt.Sprintf("EXAMPLE-%d ", i)})
	}
	for i := 41; i <= 80; i++ {
		bucket0Entries = append(bucket0Entries, TreeEntry{
			Name: fmt.Sprintf("EXAMPLE-%d %sbucket0-%02d.md", i, longTitle, i),
			ID:   b1,
			Mode: 0100644,
		})
		reqs = append(reqs, HistoryRecordRequest{Bucket: "archive/0", Prefix: fmt.Sprintf("EXAMPLE-%d ", i)})
	}
	for i := 1001; i <= 1040; i++ {
		bucket1000Entries = append(bucket1000Entries, TreeEntry{
			Name: fmt.Sprintf("EXAMPLE-%d %sbucket1000-%04d.md", i, longTitle, i),
			ID:   b2,
			Mode: 0100755,
		})
		reqs = append(reqs, HistoryRecordRequest{Bucket: "archive/1000", Prefix: fmt.Sprintf("EXAMPLE-%d ", i)})
	}
	// Mix in cross-root-and-archive ambiguity, misses, and non-regular entries.
	bucket0Entries = append(bucket0Entries, TreeEntry{
		Name: fmt.Sprintf("EXAMPLE-1 %sdup.md", longTitle),
		ID:   b2,
		Mode: 0100644,
	})
	bucket1000Entries = append(bucket1000Entries, TreeEntry{
		Name: fmt.Sprintf("EXAMPLE-1050 %ssymlink.md", longTitle),
		ID:   b1,
		Mode: 0120000,
	})
	reqs = append(reqs,
		HistoryRecordRequest{Bucket: "archive/0", Prefix: "EXAMPLE-999 "},
		HistoryRecordRequest{Bucket: "archive/1000", Prefix: "EXAMPLE-1050 "},
		HistoryRecordRequest{Bucket: "archive/2000", Prefix: "EXAMPLE-2001 "},
	)

	archive := writeTree(
		TreeEntry{Name: "0", ID: writeTree(bucket0Entries...), Mode: 0040000},
		TreeEntry{Name: "1000", ID: writeTree(bucket1000Entries...), Mode: 0040000},
	)
	rootEntries = append(rootEntries, TreeEntry{Name: "archive", ID: archive, Mode: 0040000})
	root := writeTree(rootEntries...)

	got, err := r.HistoryRecords(root, reqs)
	if err != nil {
		t.Fatalf("HistoryRecords: %v", err)
	}
	if len(got) != len(reqs) {
		t.Fatalf("len(got) = %d, want %d", len(got), len(reqs))
	}
	for i, req := range reqs {
		wantEntry, wantErr := r.HistoryRecord(root, req.Bucket, req.Prefix)
		if (got[i].Err == nil) != (wantErr == nil) {
			t.Fatalf("req[%d] %+v: err=%v, want %v", i, req, got[i].Err, wantErr)
		}
		if wantErr != nil {
			if got[i].Err.Error() != wantErr.Error() {
				t.Fatalf("req[%d] %+v: err=%q, want %q", i, req, got[i].Err, wantErr)
			}
			continue
		}
		if got[i].Entry != wantEntry {
			t.Fatalf("req[%d] %+v: entry=%+v, want %+v", i, req, got[i].Entry, wantEntry)
		}
	}
}

func TestTreeTicketEntries(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("record"))
	if err != nil {
		t.Fatal(err)
	}
	writeTree := func(entries ...TreeEntry) ID {
		t.Helper()
		id, err := r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	writeCommit := func(tree ID) ID {
		t.Helper()
		id, err := r.WriteCommit(tree, nil, Signature{Name: "Test", Email: "test@example.invalid"}, Signature{Name: "Test", Email: "test@example.invalid"}, "commit\n")
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	subTree := writeTree()

	e1 := TreeEntry{Name: "EXAMPLE-1 One.md", ID: blob, Mode: 0100644}
	e1Empty := TreeEntry{Name: "EXAMPLE-1 .md", ID: blob, Mode: 0100644}
	e1Txt := TreeEntry{Name: "EXAMPLE-1 One.txt", ID: blob, Mode: 0100644}
	e1Dir := TreeEntry{Name: "EXAMPLE-1", ID: subTree, Mode: 0040000}
	e1Line := TreeEntry{Name: "EXAMPLE-1 Line\nbreak.md", ID: blob, Mode: 0100644}
	e2 := TreeEntry{Name: "EXAMPLE-2 Two.md", ID: blob, Mode: 0100755}
	e3Root := TreeEntry{Name: "EXAMPLE-3 Three.md", ID: blob, Mode: 0100644}
	e4Symlink := TreeEntry{Name: "EXAMPLE-4 Link.md", ID: blob, Mode: 0120000}
	e4Dir := TreeEntry{Name: "EXAMPLE-4 Dir.md", ID: subTree, Mode: 0040000}
	e5DupA := TreeEntry{Name: "EXAMPLE-5 A.md", ID: blob, Mode: 0100644}
	e5DupB := TreeEntry{Name: "EXAMPLE-5 B.md", ID: blob, Mode: 0100644}
	e10 := TreeEntry{Name: "EXAMPLE-10 Ten.md", ID: blob, Mode: 0100644}

	bucket0 := writeTree(e2, e3Root, e5DupB)
	archive := writeTree(
		TreeEntry{Name: "0", ID: bucket0, Mode: 0040000},
		TreeEntry{Name: "1000", ID: blob, Mode: 0100644}, // obstructed bucket
	)
	root := writeTree(e1, e1Empty, e1Txt, e1Dir, e1Line, e3Root, e4Symlink, e4Dir, e5DupA, e5DupB, e10, TreeEntry{Name: "archive", ID: archive, Mode: 0040000})
	commit := writeCommit(root)

	want := func(entries []TreeEntry) []string {
		out := make([]string, len(entries))
		for i, e := range entries {
			out[i] = fmt.Sprintf("%s:%o", e.Name, e.Mode)
		}
		return out
	}

	for _, tc := range []struct {
		name      string
		bucket    string
		prefix    string
		wantNames []string
		wantErr   string
	}{
		{name: "root-only", bucket: "archive/0", prefix: "EXAMPLE-1 ", wantNames: []string{"EXAMPLE-1 One.md:100644"}},
		{name: "archive-only", bucket: "archive/0", prefix: "EXAMPLE-2 ", wantNames: []string{"archive/0/EXAMPLE-2 Two.md:100755"}},
		{name: "archive-excluded", bucket: "", prefix: "EXAMPLE-2 ", wantNames: nil},
		{name: "dup-root-and-archive", bucket: "archive/0", prefix: "EXAMPLE-3 ", wantNames: []string{"EXAMPLE-3 Three.md:100644", "archive/0/EXAMPLE-3 Three.md:100644"}},
		{name: "non-regular-returned", bucket: "archive/0", prefix: "EXAMPLE-4 ", wantNames: []string{"EXAMPLE-4 Dir.md:40000", "EXAMPLE-4 Link.md:120000"}},
		{name: "three-duplicates", bucket: "archive/0", prefix: "EXAMPLE-5 ", wantNames: []string{"EXAMPLE-5 A.md:100644", "EXAMPLE-5 B.md:100644", "archive/0/EXAMPLE-5 B.md:100644"}},
		{name: "missing-bucket-ok", bucket: "archive/2000", prefix: "EXAMPLE-1 ", wantNames: []string{"EXAMPLE-1 One.md:100644"}},
		{name: "not-found", bucket: "archive/0", prefix: "EXAMPLE-99 ", wantNames: nil},
		{name: "obstructed-bucket", bucket: "archive/1000", prefix: "EXAMPLE-1001 ", wantErr: `expected a directory in the committed tree: "archive/1000"`},
		{name: "prefix-slash-matching-archive-dir", bucket: "archive/0", prefix: "archive/", wantErr: "must not contain '/'"},
		{name: "prefix-slash-matching-dir-with-suffix", bucket: "archive/0", prefix: "EXAMPLE-1/One.md", wantErr: "must not contain '/'"},
		{name: "prefix-nul", bucket: "archive/0", prefix: "EXAMPLE-1\x00 ", wantErr: "Git argument contains NUL"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := r.TreeTicketEntries(commit, tc.bucket, tc.prefix)
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("TreeTicketEntries() = (%+v, %v), want error containing %q", got, err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("TreeTicketEntries() unexpected error: %v", err)
			}
			gotNames := want(got)
			if len(gotNames) != len(tc.wantNames) {
				t.Fatalf("TreeTicketEntries() = %v, want %v", gotNames, tc.wantNames)
			}
			for i := range gotNames {
				if gotNames[i] != tc.wantNames[i] {
					t.Fatalf("TreeTicketEntries()[%d] = %q, want %q (all=%v)", i, gotNames[i], tc.wantNames[i], gotNames)
				}
			}
		})
	}

	obstructedArchiveCommit := writeCommit(writeTree(e1, TreeEntry{Name: "archive", ID: blob, Mode: 0100644}))
	if _, err := r.TreeTicketEntries(obstructedArchiveCommit, "archive/0", "EXAMPLE-1 "); err == nil || !strings.Contains(err.Error(), "archive directory is obstructed in tasks: archive") {
		t.Fatalf("obstructed archive error = %v", err)
	}
	// Empty bucket skips archive inspection even if archive is obstructed.
	if got, err := r.TreeTicketEntries(obstructedArchiveCommit, "", "EXAMPLE-1 "); err != nil || len(got) != 1 || got[0].Name != "EXAMPLE-1 One.md" {
		t.Fatalf("empty bucket with obstructed archive = (%+v, %v)", got, err)
	}
}

func TestHistoryPrefixSlashGuard(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("record"))
	if err != nil {
		t.Fatal(err)
	}
	writeTree := func(entries ...TreeEntry) ID {
		t.Helper()
		id, err := r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	subTree := writeTree()
	e1 := TreeEntry{Name: "EXAMPLE-1 One.md", ID: blob, Mode: 0100644}
	bucket0 := writeTree(TreeEntry{Name: "EXAMPLE-2 Two.md", ID: blob, Mode: 0100644})
	archive := writeTree(TreeEntry{Name: "0", ID: bucket0, Mode: 0040000})
	root := writeTree(
		TreeEntry{Name: "EXAMPLE-1", ID: subTree, Mode: 0040000},
		e1,
		TreeEntry{Name: "archive", ID: archive, Mode: 0040000},
		TreeEntry{Name: "archive-a.md", ID: blob, Mode: 0100644},
		TreeEntry{Name: "archive0.md", ID: blob, Mode: 0100644},
	)
	commit, err := r.WriteCommit(root, nil, testSignature, testSignature, "commit\n")
	if err != nil {
		t.Fatal(err)
	}

	slashPrefixes := []string{"archive/", "archive/0/", "archive/x.md", "EXAMPLE-1/", "EXAMPLE-1/One.md"}
	for _, prefix := range slashPrefixes {
		if entry, err := r.HistoryRecord(root, "archive/0", prefix); err == nil || !strings.Contains(err.Error(), "must not contain '/'") {
			t.Fatalf("HistoryRecord(%q) = (%+v, %v), want slash prefix error", prefix, entry, err)
		}
		if entries, err := r.TreeTicketEntries(commit, "archive/0", prefix); err == nil || !strings.Contains(err.Error(), "must not contain '/'") {
			t.Fatalf("TreeTicketEntries(%q) = (%+v, %v), want slash prefix error", prefix, entries, err)
		}
	}

	// HistoryRecords rejects slash prefixes per request without failing valid siblings.
	batchReqs := []HistoryRecordRequest{
		{Bucket: "archive/0", Prefix: "EXAMPLE-1 "},
		{Bucket: "archive/0", Prefix: "archive/"},
		{Bucket: "archive/0", Prefix: "EXAMPLE-1/One.md"},
		{Bucket: "archive/0", Prefix: "EXAMPLE-2 "},
	}
	batchGot, err := r.HistoryRecords(root, batchReqs)
	if err != nil {
		t.Fatalf("HistoryRecords: %v", err)
	}
	if batchGot[0].Err != nil || batchGot[0].Entry != e1 {
		t.Fatalf("batchGot[0] = %+v, want %+v", batchGot[0], e1)
	}
	for _, i := range []int{1, 2} {
		if batchGot[i].Err == nil || !strings.Contains(batchGot[i].Err.Error(), "must not contain '/'") {
			t.Fatalf("batchGot[%d] (%q) = %+v, want slash prefix error", i, batchReqs[i].Prefix, batchGot[i])
		}
	}
	if batchGot[3].Err != nil || batchGot[3].Entry.Name != "EXAMPLE-2 Two.md" {
		t.Fatalf("batchGot[3] = %+v, want EXAMPLE-2 Two.md", batchGot[3])
	}

	// Exercise the C bounds check in history_next_record directly on prefixes
	// containing '/' that match a directory entry name in Git's tree sort order.
	for _, prefix := range slashPrefixes {
		if entry, err := r.historyRecord(root, "archive/0", prefix); err != nil || entry.Name != "" {
			t.Fatalf("historyRecord(%q) = (%+v, %v), want empty match without error", prefix, entry, err)
		}
		if entries, err := r.treeTicketEntries(commit, "archive/0", prefix); err != nil || len(entries) != 0 {
			t.Fatalf("treeTicketEntries(%q) = (%+v, %v), want no entries without error", prefix, entries, err)
		}
	}
}

func BenchmarkHistoryPaths(b *testing.B) {
	root := filepath.Join(b.TempDir(), "repository")
	r, err := Init(root, "", true)
	if err != nil {
		b.Fatal(err)
	}
	defer r.Close()
	blob, err := r.WriteBlob([]byte("task body\n"))
	if err != nil {
		b.Fatal(err)
	}
	const width = 200
	const commits = 150
	entries := make([]TreeEntry, 0, width)
	for i := range width {
		entries = append(entries, TreeEntry{Name: fmt.Sprintf("TASKS-%d Task title %d.md", i+1, i+1), ID: blob, Mode: 0100644})
	}
	tree, err := r.WriteTree(entries)
	if err != nil {
		b.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "seed\n")
	if err != nil {
		b.Fatal(err)
	}
	for i := 1; i < commits; i++ {
		if i%3 == 0 {
			// Repeated root tree OID (e.g., empty/revert commits).
			tip, err = r.WriteCommit(tree, []ID{tip}, testSignature, testSignature, "repeat\n")
			if err != nil {
				b.Fatal(err)
			}
			continue
		}
		updated, err := r.WriteBlob([]byte(fmt.Sprintf("task body %d\n", i)))
		if err != nil {
			b.Fatal(err)
		}
		tree, err = r.EditTree(tip, []TreeEdit{{Path: fmt.Sprintf("TASKS-%d Task title %d.md", (i%width)+1, (i%width)+1), ID: updated, Mode: 0100644}})
		if err != nil {
			b.Fatal(err)
		}
		tip, err = r.WriteCommit(tree, []ID{tip}, testSignature, testSignature, fmt.Sprintf("commit %d\n", i))
		if err != nil {
			b.Fatal(err)
		}
	}
	b.ResetTimer()
	for b.Loop() {
		paths, err := r.HistoryPathsUnsorted([]ID{tip}, "archive", 2)
		if err != nil || len(paths) != width {
			b.Fatalf("HistoryPathsUnsorted: %d %v", len(paths), err)
		}
	}
}

func TestLiteralTreeAndBlobReading(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	data := []byte{0, '\r', '\n', 0xff, 'x'}
	blob, err := r.WriteBlob(data)
	if err != nil {
		t.Fatal(err)
	}
	names := []string{"literal[abc]", "line\nbreak", "-option", "tab\tname", ":(glob)*"}
	var entries []TreeEntry
	for _, name := range names {
		entries = append(entries, TreeEntry{Name: name, ID: blob, Mode: 0100644})
	}
	subtree, err := r.WriteTree(entries)
	if err != nil {
		t.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{{Name: "nested", ID: subtree, Mode: 0040000}, {Name: "link", ID: blob, Mode: 0120000}})
	if err != nil {
		t.Fatal(err)
	}
	revision, err := r.WriteCommit(tree, nil, testSignature, testSignature, "paths\n")
	if err != nil {
		t.Fatal(err)
	}
	root, err := r.Tree(revision)
	if err != nil || len(root) != 2 || root[0].Name != "link" || root[1].Mode != 0040000 {
		t.Fatalf("root: %+v %v", root, err)
	}
	for _, name := range append(names, "../link") {
		path := "nested/" + name
		entry, err := r.Entry(revision, path)
		if name == "../link" {
			if err == nil {
				t.Fatal("accepted traversal")
			}
			continue
		}
		if err != nil || entry.ID != blob || entry.Name != path {
			t.Fatalf("entry %q: %+v %v", path, entry, err)
		}
		got, err := r.Blob(entry.ID)
		if err != nil || !bytes.Equal(got, data) {
			t.Fatalf("blob: %v %v", got, err)
		}
	}
	for _, path := range []string{"", "/link", "nested//x", "./link", ".git/config", "nul\x00suffix"} {
		if _, err := r.Entry(revision, path); err == nil {
			t.Fatalf("accepted unsafe path %q", path)
		}
	}
	if _, err := r.Entry(revision, "missing"); !HasCode(err, NotFound) {
		t.Fatalf("missing path: %v", err)
	}
	if _, err := r.Blob(tree); err == nil {
		t.Fatal("read tree as blob")
	}
}

func TestTreeAndTreeAtPackedEntries(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	b1, err := r.WriteBlob([]byte("blob-1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("blob-2"))
	if err != nil {
		t.Fatal(err)
	}
	b3, err := r.WriteBlob([]byte("target"))
	if err != nil {
		t.Fatal(err)
	}
	emptyTree, err := r.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	emptyCommit, err := r.WriteCommit(emptyTree, nil, testSignature, testSignature, "empty\n")
	if err != nil {
		t.Fatal(err)
	}
	emptyEntries, err := r.Tree(emptyCommit)
	if err != nil || emptyEntries == nil || len(emptyEntries) != 0 {
		t.Fatalf("empty root Tree: got %#v err=%v, want non-nil empty slice", emptyEntries, err)
	}

	// Build a wide subtree with 300 entries to exercise slab packing and ordering.
	const wideCount = 300
	wideInput := make([]TreeEntry, 0, wideCount)
	for i := wideCount - 1; i >= 0; i-- {
		blob := b1
		mode := uint32(0100644)
		if i%2 == 1 {
			blob = b2
			mode = 0100755
		}
		wideInput = append(wideInput, TreeEntry{
			Name: fmt.Sprintf("TASKS-%04d Task title %d.md", i, i),
			ID:   blob,
			Mode: mode,
		})
	}
	wideSubtree, err := r.WriteTree(wideInput)
	if err != nil {
		t.Fatal(err)
	}
	nestedDir, err := r.WriteTree([]TreeEntry{{Name: "inner.txt", ID: b1, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}

	// Include every Git file mode plus special characters and Git sort neighbors.
	rootEntries := []TreeEntry{
		{Name: "café.md", ID: b1, Mode: 0100644},
		{Name: "empty-dir", ID: emptyTree, Mode: 0040000},
		{Name: "exec.sh", ID: b2, Mode: 0100755},
		{Name: "foo", ID: nestedDir, Mode: 0040000},
		{Name: "foo-bar", ID: b1, Mode: 0100644},
		{Name: "foo0", ID: b2, Mode: 0100644},
		{Name: "gitlink", ID: emptyCommit, Mode: 0160000},
		{Name: "line\nbreak", ID: b1, Mode: 0100644},
		{Name: "link", ID: b3, Mode: 0120000},
		{Name: "literal[abc]\tname", ID: b2, Mode: 0100644},
		{Name: "wide", ID: wideSubtree, Mode: 0040000},
	}
	rootTree, err := r.WriteTree(rootEntries)
	if err != nil {
		t.Fatal(err)
	}
	rev, err := r.WriteCommit(rootTree, nil, testSignature, testSignature, "packed tree test\n")
	if err != nil {
		t.Fatal(err)
	}

	gotRoot, err := r.Tree(rev)
	if err != nil {
		t.Fatalf("Tree: %v", err)
	}
	gotWide, err := r.TreeAt(rev, "wide")
	if err != nil {
		t.Fatalf("TreeAt(wide): %v", err)
	}
	gotEmptyDir, err := r.TreeAt(rev, "empty-dir")
	if err != nil || gotEmptyDir == nil || len(gotEmptyDir) != 0 {
		t.Fatalf("TreeAt(empty-dir): got %#v err=%v, want non-nil empty slice", gotEmptyDir, err)
	}

	// Force GC to ensure packed name slabs are owned by Go memory and remain
	// valid after C buffers are freed.
	runtime.GC()

	// Git tree ordering sorts directories as if suffixed with '/':
	// "foo-bar" ('-'=45) < "foo/" ('/'=47) < "foo0" ('0'=48).
	wantRoot := []TreeEntry{
		{Name: "café.md", ID: b1, Mode: 0100644},
		{Name: "empty-dir", ID: emptyTree, Mode: 0040000},
		{Name: "exec.sh", ID: b2, Mode: 0100755},
		{Name: "foo-bar", ID: b1, Mode: 0100644},
		{Name: "foo", ID: nestedDir, Mode: 0040000},
		{Name: "foo0", ID: b2, Mode: 0100644},
		{Name: "gitlink", ID: emptyCommit, Mode: 0160000},
		{Name: "line\nbreak", ID: b1, Mode: 0100644},
		{Name: "link", ID: b3, Mode: 0120000},
		{Name: "literal[abc]\tname", ID: b2, Mode: 0100644},
		{Name: "wide", ID: wideSubtree, Mode: 0040000},
	}
	if !reflect.DeepEqual(gotRoot, wantRoot) {
		t.Fatalf("Tree mismatch:\ngot:  %+v\nwant: %+v", gotRoot, wantRoot)
	}

	if len(gotWide) != wideCount {
		t.Fatalf("TreeAt(wide) len = %d, want %d", len(gotWide), wideCount)
	}
	for i := range wideCount {
		wantBlob := b1
		wantMode := uint32(0100644)
		if i%2 == 1 {
			wantBlob = b2
			wantMode = 0100755
		}
		want := TreeEntry{
			Name: fmt.Sprintf("TASKS-%04d Task title %d.md", i, i),
			ID:   wantBlob,
			Mode: wantMode,
		}
		if gotWide[i] != want {
			t.Fatalf("TreeAt(wide)[%d] = %+v, want %+v", i, gotWide[i], want)
		}
	}

	// Preserve exact error semantics for invalid revisions, paths, non-dirs, and closed handles.
	if _, err := r.Tree(ID{1}); !HasCode(err, NotFound) {
		t.Fatalf("Tree(missing): got %v, want NotFound", err)
	}
	if _, err := r.Tree(b1); err == nil {
		t.Fatal("Tree(blob): expected error")
	}
	if _, err := r.TreeAt(rev, "missing"); !HasCode(err, NotFound) {
		t.Fatalf("TreeAt(missing): got %v, want NotFound", err)
	}
	for _, nonDir := range []string{"exec.sh", "link", "gitlink"} {
		if _, err := r.TreeAt(rev, nonDir); err == nil || !strings.Contains(err.Error(), "expected a directory") {
			t.Fatalf("TreeAt(%q): got %v, want directory error", nonDir, err)
		}
	}
	for _, bad := range []string{"", "/wide", "wide//x", "../wide", ".git/hooks", "wide\x00"} {
		if _, err := r.TreeAt(rev, bad); err == nil {
			t.Fatalf("TreeAt(%q): accepted unsafe path", bad)
		}
	}
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	closed, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	closed.Close()
	if _, err := closed.Tree(rev); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed Tree: got %v, want ErrClosed", err)
	}
	if _, err := closed.TreeAt(rev, "wide"); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed TreeAt: got %v, want ErrClosed", err)
	}
}

func BenchmarkTree(b *testing.B) {
	root := filepath.Join(b.TempDir(), "repository")
	r, err := Init(root, "", true)
	if err != nil {
		b.Fatal(err)
	}
	defer r.Close()
	blob, err := r.WriteBlob([]byte("task content\n"))
	if err != nil {
		b.Fatal(err)
	}
	const width = 500
	entries := make([]TreeEntry, 0, width)
	for i := range width {
		entries = append(entries, TreeEntry{
			Name: fmt.Sprintf("TASKS-%04d Benchmark task entry title %d.md", i+1, i+1),
			ID:   blob,
			Mode: 0100644,
		})
	}
	subtree, err := r.WriteTree(entries)
	if err != nil {
		b.Fatal(err)
	}
	rootTree, err := r.WriteTree(append(entries, TreeEntry{Name: "archive", ID: subtree, Mode: 0040000}))
	if err != nil {
		b.Fatal(err)
	}
	rev, err := r.WriteCommit(rootTree, nil, testSignature, testSignature, "bench\n")
	if err != nil {
		b.Fatal(err)
	}
	b.Run("Tree", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			got, err := r.Tree(rev)
			if err != nil || len(got) != width+1 {
				b.Fatalf("Tree: %d %v", len(got), err)
			}
		}
	})
	b.Run("TreeAt", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			got, err := r.TreeAt(rev, "archive")
			if err != nil || len(got) != width {
				b.Fatalf("TreeAt: %d %v", len(got), err)
			}
		}
	})
}

func TestStatusIncludesUnreadableTrackedContent(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	path := filepath.Join(root, "content.txt")
	// Keep the size unchanged so status must inspect content instead of
	// classifying a size change without trying to read the file.
	testutil.WriteFile(t, path, []byte("other"))
	readable, err := r.Status(false)
	if err != nil || len(readable) != 1 || readable[0].Status != WorktreeModified {
		t.Fatalf("readable fixture status: %+v %v", readable, err)
	}
	if err := os.Chmod(path, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(path, 0600) })
	if _, err := os.ReadFile(path); err == nil {
		t.Skip("host can read mode-000 files; unreadable-file behavior cannot be exercised")
	}
	changes, err := r.Status(false)
	if err != nil {
		// Some native diff paths return a file-access error instead of a
		// status entry. Propagating that error also prevents a false clean.
		if !HasCode(err, Locked) {
			t.Fatalf("unexpected unreadable-file error: %v", err)
		}
		return
	}
	if len(changes) != 1 || changes[0].Path != "content.txt" || changes[0].Status&WorktreeUnreadable == 0 {
		t.Fatalf("unreadable file omitted: %+v", changes)
	}
}

func TestStatusRejectsUnreadableDirectory(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	path := filepath.Join(root, "hidden")
	if err := os.Mkdir(path, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(path, "precious"), []byte("local data"))
	if err := os.Chmod(path, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(path, 0700) })
	if _, err := os.ReadDir(path); err == nil {
		t.Skip("host can read mode-000 directories; unreadable-directory behavior cannot be exercised")
	}
	if changes, err := r.Status(false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("unreadable directory omitted: %+v %v", changes, err)
	}
	paths, _ := r.Paths()
	if err := os.MkdirAll(filepath.Join(paths.CommonDir, "info"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "exclude"), []byte("hidden/\n"))
	if changes, err := r.Status(false); err != nil || len(changes) != 0 {
		t.Fatalf("untracked ignored directory not excluded: %+v %v", changes, err)
	}
	if changes, err := r.Status(true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("ignored directory omitted from full status: %+v %v", changes, err)
	}

	// Tracked nested directories sharing ancestors must still be inspected
	// under Status(false) even when an ignore rule matches their subtree.
	if err := os.Chmod(path, 0700); err != nil {
		t.Fatal(err)
	}
	blob, err := r.WriteBlob([]byte("tracked"))
	if err != nil {
		t.Fatal(err)
	}
	leaf, err := r.WriteTree([]TreeEntry{
		{Name: "one.txt", ID: blob, Mode: 0100644},
		{Name: "two.txt", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	mid, err := r.WriteTree([]TreeEntry{{Name: "sub", ID: leaf, Mode: 0040000}})
	if err != nil {
		t.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{{Name: "deep", ID: mid, Mode: 0040000}})
	if err != nil {
		t.Fatal(err)
	}
	nested, err := r.WriteCommit(tree, []ID{first}, testSignature, testSignature, "nested\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", nested, first)
	checkoutInitial(t, r, nested)
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "exclude"), []byte("hidden/\ndeep/\n"))
	deepSub := filepath.Join(root, "deep", "sub")
	if err := os.Chmod(deepSub, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(deepSub, 0700) })
	if changes, err := r.Status(false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("unreadable tracked nested directory omitted: %+v %v", changes, err)
	}
}

func TestStatusAndIndexAreFreshAndReadOnly(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "original")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	paths, _ := r.Paths()
	indexPath := filepath.Join(paths.GitDir, "index")
	before := testutil.ReadFile(t, indexPath)
	changes, err := r.Status(false)
	if err != nil || len(changes) != 0 {
		t.Fatalf("initial status: %+v %v", changes, err)
	}
	testutil.WriteFile(t, filepath.Join(root, "content.txt"), []byte("changed"))
	testutil.WriteFile(t, filepath.Join(root, ".gitignore"), []byte("ignored/\n"))
	if err := os.Mkdir(filepath.Join(root, "ignored"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(root, "ignored", "precious"), []byte("keep"))
	testutil.WriteFile(t, filepath.Join(root, "new\nfile"), []byte("new"))
	changes, err = r.Status(true)
	if err != nil {
		t.Fatal(err)
	}
	got := make(map[string]Status)
	for _, change := range changes {
		got[change.Path] = change.Status
	}
	want := map[string]Status{".gitignore": WorktreeNew, "content.txt": WorktreeModified, "ignored/precious": Ignored, "new\nfile": WorktreeNew}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("status: %+v want %+v", got, want)
	}
	entries, err := r.IndexEntries()
	if err != nil || len(entries) != 1 || entries[0].Path != "content.txt" || entries[0].Stage != 0 {
		t.Fatalf("index: %+v %v", entries, err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("read-only status/index changed index bytes")
	}
	changes, err = r.Status(false)
	if err != nil || len(changes) != 3 {
		t.Fatalf("ignored exclusion: %+v %v", changes, err)
	}
	// Atomically replace the on-disk index while the repository handle stays open.
	blob, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	replacement := filepath.Join(paths.GitDir, "replacement")
	testutil.WriteFile(t, replacement, before)
	if err := r.EditIndexFile(replacement, ID{}, []TreeEdit{{Path: "content.txt", ID: blob, Mode: 0100644}}); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, indexPath); err != nil {
		t.Fatal(err)
	}
	entries, err = r.IndexEntries()
	if err != nil || entries[0].ID != blob {
		t.Fatalf("stale index: %+v %v", entries, err)
	}
	changes, err = r.Status(false)
	if err != nil {
		t.Fatal(err)
	}
	got = make(map[string]Status)
	for _, change := range changes {
		got[change.Path] = change.Status
	}
	if got["content.txt"] != IndexModified|WorktreeModified {
		t.Fatalf("stale status: %+v", got)
	}
}

func TestStatusPathsScopedBehaviorAndLiteralMatching(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "original")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)

	// Empty path slice returns nil without touching worktree/index.
	if changes, err := r.StatusPaths(nil, true); err != nil || len(changes) != 0 {
		t.Fatalf("empty StatusPaths: %+v %v", changes, err)
	}
	if changes, flagged, err := r.StatusAndIndexFlags(nil, true); err != nil || len(changes) != 0 || len(flagged) != 0 {
		t.Fatalf("empty StatusAndIndexFlags: %+v %+v %v", changes, flagged, err)
	}

	// Unsafe/invalid paths are rejected before calling native status.
	for _, bad := range []string{"", "/abs", "../escape", ".git/config", "a//b", "nul\x00byte"} {
		if _, err := r.StatusPaths([]string{bad}, true); err == nil {
			t.Fatalf("StatusPaths accepted unsafe path %q", bad)
		}
		if _, _, err := r.StatusAndIndexFlags([]string{bad}, true); err == nil {
			t.Fatalf("StatusAndIndexFlags accepted unsafe path %q", bad)
		}
	}

	// Set up tracked modified, untracked nested, ignored file, ignored dir,
	// and glob-metacharacter lookalikes.
	testutil.WriteFile(t, filepath.Join(root, "content.txt"), []byte("changed"))
	testutil.WriteFile(t, filepath.Join(root, ".gitignore"), []byte("ignored-file.txt\nignored-dir/\n"))
	testutil.WriteFile(t, filepath.Join(root, "ignored-file.txt"), []byte("ignored"))
	if err := os.MkdirAll(filepath.Join(root, "ignored-dir", "sub"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(root, "ignored-dir", "sub", "deep.txt"), []byte("deep ignored"))
	if err := os.MkdirAll(filepath.Join(root, "untracked-dir", "sub"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(root, "untracked-dir", "sub", "file.txt"), []byte("untracked nested"))
	testutil.WriteFile(t, filepath.Join(root, "literal[abc]\nname.md"), []byte("glob literal"))
	testutil.WriteFile(t, filepath.Join(root, "literala\nname.md"), []byte("lookalike"))
	testutil.WriteFile(t, filepath.Join(root, "unrelated.txt"), []byte("unrelated"))

	paths, _ := r.Paths()
	indexPath := filepath.Join(paths.GitDir, "index")
	before := testutil.ReadFile(t, indexPath)

	// Requesting a single modified tracked file excludes all other paths.
	changes, err := r.StatusPaths([]string{"content.txt", "content.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changes, []Change{{Path: "content.txt", Status: WorktreeModified}}) {
		t.Fatalf("scoped content.txt: %+v", changes)
	}

	// Requesting a glob-metacharacter filename matches only that literal file,
	// not its fnmatch lookalike.
	changes, err = r.StatusPaths([]string{"literal[abc]\nname.md"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changes, []Change{{Path: "literal[abc]\nname.md", Status: WorktreeNew}}) {
		t.Fatalf("literal pathspec: %+v", changes)
	}

	// Untracked file inside an untracked directory hierarchy.
	changes, err = r.StatusPaths([]string{"untracked-dir/sub/file.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changes, []Change{{Path: "untracked-dir/sub/file.txt", Status: WorktreeNew}}) {
		t.Fatalf("untracked nested file: %+v", changes)
	}

	// Ignored file and ignored file inside an ignored directory hierarchy.
	changes, err = r.StatusPaths([]string{"ignored-file.txt", "ignored-dir/sub/deep.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	got := make(map[string]Status, len(changes))
	for _, change := range changes {
		got[change.Path] = change.Status
	}
	want := map[string]Status{
		"ignored-file.txt":         Ignored,
		"ignored-dir/sub/deep.txt": Ignored,
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("ignored paths (includeIgnored=true): got %+v, want %+v", got, want)
	}

	// With includeIgnored=false, ignored files and ignored dirs are omitted.
	changes, err = r.StatusPaths([]string{"ignored-file.txt", "ignored-dir/sub/deep.txt"}, false)
	if err != nil || len(changes) != 0 {
		t.Fatalf("ignored paths (includeIgnored=false): %+v %v", changes, err)
	}

	// Directory prefix scope ("ignored-dir") recurses into ignored subdirs
	// when includeIgnored=true without touching unrelated paths.
	changes, err = r.StatusPaths([]string{"ignored-dir"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changes, []Change{{Path: "ignored-dir/sub/deep.txt", Status: Ignored}}) {
		t.Fatalf("ignored directory prefix: %+v", changes)
	}

	// Absent path returns no changes and no error.
	changes, err = r.StatusPaths([]string{"does/not/exist.md"}, true)
	if err != nil || len(changes) != 0 {
		t.Fatalf("absent path: %+v %v", changes, err)
	}

	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("read-only StatusPaths changed index bytes")
	}
}

func TestStatusPathsUnreadableDirectoriesAndFiles(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)

	// Unrelated unreadable directory (e.g. storage/) must not affect status
	// of a requested path outside it.
	unrelated := filepath.Join(root, "storage", "secret")
	if err := os.MkdirAll(unrelated, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(unrelated, "blob"), []byte("hidden"))
	if err := os.Chmod(unrelated, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(unrelated, 0700) })
	if _, err := os.ReadDir(unrelated); err == nil {
		t.Skip("host can read mode-000 directories; unreadable-directory behavior cannot be exercised")
	}

	if changes, err := r.StatusPaths([]string{"content.txt"}, true); err != nil || len(changes) != 0 {
		t.Fatalf("unrelated unreadable directory broke scoped status: %+v %v", changes, err)
	}

	// Unreadable parent directory of a requested path MUST fail.
	hidden := filepath.Join(root, "hidden")
	if err := os.Mkdir(hidden, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(hidden, "precious"), []byte("local"))
	if err := os.Chmod(hidden, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(hidden, 0700) })

	if changes, err := r.StatusPaths([]string{"hidden/precious"}, false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("unreadable parent directory omitted: %+v %v", changes, err)
	}
	if changes, err := r.StatusPaths([]string{"hidden"}, true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("unreadable requested directory omitted: %+v %v", changes, err)
	}

	// Ignored unreadable parent directory is skipped only when includeIgnored=false
	// and nothing under it is tracked.
	paths, _ := r.Paths()
	if err := os.MkdirAll(filepath.Join(paths.CommonDir, "info"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "exclude"), []byte("hidden/\n"))
	if changes, err := r.StatusPaths([]string{"hidden/precious"}, false); err != nil || len(changes) != 0 {
		t.Fatalf("ignored unreadable parent not excluded when includeIgnored=false: %+v %v", changes, err)
	}
	if changes, err := r.StatusPaths([]string{"hidden/precious"}, true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("ignored unreadable parent omitted when includeIgnored=true: %+v %v", changes, err)
	}

	// Mode-0444 parent directory (readable, not searchable/executable) MUST fail.
	noExec := filepath.Join(root, "noexec")
	if err := os.Mkdir(noExec, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(noExec, "file.txt"), []byte("data"))
	if err := os.Chmod(noExec, 0444); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(noExec, 0700) })
	if changes, err := r.StatusPaths([]string{"noexec/file.txt"}, true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("mode-0444 parent directory omitted: %+v %v", changes, err)
	}
	if err := os.Chmod(hidden, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(noExec, 0700); err != nil {
		t.Fatal(err)
	}

	// Tracked nested directory under an ignored ancestor still fails even when
	// includeIgnored=false.
	blob, err := r.WriteBlob([]byte("tracked"))
	if err != nil {
		t.Fatal(err)
	}
	contentEntry, err := r.Entry(first, "content.txt")
	if err != nil {
		t.Fatal(err)
	}
	leaf, err := r.WriteTree([]TreeEntry{{Name: "one.txt", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	mid, err := r.WriteTree([]TreeEntry{{Name: "sub", ID: leaf, Mode: 0040000}})
	if err != nil {
		t.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{
		{Name: "content.txt", ID: contentEntry.ID, Mode: 0100644},
		{Name: "deep", ID: mid, Mode: 0040000},
	})
	if err != nil {
		t.Fatal(err)
	}
	nested, err := r.WriteCommit(tree, []ID{first}, testSignature, testSignature, "nested\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", nested, first)
	if err := os.Remove(filepath.Join(root, "content.txt")); err != nil {
		t.Fatal(err)
	}
	checkoutInitial(t, r, nested)
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "exclude"), []byte("hidden/\ndeep/\n"))
	deepSub := filepath.Join(root, "deep", "sub")
	if err := os.Chmod(deepSub, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(deepSub, 0700) })
	if changes, err := r.StatusPaths([]string{"deep/sub/one.txt"}, false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("unreadable tracked nested directory omitted: %+v %v", changes, err)
	}
	if changes, err := r.StatusPaths([]string{"deep"}, false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("unreadable tracked directory prefix omitted: %+v %v", changes, err)
	}

	// Unreadable tracked regular file with same-size modified content is not
	// silently reported clean.
	contentPath := filepath.Join(root, "content.txt")
	testutil.WriteFile(t, contentPath, []byte("other"))
	if err := os.Chmod(contentPath, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(contentPath, 0600) })
	if _, err := os.ReadFile(contentPath); err == nil {
		t.Skip("host can read mode-000 files; unreadable-file behavior cannot be exercised")
	}
	changes, err := r.StatusPaths([]string{"content.txt"}, true)
	if err != nil {
		if !HasCode(err, Locked) {
			t.Fatalf("unexpected unreadable-file error: %v", err)
		}
		return
	}
	if len(changes) != 1 || changes[0].Path != "content.txt" || changes[0].Status&WorktreeUnreadable == 0 {
		t.Fatalf("unreadable file omitted from StatusPaths: %+v", changes)
	}
}

func TestStatusAndIndexFlagsScopedAndFresh(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	blob, err := r.WriteBlob([]byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}
	otherBlob, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{
		{Name: "assumed.txt", ID: blob, Mode: 0100644},
		{Name: "clean.txt", ID: blob, Mode: 0100644},
		{Name: "conflict.txt", ID: blob, Mode: 0100644},
		{Name: "skipped-absent.txt", ID: blob, Mode: 0100644},
		{Name: "skipped-staged.txt", ID: blob, Mode: 0100644},
		{Name: "unrelated-assumed.txt", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "seed\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", tip, ID{})
	checkoutInitial(t, r, tip)

	indexPath := sparseIndexFixture(t, r, []IndexEntry{
		{Path: "assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
		{Path: "clean.txt", ID: blob, Mode: 0100644},
		{Path: "conflict.txt", ID: blob, Mode: 0100644, Stage: 1},
		{Path: "conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
		{Path: "conflict.txt", ID: blob, Mode: 0100644, Stage: 3},
		{Path: "intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
		{Path: "partial-conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
		{Path: "skipped-absent.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
		{Path: "skipped-staged.txt", ID: otherBlob, Mode: 0100644, SkipWorktree: true},
		{Path: "unrelated-assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
	})
	if err := os.Remove(filepath.Join(root, "skipped-absent.txt")); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(root, "skipped-staged.txt")); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(root, "assumed.txt"), []byte("hidden local edit"))
	before := testutil.ReadFile(t, indexPath)

	// Clean path returns empty changes and empty flagged entries even though
	// unrelated paths have flags and conflicts.
	changes, flagged, err := r.StatusAndIndexFlags([]string{"clean.txt"}, true)
	if err != nil || len(changes) != 0 || len(flagged) != 0 {
		t.Fatalf("clean path: changes=%+v flagged=%+v err=%v", changes, flagged, err)
	}

	// AssumeValid hides worktree diff from Status, but flagged lookup catches it.
	changes, flagged, err = r.StatusAndIndexFlags([]string{"assumed.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(flagged) != 1 || flagged[0].Path != "assumed.txt" || !flagged[0].AssumeValid {
		t.Fatalf("assumed.txt flagged: %+v (changes=%+v)", flagged, changes)
	}

	// SkipWorktree absent: WorktreeDeleted is suppressed, staged delta remains
	// visible, and flagged lookup reports SkipWorktree for both.
	changes, flagged, err = r.StatusAndIndexFlags([]string{"skipped-absent.txt", "skipped-staged.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changes, []Change{{Path: "skipped-staged.txt", Status: IndexModified}}) {
		t.Fatalf("skip-worktree changes: %+v", changes)
	}
	if len(flagged) != 2 || !flagged[0].SkipWorktree || !flagged[1].SkipWorktree {
		t.Fatalf("skip-worktree flagged: %+v", flagged)
	}

	// IntentToAdd is detected.
	_, flagged, err = r.StatusAndIndexFlags([]string{"intent.txt"}, true)
	if err != nil || len(flagged) != 1 || flagged[0].Path != "intent.txt" || !flagged[0].IntentToAdd {
		t.Fatalf("intent.txt flagged: %+v %v", flagged, err)
	}

	// Full (stages 1,2,3) and partial (stage 2 only) conflicts are detected.
	changes, flagged, err = r.StatusAndIndexFlags([]string{"conflict.txt", "partial-conflict.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(flagged) != 4 ||
		flagged[0].Path != "conflict.txt" || flagged[0].Stage != 1 ||
		flagged[1].Path != "conflict.txt" || flagged[1].Stage != 2 ||
		flagged[2].Path != "conflict.txt" || flagged[2].Stage != 3 ||
		flagged[3].Path != "partial-conflict.txt" || flagged[3].Stage != 2 {
		t.Fatalf("conflict flagged: %+v (changes=%+v)", flagged, changes)
	}
	changeByPath := make(map[string]Status, len(changes))
	for _, change := range changes {
		changeByPath[change.Path] = change.Status
	}
	if changeByPath["conflict.txt"]&Conflicted == 0 || changeByPath["partial-conflict.txt"]&Conflicted == 0 {
		t.Fatalf("conflict status missing Conflicted: %+v", changeByPath)
	}

	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("read-only StatusAndIndexFlags changed index bytes")
	}

	// Atomically replacing the on-disk index while the handle stays open is
	// immediately visible to StatusAndIndexFlags.
	replacement := filepath.Join(filepath.Dir(indexPath), "replacement-index")
	testutil.WriteFile(t, replacement, before)
	if err := r.EditIndexFile(replacement, ID{}, []TreeEdit{{Path: "clean.txt", ID: otherBlob, Mode: 0100644}}); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, indexPath); err != nil {
		t.Fatal(err)
	}
	changes, flagged, err = r.StatusAndIndexFlags([]string{"clean.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(flagged) != 0 || !reflect.DeepEqual(changes, []Change{{Path: "clean.txt", Status: IndexModified | WorktreeModified}}) {
		t.Fatalf("stale StatusAndIndexFlags after index replacement: changes=%+v flagged=%+v", changes, flagged)
	}
}

func TestStatusAndIndexAuditSinglePassFreshAndReadOnly(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	blob, err := r.WriteBlob([]byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}
	otherBlob, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	subCommit := commit(t, r, "submod-target")
	tree, err := r.WriteTree([]TreeEntry{
		{Name: "assumed.txt", ID: blob, Mode: 0100644},
		{Name: "clean.txt", ID: blob, Mode: 0100644},
		{Name: "conflict.txt", ID: blob, Mode: 0100644},
		{Name: "skipped-absent.txt", ID: blob, Mode: 0100644},
		{Name: "skipped-staged.txt", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "seed\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", tip, ID{})
	checkoutInitial(t, r, tip)

	// Clean checkout returns empty changes and zero audit without touching index.
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	indexPath := filepath.Join(paths.GitDir, "index")
	cleanIndexBytes := testutil.ReadFile(t, indexPath)
	changes, audit, err := r.StatusAndIndexAudit(false)
	if err != nil || len(changes) != 0 || audit != (IndexAudit{}) {
		t.Fatalf("clean StatusAndIndexAudit: changes=%+v audit=%+v err=%v", changes, audit, err)
	}
	if !bytes.Equal(cleanIndexBytes, testutil.ReadFile(t, indexPath)) {
		t.Fatal("clean StatusAndIndexAudit changed index bytes")
	}

	// Populate every safety-relevant flag plus gitlink and ignored/untracked files.
	sparseIndexFixture(t, r, []IndexEntry{
		{Path: "assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
		{Path: "clean.txt", ID: blob, Mode: 0100644},
		{Path: "conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
		{Path: "intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
		{Path: "skipped-absent.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
		{Path: "skipped-staged.txt", ID: otherBlob, Mode: 0100644, SkipWorktree: true},
		{Path: "submod", ID: subCommit, Mode: 0160000},
	})
	if err := os.Remove(filepath.Join(root, "skipped-absent.txt")); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(root, "skipped-staged.txt")); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(paths.CommonDir, "info"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "exclude"), []byte("ignored.txt\n"))
	testutil.WriteFile(t, filepath.Join(root, "ignored.txt"), []byte("keep"))
	testutil.WriteFile(t, filepath.Join(root, "assumed.txt"), []byte("hidden local edit"))
	before := testutil.ReadFile(t, indexPath)

	wantAudit := IndexAudit{
		HasAssumeValid:  true,
		AssumeValidPath: "assumed.txt",
		HasSkipWorktree: true,
		HasGitlink:      true,
	}
	changesFalse, auditFalse, err := r.StatusAndIndexAudit(false)
	if err != nil {
		t.Fatal(err)
	}
	if auditFalse != wantAudit {
		t.Fatalf("StatusAndIndexAudit(false) audit = %+v, want %+v", auditFalse, wantAudit)
	}
	changeByPath := make(map[string]Status, len(changesFalse))
	for _, ch := range changesFalse {
		changeByPath[ch.Path] = ch.Status
	}
	if changeByPath["conflict.txt"]&Conflicted == 0 {
		t.Fatalf("StatusAndIndexAudit(false) missing Conflicted for conflict.txt: %+v", changesFalse)
	}
	if changeByPath["intent.txt"] == 0 {
		t.Fatalf("StatusAndIndexAudit(false) missing change for intent.txt: %+v", changesFalse)
	}
	statusFalse, err := r.Status(false)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changesFalse, statusFalse) {
		t.Fatalf("StatusAndIndexAudit(false) changes = %+v, Status(false) = %+v", changesFalse, statusFalse)
	}

	changesTrue, auditTrue, err := r.StatusAndIndexAudit(true)
	if err != nil {
		t.Fatal(err)
	}
	if auditTrue != wantAudit {
		t.Fatalf("StatusAndIndexAudit(true) audit = %+v, want %+v", auditTrue, wantAudit)
	}
	statusTrue, err := r.Status(true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changesTrue, statusTrue) {
		t.Fatalf("StatusAndIndexAudit(true) changes = %+v, Status(true) = %+v", changesTrue, statusTrue)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("StatusAndIndexAudit modified index bytes")
	}

	// Atomically replacing the on-disk index while the handle stays open is
	// immediately visible to StatusAndIndexAudit.
	replacement := filepath.Join(filepath.Dir(indexPath), "replacement-audit")
	testutil.WriteFile(t, replacement, cleanIndexBytes)
	if err := os.Rename(replacement, indexPath); err != nil {
		t.Fatal(err)
	}
	_, auditAfter, err := r.StatusAndIndexAudit(false)
	if err != nil {
		t.Fatal(err)
	}
	if auditAfter != (IndexAudit{}) {
		t.Fatalf("stale StatusAndIndexAudit after index replacement: %+v", auditAfter)
	}
}

func TestReadableDirectoriesTrackedSlabGrowthAndUnreadableNested(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	blob, err := r.WriteBlob([]byte("data"))
	if err != nil {
		t.Fatal(err)
	}

	// Build a tree with 42 unique tracked directories (exercising C hash table
	// growth past the 32-entry threshold for initial cap 64 and packed slab
	// realloc past 1024 bytes), multiple sibling files per directory (exercising
	// the last_dir fast path), shared ancestor chains, and root-level files.
	const groups = 14
	var rootEntries []TreeEntry
	rootEntries = append(rootEntries, TreeEntry{Name: "root-a.txt", ID: blob, Mode: 0100644})
	rootEntries = append(rootEntries, TreeEntry{Name: "root-b.txt", ID: blob, Mode: 0100644})
	for g := range groups {
		leaf, err := r.WriteTree([]TreeEntry{
			{Name: "one.txt", ID: blob, Mode: 0100644},
			{Name: "two.txt", ID: blob, Mode: 0100644},
		})
		if err != nil {
			t.Fatal(err)
		}
		mid, err := r.WriteTree([]TreeEntry{
			{Name: fmt.Sprintf("subdir-a-%02d", g), ID: leaf, Mode: 0040000},
			{Name: fmt.Sprintf("subdir-b-%02d", g), ID: leaf, Mode: 0040000},
		})
		if err != nil {
			t.Fatal(err)
		}
		rootEntries = append(rootEntries, TreeEntry{
			Name: fmt.Sprintf("tracked-directory-prefix-%02d", g),
			ID:   mid,
			Mode: 0040000,
		})
	}
	tree, err := r.WriteTree(rootEntries)
	if err != nil {
		t.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "wide tree\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", tip, ID{})
	checkoutInitial(t, r, tip)

	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(paths.CommonDir, "info"), 0700); err != nil {
		t.Fatal(err)
	}
	// Ignore all tracked subtrees and an untracked hidden directory.
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "exclude"), []byte("tracked-directory-prefix-*/\nuntracked-hidden/\n"))

	// Unreadable untracked ignored directory is skipped when includeIgnored=false,
	// but caught when includeIgnored=true.
	untrackedHidden := filepath.Join(root, "untracked-hidden")
	if err := os.Mkdir(untrackedHidden, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(untrackedHidden, "secret"), []byte("keep"))
	if err := os.Chmod(untrackedHidden, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(untrackedHidden, 0700) })
	if _, err := os.ReadDir(untrackedHidden); err == nil {
		t.Skip("host can read mode-000 directories; unreadable-directory behavior cannot be exercised")
	}
	if changes, audit, err := r.StatusAndIndexAudit(false); err != nil || len(changes) != 0 || audit != (IndexAudit{}) {
		t.Fatalf("StatusAndIndexAudit(false) with untracked ignored hidden dir: changes=%+v audit=%+v err=%v", changes, audit, err)
	}
	if _, _, err := r.StatusAndIndexAudit(true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("StatusAndIndexAudit(true) did not reject unreadable ignored dir: %v", err)
	}

	// Unreadable tracked directory near the end of the grown hash table/slab
	// must still be inspected even though its ancestor matches an ignore rule.
	trackedLeaf := filepath.Join(root, fmt.Sprintf("tracked-directory-prefix-%02d", groups-1), fmt.Sprintf("subdir-b-%02d", groups-1))
	if err := os.Chmod(trackedLeaf, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(trackedLeaf, 0700) })
	if _, err := r.Status(false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("Status(false) missed unreadable tracked dir after slab growth: %v", err)
	}
	if _, _, err := r.StatusAndIndexAudit(false); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("StatusAndIndexAudit(false) missed unreadable tracked dir after slab growth: %v", err)
	}
}

func TestCompactStatusScanPathsAndMatcher(t *testing.T) {
	t.Parallel()
	// At or below threshold: keep literal pathspecs unchanged without Go filter.
	small := make([]string, statusPathsLiteralThreshold)
	for i := range small {
		small[i] = fmt.Sprintf("root-%03d.md", i)
	}
	scan, useGlob, filter := compactStatusScanPaths(small, nil)
	if useGlob || filter || !reflect.DeepEqual(scan, small) {
		t.Fatalf("below/at threshold: scan=%d useGlob=%v filter=%v", len(scan), useGlob, filter)
	}

	// Level 1: many subdirectory paths plus a few root paths collapse to parent
	// directories with nested prefixes pruned.
	level1 := []string{"root-a.md", "root-b.md", "archive"}
	for i := range statusPathsLiteralThreshold + 10 {
		level1 = append(level1, fmt.Sprintf("archive/0/TASK-%03d.md", i))
		level1 = append(level1, fmt.Sprintf("other/sub/file-%03d.md", i))
	}
	scan, useGlob, filter = compactStatusScanPaths(level1, nil)
	wantLevel1 := []string{"root-a.md", "root-b.md", "archive", "other/sub"}
	if useGlob || !filter || !reflect.DeepEqual(scan, wantLevel1) {
		t.Fatalf("Level 1 compaction: scan=%v useGlob=%v filter=%v, want %v", scan, useGlob, filter, wantLevel1)
	}

	// Level 2: > threshold distinct subdirectories under one top-level dir
	// collapse to the top-level directory, still excluding sibling dirs like storage/.
	level2 := []string{"root-a.md"}
	for i := range statusPathsLiteralThreshold + 10 {
		level2 = append(level2, fmt.Sprintf("archive/%d/TASK-%d.md", i*1000, i+1))
	}
	scan, useGlob, filter = compactStatusScanPaths(level2, nil)
	wantLevel2 := []string{"root-a.md", "archive"}
	if useGlob || !filter || !reflect.DeepEqual(scan, wantLevel2) {
		t.Fatalf("Level 2 compaction: scan=%v useGlob=%v filter=%v, want %v", scan, useGlob, filter, wantLevel2)
	}

	// Level 3 without unrequested top-level directories falls back to unscoped scan.
	level3 := make([]string, statusPathsLiteralThreshold+1)
	for i := range level3 {
		level3[i] = fmt.Sprintf("TASK-%03d.md", i+1)
	}
	scan, useGlob, filter = compactStatusScanPaths(level3, map[string]struct{}{".git": {}})
	if useGlob || !filter || scan != nil {
		t.Fatalf("Level 3 without excluded dirs: scan=%v useGlob=%v filter=%v, want nil, false, true", scan, useGlob, filter)
	}

	// Level 3 with unrequested top-level directories (storage/, archive/) groups
	// root files into compact glob prefixes that exclude those directories.
	rootDirs := map[string]struct{}{".git": {}, "storage": {}, "archive": {}}
	scan, useGlob, filter = compactStatusScanPaths(level3, rootDirs)
	wantLevel3 := []string{"T*"}
	if !useGlob || !filter || !reflect.DeepEqual(scan, wantLevel3) {
		t.Fatalf("Level 3 excluding storage/archive: scan=%v useGlob=%v filter=%v, want %v", scan, useGlob, filter, wantLevel3)
	}

	// Colliding prefix (STORE-* vs storage/) refines until collision clears,
	// while exact prefixes ("s", "st") are emitted without wildcards.
	colliding := make([]string, 0, statusPathsLiteralThreshold+5)
	colliding = append(colliding, "s", "st", "storage-notes.md", "archive/0/TASK-1.md")
	for i := range statusPathsLiteralThreshold + 1 {
		colliding = append(colliding, fmt.Sprintf("STORE-%03d.md", i+1))
	}
	scan, useGlob, filter = compactStatusScanPaths(colliding, rootDirs)
	wantColliding := []string{"archive/0", "s", "st", "storage-*", "STORE*"}
	if !useGlob || !filter || !reflect.DeepEqual(scan, wantColliding) {
		t.Fatalf("Level 3 colliding prefixes: scan=%v useGlob=%v filter=%v, want %v", scan, useGlob, filter, wantColliding)
	}

	// Exact and directory-prefix literal matching must not match sibling prefixes.
	exact := map[string]struct{}{
		"content.txt":           {},
		"ignored-dir":           {},
		"literal[abc]\nname.md": {},
		"archive/0/TASK-1.md":   {},
	}
	for _, tc := range []struct {
		path string
		want bool
	}{
		{"content.txt", true},
		{"content.txt.bak", false},
		{"ignored-dir", true},
		{"ignored-dir/", true},
		{"ignored-dir/sub/deep.txt", true},
		{"ignored-dir2/file.txt", false},
		{"literal[abc]\nname.md", true},
		{"literala\nname.md", false},
		{"archive/0/TASK-1.md", true},
		{"archive/0/TASK-2.md", false},
		{"storage/EXAMPLE-1/blob.txt", false},
	} {
		if got := matchesLiteralPaths(tc.path, exact); got != tc.want {
			t.Fatalf("matchesLiteralPaths(%q) = %v, want %v", tc.path, got, tc.want)
		}
	}
}

func TestStatusPathsAndFlaggedIndexSinglePassFreshAndReadOnly(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	blob, err := r.WriteBlob([]byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}
	otherBlob, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := r.WriteTree([]TreeEntry{
		{Name: "assumed.txt", ID: blob, Mode: 0100644},
		{Name: "clean.txt", ID: blob, Mode: 0100644},
		{Name: "dirty.txt", ID: blob, Mode: 0100644},
		{Name: "skipped.txt", ID: blob, Mode: 0100644},
		{Name: "unrelated-dirty.txt", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "seed\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", tip, ID{})
	checkoutInitial(t, r, tip)

	indexPath := sparseIndexFixture(t, r, []IndexEntry{
		{Path: "assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
		{Path: "clean.txt", ID: blob, Mode: 0100644},
		{Path: "conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
		{Path: "dirty.txt", ID: blob, Mode: 0100644},
		{Path: "intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
		{Path: "skipped.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
		{Path: "unrelated-dirty.txt", ID: blob, Mode: 0100644},
	})
	testutil.WriteFile(t, filepath.Join(root, "dirty.txt"), []byte("modified"))
	testutil.WriteFile(t, filepath.Join(root, "unrelated-dirty.txt"), []byte("unrelated"))
	if err := os.Remove(filepath.Join(root, "skipped.txt")); err != nil {
		t.Fatal(err)
	}
	before := testutil.ReadFile(t, indexPath)

	// Invalid paths are rejected before native calls.
	for _, bad := range []string{"", "/abs", "../escape", ".git/config", "a//b", "nul\x00byte"} {
		if _, _, err := r.StatusPathsAndFlaggedIndex([]string{bad}, true); err == nil {
			t.Fatalf("StatusPathsAndFlaggedIndex accepted unsafe path %q", bad)
		}
	}

	wantFlagged := []IndexEntry{
		{Path: "assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
		{Path: "conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
		{Path: "intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
		{Path: "skipped.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
	}

	// Empty path slice skips status/directory scanning while still returning
	// all flagged index entries across the repository.
	changes, flagged, err := r.StatusPathsAndFlaggedIndex(nil, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(changes) != 0 {
		t.Fatalf("empty paths returned status changes: %+v", changes)
	}
	if !reflect.DeepEqual(flagged, wantFlagged) {
		t.Fatalf("empty paths flagged = %+v, want %+v", flagged, wantFlagged)
	}

	// Scoped paths return only scoped status changes AND full-index flagged entries.
	changes, flagged, err = r.StatusPathsAndFlaggedIndex([]string{"dirty.txt", "clean.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(changes, []Change{{Path: "dirty.txt", Status: WorktreeModified}}) {
		t.Fatalf("scoped changes = %+v", changes)
	}
	if !reflect.DeepEqual(flagged, wantFlagged) {
		t.Fatalf("scoped flagged = %+v, want %+v", flagged, wantFlagged)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("read-only StatusPathsAndFlaggedIndex changed index bytes")
	}

	// Atomic replacement of .git/index is immediately visible.
	replacement := filepath.Join(filepath.Dir(indexPath), "replacement-flagged")
	if err := r.EditIndexFile(replacement, tip, []TreeEdit{{Path: "clean.txt", ID: otherBlob, Mode: 0100644}}); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, indexPath); err != nil {
		t.Fatal(err)
	}
	changes, flagged, err = r.StatusPathsAndFlaggedIndex([]string{"clean.txt"}, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(flagged) != 0 || !reflect.DeepEqual(changes, []Change{{Path: "clean.txt", Status: IndexModified | WorktreeModified}}) {
		t.Fatalf("stale StatusPathsAndFlaggedIndex after index replacement: changes=%+v flagged=%+v", changes, flagged)
	}
}

func TestStatusPathsWideFallbackParityAndStorageExclusion(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	blob, err := r.WriteBlob([]byte("clean\n"))
	if err != nil {
		t.Fatal(err)
	}

	// Build a repository with > statusPathsLiteralThreshold root files,
	// > statusPathsLiteralThreshold files in archive/0, another archive bucket
	// archive/1000, and tracked + untracked files under storage/.
	const wideCount = statusPathsLiteralThreshold + 16
	rootFiles := make([]string, 0, wideCount)
	archive0Files := make([]string, 0, wideCount)
	var rootEntries []TreeEntry
	var archive0Entries []TreeEntry
	for i := range wideCount {
		rName := fmt.Sprintf("TASK-%03d.md", i+1)
		rootFiles = append(rootFiles, rName)
		rootEntries = append(rootEntries, TreeEntry{Name: rName, ID: blob, Mode: 0100644})

		aName := fmt.Sprintf("TASK-%03d.md", i+1000)
		archive0Files = append(archive0Files, "archive/0/"+aName)
		archive0Entries = append(archive0Entries, TreeEntry{Name: aName, ID: blob, Mode: 0100644})
	}
	archive0Tree, err := r.WriteTree(archive0Entries)
	if err != nil {
		t.Fatal(err)
	}
	archive1000Tree, err := r.WriteTree([]TreeEntry{{Name: "TASK-2000.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	archiveTree, err := r.WriteTree([]TreeEntry{
		{Name: "0", ID: archive0Tree, Mode: 0040000},
		{Name: "1000", ID: archive1000Tree, Mode: 0040000},
	})
	if err != nil {
		t.Fatal(err)
	}
	storageTrackedTree, err := r.WriteTree([]TreeEntry{{Name: "artifact.bin", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	storageReadableTree, err := r.WriteTree([]TreeEntry{{Name: "secret.bin", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	storageTree, err := r.WriteTree([]TreeEntry{
		{Name: "readable", ID: storageReadableTree, Mode: 0040000},
		{Name: "tracked", ID: storageTrackedTree, Mode: 0040000},
	})
	if err != nil {
		t.Fatal(err)
	}
	rootEntries = append(rootEntries,
		TreeEntry{Name: "archive", ID: archiveTree, Mode: 0040000},
		TreeEntry{Name: "storage", ID: storageTree, Mode: 0040000},
	)
	tree, err := r.WriteTree(rootEntries)
	if err != nil {
		t.Fatal(err)
	}
	tip, err := r.WriteCommit(tree, nil, testSignature, testSignature, "wide store\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", tip, ID{})
	checkoutInitial(t, r, tip)

	// Introduce dirty, untracked, ignored, and glob-metacharacter files, plus
	// unrelated dirty files in storage/ and archive/1000/.
	testutil.WriteFile(t, filepath.Join(root, ".gitignore"), []byte("ignored-root.md\narchive/0/ignored-arch.md\n"))
	testutil.WriteFile(t, filepath.Join(root, "TASK-005.md"), []byte("modified root\n"))
	testutil.WriteFile(t, filepath.Join(root, "untracked-root.md"), []byte("new root\n"))
	testutil.WriteFile(t, filepath.Join(root, "ignored-root.md"), []byte("ignored root\n"))
	testutil.WriteFile(t, filepath.Join(root, "literal[abc]\nname.md"), []byte("glob literal\n"))
	testutil.WriteFile(t, filepath.Join(root, "literala\nname.md"), []byte("glob lookalike\n"))
	testutil.WriteFile(t, filepath.Join(root, "[lead].md"), []byte("leading bracket\n"))
	testutil.WriteFile(t, filepath.Join(root, "archive", "0", "TASK-1005.md"), []byte("modified arch\n"))
	testutil.WriteFile(t, filepath.Join(root, "archive", "0", "untracked-arch.md"), []byte("new arch\n"))
	testutil.WriteFile(t, filepath.Join(root, "archive", "0", "ignored-arch.md"), []byte("ignored arch\n"))
	testutil.WriteFile(t, filepath.Join(root, "archive", "1000", "TASK-2000.md"), []byte("unrelated arch\n"))
	testutil.WriteFile(t, filepath.Join(root, "storage", "tracked", "artifact.bin"), []byte("dirty storage\n"))
	storageSecretFile := filepath.Join(root, "storage", "readable", "secret.bin")
	testutil.WriteFile(t, storageSecretFile, []byte("other\n"))
	if err := os.Chmod(storageSecretFile, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(storageSecretFile, 0600) })

	// Make both an untracked storage/ subdirectory AND a tracked storage/
	// subdirectory unreadable, plus an unrelated archive/1000 bucket unreadable.
	storageUntrackedHidden := filepath.Join(root, "storage", "untracked-hidden")
	if err := os.MkdirAll(storageUntrackedHidden, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(storageUntrackedHidden, "secret.txt"), []byte("hidden\n"))
	storageTrackedDir := filepath.Join(root, "storage", "tracked")
	archive1000Dir := filepath.Join(root, "archive", "1000")
	for _, dir := range []string{storageUntrackedHidden, storageTrackedDir, archive1000Dir} {
		if err := os.Chmod(dir, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.Chmod(dir, 0700) })
	}
	if _, err := os.ReadDir(storageUntrackedHidden); err == nil {
		t.Skip("host can read mode-000 directories; unreadable-directory behavior cannot be exercised")
	}

	toMap := func(changes []Change) map[string]Status {
		m := make(map[string]Status, len(changes))
		for _, c := range changes {
			m[c.Path] = c.Status
		}
		return m
	}

	// Level 1 wide fallback (many paths under archive/0 + a few root paths):
	// skips unreadable storage/ and archive/1000/, matches exact paths only.
	level1Paths := append([]string{"TASK-005.md", "literal[abc]\nname.md", "archive/0/untracked-arch.md", "archive/0/ignored-arch.md"}, archive0Files...)
	changes, err := r.StatusPaths(level1Paths, true)
	if err != nil {
		t.Fatalf("Level 1 wide StatusPaths(true): %v", err)
	}
	wantLevel1True := map[string]Status{
		"TASK-005.md":                 WorktreeModified,
		"literal[abc]\nname.md":       WorktreeNew,
		"archive/0/TASK-1005.md":      WorktreeModified,
		"archive/0/untracked-arch.md": WorktreeNew,
		"archive/0/ignored-arch.md":   Ignored,
	}
	if got := toMap(changes); !reflect.DeepEqual(got, wantLevel1True) {
		t.Fatalf("Level 1 wide StatusPaths(true) = %+v, want %+v", got, wantLevel1True)
	}
	changes, err = r.StatusPaths(level1Paths, false)
	if err != nil {
		t.Fatalf("Level 1 wide StatusPaths(false): %v", err)
	}
	delete(wantLevel1True, "archive/0/ignored-arch.md")
	if got := toMap(changes); !reflect.DeepEqual(got, wantLevel1True) {
		t.Fatalf("Level 1 wide StatusPaths(false) = %+v, want %+v", got, wantLevel1True)
	}

	// Level 3 wide fallback (> threshold root files): skips unreadable storage/
	// (tracked dir, untracked dir, and mode-000 tracked file) and unreadable
	// archive/1000, matches only requested literal paths.
	level3Paths := append([]string{"untracked-root.md", "ignored-root.md", "literal[abc]\nname.md", "[lead].md"}, rootFiles...)
	changes, err = r.StatusPaths(level3Paths, true)
	if err != nil {
		t.Fatalf("Level 3 wide StatusPaths(true): %v", err)
	}
	wantLevel3True := map[string]Status{
		"TASK-005.md":           WorktreeModified,
		"untracked-root.md":     WorktreeNew,
		"ignored-root.md":       Ignored,
		"literal[abc]\nname.md": WorktreeNew,
		"[lead].md":             WorktreeNew,
	}
	if got := toMap(changes); !reflect.DeepEqual(got, wantLevel3True) {
		t.Fatalf("Level 3 wide StatusPaths(true) = %+v, want %+v", got, wantLevel3True)
	}
	changes, flagged, err := r.StatusPathsAndFlaggedIndex(level3Paths, true)
	if err != nil {
		t.Fatalf("Level 3 wide StatusPathsAndFlaggedIndex: %v", err)
	}
	if len(flagged) != 0 {
		t.Fatalf("expected no flagged entries, got %+v", flagged)
	}
	if got := toMap(changes); !reflect.DeepEqual(got, wantLevel3True) {
		t.Fatalf("Level 3 wide StatusPathsAndFlaggedIndex = %+v, want %+v", got, wantLevel3True)
	}
	changes, flagged, err = r.StatusAndIndexFlags(level3Paths, false)
	if err != nil {
		t.Fatalf("Level 3 wide StatusAndIndexFlags(false): %v", err)
	}
	delete(wantLevel3True, "ignored-root.md")
	if len(flagged) != 0 || !reflect.DeepEqual(toMap(changes), wantLevel3True) {
		t.Fatalf("Level 3 wide StatusAndIndexFlags(false) = %+v, flagged=%+v, want %+v", changes, flagged, wantLevel3True)
	}

	// Requesting "archive" alongside > threshold root files MUST still fail
	// because archive/1000 is unreadable.
	withArchive := append(append([]string(nil), level3Paths...), "archive")
	if _, err := r.StatusPaths(withArchive, true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("Level 3 wide StatusPaths with unreadable archive/1000: got %v, want permission error", err)
	}

	// Restore archive/1000 and verify empty + non-empty mode-0444 directories
	// inside visitSubtree (merged readDirectoryChecked) still fail with permission error.
	if err := os.Chmod(archive1000Dir, 0700); err != nil {
		t.Fatal(err)
	}
	emptyNoExec := filepath.Join(root, "archive", "empty-noexec")
	if err := os.Mkdir(emptyNoExec, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(emptyNoExec, 0444); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(emptyNoExec, 0700) })
	if _, err := r.StatusPaths([]string{"archive"}, true); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("visitSubtree missed empty mode-0444 directory: %v", err)
	}
	if err := os.Chmod(emptyNoExec, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(emptyNoExec); err != nil {
		t.Fatal(err)
	}

	// With archive/1000 readable, requesting root files + "archive" succeeds
	// even while storage/ (both tracked and untracked) remains unreadable.
	changes, err = r.StatusPaths(withArchive, true)
	if err != nil {
		t.Fatalf("Level 3 wide StatusPaths with readable archive and unreadable storage: %v", err)
	}
	gotWithArchive := toMap(changes)
	if gotWithArchive["archive/1000/TASK-2000.md"] != WorktreeModified || gotWithArchive["TASK-005.md"] != WorktreeModified {
		t.Fatalf("missing expected changes in wide root+archive scan: %+v", gotWithArchive)
	}
	for path := range gotWithArchive {
		if strings.HasPrefix(path, "storage/") {
			t.Fatalf("storage/ path leaked into wide StatusPaths: %+v", gotWithArchive)
		}
	}
}

func TestReadableDirectoriesAndHelpersRejectFIFOAndSymlinks(t *testing.T) {
	t.Parallel()
	tmp := t.TempDir()

	realDir := filepath.Join(tmp, "real")
	if err := os.Mkdir(realDir, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(realDir, "item.txt"), []byte("ok\n"))
	regular := filepath.Join(tmp, "regular.txt")
	testutil.WriteFile(t, regular, []byte("file\n"))
	fifo := filepath.Join(tmp, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	linkDir := filepath.Join(tmp, "link-dir")
	if err := os.Symlink(realDir, linkDir); err != nil {
		t.Fatal(err)
	}
	linkFIFO := filepath.Join(tmp, "link-fifo")
	if err := os.Symlink(fifo, linkFIFO); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(tmp, "dangling")
	if err := os.Symlink(filepath.Join(tmp, "absent"), dangling); err != nil {
		t.Fatal(err)
	}

	// Child directory mode (noFollow=true) accepts real directories and rejects
	// symlinks (even with a trailing slash), dangling links, FIFOs, and files
	// without blocking.
	if err := checkDirectoryReadable(realDir, true); err != nil {
		t.Fatalf("checkDirectoryReadable(realDir, true) = %v", err)
	}
	if entries, err := readDirectoryChecked(realDir, true); err != nil || len(entries) != 1 {
		t.Fatalf("readDirectoryChecked(realDir, true) = (%v, %v)", entries, err)
	}
	for _, tc := range []struct {
		name string
		path string
	}{
		{"regular", regular},
		{"fifo", fifo},
		{"link-dir", linkDir},
		{"link-dir-slash", linkDir + string(filepath.Separator)},
		{"link-fifo", linkFIFO},
		{"dangling", dangling},
	} {
		if err := checkDirectoryReadable(tc.path, true); err == nil {
			t.Fatalf("checkDirectoryReadable(%s, true) succeeded, want error", tc.name)
		}
		if entries, err := readDirectoryChecked(tc.path, true); err == nil {
			t.Fatalf("readDirectoryChecked(%s, true) = %v, want error", tc.name, entries)
		}
		if entries, err := readDirectoryEntries(tc.path, true); err == nil {
			t.Fatalf("readDirectoryEntries(%s, true) = %v, want error", tc.name, entries)
		}
	}

	// Top-level root mode (noFollow=false) preserves symlinked roots while still
	// rejecting FIFOs, symlinked FIFOs, regular files, and dangling links without
	// blocking.
	if err := checkDirectoryReadable(linkDir, false); err != nil {
		t.Fatalf("checkDirectoryReadable(linkDir, false) = %v", err)
	}
	if entries, err := readDirectoryChecked(linkDir, false); err != nil || len(entries) != 1 {
		t.Fatalf("readDirectoryChecked(linkDir, false) = (%v, %v)", entries, err)
	}
	for _, tc := range []struct {
		name string
		path string
	}{
		{"regular", regular},
		{"fifo", fifo},
		{"link-fifo", linkFIFO},
		{"dangling", dangling},
	} {
		if err := checkDirectoryReadable(tc.path, false); err == nil {
			t.Fatalf("checkDirectoryReadable(%s, false) succeeded, want error", tc.name)
		}
		if entries, err := readDirectoryChecked(tc.path, false); err == nil {
			t.Fatalf("readDirectoryChecked(%s, false) = %v, want error", tc.name, entries)
		}
	}

	// End-to-end worktree status must not block on FIFOs or traverse symlinks
	// pointing outside the worktree (including unreadable external directories).
	r, root := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)

	outside := filepath.Join(t.TempDir(), "outside-unreadable")
	if err := os.Mkdir(outside, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(outside, "secret.txt"), []byte("secret\n"))
	if err := os.Chmod(outside, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(outside, 0700) })

	worktreeFIFO := filepath.Join(root, "worktree.fifo")
	if err := syscall.Mkfifo(worktreeFIFO, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(root, "outside-link")); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(worktreeFIFO, filepath.Join(root, "fifo-link")); err != nil {
		t.Fatal(err)
	}

	if _, err := r.Status(true); err != nil {
		t.Fatalf("Status(true) with worktree FIFO and symlinked outside dir: %v", err)
	}
	if _, err := r.StatusPaths([]string{"worktree.fifo", "outside-link", "outside-link/secret.txt", "fifo-link"}, true); err != nil {
		t.Fatalf("StatusPaths(true) with worktree FIFO and symlinked outside dir: %v", err)
	}

	// Opening the repository through a symlinked worktree root remains supported.
	symlinkRoot := filepath.Join(t.TempDir(), "symlinked-repo")
	if err := os.Symlink(root, symlinkRoot); err != nil {
		t.Fatal(err)
	}
	linked, err := Open(symlinkRoot)
	if err != nil {
		t.Fatalf("Open(symlinkRoot): %v", err)
	}
	defer linked.Close()
	if _, err := linked.Status(false); err != nil {
		t.Fatalf("linked.Status(false): %v", err)
	}
	if _, err := linked.StatusPaths([]string{"content.txt"}, false); err != nil {
		t.Fatalf("linked.StatusPaths(false): %v", err)
	}
}
