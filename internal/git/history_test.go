package git

import (
	"bytes"
	"compress/zlib"
	"crypto/sha1"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
	"unsafe"

	"github.com/wincent/tasks/internal/testutil"
)

func writeLooseObject(t *testing.T, commonDir, kind string, body []byte) ID {
	t.Helper()
	header := fmt.Sprintf("%s %d\x00", kind, len(body))
	raw := make([]byte, 0, len(header)+len(body))
	raw = append(raw, header...)
	raw = append(raw, body...)
	id := ID(sha1.Sum(raw))
	hexID := id.String()
	objectPath := filepath.Join(commonDir, "objects", hexID[:2], hexID[2:])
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
	if err := os.WriteFile(objectPath, compressed.Bytes(), 0600); err != nil {
		t.Fatal(err)
	}
	return id
}

func rawTreeEntry(mode, name string, id ID) []byte {
	out := make([]byte, 0, len(mode)+1+len(name)+1+len(id))
	out = append(out, mode...)
	out = append(out, ' ')
	out = append(out, name...)
	out = append(out, 0)
	out = append(out, id[:]...)
	return out
}

func assertTreeChangesParity(t *testing.T, r *Repository, before, after ID, limit int) ([]TreeChange, bool) {
	t.Helper()
	got, gotComplete, gotErr := r.TreeChanges(before, after, limit)
	want, wantComplete, wantErr := r.treeChanges(before, after, limit, true)
	if (gotErr != nil) != (wantErr != nil) {
		t.Fatalf("TreeChanges(%s, %s, %d) err=%v, lookup err=%v", before, after, limit, gotErr, wantErr)
	}
	if gotErr != nil {
		var gotNative, wantNative *Error
		if reflect.TypeOf(gotErr) == reflect.TypeOf(wantErr) {
			if e1, ok := gotErr.(*Error); ok {
				gotNative = e1
			}
			if e2, ok := wantErr.(*Error); ok {
				wantNative = e2
			}
			if gotNative != nil && wantNative != nil && gotNative.Code != wantNative.Code {
				t.Fatalf("TreeChanges(%s, %s, %d) code=%d, lookup code=%d", before, after, limit, gotNative.Code, wantNative.Code)
			}
		}
		return nil, false
	}
	if gotComplete != wantComplete {
		t.Fatalf("TreeChanges(%s, %s, %d) complete=%v, lookup complete=%v", before, after, limit, gotComplete, wantComplete)
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("TreeChanges(%s, %s, %d) mismatch:\ngot:  %+v\nwant: %+v", before, after, limit, got, want)
	}
	return got, gotComplete
}

func TestTreeChangesParity(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, true)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}

	b1, err := r.WriteBlob([]byte("version-1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("version-2"))
	if err != nil {
		t.Fatal(err)
	}
	emptyTree, err := r.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	subTree1, err := r.WriteTree([]TreeEntry{{Name: "child.md", ID: b1, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	subTree2, err := r.WriteTree([]TreeEntry{{Name: "child.md", ID: b2, Mode: 0100644}})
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

	// Build a wide base tree (>100 entries) so 64-bit common prefix/suffix
	// skipping spans many uint64 words.
	const wideCount = 120
	baseEntries := make([]TreeEntry, wideCount)
	for i := range baseEntries {
		baseEntries[i] = TreeEntry{
			Name: fmt.Sprintf("EXAMPLE-%04d Record.md", i+1),
			ID:   b1,
			Mode: 0100644,
		}
	}
	baseTree := writeTree(baseEntries...)

	// Head, middle, and tail single-entry edits.
	editAt := func(idx int, mut func(*TreeEntry)) ID {
		entries := slices.Clone(baseEntries)
		mut(&entries[idx])
		return writeTree(entries...)
	}
	removeAt := func(idx int) ID {
		entries := append(slices.Clone(baseEntries[:idx]), baseEntries[idx+1:]...)
		return writeTree(entries...)
	}
	addEntry := func(entry TreeEntry) ID {
		entries := append(slices.Clone(baseEntries), entry)
		return writeTree(entries...)
	}

	headMod := editAt(0, func(e *TreeEntry) { e.ID = b2 })
	midMod := editAt(wideCount/2, func(e *TreeEntry) { e.ID = b2 })
	tailMod := editAt(wideCount-1, func(e *TreeEntry) { e.ID = b2 })

	headMode := editAt(0, func(e *TreeEntry) { e.Mode = 0100755 })
	midMode := editAt(wideCount/2, func(e *TreeEntry) { e.Mode = 0120000 })
	tailMode := editAt(wideCount-1, func(e *TreeEntry) { e.Mode = 0100755 })

	headDel := removeAt(0)
	midDel := removeAt(wideCount / 2)
	tailDel := removeAt(wideCount - 1)

	headAdd := addEntry(TreeEntry{Name: "000-head.md", ID: b2, Mode: 0100644})
	midAdd := addEntry(TreeEntry{Name: fmt.Sprintf("EXAMPLE-%04d-extra.md", wideCount/2), ID: b2, Mode: 0100644})
	tailAdd := addEntry(TreeEntry{Name: "zzz-tail.md", ID: b2, Mode: 0100644})
	utf8Add := addEntry(TreeEntry{Name: "EXAMPLE-0060 café.md", ID: b2, Mode: 0100644})

	// Multi-window changes touching head, middle, and tail simultaneously.
	multiEntries := slices.Clone(baseEntries)
	multiEntries[0].ID = b2
	multiEntries[wideCount/2].Mode = 0100755
	multiEntries[wideCount-1].ID = b2
	multiEntries = append(multiEntries,
		TreeEntry{Name: "000-added.md", ID: b1, Mode: 0100644},
		TreeEntry{Name: "zzz-added.md", ID: b2, Mode: 0100644},
	)
	multiTree := writeTree(multiEntries...)

	// Git sort-order boundary cases: blob "foo" vs "foo-bar" vs tree "foo" vs "foo0".
	sortBlobTree := writeTree(
		TreeEntry{Name: "foo", ID: b1, Mode: 0100644},
		TreeEntry{Name: "foo-bar", ID: b1, Mode: 0100644},
		TreeEntry{Name: "foo0", ID: b1, Mode: 0100644},
	)
	sortDirTree := writeTree(
		TreeEntry{Name: "foo", ID: subTree1, Mode: 0040000},
		TreeEntry{Name: "foo-bar", ID: b1, Mode: 0100644},
		TreeEntry{Name: "foo0", ID: b1, Mode: 0100644},
	)
	sortDirTreeMod := writeTree(
		TreeEntry{Name: "foo", ID: subTree2, Mode: 0040000},
		TreeEntry{Name: "foo-bar", ID: b1, Mode: 0100644},
		TreeEntry{Name: "foo0", ID: b1, Mode: 0100644},
	)

	// Non-canonical raw tree modes: leading-zero 040000, directory 40755, file 100664.
	canonicalDir := writeLooseObject(t, paths.CommonDir, "tree", append(
		rawTreeEntry("40000", "dir", subTree1),
		rawTreeEntry("100644", "file.md", b1)...,
	))
	leadingZeroDir := writeLooseObject(t, paths.CommonDir, "tree", append(
		rawTreeEntry("040000", "dir", subTree1),
		rawTreeEntry("100644", "file.md", b1)...,
	))
	permDir := writeLooseObject(t, paths.CommonDir, "tree", append(
		rawTreeEntry("40755", "dir", subTree1),
		rawTreeEntry("100664", "file.md", b1)...,
	))

	// Craft two OIDs that share their last 10 bytes so common-suffix extends
	// into the differing entry's OID bytes.
	var oidSharedA, oidSharedB ID
	for i := range oidSharedA {
		oidSharedA[i] = byte(i + 1)
		oidSharedB[i] = byte(i + 1)
	}
	oidSharedB[5] ^= 0xff
	sharedSuffixBefore := writeLooseObject(t, paths.CommonDir, "tree", bytes.Join([][]byte{
		rawTreeEntry("100644", "a.md", b1),
		rawTreeEntry("100644", "m.md", oidSharedA),
		rawTreeEntry("100644", "z.md", b1),
	}, nil))
	sharedSuffixAfter := writeLooseObject(t, paths.CommonDir, "tree", bytes.Join([][]byte{
		rawTreeEntry("100644", "a.md", b1),
		rawTreeEntry("100644", "m.md", oidSharedB),
		rawTreeEntry("100644", "z.md", b1),
	}, nil))

	cases := []struct {
		name         string
		before       ID
		after        ID
		limit        int
		wantCount    int
		wantComplete bool
	}{
		{"identical non-empty", baseTree, baseTree, 10, 0, true},
		{"identical absent", ID{}, ID{}, 10, 0, true},
		{"identical negative limit", baseTree, baseTree, -1, 0, true},
		{"absent vs empty limit 0", ID{}, emptyTree, 0, 0, true},
		{"empty vs absent limit 0", emptyTree, ID{}, 0, 0, true},
		{"absent vs non-empty", ID{}, sortBlobTree, 10, 3, true},
		{"non-empty vs absent", sortBlobTree, ID{}, 10, 3, true},
		{"absent vs non-empty cutoff", ID{}, sortBlobTree, 2, 0, false},
		{"non-empty vs absent cutoff", sortBlobTree, ID{}, 2, 0, false},
		{"head mod", baseTree, headMod, 10, 1, true},
		{"mid mod", baseTree, midMod, 10, 1, true},
		{"tail mod", baseTree, tailMod, 10, 1, true},
		{"head mode", baseTree, headMode, 10, 1, true},
		{"mid mode", baseTree, midMode, 10, 1, true},
		{"tail mode", baseTree, tailMode, 10, 1, true},
		{"head del", baseTree, headDel, 10, 1, true},
		{"mid del", baseTree, midDel, 10, 1, true},
		{"tail del", baseTree, tailDel, 10, 1, true},
		{"head add", baseTree, headAdd, 10, 1, true},
		{"mid add", baseTree, midAdd, 10, 1, true},
		{"tail add", baseTree, tailAdd, 10, 1, true},
		{"utf8 add", baseTree, utf8Add, 10, 1, true},
		{"multi exact limit", baseTree, multiTree, 5, 5, true},
		{"multi under limit", baseTree, multiTree, 4, 0, false},
		{"multi over limit", baseTree, multiTree, 6, 5, true},
		{"limit 0 with change", baseTree, midMod, 0, 0, false},
		{"negative limit with change", baseTree, midMod, -1, 0, false},
		{"negative limit absent vs empty", ID{}, emptyTree, -1, 0, false},
		{"blob to tree sort neighbor", sortBlobTree, sortDirTree, 10, 2, true},
		{"tree to blob sort neighbor", sortDirTree, sortBlobTree, 10, 2, true},
		{"tree to blob cutoff 1", sortDirTree, sortBlobTree, 1, 0, false},
		{"subtree oid change", sortDirTree, sortDirTreeMod, 10, 1, true},
		{"leading zero tree mode identical", canonicalDir, leadingZeroDir, 10, 0, true},
		{"non-canonical raw modes", canonicalDir, permDir, 10, 2, true},
		{"shared oid suffix bytes", sharedSuffixBefore, sharedSuffixAfter, 10, 1, true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, complete := assertTreeChangesParity(t, r, tc.before, tc.after, tc.limit)
			if complete != tc.wantComplete || len(got) != tc.wantCount {
				t.Fatalf("got len=%d complete=%v, want len=%d complete=%v", len(got), complete, tc.wantCount, tc.wantComplete)
			}
		})
	}
}

func TestTreeChangesFallback(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, true)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}

	blob, err := r.WriteBlob([]byte("blob-content"))
	if err != nil {
		t.Fatal(err)
	}
	validTree, err := r.WriteTree([]TreeEntry{
		{Name: "a.md", ID: blob, Mode: 0100644},
		{Name: "b.md", ID: blob, Mode: 0100644},
		{Name: "c.md", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	commitID, err := r.WriteCommit(validTree, nil, testSignature, testSignature, "commit\n")
	if err != nil {
		t.Fatal(err)
	}
	tagID := ID(testutil.WriteLooseTag(t, paths.CommonDir, commitID, "commit", "v1"))
	missingID := ID{0xde, 0xad, 0xbe, 0xef}

	// Non-tree objects and missing objects must fall back and match git_tree_lookup errors.
	for _, tc := range []struct {
		name          string
		before, after ID
		wantNotFound  bool
	}{
		{"blob before", blob, validTree, false},
		{"blob after", validTree, blob, false},
		{"commit before", commitID, validTree, false},
		{"tag after", validTree, tagID, false},
		{"missing before", missingID, validTree, true},
		{"missing after", validTree, missingID, true},
		{"missing vs absent", missingID, ID{}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, _, err := r.TreeChanges(tc.before, tc.after, 10)
			if err == nil {
				t.Fatalf("expected error for %s", tc.name)
			}
			if tc.wantNotFound && !HasCode(err, NotFound) {
				t.Fatalf("expected NotFound, got %v", err)
			}
			assertTreeChangesParity(t, r, tc.before, tc.after, 10)
		})
	}

	// Malformed raw tree objects must fall back to git_tree_lookup and match its errors.
	validRaw := bytes.Join([][]byte{
		rawTreeEntry("100644", "a.md", blob),
		rawTreeEntry("100644", "b.md", blob),
		rawTreeEntry("100644", "c.md", blob),
	}, nil)
	malformed := []struct {
		name string
		raw  []byte
	}{
		{"truncated oid", append([]byte("100644 a.md\x00"), blob[:10]...)},
		{"missing nul", []byte("100644 a.md")},
		{"invalid octal mode", append([]byte("100844 a.md\x00"), blob[:]...)},
		{"missing space after mode", append([]byte("100644a.md\x00"), blob[:]...)},
		{"empty mode", append([]byte(" a.md\x00"), blob[:]...)},
		{"empty name", append([]byte("100644 \x00"), blob[:]...)},
		{"mode overflow", append([]byte("200000 a.md\x00"), blob[:]...)},
		{"huge mode", append([]byte("7777777777777 a.md\x00"), blob[:]...)},
		{"truncated prefix of valid tree", validRaw[:len(validRaw)/2]},
		{"leading nul byte", append([]byte{0}, validRaw...)},
	}
	for _, tc := range malformed {
		t.Run("malformed/"+tc.name, func(t *testing.T) {
			corruptID := writeLooseObject(t, paths.CommonDir, "tree", tc.raw)
			for _, pair := range [][2]ID{{validTree, corruptID}, {corruptID, validTree}, {ID{}, corruptID}} {
				_, _, err := r.TreeChanges(pair[0], pair[1], 10)
				if err == nil {
					t.Fatalf("expected error for malformed tree %s (%s vs %s)", tc.name, pair[0], pair[1])
				}
				assertTreeChangesParity(t, r, pair[0], pair[1], 10)
			}
		})
	}
}

func TestTreeChangesLimitDoesNotPopulateCache(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, true)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	b1, err := r.WriteBlob([]byte("v1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("v2"))
	if err != nil {
		t.Fatal(err)
	}

	before := writeLooseObject(t, paths.CommonDir, "tree", bytes.Join([][]byte{
		rawTreeEntry("100644", "a.md", b1),
		rawTreeEntry("100644", "b.md", b1),
	}, nil))
	after := writeLooseObject(t, paths.CommonDir, "tree", bytes.Join([][]byte{
		rawTreeEntry("100644", "a.md", b2),
		rawTreeEntry("100644", "b.md", b2),
		[]byte("100644 z.md"), // Missing NUL and OID, beyond the limit cutoff.
	}, nil))

	checkLimit := func(wantCached int) {
		t.Helper()
		got, complete, err := r.TreeChanges(before, after, 1)
		if got != nil || complete || err != nil {
			t.Fatalf("limited comparison: got %+v, complete=%v, err=%v; want nil, false, nil", got, complete, err)
		}
		if n := r.rawTreeCacheLen(); n != wantCached {
			t.Fatalf("cache size after limited comparison = %d, want %d", n, wantCached)
		}
	}
	checkLimit(0)
	checkLimit(0)

	// A complete comparison can still populate the cache. A subsequent
	// cutoff must neither remove the cached tree nor add the partially parsed tree.
	if got, complete := assertTreeChangesParity(t, r, ID{}, before, 2); !complete || len(got) != 2 {
		t.Fatalf("complete comparison: got %+v, complete=%v", got, complete)
	}
	checkLimit(1)

	// A higher limit reaches the malformed entry and falls back to lookup.
	if _, _, err := r.TreeChanges(before, after, 2); err == nil {
		t.Fatal("expected error when comparison reaches the malformed entry")
	}
}

func TestTreeChangesCacheReuseAndEviction(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, true)
	b1, err := r.WriteBlob([]byte("v1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("v2"))
	if err != nil {
		t.Fatal(err)
	}

	// Walk > TASK_RAW_TREE_CACHE_SLOTS (8) consecutive tree versions to
	// exercise both cache hits on interior trees and LRU eviction.
	const steps = 16
	trees := make([]ID, steps+1)
	entries := make([]TreeEntry, 20)
	for i := range entries {
		entries[i] = TreeEntry{Name: fmt.Sprintf("EXAMPLE-%02d.md", i+1), ID: b1, Mode: 0100644}
	}
	trees[0], err = r.WriteTree(entries)
	if err != nil {
		t.Fatal(err)
	}
	for step := 1; step <= steps; step++ {
		entries[step-1].ID = b2
		trees[step], err = r.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
	}
	for step := steps; step >= 1; step-- {
		got, complete := assertTreeChangesParity(t, r, trees[step-1], trees[step], 10)
		if !complete || len(got) != 1 || got[0].After.Name != fmt.Sprintf("EXAMPLE-%02d.md", step) {
			t.Fatalf("step %d: got %+v complete=%v", step, got, complete)
		}
	}
	// Closing twice must safely free the raw tree cache without double-free.
	r.Close()
	r.Close()
}

func TestTreeChangesDecodeBounds(t *testing.T) {
	t.Parallel()
	var dummy byte
	ptr := unsafe.Pointer(&dummy)

	if got, err := decodeTreeChanges(nil, 0, nil, 0); err != nil || got != nil {
		t.Fatalf("empty decode: %+v, %v", got, err)
	}
	if _, err := decodeTreeChanges(nil, 1, nil, 0); err == nil || !strings.Contains(err.Error(), "null buffer") {
		t.Fatalf("null changes: %v", err)
	}
	if _, err := decodeTreeChanges(ptr, uint64(math.MaxInt)+1, nil, 0); err == nil || !strings.Contains(err.Error(), "does not fit in memory") {
		t.Fatalf("overflow count: %v", err)
	}
	if _, err := decodeTreeChanges(ptr, 1, nil, 4); err == nil || !strings.Contains(err.Error(), "null buffer") {
		t.Fatalf("null names: %v", err)
	}
	if _, err := decodeTreeChanges(ptr, 1, ptr, uint64(math.MaxInt)+1); err == nil || !strings.Contains(err.Error(), "does not fit in memory") {
		t.Fatalf("overflow names: %v", err)
	}
}

func TestHistoryRecordsDecodeBounds(t *testing.T) {
	t.Parallel()
	var dummy byte
	dummyPtr := unsafe.Pointer(&dummy)

	if err := applyHistoryFindings(nil, nil, nil, 0, nil, 0); err != nil {
		t.Fatalf("empty decode: %v", err)
	}
	if err := applyHistoryFindings(make([]HistoryRecordResult, 1), []int{0}, nil, 1, nil, 0); err == nil || !strings.Contains(err.Error(), "null buffer") {
		t.Fatalf("null findings: %v", err)
	}
	if err := applyHistoryFindings(make([]HistoryRecordResult, 1), []int{0}, dummyPtr, uint64(math.MaxInt)+1, nil, 0); err == nil || !strings.Contains(err.Error(), "does not fit in memory") {
		t.Fatalf("overflow findings count: %v", err)
	}

	oid1 := ID{1, 2, 3, 4}
	oid2 := ID{5, 6, 7, 8}
	rawNames := []byte("EXAMPLE-1 First.mdEXAMPLE-2 Second.md")
	name1Len := uint64(len("EXAMPLE-1 First.md"))
	name2Len := uint64(len("EXAMPLE-2 Second.md"))

	shortFindings := makeHistoryFindResults(historyFindSpec{count: 1, nameOffset: 0, nameLen: name1Len, id: oid1, mode: 0100644})
	if err := applyHistoryFindings(make([]HistoryRecordResult, 2), []int{0, 1}, unsafe.Pointer(&shortFindings[0]), 1, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))); err == nil || !strings.Contains(err.Error(), "shorter than request batch") {
		t.Fatalf("short findings: %v", err)
	}
	if err := applyHistoryFindings(make([]HistoryRecordResult, 1), []int{0}, unsafe.Pointer(&shortFindings[0]), 1, nil, 4); err == nil || !strings.Contains(err.Error(), "null buffer") {
		t.Fatalf("null names: %v", err)
	}
	if err := applyHistoryFindings(make([]HistoryRecordResult, 1), []int{0}, unsafe.Pointer(&shortFindings[0]), 1, unsafe.Pointer(&rawNames[0]), uint64(math.MaxInt)+1); err == nil || !strings.Contains(err.Error(), "does not fit in memory") {
		t.Fatalf("overflow names len: %v", err)
	}
	if err := applyHistoryFindings(make([]HistoryRecordResult, 1), []int{1}, unsafe.Pointer(&shortFindings[0]), 1, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))); err == nil || !strings.Contains(err.Error(), "index out of bounds") {
		t.Fatalf("out-of-range reqIdx: %v", err)
	}
	if err := applyHistoryFindings(make([]HistoryRecordResult, 1), []int{-1}, unsafe.Pointer(&shortFindings[0]), 1, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))); err == nil || !strings.Contains(err.Error(), "index out of bounds") {
		t.Fatalf("negative reqIdx: %v", err)
	}

	// Out-of-bounds name offsets and lengths, including uint64 addition overflow.
	oobCases := []struct {
		name     string
		spec     historyFindSpec
		namesPtr unsafe.Pointer
		namesLen uint64
	}{
		{"offset past end", historyFindSpec{count: 1, nameOffset: uint64(len(rawNames)) + 1, nameLen: 0, id: oid1, mode: 0100644}, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))},
		{"length past end from end", historyFindSpec{count: 1, nameOffset: uint64(len(rawNames)), nameLen: 1, id: oid1, mode: 0100644}, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))},
		{"offset plus length past end", historyFindSpec{count: 1, nameOffset: 2, nameLen: uint64(len(rawNames)) - 1, id: oid1, mode: 0100644}, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))},
		{"length uint64 overflow", historyFindSpec{count: 1, nameOffset: 1, nameLen: math.MaxUint64, id: oid1, mode: 0100644}, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))},
		{"offset uint64 max", historyFindSpec{count: 1, nameOffset: math.MaxUint64, nameLen: 0, id: oid1, mode: 0100644}, unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))},
		{"empty slab with non-zero len", historyFindSpec{count: 1, nameOffset: 0, nameLen: 1, id: oid1, mode: 0100644}, nil, 0},
	}
	for _, tc := range oobCases {
		t.Run(tc.name, func(t *testing.T) {
			f := makeHistoryFindResults(tc.spec)
			results := make([]HistoryRecordResult, 1)
			err := applyHistoryFindings(results, []int{0}, unsafe.Pointer(&f[0]), 1, tc.namesPtr, tc.namesLen)
			if err == nil || !strings.Contains(err.Error(), "name out of bounds") {
				t.Fatalf("expected name out of bounds error, got %v", err)
			}
		})
	}

	// Valid packed slab decode, copy independence, and cross-pass ambiguity.
	slabCopy := slices.Clone(rawNames)
	validFindings := makeHistoryFindResults(
		historyFindSpec{count: 1, nameOffset: 0, nameLen: name1Len, id: oid1, mode: 0100644},
		historyFindSpec{count: 1, nameOffset: name1Len, nameLen: name2Len, id: oid2, mode: 0100755},
		historyFindSpec{count: 0},
		historyFindSpec{count: 2},
		historyFindSpec{count: 1, nameOffset: 0, nameLen: name1Len, id: oid1, mode: 0120000},
	)
	results := make([]HistoryRecordResult, 5)
	if err := applyHistoryFindings(results, []int{0, 1, 2, 3, 4}, unsafe.Pointer(&validFindings[0]), uint64(len(validFindings)), unsafe.Pointer(&slabCopy[0]), uint64(len(slabCopy))); err != nil {
		t.Fatalf("valid decode: %v", err)
	}
	// Mutating the source slab after decoding must not affect Go strings.
	for i := range slabCopy {
		slabCopy[i] = 'X'
	}
	if results[0].Err != nil || results[0].Entry != (TreeEntry{Name: "EXAMPLE-1 First.md", ID: oid1, Mode: 0100644}) {
		t.Fatalf("results[0] = %+v", results[0])
	}
	if results[1].Err != nil || results[1].Entry != (TreeEntry{Name: "EXAMPLE-2 Second.md", ID: oid2, Mode: 0100755}) {
		t.Fatalf("results[1] = %+v", results[1])
	}
	if results[2].Err != nil || results[2].Entry != (TreeEntry{}) {
		t.Fatalf("results[2] = %+v", results[2])
	}
	if results[3].Err == nil || results[3].Err.Error() != "ambiguous committed record" {
		t.Fatalf("results[3] = %+v", results[3])
	}
	if results[4].Err == nil || results[4].Err.Error() != "not a regular committed record" {
		t.Fatalf("results[4] = %+v", results[4])
	}

	// Second pass matching an already-matched slot reports ambiguity and clears Entry.
	secondPass := makeHistoryFindResults(
		historyFindSpec{count: 1, nameOffset: 0, nameLen: name1Len, id: oid1, mode: 0100644},
		historyFindSpec{count: 0},
	)
	if err := applyHistoryFindings(results, []int{0, 1}, unsafe.Pointer(&secondPass[0]), uint64(len(secondPass)), unsafe.Pointer(&rawNames[0]), uint64(len(rawNames))); err != nil {
		t.Fatalf("second pass decode: %v", err)
	}
	if results[0].Err == nil || results[0].Err.Error() != "ambiguous committed record" || results[0].Entry != (TreeEntry{}) {
		t.Fatalf("cross-pass ambiguity results[0] = %+v", results[0])
	}
	if results[1].Err != nil || results[1].Entry != (TreeEntry{Name: "EXAMPLE-2 Second.md", ID: oid2, Mode: 0100755}) {
		t.Fatalf("preserved results[1] = %+v", results[1])
	}
}

func TestCommitInfoTreeAndShallow(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, true)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}

	b1, err := r.WriteBlob([]byte("one"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("two"))
	if err != nil {
		t.Fatal(err)
	}
	t1, err := r.WriteTree([]TreeEntry{{Name: "a.md", ID: b1, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	t2, err := r.WriteTree([]TreeEntry{{Name: "a.md", ID: b2, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	t3, err := r.WriteTree([]TreeEntry{{Name: "a.md", ID: b1, Mode: 0100644}, {Name: "b.md", ID: b2, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}

	c1, err := r.WriteCommit(t1, nil, testSignature, testSignature, "root\n")
	if err != nil {
		t.Fatal(err)
	}
	c2, err := r.WriteCommit(t2, []ID{c1}, testSignature, testSignature, "child\n")
	if err != nil {
		t.Fatal(err)
	}
	c3, err := r.WriteCommit(t3, []ID{c1, c2}, testSignature, testSignature, "merge\n")
	if err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name        string
		commit      ID
		wantTree    ID
		wantParents []ID
	}{
		{"root", c1, t1, nil},
		{"child", c2, t2, []ID{c1}},
		{"merge", c3, t3, []ID{c1, c2}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			info, err := r.CommitInfo(tc.commit)
			if err != nil {
				t.Fatal(err)
			}
			rootTree, err := r.RootTreeID(tc.commit)
			if err != nil {
				t.Fatal(err)
			}
			if info.Tree != tc.wantTree || info.Tree != rootTree {
				t.Fatalf("Tree = %s, want %s (RootTreeID=%s)", info.Tree, tc.wantTree, rootTree)
			}
			if !reflect.DeepEqual(info.Parents, tc.wantParents) {
				t.Fatalf("Parents = %v, want %v", info.Parents, tc.wantParents)
			}
			if !info.Time.Equal(testSignature.When) {
				t.Fatalf("Time = %v, want %v", info.Time, testSignature.When)
			}
		})
	}

	// Mark c2 as a shallow boundary and reopen so libgit2 loads the shallow file.
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "shallow"), []byte(c2.String()+"\n"), 0600); err != nil {
		t.Fatal(err)
	}
	shallowRepo, err := Open(paths.CommonDir)
	if err != nil {
		t.Fatal(err)
	}
	defer shallowRepo.Close()

	info, err := shallowRepo.CommitInfo(c2)
	if err == nil || !strings.Contains(err.Error(), "shallow history at") {
		t.Fatalf("shallow CommitInfo: got %+v, %v; want shallow history error", info, err)
	}
	if info.Tree != (ID{}) || len(info.Parents) != 0 || !info.Time.IsZero() {
		t.Fatalf("shallow CommitInfo populated result on error: %+v", info)
	}
	// RootTreeID must still succeed on a shallow boundary commit.
	gotTree, err := shallowRepo.RootTreeID(c2)
	if err != nil || gotTree != t2 {
		t.Fatalf("shallow RootTreeID: got %s, %v; want %s", gotTree, err, t2)
	}
}
