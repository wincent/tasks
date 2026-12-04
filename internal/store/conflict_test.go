package store

import (
	"strings"
	"testing"
)

func TestStatusConflictDiagnostics(t *testing.T) {
	t.Parallel()
	for _, test := range []struct {
		name, content string
		conflict      bool
	}{
		{"status", "<<<<<<< HEAD\nStatus: open\n=======\nStatus: blocked\n>>>>>>> incoming\n", true},
		{"body", "Status: open\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n", true},
		{"diff3", "Status: open\n<<<<<<< HEAD\nleft\n||||||| base\nbase\n=======\nright\n>>>>>>> incoming", true},
		{"custom-width-crlf", "Status: open\n<<<<<<<<<< ours\r\nleft\r\n==========\r\nright\r\n>>>>>>>>>> theirs\r\n", true},
		{"bare-markers", "Status: open\n<<<<<<<\nleft\n=======\nright\n>>>>>>>\n", true},
		{"fenced-example", "Status: open\n```diff\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n```\n", false},
		{"tilde-example", "Status: open\n   ~~~~text\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n   ~~~~\n", false},
		{"after-example", "Status: open\n```\nexample\n```\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n", true},
		{"body-opens-fence", "Status: open\n<<<<<<< HEAD\n```\nleft\n=======\nright\n>>>>>>> incoming\n", true},
		{"quoted-example", "Status: open\n> <<<<<<< HEAD\n> left\n> =======\n> right\n> >>>>>>> incoming\n", false},
		{"prose", "Status: open\nUse <<<<<<< and >>>>>>> in examples.\n=======\n", false},
		{"heading", "Status: open\nHeading\n=======\n", false},
		{"mismatched-width", "Status: open\n<<<<<<< HEAD\nleft\n========\nright\n>>>>>>> incoming\n", false},
		{"incomplete", "Status: open\n<<<<<<< HEAD\nleft\n=======\nright\n", false},
	} {
		t.Run(test.name, func(t *testing.T) {
			if got := HasMergeConflict(test.content); got != test.conflict {
				t.Fatalf("HasMergeConflict() = %v, want %v", got, test.conflict)
			}
			status, err := Status(test.content)
			if test.conflict {
				if err == nil || status != "" || !strings.Contains(err.Error(), "unresolved merge conflict") {
					t.Fatalf("%q %v", status, err)
				}
				if _, err := WithStatus(test.content, "active"); err == nil {
					t.Fatal("mutation accepted conflicted metadata")
				}
			} else if err != nil || status != "open" {
				t.Fatalf("literal text misclassified: %q %v", status, err)
			}
		})
	}
	for _, content := range []string{"Status: invalid\n", "Status: open\nStatus: blocked\n", "<<<<<<< HEAD\nStatus: invalid\n"} {
		_, err := Status(content)
		if err == nil || strings.Contains(err.Error(), "merge conflict") || !strings.Contains(err.Error(), "expected exactly one Status:") {
			t.Fatalf("ordinary parse error misdiagnosed: %v", err)
		}
	}
}

func TestParseTaskMetadataMatchesStatusAndTopic(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name      string
		content   string
		status    string
		topic     string
		wantError string
	}{
		{
			name:    "valid-without-topic",
			content: "# EXAMPLE-1: Clean\n\nStatus: open\n\n## Description\n\nBody\n",
			status:  "open",
		},
		{
			name:    "valid-with-topic-and-fenced-conflict",
			content: "# EXAMPLE-1: Clean\n\nStatus: active\nTopic: feat/perf\n\n## Description\n\n```diff\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```\n",
			status:  "active",
			topic:   "feat/perf",
		},
		{
			name:      "conflict",
			content:   "Status: open\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n",
			wantError: "unresolved merge conflict markers; resolve the task record before editing it",
		},
		{
			name:      "invalid-status",
			content:   "Status: bogus\nTopic: feat/perf\n",
			wantError: "expected exactly one Status:",
		},
		{
			name:      "invalid-topic",
			content:   "Status: open\nTopic: refs/heads/bad\n",
			wantError: "expected at most one Topic:",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			status, topic, err := parseTaskMetadata(tc.content)
			if tc.wantError != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantError) {
					t.Fatalf("parseTaskMetadata() = (%q, %q, %v); want error containing %q", status, topic, err, tc.wantError)
				}
				return
			}
			if err != nil || status != tc.status || topic != tc.topic {
				t.Fatalf("parseTaskMetadata() = (%q, %q, %v); want (%q, %q, nil)", status, topic, err, tc.status, tc.topic)
			}
		})
	}
}
