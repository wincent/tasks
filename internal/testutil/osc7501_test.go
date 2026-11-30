package testutil

import (
	"slices"
	"strings"
	"testing"
)

func tmuxOSC7501(payload string) string {
	return "\x1bPtmux;\x1b\x1b]7501;" + payload + "\x1b\x1b\\\x1b\\"
}

func runFatalHelper(t *testing.T, fn func(testing.TB)) string {
	t.Helper()
	stub := &captureStubTB{TB: t}
	done := make(chan struct{})
	go func() {
		defer close(done)
		fn(stub)
	}()
	<-done
	return stub.fatalMsg
}

func TestParseTmuxOSC7501(t *testing.T) {
	t.Parallel()

	const id = "tasks/0123456789abcdef0123456789abcdef"

	t.Run("parses valid sequences surrounded by output", func(t *testing.T) {
		t.Parallel()
		raw := "before" +
			tmuxOSC7501("state=working:id="+id+":app=tasks") +
			"middle" +
			tmuxOSC7501("state=done:id="+id+":app=tasks") +
			"after"
		got := ParseTmuxOSC7501(t, raw)
		want := []OSC7501Record{
			{State: "working", ID: id, App: "tasks"},
			{State: "done", ID: id, App: "tasks"},
		}
		if !slices.Equal(got, want) {
			t.Fatalf("ParseTmuxOSC7501 = %+v, want %+v", got, want)
		}
	})

	t.Run("returns empty for plain output", func(t *testing.T) {
		t.Parallel()
		if got := ParseTmuxOSC7501(t, "plain text"); len(got) != 0 {
			t.Fatalf("ParseTmuxOSC7501 = %+v, want empty", got)
		}
	})

	invalidCases := []struct {
		name    string
		raw     string
		wantErr string
	}{
		{
			name:    "malformed field",
			raw:     tmuxOSC7501("state=working:badfield:app=tasks"),
			wantErr: "malformed OSC 7501 field",
		},
		{
			name:    "unexpected field count",
			raw:     tmuxOSC7501("state=working:id=" + id),
			wantErr: "unexpected OSC 7501 fields",
		},
		{
			name:    "invalid id",
			raw:     tmuxOSC7501("state=working:id=tasks/short:app=tasks"),
			wantErr: "unexpected OSC 7501 id",
		},
		{
			name:    "invalid app",
			raw:     tmuxOSC7501("state=working:id=" + id + ":app=other"),
			wantErr: "unexpected OSC 7501 app",
		},
	}

	for _, tc := range invalidCases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			msg := runFatalHelper(t, func(tb testing.TB) {
				ParseTmuxOSC7501(tb, tc.raw)
			})
			if !strings.Contains(msg, tc.wantErr) {
				t.Fatalf("fatal = %q, want substring %q", msg, tc.wantErr)
			}
		})
	}
}

func TestAssertOSC7501States(t *testing.T) {
	t.Parallel()

	const (
		id1 = "tasks/0123456789abcdef0123456789abcdef"
		id2 = "tasks/fedcba9876543210fedcba9876543210"
	)

	t.Run("accepts matching states with consistent id", func(t *testing.T) {
		t.Parallel()
		raw := tmuxOSC7501("state=working:id="+id1+":app=tasks") +
			tmuxOSC7501("state=done:id="+id1+":app=tasks")
		AssertOSC7501States(t, raw, "working", "done")
	})

	t.Run("accepts empty states when no sequence is present", func(t *testing.T) {
		t.Parallel()
		AssertOSC7501States(t, "plain output")
	})

	failureCases := []struct {
		name    string
		raw     string
		want    []string
		wantErr string
	}{
		{
			name: "id changed mid-run",
			raw: tmuxOSC7501("state=working:id="+id1+":app=tasks") +
				tmuxOSC7501("state=done:id="+id2+":app=tasks"),
			want:    []string{"working", "done"},
			wantErr: "OSC 7501 id changed mid-run",
		},
		{
			name:    "states mismatch",
			raw:     tmuxOSC7501("state=working:id=" + id1 + ":app=tasks"),
			want:    []string{"working", "done"},
			wantErr: "OSC 7501 states =",
		},
		{
			name:    "unparsed sequence remains",
			raw:     "\x1b]7501;state=working:id=" + id1 + ":app=tasks\x1b\\",
			want:    nil,
			wantErr: "found unparsed OSC 7501 sequence",
		},
	}

	for _, tc := range failureCases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			msg := runFatalHelper(t, func(tb testing.TB) {
				AssertOSC7501States(tb, tc.raw, tc.want...)
			})
			if !strings.Contains(msg, tc.wantErr) {
				t.Fatalf("fatal = %q, want substring %q", msg, tc.wantErr)
			}
		})
	}
}
