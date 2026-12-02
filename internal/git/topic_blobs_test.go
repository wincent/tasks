package git

import (
	"bytes"
	"errors"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
)

func TestScanTopicBlobs(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)

	// Empty input returns no matches and no failure without error.
	emptyScan, err := r.ScanTopicBlobs(nil)
	if err != nil || len(emptyScan.Matches) != 0 || emptyScan.FailedIndex != -1 || emptyScan.FailedErr != nil {
		t.Fatalf("ScanTopicBlobs(nil) = %+v, %v", emptyScan, err)
	}
	emptyScan, err = r.ScanTopicBlobs([]ID{})
	if err != nil || len(emptyScan.Matches) != 0 || emptyScan.FailedIndex != -1 || emptyScan.FailedErr != nil {
		t.Fatalf("ScanTopicBlobs([]) = %+v, %v", emptyScan, err)
	}

	write := func(data []byte) ID {
		t.Helper()
		id, err := r.WriteBlob(data)
		if err != nil {
			t.Fatal(err)
		}
		return id
	}

	// Clean blobs that must NOT be copied back to Go.
	cleanCases := [][]byte{
		{},
		[]byte("# EXAMPLE-1: Plain\n\nStatus: open\n\n## Description\n\nValid UTF-8 café.\n"),
		[]byte("# EXAMPLE-2: Body topic\n\nStatus: open\n\n## Description\n\nTopic: ignored-in-body\n"),
		[]byte("# EXAMPLE-3: Indented topic\n\nStatus: open\n  Topic: indented\nSubTopic: nope\nTopic\n\n## Description\n\nBody.\n"),
		[]byte("# EXAMPLE-4: Almost conflict\n\nStatus: open\n\n## Description\n\n<<<<<< six only\n"),
	}

	type flaggedCase struct {
		name  string
		data  []byte
		flags TopicBlobFlag
	}
	flaggedCases := []flaggedCase{
		{
			name:  "standard-topic",
			data:  []byte("# EXAMPLE-10: With topic\n\nStatus: open\nTopic: feature/one\n\n## Description\n\nBody.\n"),
			flags: TopicBlobTopicHeader,
		},
		{
			name:  "topic-at-offset-zero",
			data:  []byte("Topic: first-line\n"),
			flags: TopicBlobTopicHeader,
		},
		{
			name:  "topic-crlf",
			data:  []byte("# EXAMPLE-11: CRLF\r\n\r\nStatus: open\r\nTopic: feature/crlf\r\n\r\n## Description\r\n\r\nBody.\r\n"),
			flags: TopicBlobTopicHeader,
		},
		{
			name:  "topic-no-space-at-eof",
			data:  []byte("# EXAMPLE-12: Malformed\nTopic:"),
			flags: TopicBlobTopicHeader,
		},
		{
			name:  "topic-after-nul",
			data:  []byte("# EXAMPLE-13: Nul\n\x00\nTopic: after-nul\n\n## Description\n\nBody.\n"),
			flags: TopicBlobTopicHeader,
		},
		{
			name:  "heading-at-offset-zero-is-preamble",
			data:  []byte("## Description\n\nTopic: still-preamble\n"),
			flags: TopicBlobTopicHeader,
		},
		{
			name:  "conflict-in-body",
			data:  []byte("# EXAMPLE-14: Conflict\n\nStatus: open\n\n## Description\n\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> branch\n"),
			flags: TopicBlobConflictMarker,
		},
		{
			name:  "conflict-after-nul-at-eof",
			data:  []byte("# EXAMPLE-15: Conflict\n\x00\n<<<<<<<"),
			flags: TopicBlobConflictMarker,
		},
		{
			name:  "fenced-conflict-still-flagged-for-go",
			data:  []byte("# EXAMPLE-16: Fenced\n\nStatus: open\n\n## Description\n\n```text\n<<<<<<< HEAD\n=======\n>>>>>>> other\n```\n"),
			flags: TopicBlobConflictMarker,
		},
		{
			name:  "invalid-utf8-raw-byte",
			data:  []byte("# EXAMPLE-17: Bad UTF-8\n\nStatus: open\n\n## Description\n\n\xff\n"),
			flags: TopicBlobInvalidUTF8,
		},
		{
			name:  "invalid-utf8-overlong",
			data:  []byte("# EXAMPLE-18: Overlong\n\xc0\x80\n"),
			flags: TopicBlobInvalidUTF8,
		},
		{
			name:  "invalid-utf8-surrogate",
			data:  []byte("# EXAMPLE-19: Surrogate\n\xed\xa0\x80\n"),
			flags: TopicBlobInvalidUTF8,
		},
		{
			name:  "invalid-utf8-above-max-scalar",
			data:  []byte("# EXAMPLE-20: Above max\n\xf4\x90\x80\x80\n"),
			flags: TopicBlobInvalidUTF8,
		},
		{
			name:  "invalid-utf8-truncated",
			data:  []byte("# EXAMPLE-21: Truncated\n\xe2\x82"),
			flags: TopicBlobInvalidUTF8,
		},
		{
			name:  "all-three-flags",
			data:  []byte("# EXAMPLE-22: All\nTopic: combo\n\n## Description\n\n<<<<<<< HEAD\n\xff\n"),
			flags: TopicBlobInvalidUTF8 | TopicBlobConflictMarker | TopicBlobTopicHeader,
		},
	}

	var ids []ID
	type expected struct {
		index int
		flags TopicBlobFlag
		data  []byte
		name  string
	}
	var want []expected

	// Interleave clean and flagged blobs, plus a duplicate flagged OID.
	for i, c := range cleanCases {
		ids = append(ids, write(c))
		if i < len(flaggedCases) {
			fc := flaggedCases[i]
			want = append(want, expected{index: len(ids), flags: fc.flags, data: fc.data, name: fc.name})
			ids = append(ids, write(fc.data))
		}
	}
	for i := len(cleanCases); i < len(flaggedCases); i++ {
		fc := flaggedCases[i]
		want = append(want, expected{index: len(ids), flags: fc.flags, data: fc.data, name: fc.name})
		ids = append(ids, write(fc.data))
	}
	// Duplicate OID of the first flagged case at the end.
	dupID := write(flaggedCases[0].data)
	want = append(want, expected{index: len(ids), flags: flaggedCases[0].flags, data: flaggedCases[0].data, name: "duplicate-oid"})
	ids = append(ids, dupID)

	scan, err := r.ScanTopicBlobs(ids)
	if err != nil {
		t.Fatalf("ScanTopicBlobs: %v", err)
	}
	if scan.FailedIndex != -1 || scan.FailedErr != nil {
		t.Fatalf("unexpected scan failure: idx=%d err=%v", scan.FailedIndex, scan.FailedErr)
	}
	if len(scan.Matches) != len(want) {
		t.Fatalf("len(Matches) = %d, want %d", len(scan.Matches), len(want))
	}
	for i, got := range scan.Matches {
		w := want[i]
		if got.Index != w.index || got.Flags != w.flags || !bytes.Equal(got.Data, w.data) {
			t.Errorf("match[%d] (%s): got index=%d flags=%b data=%q; want index=%d flags=%b data=%q",
				i, w.name, got.Index, got.Flags, got.Data, w.index, w.flags, w.data)
		}
		if cap(got.Data) != len(got.Data) {
			t.Errorf("match[%d] (%s): cap=%d != len=%d (expected full slice expression)", i, w.name, cap(got.Data), len(got.Data))
		}
	}

	// Missing OID preserves earlier matches and reports exact FailedIndex/NotFound.
	missingID := ID{0xde, 0xad, 0xbe, 0xef}
	partialIDs := []ID{write(flaggedCases[0].data), write(cleanCases[1]), missingID, write(flaggedCases[1].data)}
	partial, err := r.ScanTopicBlobs(partialIDs)
	if err != nil {
		t.Fatalf("ScanTopicBlobs with missing OID returned top-level err: %v", err)
	}
	if partial.FailedIndex != 2 || !HasCode(partial.FailedErr, NotFound) {
		t.Fatalf("missing OID failure = (idx=%d, err=%v), want idx=2 NotFound", partial.FailedIndex, partial.FailedErr)
	}
	if len(partial.Matches) != 1 || partial.Matches[0].Index != 0 || !bytes.Equal(partial.Matches[0].Data, flaggedCases[0].data) {
		t.Fatalf("missing OID partial matches = %+v, want only index 0", partial.Matches)
	}

	// Non-blob OID (tree OID) fails with lookup blob error and preserves earlier matches.
	treeID, err := r.WriteTree([]TreeEntry{{Name: "a.md", ID: write(cleanCases[1]), Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	nonBlob, err := r.ScanTopicBlobs([]ID{write(flaggedCases[0].data), treeID})
	if err != nil {
		t.Fatalf("ScanTopicBlobs with tree OID returned top-level err: %v", err)
	}
	var nativeErr *Error
	if nonBlob.FailedIndex != 1 || !errors.As(nonBlob.FailedErr, &nativeErr) || nativeErr.Operation != "lookup blob" {
		t.Fatalf("tree OID failure = (idx=%d, err=%v), want idx=1 lookup blob native error", nonBlob.FailedIndex, nonBlob.FailedErr)
	}
	if len(nonBlob.Matches) != 1 || nonBlob.Matches[0].Index != 0 {
		t.Fatalf("tree OID partial matches = %+v, want only index 0", nonBlob.Matches)
	}

	// Closed repository returns ErrClosed.
	closed, _ := fixture(t, false)
	closed.Close()
	if _, err := closed.ScanTopicBlobs([]ID{dupID}); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed ScanTopicBlobs = %v, want ErrClosed", err)
	}
}

func TestDecodeTopicBlobMatchesBoundsChecks(t *testing.T) {
	t.Parallel()
	if _, err := decodeTopicBlobMatches(nil, 1, nil, 0, 1); err == nil || !strings.Contains(err.Error(), "null buffer") {
		t.Fatalf("null entries with non-zero count = %v, want null buffer error", err)
	}
	matches, err := decodeTopicBlobMatches(nil, 0, nil, 0, 0)
	if err != nil || len(matches) != 0 {
		t.Fatalf("zero entries = %v, %v; want nil, nil", matches, err)
	}
}

func BenchmarkScanTopicBlobs(b *testing.B) {
	root := filepath.Join(b.TempDir(), "repository")
	r, err := Init(root, "", true)
	if err != nil {
		b.Fatal(err)
	}
	defer r.Close()

	const total = 500
	body := strings.Repeat("Detailed ticket notes and history context.\n", 45) // ~2 KB
	ids := make([]ID, total)
	wantMatches := 0
	for i := range total {
		var content string
		if i%10 == 0 {
			content = fmt.Sprintf("# TASKS-%d: Ticket %d\n\nStatus: open\nTopic: feature/topic-%d\n\n## Description\n\n%s", i+1, i+1, i+1, body)
			wantMatches++
		} else {
			content = fmt.Sprintf("# TASKS-%d: Ticket %d\n\nStatus: done\n\n## Description\n\n%s", i+1, i+1, body)
		}
		id, err := r.WriteBlob([]byte(content))
		if err != nil {
			b.Fatal(err)
		}
		ids[i] = id
	}

	b.Run("ScanTopicBlobs", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			scan, err := r.ScanTopicBlobs(ids)
			if err != nil || scan.FailedErr != nil || len(scan.Matches) != wantMatches {
				b.Fatalf("ScanTopicBlobs: matches=%d err=%v failed=%v", len(scan.Matches), err, scan.FailedErr)
			}
		}
	})

	b.Run("PerEntryBlob", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			for _, id := range ids {
				if _, err := r.Blob(id); err != nil {
					b.Fatal(err)
				}
			}
		}
	})
}
