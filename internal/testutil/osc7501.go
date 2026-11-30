package testutil

import (
	"regexp"
	"slices"
	"strings"
	"testing"
)

var (
	tmuxOSC7501Pattern = regexp.MustCompile(`\x1bPtmux;\x1b\x1b\]7501;([^\x1b]+)\x1b\x1b\\\x1b\\`)
	osc7501IDPattern   = regexp.MustCompile(`^tasks/[0-9a-f]{32}$`)
)

// OSC7501Record holds the parsed fields of a tmux-wrapped OSC 7501 program
// status escape sequence emitted by tasks.
type OSC7501Record struct {
	State string
	ID    string
	App   string
}

// ParseTmuxOSC7501 extracts and validates all tmux-wrapped OSC 7501 program
// status records from raw terminal output.
func ParseTmuxOSC7501(t testing.TB, raw string) []OSC7501Record {
	t.Helper()
	matches := tmuxOSC7501Pattern.FindAllStringSubmatch(raw, -1)
	var records []OSC7501Record
	for _, match := range matches {
		fields := map[string]string{}
		for _, pair := range strings.Split(match[1], ":") {
			k, v, ok := strings.Cut(pair, "=")
			if !ok {
				t.Fatalf("malformed OSC 7501 field %q in %q", pair, match[0])
			}
			fields[k] = v
		}
		if len(fields) != 3 {
			t.Fatalf("unexpected OSC 7501 fields %v in %q", fields, match[0])
		}
		rec := OSC7501Record{
			State: fields["state"],
			ID:    fields["id"],
			App:   fields["app"],
		}
		if !osc7501IDPattern.MatchString(rec.ID) {
			t.Fatalf("unexpected OSC 7501 id %q in %q", rec.ID, match[0])
		}
		if rec.App != "tasks" {
			t.Fatalf("unexpected OSC 7501 app %q in %q", rec.App, match[0])
		}
		records = append(records, rec)
	}
	return records
}

// AssertOSC7501States verifies that raw contains exactly the expected sequence
// of OSC 7501 states with a single consistent ID and no unparsed 7501
// sequences remaining.
func AssertOSC7501States(t testing.TB, raw string, want ...string) {
	t.Helper()
	records := ParseTmuxOSC7501(t, raw)
	var got []string
	var id string
	for i, rec := range records {
		got = append(got, rec.State)
		if i == 0 {
			id = rec.ID
		} else if rec.ID != id {
			t.Fatalf("OSC 7501 id changed mid-run: %q -> %q (%+v)", id, rec.ID, records)
		}
	}
	if !slices.Equal(got, want) {
		t.Fatalf("OSC 7501 states = %q, want %q\nraw output: %q", got, want, raw)
	}
	// Ensure no unparsed 7501 sequences remain.
	stripped := tmuxOSC7501Pattern.ReplaceAllString(raw, "")
	if strings.Contains(stripped, "7501;") {
		t.Fatalf("found unparsed OSC 7501 sequence in %q", stripped)
	}
}
