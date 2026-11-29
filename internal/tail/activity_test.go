package tail

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestActivityTrackerEntries(t *testing.T) {
	t.Parallel()
	t0 := time.Date(2026, 4, 1, 12, 0, 0, 0, time.UTC)
	t1 := t0.Add(2 * time.Second)
	t2 := t0.Add(5 * time.Second)
	t3 := t0.Add(8 * time.Second)
	t4 := t0.Add(11 * time.Second)
	fallback := t0.Add(99 * time.Second)

	applyLine := func(t *testing.T, tracker *ActivityTracker, line string) {
		t.Helper()
		entry, err := decode([]byte(line))
		if err != nil {
			t.Fatalf("decode %s: %v", line, err)
		}
		tracker.Apply(entry, fallback)
	}

	assertActivity := func(t *testing.T, tracker *ActivityTracker, wantDesc string, wantAt time.Time) {
		t.Helper()
		got, ok := tracker.Activity()
		if !ok {
			t.Fatalf("expected activity %q, got none", wantDesc)
		}
		if got.Description != wantDesc || !got.At.Equal(wantAt) {
			t.Fatalf("activity = (%q, %s), want (%q, %s)", got.Description, got.At, wantDesc, wantAt)
		}
	}

	t.Run("tool-calls-errors-and-final-summary", func(t *testing.T) {
		t.Parallel()
		var tracker ActivityTracker

		applyLine(t, &tracker, `{"type":"session","version":3,"id":"s1","cwd":"/tmp","timestamp":"`+t0.Format(time.RFC3339Nano)+`"}`)
		assertActivity(t, &tracker, "Starting session...", t0)

		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t1.Format(time.RFC3339Nano)+`","message":{"role":"user","content":"Read EX-100"}}`)
		assertActivity(t, &tracker, "Sent prompt.", t1)

		for _, tool := range []string{"bash", "codemode", "read", "edit", "write"} {
			applyLine(t, &tracker, `{"type":"message","timestamp":"`+t2.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"thinking","thinking":"plan"},{"type":"toolCall","id":"call-1","name":"`+tool+`","arguments":{}}]}}`)
			assertActivity(t, &tracker, "Running "+tool+"...", t2)
		}

		// Tool error reports exact phrasing.
		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t3.Format(time.RFC3339Nano)+`","message":{"role":"toolResult","toolCallId":"call-1","toolName":"bash","isError":true,"content":[{"type":"text","text":"exit 1"}]}}`)
		assertActivity(t, &tracker, "bash reported an error (see `tasks tail`).", t3)

		// Hidden metadata records must not overwrite last activity or timestamp.
		for _, hidden := range []string{
			`{"type":"message","timestamp":"` + t4.Format(time.RFC3339Nano) + `","message":{"role":"system","content":"prompt"}}`,
			`{"type":"usage","timestamp":"` + t4.Format(time.RFC3339Nano) + `","kind":"cache_warm"}`,
			`{"type":"custom","timestamp":"` + t4.Format(time.RFC3339Nano) + `","customType":"state","data":{"a":1}}`,
			`{"type":"custom_message","timestamp":"` + t4.Format(time.RFC3339Nano) + `","display":false,"content":"secret"}`,
			`{"type":"label","timestamp":"` + t4.Format(time.RFC3339Nano) + `","label":"cp"}`,
			`{"type":"session_info","timestamp":"` + t4.Format(time.RFC3339Nano) + `","name":"title"}`,
			`{"type":"context_edit","timestamp":"` + t4.Format(time.RFC3339Nano) + `","targetId":"x"}`,
			`{"type":"unknown_future","timestamp":"` + t4.Format(time.RFC3339Nano) + `"}`,
		} {
			applyLine(t, &tracker, hidden)
			assertActivity(t, &tracker, "bash reported an error (see `tasks tail`).", t3)
		}

		// Final multi-line assistant message takes the first non-empty line.
		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t4.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"text","text":"\nImplemented EX-100 on branch `+"`task/ex-100-492215883`"+` in commit `+"`deadbeef`"+`.\n\nChecks:\n- go test ./..."}]}}`)
		assertActivity(t, &tracker, "Implemented EX-100 on branch `task/ex-100-492215883` in commit `deadbeef`.", t4)
	})

	t.Run("parallel-tool-calls", func(t *testing.T) {
		t.Parallel()
		var tracker ActivityTracker

		// Deduplicated identical names.
		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t1.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"},{"type":"toolCall","id":"c2","name":"read"}]}}`)
		assertActivity(t, &tracker, "Running read...", t1)

		// Mixed parallel calls keep initiation timestamp while remaining call runs.
		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t1.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"},{"type":"toolCall","id":"c2","name":"bash"}]}}`)
		assertActivity(t, &tracker, "Running read, bash...", t1)

		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t2.Format(time.RFC3339Nano)+`","message":{"role":"toolResult","toolCallId":"c1","toolName":"read","isError":false,"content":"ok"}}`)
		assertActivity(t, &tracker, "Running bash...", t1)

		applyLine(t, &tracker, `{"type":"message","timestamp":"`+t3.Format(time.RFC3339Nano)+`","message":{"role":"toolResult","toolCallId":"c2","toolName":"bash","isError":false,"content":"ok"}}`)
		assertActivity(t, &tracker, "Finished bash.", t3)
	})

	t.Run("other-entry-types-and-sanitization", func(t *testing.T) {
		t.Parallel()
		var tracker ActivityTracker

		cases := []struct {
			line string
			want string
			at   time.Time
		}{
			{
				`{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"assistant","content":"Plain\u001b]52;c;ZGF0YQ==\u0007\u001b[31m line\u001b[0m\nsecond"}}`,
				"Plain line",
				t1,
			},
			{
				`{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"assistant","content":[{"type":"thinking","thinking":"deep"}]}}`,
				"Thinking...",
				t1,
			},
			{
				`{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"assistant","errorMessage":"provider\u009b31m failed\nmore"}}`,
				"Error: provider failed",
				t1,
			},
			{
				`{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"assistant","stopReason":"aborted","content":"partial"}}`,
				"Pi stopped: aborted",
				t1,
			},
			{
				`{"type":"message","timestamp":"` + t2.Format(time.RFC3339Nano) + `","message":{"role":"bashExecution","command":"go test ./...","exitCode":0}}`,
				"Ran bash: go test ./...",
				t2,
			},
			{
				`{"type":"message","timestamp":"` + t2.Format(time.RFC3339Nano) + `","message":{"role":"bashExecution","command":"false","exitCode":1}}`,
				"bash reported an error (see `tasks tail`).",
				t2,
			},
			{
				`{"type":"message","timestamp":"` + t2.Format(time.RFC3339Nano) + `","message":{"role":"custom","display":true,"customType":"notice","content":"Custom notice\nmore"}}`,
				"Custom notice",
				t2,
			},
			{
				`{"type":"custom_message","timestamp":"` + t2.Format(time.RFC3339Nano) + `","display":true,"customType":"ext","content":[{"type":"text","text":"Injected context"}]}`,
				"Injected context",
				t2,
			},
			{
				`{"type":"compaction","timestamp":"` + t3.Format(time.RFC3339Nano) + `","summary":"summary"}`,
				"Compacted session.",
				t3,
			},
			{
				`{"type":"branch_summary","timestamp":"` + t3.Format(time.RFC3339Nano) + `","summary":"Explored approach A\nmore"}`,
				"Branch summary: Explored approach A",
				t3,
			},
			{
				`{"type":"model_change","timestamp":"` + t3.Format(time.RFC3339Nano) + `","provider":"openai","modelId":"gpt-5"}`,
				"Switched model to openai/gpt-5.",
				t3,
			},
			{
				`{"type":"thinking_level_change","timestamp":"` + t3.Format(time.RFC3339Nano) + `","thinkingLevel":"high"}`,
				"Set thinking level to high.",
				t3,
			},
			{
				// Falls back to nested Unix ms timestamp when outer timestamp is absent.
				`{"type":"message","message":{"role":"assistant","timestamp":` + json.Number("1775044802500").String() + `,"content":"From ms"}}`,
				"From ms",
				time.UnixMilli(1775044802500),
			},
			{
				// Falls back to provided fallback when no valid timestamp is present.
				`{"type":"message","timestamp":"not-a-date","message":{"role":"assistant","timestamp":0,"content":"No ts"}}`,
				"No ts",
				fallback,
			},
		}
		for _, tc := range cases {
			applyLine(t, &tracker, tc.line)
			assertActivity(t, &tracker, tc.want, tc.at)
		}
	})
}

func TestActivityTrackerPollIncrementalPartialAndLifecycle(t *testing.T) {
	t.Parallel()
	t0 := time.Date(2026, 4, 1, 12, 0, 0, 0, time.UTC)
	t1 := t0.Add(3 * time.Second)
	t2 := t0.Add(6 * time.Second)

	dir := t.TempDir()
	path := filepath.Join(dir, "session.jsonl")
	header := `{"type":"session","version":3,"id":"s1","cwd":"` + dir + `","timestamp":"` + t0.Format(time.RFC3339Nano) + `"}` + "\n"
	if err := os.WriteFile(path, []byte(header), 0600); err != nil {
		t.Fatal(err)
	}
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	tracker, err := NewActivityTracker(file)
	if err != nil {
		file.Close()
		t.Fatal(err)
	}
	defer tracker.Close()

	act, ok, err := tracker.Poll(t0)
	if err != nil || !ok || act.Description != "Starting session..." || !act.At.Equal(t0) {
		t.Fatalf("initial Poll = (%+v, %v, %v)", act, ok, err)
	}

	// Append a malformed line + partial valid line (no newline yet).
	partialLine := `{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"codemode"}]}}`
	appendFile := func(text string) {
		t.Helper()
		f, err := os.OpenFile(path, os.O_WRONLY|os.O_APPEND, 0600)
		if err != nil {
			t.Fatal(err)
		}
		defer f.Close()
		if _, err := f.WriteString(text); err != nil {
			t.Fatal(err)
		}
	}
	split := len(partialLine) / 2
	appendFile("not-json\n" + partialLine[:split])

	act, ok, err = tracker.Poll(t1)
	if err != nil || !ok || act.Description != "Starting session..." {
		t.Fatalf("partial Poll = (%+v, %v, %v)", act, ok, err)
	}

	// Complete the partial line and append an oversized line.
	appendFile(partialLine[split:] + "\n")
	act, ok, err = tracker.Poll(t1)
	if err != nil || !ok || act.Description != "Running codemode..." || !act.At.Equal(t1) {
		t.Fatalf("completed partial Poll = (%+v, %v, %v)", act, ok, err)
	}

	oversizeLine := `{"type":"message","timestamp":"` + t2.Format(time.RFC3339Nano) + `","message":{"role":"assistant","content":"Done ` + strings.Repeat("x", scanBufferSize+1024) + `"}}` + "\n"
	appendFile(oversizeLine)
	act, ok, err = tracker.Poll(t2)
	if err != nil || !ok || !strings.HasPrefix(act.Description, "Done xxxx") || !act.At.Equal(t2) {
		t.Fatalf("oversize Poll = (%+v, %v, %v)", act, ok, err)
	}

	// Truncation is reported cleanly.
	if err := os.Truncate(path, 0); err != nil {
		t.Fatal(err)
	}
	if _, _, err := tracker.Poll(t2); !errors.Is(err, ErrSessionTruncated) {
		t.Fatalf("truncated Poll err = %v, want ErrSessionTruncated", err)
	}

	// Replacement is reported cleanly.
	if err := os.Rename(path, path+".old"); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(header), 0600); err != nil {
		t.Fatal(err)
	}
	if _, _, err := tracker.Poll(t2); !errors.Is(err, ErrSessionReplaced) {
		t.Fatalf("replaced Poll err = %v, want ErrSessionReplaced", err)
	}
}
