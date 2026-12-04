package tail

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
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
		tracker.apply(entry, fallback)
	}

	assertActivity := func(t *testing.T, tracker *ActivityTracker, wantDesc string, wantAt time.Time) {
		t.Helper()
		got, ok := tracker.activity, tracker.hasActivity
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

func TestActivityTrackerPollMatchesApply(t *testing.T) {
	t.Parallel()
	t0 := time.Date(2026, 4, 1, 12, 0, 0, 0, time.UTC)
	ts := func(sec int) string {
		return t0.Add(time.Duration(sec) * time.Second).Format(time.RFC3339Nano)
	}

	bigText := strings.Repeat(`tool-output-line\n`, 4096)
	mediumText := strings.Repeat(`tool-output-line\n`, 128)
	bigThinking := strings.Repeat("chain-of-thought ", 4096)
	bigArgs := strings.Repeat("file-content-chunk ", 4096)
	bigBashOut := strings.Repeat(`stdout line\n`, 4096)
	bigBase64 := strings.Repeat("QUJDREVGR0hJSktMTU5PUA==", 4096)

	type step struct {
		line     string
		wantDesc string // optional explicit checkpoint when non-empty
	}
	steps := []step{
		// Session header and prompt.
		{`{"type":"session","version":3,"id":"s1","cwd":"/tmp","timestamp":"` + ts(0) + `"}`, "Starting session..."},
		{`{"type":"message","timestamp":"` + ts(1) + `","message":{"role":"user","content":"` + mediumText + `"}}`, "Sent prompt."},
		// Assistant with large thinking block and large toolCall arguments + large text (toolCall wins).
		{`{"type":"message","timestamp":"` + ts(2) + `","message":{"role":"assistant","content":[{"type":"thinking","thinking":"` + bigThinking + `"},{"type":"text","text":"` + mediumText + `"},{"type":"toolCall","id":"c1","name":"write","arguments":{"path":"big.go","content":"` + bigArgs + `"}},{"type":"toolCall","id":"c2","name":"bash","arguments":{"command":"go test"}}]}}`, "Running write, bash..."},
		// Tool result with huge text + base64 image content (content ignored by tracker).
		{`{"type":"message","timestamp":"` + ts(3) + `","message":{"role":"toolResult","toolCallId":"c1","toolName":"write","isError":false,"content":[{"type":"text","text":"` + bigText + `"},{"type":"image","data":"` + bigBase64 + `","mimeType":"image/png"}]}}`, "Running bash..."},
		// Second tool result with non-boolean truthy/falsy isError values.
		{`{"type":"message","timestamp":"` + ts(4) + `","message":{"role":"toolResult","toolCallId":"c2","toolName":"bash","isError":0,"content":"` + bigText + `"}}`, "Finished bash."},
		{`{"type":"message","timestamp":"` + ts(5) + `","message":{"role":"toolResult","toolCallId":"c3","toolName":"bash","isError":1,"content":"` + bigText + `"}}`, "bash reported an error (see `tasks tail`)."},
		{`{"type":"message","timestamp":"` + ts(6) + `","message":{"role":"toolResult","toolCallId":"c4","toolName":null,"isError":"yes","content":"err"}}`, "? reported an error (see `tasks tail`)."},
		{`{"type":"message","timestamp":"` + ts(7) + `","message":{"role":"toolResult","toolCallId":"c5","isError":0.0,"content":"ok"}}`, "Finished ?."},
		// Large bashExecution output with various exitCode/cancelled encodings.
		{`{"type":"message","timestamp":"` + ts(8) + `","message":{"role":"bashExecution","command":"go test ./...","exitCode":0,"output":"` + bigBashOut + `"}}`, "Ran bash: go test ./..."},
		{`{"type":"message","timestamp":"` + ts(9) + `","message":{"role":"bashExecution","command":"go test ./...","exitCode":0.0,"output":"` + bigBashOut + `"}}`, "Ran bash: go test ./..."},
		{`{"type":"message","timestamp":"` + ts(10) + `","message":{"role":"bashExecution","command":"go test ./...","exitCode":-0,"output":"` + bigBashOut + `"}}`, "Ran bash: go test ./..."},
		{`{"type":"message","timestamp":"` + ts(11) + `","message":{"role":"bashExecution","command":"go test ./...","exitCode":0e5,"output":"` + bigBashOut + `"}}`, "Ran bash: go test ./..."},
		{`{"type":"message","timestamp":"` + ts(12) + `","message":{"role":"bashExecution","command":"false","exitCode":1,"output":"` + bigBashOut + `"}}`, "bash reported an error (see `tasks tail`)."},
		{`{"type":"message","timestamp":"` + ts(13) + `","message":{"role":"bashExecution","command":"sleep 10","exitCode":0,"cancelled":true,"output":"` + bigBashOut + `"}}`, "bash reported an error (see `tasks tail`)."},
		{`{"type":"message","timestamp":"` + ts(14) + `","message":{"role":"bashExecution","exitCode":null,"cancelled":false,"output":"` + bigBashOut + `"}}`, "Finished bash."},
		// Assistant with large thinking only, then large base64 image only.
		{`{"type":"message","timestamp":"` + ts(15) + `","message":{"role":"assistant","content":[{"type":"thinking","thinking":"` + bigThinking + `"}]}}`, "Thinking..."},
		{`{"type":"message","timestamp":"` + ts(16) + `","message":{"role":"assistant","content":[{"type":"image","data":"` + bigBase64 + `","mimeType":"image/png"}]}}`, "[image]"},
		// Assistant errorMessage, stopReason (including non-string stopReason falling through to content), and ANSI sanitization.
		{`{"type":"message","timestamp":"` + ts(17) + `","message":{"role":"assistant","errorMessage":"\u001b[31mrate limit\u001b[0m\ndetails"}}`, "Error: rate limit"},
		{`{"type":"message","timestamp":"` + ts(18) + `","message":{"role":"assistant","errorMessage":"\u001b[31m","stopReason":"length","content":"ignored"}}`, "Pi stopped: length"},
		{`{"type":"message","timestamp":"` + ts(19) + `","message":{"role":"assistant","stopReason":123,"content":"non-string stopReason falls through"}}`, "non-string stopReason falls through"},
		{`{"type":"message","timestamp":"` + ts(19) + `","message":{"role":"assistant","content":"   \n\t  "}}`, "non-string stopReason falls through"},
		{`{"type":"message","timestamp":"` + ts(19) + `","message":{"role":"assistant","content":"before\u001b]0;title\nstill-osc\u0007after\nsecond"}}`, "beforeafter"},
		{`{"type":"message","timestamp":"` + ts(19) + `","message":{"role":"assistant","content":"before\u009d0;title\nstill-osc\u009cafter\nsecond"}}`, "beforeafter"},
		// Mixed non-object elements in content array and empty leading text block.
		{`{"type":"message","timestamp":"` + ts(20) + `","message":{"role":"assistant","content":[null,123,"ignored",{"type":"text","text":"   \n  "},{"type":"text","text":"second text wins"}]}}`, "second text wins"},
		// Unicode-escaped JSON keys/values.
		{`{"type":"\u006dessage","timestamp":"` + ts(21) + `","message":{"role":"\u0061ssistant","content":[{"type":"\u0074oolCall","id":"esc-1","name":"re\u0061d","arguments":{"path":"a"}}]}}`, "Running read..."},
		{`{"type":"message","timestamp":"` + ts(22) + `","message":{"role":"toolResult","toolCallId":"esc-1","toolName":"read","isError":false,"content":"ok"}}`, "Finished read."},
		// Dynamic display truthiness on custom and custom_message (absent vs false/null/0/empty vs truthy).
		{`{"type":"message","timestamp":"` + ts(23) + `","message":{"role":"custom","display":null,"content":"hidden-null"}}`, "Finished read."},
		{`{"type":"message","timestamp":"` + ts(24) + `","message":{"role":"custom","display":false,"content":"hidden-false"}}`, "Finished read."},
		{`{"type":"message","timestamp":"` + ts(25) + `","message":{"role":"custom","display":0,"content":"hidden-zero"}}`, "Finished read."},
		{`{"type":"message","timestamp":"` + ts(26) + `","message":{"role":"custom","display":"","content":"hidden-empty-str"}}`, "Finished read."},
		{`{"type":"message","timestamp":"` + ts(27) + `","message":{"role":"custom","display":[],"content":"hidden-empty-arr"}}`, "Finished read."},
		{`{"type":"message","timestamp":"` + ts(28) + `","message":{"role":"custom","display":{},"content":"hidden-empty-obj"}}`, "Finished read."},
		{`{"type":"message","timestamp":"` + ts(29) + `","message":{"role":"custom","content":"shown-absent-display"}}`, "shown-absent-display"},
		{`{"type":"message","timestamp":"` + ts(30) + `","message":{"role":"custom","display":[1],"customType":"ext","content":""}}`, "Extension ext"},
		{`{"type":"message","timestamp":"` + ts(31) + `","message":{"role":"custom","display":{"ok":true},"customType":null,"content":""}}`, "Extension ext"},
		{`{"type":"custom_message","timestamp":"` + ts(32) + `","display":0.0,"content":"hidden-custom-msg"}`, "Extension ext"},
		{`{"type":"custom_message","timestamp":"` + ts(33) + `","display":"yes","content":[{"type":"text","text":"shown custom_message"}]}`, "shown custom_message"},
		{`{"type":"custom_message","timestamp":"` + ts(34) + `","customType":42,"content":[]}`, "Extension 42"},
		// Compaction, branch_summary, model_change, thinking_level_change (including absent vs null vs non-string fields).
		{`{"type":"compaction","timestamp":"` + ts(35) + `","summary":"` + bigText + `"}`, "Compacted session."},
		{`{"type":"compaction","timestamp":"` + ts(36) + `","message":"non-object-message-still-applies"}`, "Compacted session."},
		{`{"type":"branch_summary","timestamp":"` + ts(37) + `","summary":"first line\nsecond"}`, "Branch summary: first line"},
		{`{"type":"branch_summary","timestamp":"` + ts(38) + `","summary":""}`, "Summarized branch."},
		{`{"type":"model_change","timestamp":"` + ts(39) + `","provider":"anthropic","modelId":"claude"}`, "Switched model to anthropic/claude."},
		{`{"type":"model_change","timestamp":"` + ts(40) + `","provider":null,"modelId":123}`, "Switched model to /123."},
		{`{"type":"model_change","timestamp":"` + ts(41) + `"}`, "Switched model to ?/?."},
		{`{"type":"thinking_level_change","timestamp":"` + ts(42) + `","thinkingLevel":"high"}`, "Set thinking level to high."},
		{`{"type":"thinking_level_change","timestamp":"` + ts(43) + `","thinkingLevel":null}`, "Set thinking level to ."},
		// Timestamps: Unix ms int, Unix ms float, nested message timestamp, fallback on invalid/0/negative.
		{`{"type":"message","timestamp":1775044802500,"message":{"role":"assistant","content":"ts int ms"}}`, "ts int ms"},
		{`{"type":"message","timestamp":1775044803500.5,"message":{"role":"assistant","content":"ts float ms"}}`, "ts float ms"},
		{`{"type":"message","timestamp":0,"message":{"role":"assistant","timestamp":1775044804500,"content":"ts nested ms"}}`, "ts nested ms"},
		{`{"type":"message","timestamp":-10,"message":{"role":"assistant","timestamp":"bad","content":"ts fallback"}}`, "ts fallback"},
		{`{"type":"message","timestamp":true,"message":{"role":"assistant","timestamp":null,"content":"ts bool fallback"}}`, "ts bool fallback"},
		// Malformed, non-object, invalid UTF-8, and trailing-garbage lines must all be ignored identically.
		{``, "ts bool fallback"},
		{`   `, "ts bool fallback"},
		{`null`, "ts bool fallback"},
		{`[]`, "ts bool fallback"},
		{`123`, "ts bool fallback"},
		{`"just a string"`, "ts bool fallback"},
		{`true`, "ts bool fallback"},
		{`{`, "ts bool fallback"},
		{`{"type":"message","message":"not-an-object"}`, "ts bool fallback"},
		{`{"type":"message","timestamp":"` + ts(50) + `","message":{"role":"user","content":"trailing"}} {}`, "ts bool fallback"},
		{`{"type":"message","timestamp":"` + ts(51) + `","message":{"role":"user","content":"trailing"}} garbage`, "ts bool fallback"},
		{"{\"type\":\"message\",\"timestamp\":\"" + ts(52) + "\",\"message\":{\"role\":\"user\",\"content\":\"bad-\xff-utf8\"}}", "ts bool fallback"},
		{string([]byte{0xff, 0xfe}), "ts bool fallback"},
		// Valid record after corruption must still be processed.
		{`{"type":"message","timestamp":"` + ts(60) + `","message":{"role":"assistant","content":"survived"}}`, "survived"},
	}

	dir := t.TempDir()
	path := filepath.Join(dir, "session.jsonl")
	if err := os.WriteFile(path, nil, 0600); err != nil {
		t.Fatal(err)
	}
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	pollTracker, err := NewActivityTracker(file)
	if err != nil {
		file.Close()
		t.Fatal(err)
	}
	defer pollTracker.Close()

	var applyTracker ActivityTracker

	for i, s := range steps {
		line := s.line
		f, err := os.OpenFile(path, os.O_WRONLY|os.O_APPEND, 0600)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := f.WriteString(line + "\n"); err != nil {
			f.Close()
			t.Fatal(err)
		}
		if err := f.Close(); err != nil {
			t.Fatal(err)
		}
		info, err := os.Stat(path)
		if err != nil {
			t.Fatal(err)
		}
		fallback := info.ModTime()

		gotAct, gotOK, err := pollTracker.Poll(t0)
		if err != nil {
			t.Fatalf("line %d: Poll error: %v", i, err)
		}

		if raw, decErr := decode([]byte(line + "\n")); decErr == nil {
			applyTracker.apply(raw, fallback)
		}
		wantAct, wantOK := applyTracker.activity, applyTracker.hasActivity

		if gotOK != wantOK || gotAct.Description != wantAct.Description || !gotAct.At.Equal(wantAct.At) {
			preview := line
			if len(preview) > 160 {
				preview = preview[:160] + "..."
			}
			t.Fatalf("line %d (%s): Poll = (%+v, %v), apply = (%+v, %v)", i, preview, gotAct, gotOK, wantAct, wantOK)
		}
		if s.wantDesc != "" && gotAct.Description != s.wantDesc {
			preview := line
			if len(preview) > 160 {
				preview = preview[:160] + "..."
			}
			t.Fatalf("line %d (%s): description = %q, want %q", i, preview, gotAct.Description, s.wantDesc)
		}
	}

	if cap(pollTracker.pending) > scanBufferSize {
		t.Fatalf("idle pending buffer retained %d bytes (> %d)", cap(pollTracker.pending), scanBufferSize)
	}

	final, ok, err := pollTracker.Poll(t0)
	if err != nil || !ok || final.Description != "survived" || !final.At.Equal(t0.Add(60*time.Second)) {
		t.Fatalf("final activity = (%+v, %v, %v)", final, ok, err)
	}
}

func TestActivityTrackerPollPartialOversizedLines(t *testing.T) {
	t.Parallel()
	t0 := time.Date(2026, 4, 1, 12, 0, 0, 0, time.UTC)
	t1 := t0.Add(2 * time.Second)
	t2 := t0.Add(4 * time.Second)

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

	appendFile := func(text string) {
		t.Helper()
		f, err := os.OpenFile(path, os.O_WRONLY|os.O_APPEND, 0600)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := f.WriteString(text); err != nil {
			f.Close()
			t.Fatal(err)
		}
		if err := f.Close(); err != nil {
			t.Fatal(err)
		}
	}

	if act, ok, err := tracker.Poll(t0); err != nil || !ok || act.Description != "Starting session..." {
		t.Fatalf("initial Poll = (%+v, %v, %v)", act, ok, err)
	}

	// Split an oversized line at the exact bufio scanBufferSize boundary.
	oversizeToolResult := `{"type":"message","timestamp":"` + t1.Format(time.RFC3339Nano) + `","message":{"role":"toolResult","toolCallId":"c1","toolName":"read","isError":false,"content":"` + strings.Repeat("a", scanBufferSize+4096) + `"}}` + "\n"
	appendFile(oversizeToolResult[:scanBufferSize])
	if act, ok, err := tracker.Poll(t1); err != nil || !ok || act.Description != "Starting session..." {
		t.Fatalf("partial exact-buffer Poll = (%+v, %v, %v)", act, ok, err)
	}
	if len(tracker.pending) != scanBufferSize {
		t.Fatalf("pending len = %d, want %d", len(tracker.pending), scanBufferSize)
	}

	appendFile(oversizeToolResult[scanBufferSize:])
	if act, ok, err := tracker.Poll(t1); err != nil || !ok || act.Description != "Finished read." || !act.At.Equal(t1) {
		t.Fatalf("completed exact-buffer Poll = (%+v, %v, %v)", act, ok, err)
	}
	if cap(tracker.pending) > scanBufferSize {
		t.Fatalf("idle pending buffer retained %d bytes (> %d)", cap(tracker.pending), scanBufferSize)
	}

	// Split an oversized line larger than scanBufferSize across two polls.
	oversizeBash := `{"type":"message","timestamp":"` + t2.Format(time.RFC3339Nano) + `","message":{"role":"bashExecution","command":"go test ./...","exitCode":0,"output":"` + strings.Repeat("b", scanBufferSize*2+1024) + `"}}` + "\n"
	split := scanBufferSize + 512
	appendFile(oversizeBash[:split])
	if act, ok, err := tracker.Poll(t2); err != nil || !ok || act.Description != "Finished read." {
		t.Fatalf("partial oversize Poll = (%+v, %v, %v)", act, ok, err)
	}
	appendFile(oversizeBash[split:])
	if act, ok, err := tracker.Poll(t2); err != nil || !ok || act.Description != "Ran bash: go test ./..." || !act.At.Equal(t2) {
		t.Fatalf("completed oversize Poll = (%+v, %v, %v)", act, ok, err)
	}
	if cap(tracker.pending) > scanBufferSize {
		t.Fatalf("idle pending buffer retained %d bytes (> %d)", cap(tracker.pending), scanBufferSize)
	}
}

func TestSingleLine(t *testing.T) {
	t.Parallel()
	largeTail := strings.Repeat("additional body line with details\n", 1000)

	for _, tc := range []struct {
		name  string
		input string
		want  string
	}{
		{
			name:  "empty",
			input: "",
			want:  "",
		},
		{
			name:  "whitespace only",
			input: "   \t\n \r\n\t  ",
			want:  "",
		},
		{
			name:  "pure ascii single line",
			input: "All checks passed.",
			want:  "All checks passed.",
		},
		{
			name:  "pure ascii collapses spaces and tabs",
			input: "  hello \t  world  ",
			want:  "hello world",
		},
		{
			name:  "pure ascii multiline with leading blank lines",
			input: "\n  \t \nImplemented TASKS-213.\n" + largeTail,
			want:  "Implemented TASKS-213.",
		},
		{
			name:  "crlf and embedded c0 controls",
			input: "hello\rworld\r\nsecond",
			want:  "helloworld",
		},
		{
			name:  "leading line with only stripped c0 controls",
			input: "\x00\x07\r\x7f\nsecond line\nthird",
			want:  "second line",
		},
		{
			name:  "utf8 without c1 controls",
			input: "Implemented — café 日本語 ✓ 🚀\n" + largeTail,
			want:  "Implemented — café 日本語 ✓ 🚀",
		},
		{
			name:  "utf8 with c2 lead byte",
			input: "copyright © 2026\nsecond",
			want:  "copyright © 2026",
		},
		{
			name:  "utf8 unicode spaces collapsed",
			input: "  \u3000héllo\u00a0world\nsecond",
			want:  "héllo world",
		},
		{
			name:  "invalid utf8 before newline",
			input: "a\xff\nb",
			want:  "a\ufffd",
		},
		{
			name:  "invalid raw 0x9b byte",
			input: "a\x9b31m\nb",
			want:  "a\ufffd31m",
		},
		{
			name:  "invalid lone 0xc2 byte before newline",
			input: "a\xc2\nb",
			want:  "a\ufffd",
		},
		{
			name:  "ansi csi sgr",
			input: "\x1b[1;31merror\x1b[0m: plain\nsecond",
			want:  "error: plain",
		},
		{
			name:  "ansi osc single line",
			input: "before\x1b]52;c;ZGF0YQ==\x07after\nsecond",
			want:  "beforeafter",
		},
		{
			name:  "multiline 7-bit osc with bel spanning lines",
			input: "before\x1b]0;title\nstill-osc\x07after\nsecond",
			want:  "beforeafter",
		},
		{
			name:  "multiline 7-bit osc with st spanning lines",
			input: "before\x1b]0;title\nstill-osc\x1b\\after\nsecond",
			want:  "beforeafter",
		},
		{
			name:  "multiline 7-bit csi spanning lines",
			input: "before\x1b[31\n;1mred\x1b[0m\nsecond",
			want:  "beforered",
		},
		{
			name:  "multiline 7-bit dcs spanning lines",
			input: "before\x1bPpayload\nmore\x1b\x1b\\after\nsecond",
			want:  "beforeafter",
		},
		{
			name:  "esc immediately before newline swallows newline",
			input: "hello\x1b\nworld\nthird",
			want:  "helloworld",
		},
		{
			name:  "whitespace and multiline osc before real line",
			input: "  \x1b]0;title\nstill-osc\x07\nactual line\nrest",
			want:  "actual line",
		},
		{
			name:  "leading empty lines before multiline osc",
			input: "\n\nhello\x1b]0;title\nignored\x07 world\nnext",
			want:  "hello world",
		},
		{
			name:  "escape sequence only on second line",
			input: "hello\n\x1b]0;title\nworld\x07",
			want:  "hello",
		},
		{
			name:  "c1 8-bit csi single line",
			input: "\u009b31mred\u009b0m\nsecond",
			want:  "red",
		},
		{
			name:  "multiline c1 8-bit csi spanning lines",
			input: "before\u009b31\n;1mred\u009b0m\nsecond",
			want:  "beforered",
		},
		{
			name:  "multiline c1 8-bit osc with st spanning lines",
			input: "before\u009d0;title\nstill-osc\u009cafter\nsecond",
			want:  "beforeafter",
		},
		{
			name:  "multiline c1 8-bit osc with bel spanning lines",
			input: "before\u009d0;title\nstill-osc\x07after\nsecond",
			want:  "beforeafter",
		},
		{
			name:  "multiline c1 8-bit dcs spanning lines",
			input: "a\u0090dcs\nline2\u009cb\nline3",
			want:  "ab",
		},
		{
			name:  "c1 nel control skipped",
			input: "   \u0085   \nsecond",
			want:  "second",
		},
		{
			name:  "unterminated osc on first line swallows following lines",
			input: "ok\x1b]0;unterminated\nsecond",
			want:  "ok",
		},
		{
			name:  "only unterminated osc returns empty",
			input: "\x1b]0;unterminated\nsecond",
			want:  "",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got := singleLine(tc.input)
			if got != tc.want {
				t.Fatalf("singleLine(%q) = %q; want %q", tc.input, got, tc.want)
			}
			if ref := singleLinePlain(tc.input); got != ref {
				t.Fatalf("singleLine(%q) = %q; singleLinePlain = %q", tc.input, got, ref)
			}
		})
	}
}

func TestSingleLineASCIIFastPathNoAllocs(t *testing.T) {
	largeMultiline := "\nImplemented TASKS-213 on branch `task/tasks-213`.\n\n" + strings.Repeat("details line with markdown content\n", 1000)
	for _, tc := range []struct {
		name  string
		input string
		want  string
	}{
		{
			name:  "single line",
			input: "Running bash...",
			want:  "Running bash...",
		},
		{
			name:  "large multiline",
			input: largeMultiline,
			want:  "Implemented TASKS-213 on branch `task/tasks-213`.",
		},
	} {
		if allocs := testing.AllocsPerRun(20, func() {
			if got := singleLine(tc.input); got != tc.want {
				t.Fatalf("singleLine(%s) = %q; want %q", tc.name, got, tc.want)
			}
		}); allocs != 0 {
			t.Fatalf("singleLine(%s) allocs = %v, want 0", tc.name, allocs)
		}
	}
}

func buildLargeSessionFixture(t testing.TB) string {
	t.Helper()
	t0 := time.Date(2026, 4, 1, 12, 0, 0, 0, time.UTC)
	ts := func(i int) string {
		return t0.Add(time.Duration(i) * time.Second).Format(time.RFC3339Nano)
	}
	var buf bytes.Buffer
	fmt.Fprintf(&buf, `{"type":"session","version":3,"id":"bench-session","cwd":"/tmp","timestamp":%q}`+"\n", ts(0))

	toolResultPayload := strings.Repeat("0123456789abcdef\n", 2048) // ~34 KiB
	toolArgsPayload := strings.Repeat("func example() { return }\n", 1024)
	thinkingPayload := strings.Repeat("evaluating candidate approaches ", 1024)
	bashOutputPayload := strings.Repeat("ok github.com/wincent/tasks/internal/tail\n", 1024)
	base64Payload := strings.Repeat("iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB", 2048) // ~64 KiB

	step := 1
	for range 20 {
		fmt.Fprintf(&buf, `{"type":"message","timestamp":%q,"message":{"role":"assistant","content":[{"type":"thinking","thinking":%q},{"type":"toolCall","id":"c1","name":"write","arguments":{"path":"internal/file.go","content":%q}}]}}`+"\n", ts(step), thinkingPayload, toolArgsPayload)
		step++
		fmt.Fprintf(&buf, `{"type":"message","timestamp":%q,"message":{"role":"toolResult","toolCallId":"c1","toolName":"write","isError":false,"content":[{"type":"text","text":%q}]}}`+"\n", ts(step), toolResultPayload)
		step++
		fmt.Fprintf(&buf, `{"type":"message","timestamp":%q,"message":{"role":"bashExecution","command":"go test ./...","exitCode":0,"output":%q}}`+"\n", ts(step), bashOutputPayload)
		step++
		fmt.Fprintf(&buf, `{"type":"message","timestamp":%q,"message":{"role":"assistant","content":[{"type":"image","data":%q,"mimeType":"image/png"}]}}`+"\n", ts(step), base64Payload)
		step++
	}
	fmt.Fprintf(&buf, `{"type":"message","timestamp":%q,"message":{"role":"assistant","content":[{"type":"text","text":"All checks passed."}]}}`+"\n", ts(step))

	path := filepath.Join(t.TempDir(), "large-session.jsonl")
	if err := os.WriteFile(path, buf.Bytes(), 0600); err != nil {
		t.Fatal(err)
	}
	return path
}

func BenchmarkActivityTrackerPollLargeSession(b *testing.B) {
	path := buildLargeSessionFixture(b)
	now := time.Date(2026, 4, 1, 13, 0, 0, 0, time.UTC)

	b.Run("typed-poll", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			file, err := os.Open(path)
			if err != nil {
				b.Fatal(err)
			}
			tracker, err := NewActivityTracker(file)
			if err != nil {
				file.Close()
				b.Fatal(err)
			}
			act, ok, err := tracker.Poll(now)
			if err != nil || !ok || act.Description != "All checks passed." {
				tracker.Close()
				b.Fatalf("Poll = (%+v, %v, %v)", act, ok, err)
			}
			if err := tracker.Close(); err != nil {
				b.Fatal(err)
			}
		}
	})

	b.Run("generic-decode-apply", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			file, err := os.Open(path)
			if err != nil {
				b.Fatal(err)
			}
			reader := bufio.NewReaderSize(file, scanBufferSize)
			var tracker ActivityTracker
			for {
				line, err := reader.ReadBytes('\n')
				if len(line) > 0 && line[len(line)-1] == '\n' {
					if entry, decErr := decode(line); decErr == nil {
						tracker.apply(entry, now)
					}
				}
				if err == io.EOF {
					break
				}
				if err != nil {
					file.Close()
					b.Fatal(err)
				}
			}
			act, ok := tracker.activity, tracker.hasActivity
			if !ok || act.Description != "All checks passed." {
				file.Close()
				b.Fatalf("apply = (%+v, %v)", act, ok)
			}
			if err := file.Close(); err != nil {
				b.Fatal(err)
			}
		}
	})
}
