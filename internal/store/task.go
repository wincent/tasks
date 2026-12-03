package store

import (
	"bytes"
	"cmp"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
)

var ticketNumber = regexp.MustCompile(`^(?:([A-Za-z][A-Za-z0-9]*)-)?([1-9][0-9]*)$`)

// ErrTaskNotFound means no task record exists for the requested number.
var ErrTaskNotFound = errors.New("task not found")

// ParseNumber validates the syntax; the CLI checks the optional prefix against
// the repository setting before dispatching the command.
func ParseNumber(value string) (Prefix, int, error) {
	match := ticketNumber.FindStringSubmatch(value)
	if match == nil {
		return "", 0, errors.New("expected a positive ticket number (for example, 1 or PREFIX-1)")
	}
	n, err := decimalNumber(match[2])
	return Prefix(strings.ToUpper(match[1])), n, err
}

func decimalNumber(digits string) (int, error) {
	n, err := strconv.Atoi(digits)
	if err != nil {
		return 0, fmt.Errorf("ticket number exceeds supported integer range: %w", err)
	}
	return n, nil
}

func (store *Store) matchTicket(name string) (digits, title string, ok bool) {
	prefix, digits, title, ok := parseTicketBaseRaw(name)
	if !ok || prefix != store.Prefix {
		return "", "", false
	}
	return digits, title, true
}

// ID returns the task identifier as recorded in its ticket filename.
func (task Task) ID() string {
	id, _, _ := strings.Cut(filepath.Base(task.Path), " ")
	return id
}

const filenameSlash = '\u2215' // DIVISION SLASH (∕), substitutes '/' in task filenames.

// ErrInvalidTitle describes the validation rules enforced by ValidTitle.
var ErrInvalidTitle = errors.New("title must be nonempty, single-line text without backslashes or U+2215 (∕)")

func ValidTitle(title string) bool {
	if title == "" || strings.TrimSpace(title) != title || !utf8.ValidString(title) {
		return false
	}
	for _, r := range title {
		if unicode.IsControl(r) || r == '\\' || r == filenameSlash {
			return false
		}
	}
	return true
}

func validFilenameTitle(title string) bool {
	if title == "" || strings.TrimSpace(title) != title || !utf8.ValidString(title) {
		return false
	}
	for _, r := range title {
		if unicode.IsControl(r) || r == '/' || r == '\\' {
			return false
		}
	}
	return true
}

func encodeFilenameTitle(title string) string {
	return strings.ReplaceAll(title, "/", string(filenameSlash))
}

func decodeFilenameTitle(segment string) string {
	return strings.ReplaceAll(segment, string(filenameSlash), "/")
}

func canonicalStatus(status string) (string, bool) {
	switch status {
	case "open":
		return "open", true
	case "active":
		return "active", true
	case "blocked":
		return "blocked", true
	case "done":
		return "done", true
	case "merged":
		return "merged", true
	case "closed":
		return "closed", true
	}
	return "", false
}

func ValidStatus(status string) bool {
	_, ok := canonicalStatus(status)
	return ok
}

var (
	errInvalidStatus = errors.New("expected exactly one Status: open, active, blocked, done, merged, or closed line")
	errInvalidTopic  = errors.New("expected at most one Topic: BRANCH line naming a local implementation branch")
)

func parseTitleHeader(header, id string) (string, error) {
	var title string
	found := false
	for line := range strings.SplitSeq(header, "\n") {
		line = strings.TrimSuffix(line, "\r")
		rest, ok := strings.CutPrefix(line, "# ")
		if !ok {
			continue
		}
		if found {
			return "", fmt.Errorf("expected exactly one '# %s: <title>' heading", id)
		}
		afterID, ok := strings.CutPrefix(rest, id)
		if !ok {
			return "", fmt.Errorf("expected '# %s: <title>' heading", id)
		}
		value, ok := strings.CutPrefix(afterID, ": ")
		if !ok {
			return "", fmt.Errorf("expected '# %s: <title>' heading", id)
		}
		if !ValidTitle(value) {
			return "", fmt.Errorf("invalid task title in '# %s: <title>' heading: %w", id, ErrInvalidTitle)
		}
		title = value
		found = true
	}
	if !found {
		return "", fmt.Errorf("missing '# %s: <title>' heading", id)
	}
	return title, nil
}

// Title reads and validates the canonical '# <ID>: <title>' heading from the
// task preamble.
func Title(content, id string) (string, error) {
	if hasMergeConflict(content) {
		return "", errors.New("unresolved merge conflict markers; resolve the task record before editing it")
	}
	header, _ := taskHeader(content)
	return parseTitleHeader(header, id)
}

func parseTaskRecord(content, id, base string) (string, string, error) {
	if hasMergeConflict(content) {
		return "", "", errors.New("unresolved merge conflict markers; resolve the task record before editing it")
	}
	header, _ := taskHeader(content)
	return parseTaskRecordHeader(header, id, base)
}

func parseTaskRecordBytes(data []byte, id, base string) (string, string, error) {
	if hasMergeConflictBytes(data) {
		return "", "", errors.New("unresolved merge conflict markers; resolve the task record before editing it")
	}
	header := string(taskHeaderBytes(data))
	title, status, err := parseTaskRecordHeader(header, id, base)
	if err != nil {
		return "", "", err
	}
	// Detach title from header in case the ticket had no "## " body delimiter
	// and header spans the full file.
	return strings.Clone(title), status, nil
}

func parseTaskRecordHeader(header, id, base string) (string, string, error) {
	var (
		title     string
		hasTitle  bool
		titleErr  error
		status    string
		statusErr error
		topic     string
		topicErr  error
	)
	for line := range strings.SplitSeq(header, "\n") {
		line = strings.TrimSuffix(line, "\r")
		if len(line) == 0 {
			continue
		}
		switch line[0] {
		case '#':
			rest, ok := strings.CutPrefix(line, "# ")
			if !ok || titleErr != nil {
				continue
			}
			if hasTitle {
				titleErr = fmt.Errorf("expected exactly one '# %s: <title>' heading", id)
				continue
			}
			afterID, ok := strings.CutPrefix(rest, id)
			if !ok {
				titleErr = fmt.Errorf("expected '# %s: <title>' heading", id)
				continue
			}
			value, ok := strings.CutPrefix(afterID, ": ")
			if !ok {
				titleErr = fmt.Errorf("expected '# %s: <title>' heading", id)
				continue
			}
			if !ValidTitle(value) {
				titleErr = fmt.Errorf("invalid task title in '# %s: <title>' heading: %w", id, ErrInvalidTitle)
				continue
			}
			title = value
			hasTitle = true
		case 'S':
			value, ok := strings.CutPrefix(line, "Status: ")
			if !ok || statusErr != nil {
				continue
			}
			if status != "" {
				statusErr = errInvalidStatus
				continue
			}
			canonical, valid := canonicalStatus(value)
			if !valid {
				statusErr = errInvalidStatus
				continue
			}
			status = canonical
		case 'T':
			value, ok := strings.CutPrefix(line, "Topic:")
			if !ok || topicErr != nil {
				continue
			}
			name, spaced := strings.CutPrefix(value, " ")
			if topic != "" || !spaced || !ValidTopic(name) {
				topicErr = errInvalidTopic
				continue
			}
			topic = name
		}
	}
	if titleErr != nil {
		return "", "", titleErr
	}
	if !hasTitle {
		return "", "", fmt.Errorf("missing '# %s: <title>' heading", id)
	}
	if expected := TaskFilename(id, title); base != expected {
		return "", "", fmt.Errorf("heading title %q does not match filename %q (expected %q)", title, base, expected)
	}
	if statusErr != nil {
		return "", "", statusErr
	}
	if status == "" {
		return "", "", errInvalidStatus
	}
	if topicErr != nil {
		return "", "", topicErr
	}
	return title, status, nil
}

func parseStatusHeader(header string) (string, error) {
	var status string
	for line := range strings.SplitSeq(header, "\n") {
		line = strings.TrimSuffix(line, "\r")
		value, ok := strings.CutPrefix(line, "Status: ")
		if !ok {
			continue
		}
		if status != "" {
			return "", errInvalidStatus
		}
		canonical, valid := canonicalStatus(value)
		if !valid {
			return "", errInvalidStatus
		}
		status = canonical
	}
	if status == "" {
		return "", errInvalidStatus
	}
	return status, nil
}

var (
	topicLinePrefix = []byte("Topic:")
	newlineByte     = []byte{'\n'}
	crByte          = []byte{'\r'}
	spaceByte       = []byte{' '}
)

func parseTopicHeaderBytes(header []byte) (string, error) {
	var topic string
	for line := range bytes.SplitSeq(header, newlineByte) {
		line = bytes.TrimSuffix(line, crByte)
		value, found := bytes.CutPrefix(line, topicLinePrefix)
		if !found {
			continue
		}
		nameBytes, spaced := bytes.CutPrefix(value, spaceByte)
		if topic != "" || !spaced {
			return "", errInvalidTopic
		}
		name := string(nameBytes)
		if !ValidTopic(name) {
			return "", errInvalidTopic
		}
		topic = name
	}
	return topic, nil
}

func parseTopicHeader(header string) (string, error) {
	var topic string
	for line := range strings.SplitSeq(header, "\n") {
		line = strings.TrimSuffix(line, "\r")
		value, found := strings.CutPrefix(line, "Topic:")
		if !found {
			continue
		}
		name, spaced := strings.CutPrefix(value, " ")
		if topic != "" || !spaced || !ValidTopic(name) {
			return "", errInvalidTopic
		}
		topic = name
	}
	return topic, nil
}

func parseTaskMetadata(content string) (string, string, error) {
	if hasMergeConflict(content) {
		return "", "", errors.New("unresolved merge conflict markers; resolve the task record before editing it")
	}
	header, _ := taskHeader(content)
	status, err := parseStatusHeader(header)
	if err != nil {
		return "", "", err
	}
	topic, err := parseTopicHeader(header)
	if err != nil {
		return "", "", err
	}
	return status, topic, nil
}

func Status(content string) (string, error) {
	if hasMergeConflict(content) {
		return "", errors.New("unresolved merge conflict markers; resolve the task record before editing it")
	}
	header, _ := taskHeader(content)
	return parseStatusHeader(header)
}

func WithStatus(content, status string) (string, error) {
	if !ValidStatus(status) {
		return "", errors.New("invalid target status")
	}
	if _, err := Status(content); err != nil {
		return "", err
	}
	header, body := taskHeader(content)
	lines := strings.Split(header, "\n")
	for i, line := range lines {
		stripped, hasCR := strings.CutSuffix(line, "\r")
		if strings.HasPrefix(stripped, "Status: ") {
			if hasCR {
				lines[i] = "Status: " + status + "\r"
			} else {
				lines[i] = "Status: " + status
			}
			break
		}
	}
	return strings.Join(lines, "\n") + body, nil
}

// TaskFilename builds the literal filename for a task record, substituting
// '/' with U+2215 (∕) so titles with slashes map 1:1 to root filenames.
func TaskFilename(id, title string) string {
	return fmt.Sprintf("%s %s.md", id, encodeFilenameTitle(title))
}

func contentEOL(content string) string {
	if strings.Contains(content, "\r\n") {
		return "\r\n"
	}
	return "\n"
}

func normalizeLF(text string) string {
	return strings.ReplaceAll(text, "\r\n", "\n")
}

// WithTitle updates the top-level Markdown heading in the task preamble while
// preserving status, topic, description, comments, and line endings.
func WithTitle(content, id, title string) (string, error) {
	if !ValidTitle(title) {
		return "", ErrInvalidTitle
	}
	if _, _, err := parseTaskMetadata(content); err != nil {
		return "", err
	}
	header, rest := taskHeader(content)
	heading := "# " + id + ": " + title
	lines := strings.Split(header, "\n")
	for i, line := range lines {
		stripped, hasCR := strings.CutSuffix(line, "\r")
		if strings.HasPrefix(stripped, "# ") {
			if stripped == heading {
				return content, nil
			}
			if hasCR {
				lines[i] = heading + "\r"
			} else {
				lines[i] = heading
			}
			return strings.Join(lines, "\n") + rest, nil
		}
	}
	eol := contentEOL(content)
	return heading + eol + eol + strings.TrimLeft(content, "\r\n"), nil
}

// WithDescription replaces the task's ## Description body while preserving all
// metadata and other sections (such as comments and run results).
func WithDescription(content, body string) (string, error) {
	if !utf8.ValidString(body) {
		return "", errors.New("task text must be UTF-8")
	}
	trimmed := strings.TrimSpace(body)
	if trimmed == "" {
		return "", errors.New("task text must not be empty")
	}
	if _, _, err := parseTaskMetadata(content); err != nil {
		return "", err
	}

	var fence markdownFence
	descLineStart, descLineEnd, nextSectionStart := -1, -1, len(content)
	descEOL := contentEOL(content)
	for offset := 0; offset < len(content); {
		nl := strings.IndexByte(content[offset:], '\n')
		var lineEnd, nextOffset int
		if nl < 0 {
			lineEnd = len(content)
			nextOffset = len(content)
		} else {
			lineEnd = offset + nl
			nextOffset = lineEnd + 1
		}
		rawLine := content[offset:lineEnd]
		line, hasCR := strings.CutSuffix(rawLine, "\r")
		if !fence.step(line) {
			if descLineStart < 0 {
				if strings.TrimRight(line, " \t") == "## Description" {
					descLineStart = offset
					descLineEnd = nextOffset
					if hasCR {
						descEOL = "\r\n"
					} else if nl >= 0 {
						descEOL = "\n"
					}
				}
			} else if strings.HasPrefix(line, "## ") {
				nextSectionStart = offset
				break
			}
		}
		offset = nextOffset
	}

	normalized := normalizeLF(trimmed)
	formatted := normalized
	if descEOL == "\r\n" {
		formatted = strings.ReplaceAll(normalized, "\n", "\r\n")
	}

	var updated string
	if descLineStart >= 0 {
		existing := content[descLineEnd:nextSectionStart]
		if strings.TrimSpace(normalizeLF(existing)) == normalized {
			return content, nil
		}
		if nextSectionStart < len(content) {
			updated = content[:descLineStart] + "## Description" + descEOL + descEOL + formatted + descEOL + descEOL + content[nextSectionStart:]
		} else {
			updated = content[:descLineStart] + "## Description" + descEOL + descEOL + formatted + descEOL
		}
	} else {
		header, rest := taskHeader(content)
		if rest == "" {
			updated = strings.TrimRight(content, "\r\n") + descEOL + descEOL + "## Description" + descEOL + descEOL + formatted + descEOL
		} else {
			updated = strings.TrimRight(header, "\r\n") + descEOL + descEOL + "## Description" + descEOL + descEOL + formatted + descEOL + descEOL + strings.TrimLeft(rest, "\r\n")
		}
	}
	if _, _, err := parseTaskMetadata(updated); err != nil {
		return "", err
	}
	return updated, nil
}

// ValidTopic accepts local branch names other than the shared metadata branch.
func ValidTopic(name string) bool {
	if !utf8.ValidString(name) || strings.HasPrefix(name, "refs/") || strings.EqualFold("refs/heads/"+name, Branch) {
		return false
	}
	for _, r := range name {
		if unicode.IsControl(r) {
			return false
		}
	}
	return git.ValidBranchName(name)
}

// Topic reads the optional destination from the task preamble. An empty result
// means the repository's default target branch.
func Topic(content string) (string, error) {
	if hasMergeConflict(content) {
		return "", errors.New("unresolved merge conflict markers; resolve the task record first")
	}
	header, _ := taskHeader(content)
	return parseTopicHeader(header)
}

// topicBytes reads the optional destination from raw task bytes without copying
// the full file into a string. An empty result means the repository's default
// target branch.
func topicBytes(content []byte) (string, error) {
	if hasMergeConflictBytes(content) {
		return "", errors.New("unresolved merge conflict markers; resolve the task record first")
	}
	return parseTopicHeaderBytes(taskHeaderBytes(content))
}

var taskBodyMarker = []byte("\n## ")

// Task metadata is in the preamble, not in Markdown notes.
func taskHeader(content string) (string, string) {
	if i := strings.Index(content, "\n## "); i >= 0 {
		return content[:i], content[i:]
	}
	return content, ""
}

func taskHeaderBytes(content []byte) []byte {
	if i := bytes.Index(content, taskBodyMarker); i >= 0 {
		return content[:i]
	}
	return content
}

type Activity struct {
	Worktree    string  `json:"worktree"`
	SessionID   *string `json:"session_id"`
	SessionFile string  `json:"session,omitempty"`
}

type Task struct {
	Number   int        `json:"number"`
	Title    string     `json:"title"`
	Status   string     `json:"status"`
	Path     string     `json:"path"`
	Archived bool       `json:"archived"`
	Content  string     `json:"-"`
	Activity []Activity `json:"activity,omitempty"`
}

// Read locates an explicit task number, including archived records, without
// requiring valid status. It refuses to resolve missing committed records and
// never follows symlinks or opens special files.
func (store *Store) Read(number int) (Task, error) {
	return store.read(number, true, false)
}

// ReadForDisplay locates an explicit task number, including archived records.
// A unique working-tree record can be shown even if its committed path is gone.
func (store *Store) ReadForDisplay(number int) (Task, error) {
	return store.read(number, true, true)
}

func (store *Store) read(number int, includeArchived, forDisplay bool) (Task, error) {
	head, err := store.Head()
	if err != nil {
		return Task{}, err
	}
	var selected []taskEntry
	if store.prospective {
		selected, err = store.committedTicketEntries(store.revision, number, includeArchived)
		if err != nil {
			return Task{}, err
		}
	} else {
		dirs := []string{""}
		if includeArchived {
			dirs = append(dirs, archiveBucket(number))
		}
		for _, dir := range dirs {
			entries, err := store.readFilesystemTicketEntries(dir, number)
			if err != nil {
				return Task{}, err
			}
			selected = append(selected, entries...)
		}
	}
	missing := ""
	if !store.prospective && head.ID != (git.ID{}) && (!forDisplay || len(selected) == 0) {
		// A committed record missing locally is not a legacy task with no
		// record. In particular, cleanup must not fall back to the default target branch.
		committed, err := store.committedTicketEntries(head.ID, number, includeArchived)
		if err != nil {
			return Task{}, err
		}
		for _, entry := range committed {
			if !slices.ContainsFunc(selected, func(other taskEntry) bool { return other.name == entry.name }) {
				missing = entry.name
			}
		}
	}
	return store.finishRead(store.Prefix, number, selected, missing)
}

func (store *Store) committedTicketEntries(revision git.ID, number int, includeArchived bool) ([]taskEntry, error) {
	bucket := ""
	if includeArchived {
		bucket = archiveBucket(number)
	}
	prefix := store.Prefix.ID(number) + " "
	entries, err := store.Repository.TreeTicketEntries(revision, bucket, prefix)
	if err != nil {
		return nil, err
	}
	if len(entries) == 0 {
		return nil, nil
	}
	result := make([]taskEntry, 0, len(entries))
	for _, entry := range entries {
		base := entry.Name
		if slash := strings.LastIndexByte(entry.Name, '/'); slash >= 0 {
			base = entry.Name[slash+1:]
		}
		ticketPrefix, n, _, ok := parseTicketBase(base)
		if !ok || ticketPrefix != store.Prefix || n != number {
			continue
		}
		te := entry
		te.Name = base
		result = append(result, taskEntry{
			name:      filepath.FromSlash(entry.Name),
			tree:      te,
			directory: entry.Mode == 0040000,
		})
	}
	return result, nil
}

func (store *Store) finishRead(prefix Prefix, number int, selected []taskEntry, missing string) (Task, error) {
	switch {
	case len(selected) > 1:
		return Task{}, fmt.Errorf("expected one %s task in the shared store; found %d", prefix.ID(number), len(selected))
	case len(selected) != 0 && missing != "":
		return Task{}, fmt.Errorf("ambiguous %s: %s is committed but missing from the shared checkout", prefix.ID(number), missing)
	case missing != "":
		return Task{}, fmt.Errorf("%s is missing from the shared checkout; restore it before retrying", missing)
	case len(selected) == 0:
		return Task{}, fmt.Errorf("expected one %s task in the shared store; found 0: %w", prefix.ID(number), ErrTaskNotFound)
	}
	entry := selected[0]
	path := filepath.Join(store.Path, entry.name)
	_, _, rawTitle, ok := parseTicketBase(filepath.Base(entry.name))
	if !ok || !validFilenameTitle(rawTitle) {
		return Task{}, fmt.Errorf("%s: invalid task title", path)
	}
	data, err := store.readTaskEntry(entry, store.prospective, true)
	if err != nil {
		return Task{}, fmt.Errorf("%s: %w", path, err)
	}
	content := string(data)
	title, err := Title(content, prefix.ID(number))
	if err != nil {
		title = decodeFilenameTitle(rawTitle)
	}
	return Task{Number: number, Title: title, Path: path, Content: content, Archived: filepath.Dir(entry.name) != "."}, nil
}

func parseTicketBaseRaw(base string) (Prefix, string, string, bool) {
	if !strings.HasSuffix(base, ".md") {
		return "", "", "", false
	}
	space := strings.IndexByte(base, ' ')
	if space <= 0 {
		return "", "", "", false
	}
	title := base[space+1 : len(base)-len(".md")]
	if title == "" || strings.IndexByte(title, '\n') >= 0 {
		return "", "", "", false
	}
	id := base[:space]
	dash := strings.IndexByte(id, '-')
	if dash <= 0 || dash == len(id)-1 {
		return "", "", "", false
	}
	prefix := id[:dash]
	if prefix[0] < 'A' || prefix[0] > 'Z' {
		return "", "", "", false
	}
	for i := 1; i < len(prefix); i++ {
		c := prefix[i]
		if !((c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')) {
			return "", "", "", false
		}
	}
	digits := id[dash+1:]
	if digits[0] < '1' || digits[0] > '9' {
		return "", "", "", false
	}
	for i := 1; i < len(digits); i++ {
		if digits[i] < '0' || digits[i] > '9' {
			return "", "", "", false
		}
	}
	return Prefix(prefix), digits, title, true
}

func parseTicketBase(base string) (Prefix, int, string, bool) {
	prefix, digits, title, ok := parseTicketBaseRaw(base)
	if !ok {
		return "", 0, "", false
	}
	n, err := strconv.Atoi(digits)
	if err != nil {
		return "", 0, "", false
	}
	return prefix, n, title, true
}

type dirIndex struct {
	byName   map[string]taskEntry
	byTicket map[ticketKey][]taskEntry
}

func indexDirEntries(entries []taskEntry) *dirIndex {
	idx := &dirIndex{
		byName:   make(map[string]taskEntry, len(entries)),
		byTicket: make(map[ticketKey][]taskEntry, len(entries)),
	}
	for _, entry := range entries {
		idx.byName[entry.name] = entry
		prefix, n, _, ok := parseTicketBase(filepath.Base(entry.name))
		if !ok {
			continue
		}
		key := ticketKey{prefix: prefix, number: n}
		idx.byTicket[key] = append(idx.byTicket[key], entry)
	}
	return idx
}

// TicketSnapshot caches directory scans and ticket-number indexes for root and
// touched archive buckets across a single read-only batch pass, keeping M
// ticket lookups in a store with N tasks O(N + M) instead of O(M * N).
type TicketSnapshot struct {
	store          *Store
	head           git.ID
	working        map[string]*dirIndex
	committed      map[string]*dirIndex
	workingScans   int
	committedScans int
}

// TicketSnapshot creates a snapshot-backed reader pinned to head for batch
// ticket lookups without rescanning directories or committed trees per ticket.
func (store *Store) TicketSnapshot(head git.ID) *TicketSnapshot {
	return &TicketSnapshot{
		store:     store,
		head:      head,
		working:   make(map[string]*dirIndex),
		committed: make(map[string]*dirIndex),
	}
}

func (s *TicketSnapshot) dir(dir string, committed bool) (*dirIndex, error) {
	if committed {
		if s.store.prospective && s.head == s.store.revision {
			return s.dir(dir, false)
		}
		if s.head == (git.ID{}) {
			return nil, errors.New("committed snapshot requires a non-zero revision")
		}
		if idx, ok := s.committed[dir]; ok {
			return idx, nil
		}
		entries, err := s.store.entries(dir, s.head)
		if err != nil {
			return nil, err
		}
		idx := indexDirEntries(entries)
		s.committed[dir] = idx
		s.committedScans++
		return idx, nil
	}
	if idx, ok := s.working[dir]; ok {
		return idx, nil
	}
	var (
		entries []taskEntry
		err     error
	)
	if s.store.revision == (git.ID{}) {
		entries, _, err = s.store.readFilesystemEntries(dir, false)
	} else {
		entries, err = s.store.entries(dir, s.store.revision)
	}
	if err != nil {
		return nil, err
	}
	idx := indexDirEntries(entries)
	s.working[dir] = idx
	s.workingScans++
	return idx, nil
}

// Read locates an explicit task number using the cached directory and tree
// indexes, preserving Store.Read's missing-committed-record checks and errors.
func (s *TicketSnapshot) Read(number int) (Task, error) {
	return s.read(s.store.Prefix, number, true, false)
}

// ReadForDisplay locates an explicit task number for display using the cached
// directory and tree indexes.
func (s *TicketSnapshot) ReadForDisplay(number int) (Task, error) {
	return s.read(s.store.Prefix, number, true, true)
}

// ReadWorking resolves an unarchived task using the cached directory and tree
// indexes.
func (s *TicketSnapshot) ReadWorking(number int) (Task, error) {
	return s.readWorking(s.store.Prefix, number)
}

func (s *TicketSnapshot) read(prefix Prefix, number int, includeArchived, forDisplay bool) (Task, error) {
	dirs := []string{""}
	if includeArchived {
		dirs = append(dirs, archiveBucket(number))
	}
	key := ticketKey{prefix: prefix, number: number}
	var selected []taskEntry
	for _, dir := range dirs {
		idx, err := s.dir(dir, false)
		if err != nil {
			return Task{}, err
		}
		selected = append(selected, idx.byTicket[key]...)
	}
	missing := ""
	if !s.store.prospective && (!forDisplay || len(selected) == 0) {
		for _, dir := range dirs {
			idx, err := s.dir(dir, true)
			if err != nil {
				return Task{}, err
			}
			for _, entry := range idx.byTicket[key] {
				if !slices.ContainsFunc(selected, func(other taskEntry) bool { return other.name == entry.name }) {
					missing = entry.name
				}
			}
		}
	}
	return s.store.finishRead(prefix, number, selected, missing)
}

func (s *TicketSnapshot) readWorking(prefix Prefix, number int) (Task, error) {
	task, err := s.read(prefix, number, true, false)
	if err == nil && task.Archived {
		return Task{}, fmt.Errorf("%s is archived; run 'tasks unarchive %s' first", task.ID(), task.ID())
	}
	return task, err
}

func (s *TicketSnapshot) cachedCommittedEntry(path string) (git.TreeEntry, bool) {
	if s == nil {
		return git.TreeEntry{}, false
	}
	dir := filepath.Dir(path)
	if dir == "." {
		dir = ""
	}
	if dir != "" && !validArchiveBucket(dir) {
		return git.TreeEntry{}, false
	}
	cache := s.committed
	if s.store.prospective && s.head == s.store.revision {
		cache = s.working
	}
	idx, ok := cache[dir]
	if !ok {
		return git.TreeEntry{}, false
	}
	te, ok := idx.byName[path]
	if !ok {
		return git.TreeEntry{}, false
	}
	return git.TreeEntry{Name: path, ID: te.tree.ID, Mode: te.tree.Mode}, true
}

func (s *TicketSnapshot) committedEntry(path string) (git.TreeEntry, error) {
	dir := filepath.Dir(path)
	if dir == "." {
		dir = ""
	}
	if dir == "" || validArchiveBucket(dir) {
		idx, err := s.dir(dir, true)
		if err != nil {
			return git.TreeEntry{}, err
		}
		if te, ok := idx.byName[path]; ok {
			return git.TreeEntry{Name: path, ID: te.tree.ID, Mode: te.tree.Mode}, nil
		}
	}
	return s.store.Repository.Entry(s.head, path)
}

// ReadWorking resolves a task for execution or mutation, not just inspection.
func (store *Store) ReadWorking(number int) (Task, error) {
	task, err := store.Read(number)
	if err == nil && task.Archived {
		return Task{}, fmt.Errorf("%s is archived; run 'tasks unarchive %s' first", task.ID(), task.ID())
	}
	return task, err
}

// RelativePath is the literal ticket path in the metadata checkout.
func (store *Store) RelativePath(task Task) string {
	path, _ := filepath.Rel(store.Path, task.Path)
	return path
}

// ReadLatest reads the highest-numbered unarchived task for display without
// requiring valid task status.
func (store *Store) ReadLatest() (Task, error) {
	entries, err := store.entries("", store.revision)
	if err != nil {
		return Task{}, err
	}
	latest := 0
	for _, entry := range entries {
		digits, _, ok := store.matchTicket(entry.name)
		if !ok {
			continue
		}
		n, err := decimalNumber(digits)
		if err != nil {
			return Task{}, err
		}
		latest = max(latest, n)
	}
	if latest == 0 {
		return Task{}, errors.New("no tasks in the shared store")
	}
	return store.read(latest, false, true)
}

func (store *Store) scanFull(includeArchived bool) ([]Task, error) {
	return store.scan(includeArchived, true)
}

// ScanSummaries scans task metadata with the same strict validation as scanFull
// without retaining full Markdown Content on returned Task values.
func (store *Store) ScanSummaries(includeArchived bool) ([]Task, error) {
	return store.scan(includeArchived, false)
}

func (store *Store) scan(includeArchived, includeContent bool) ([]Task, error) {
	entries, err := store.entries("", store.revision)
	if err != nil {
		return nil, err
	}
	var failures []error
	if includeArchived {
		archived, err := store.archiveEntries(store.revision)
		entries = append(entries, archived...)
		if err != nil {
			failures = append(failures, err)
		}
	}
	return store.scanEntries(entries, failures, func(entry taskEntry, _, id, base string) (string, string, string, error) {
		data, err := store.readTaskEntry(entry, store.prospective, false)
		if err != nil {
			return "", "", "", err
		}
		if !includeContent {
			title, status, err := parseTaskRecordBytes(data, id, base)
			if err != nil {
				return "", "", "", err
			}
			return title, status, "", nil
		}
		content := string(data)
		title, status, err := parseTaskRecord(content, id, base)
		if err != nil {
			return "", "", "", err
		}
		return title, status, content, nil
	})
}

type scanSlot struct {
	entry    taskEntry
	number   int
	path     string
	id       string
	base     string
	archived bool
}

type scanSkeleton struct {
	slots     []scanSlot
	failures  []error
	staticErr error
}

func (store *Store) buildScanSkeleton(entries []taskEntry, failures []error) scanSkeleton {
	slots := make([]scanSlot, 0, len(entries))
	seen := make(map[int]string, len(entries))
	var duplicates map[int]bool
	for _, entry := range entries {
		base := filepath.Base(entry.name)
		if strings.HasPrefix(base, ".") || (entry.directory && (entry.name == artifactStorage || entry.name == archiveDirectory)) {
			continue
		}
		path := filepath.Join(store.Path, entry.name)
		digits, rawTitle, ok := store.matchTicket(base)
		if !ok {
			failures = append(failures, fmt.Errorf("%s: expected '%s-<positive number> <title>.md'", path, store.Prefix))
			continue
		}
		n, err := decimalNumber(digits)
		if err != nil {
			failures = append(failures, err)
			continue
		}
		archived := entry.name != base
		if !inTicketLocation(entry.name, n) {
			failures = append(failures, fmt.Errorf("%s: expected archive bucket %s", path, archiveBucket(n)))
			continue
		}
		if previous, ok := seen[n]; ok {
			if duplicates == nil {
				duplicates = map[int]bool{}
			}
			duplicates[n] = true
			failures = append(failures, fmt.Errorf("%s: duplicate %s (also %s)", path, store.Prefix.ID(n), previous))
			continue
		}
		seen[n] = path
		if !validFilenameTitle(rawTitle) {
			failures = append(failures, fmt.Errorf("%s: invalid task title", path))
			continue
		}
		slots = append(slots, scanSlot{
			entry:    entry,
			number:   n,
			path:     path,
			id:       store.Prefix.ID(n),
			base:     base,
			archived: archived,
		})
	}
	// Neither side of an ambiguous ticket number is authoritative, including
	// when a caller elects to display partial results alongside scan errors.
	if len(duplicates) > 0 {
		valid := slots[:0]
		for _, slot := range slots {
			if !duplicates[slot.number] {
				valid = append(valid, slot)
			}
		}
		clear(slots[len(valid):])
		slots = valid
	}
	slices.SortFunc(slots, func(a, b scanSlot) int {
		return cmp.Compare(a.number, b.number)
	})
	return scanSkeleton{
		slots:     slots,
		failures:  failures,
		staticErr: errors.Join(failures...),
	}
}

func (store *Store) scanEntries(entries []taskEntry, failures []error, readEntry func(entry taskEntry, path, id, base string) (title, status, content string, err error)) ([]Task, error) {
	skeleton := store.buildScanSkeleton(entries, failures)
	tasks := make([]Task, 0, len(skeleton.slots))
	var combinedFailures []error
	for _, slot := range skeleton.slots {
		title, status, content, err := readEntry(slot.entry, slot.path, slot.id, slot.base)
		if err != nil {
			if combinedFailures == nil && len(skeleton.failures) > 0 {
				combinedFailures = append(make([]error, 0, len(skeleton.failures)+1), skeleton.failures...)
			}
			combinedFailures = append(combinedFailures, fmt.Errorf("%s: %w", slot.path, err))
			continue
		}
		tasks = append(tasks, Task{
			Number:   slot.number,
			Title:    title,
			Status:   status,
			Path:     slot.path,
			Content:  content,
			Archived: slot.archived,
		})
	}
	if len(combinedFailures) == 0 {
		return tasks, skeleton.staticErr
	}
	return tasks, errors.Join(combinedFailures...)
}

type cachedTaskEntry struct {
	info   os.FileInfo
	title  string
	status string
	err    error
}

// ScanCache caches unarchived task summaries (all Task fields except Content)
// across repeated read-only scans such as `tasks status --watch`. Cached file
// entries and pre-parsed directory skeletons are cached and reused only when
// state.SameVersion matches and state.VersionSettled confirms their timestamps
// are outside the racy-stat window (cached directory skeletons additionally
// require matching opened-directory metadata), falling back to fail-closed
// reads on any change.
type ScanCache struct {
	prefix      Prefix
	path        string
	prospective bool
	revision    git.ID
	prospTasks  []Task
	prospErr    error

	dirInfo        os.FileInfo
	dirSkeleton    scanSkeleton
	files          map[string]cachedTaskEntry
	dirReads       int
	skeletonBuilds int
	fileReads      int
	now            func() time.Time
	beforeReadDir  func()
}

func (c *ScanCache) clearDirCache() {
	c.dirInfo = nil
	c.dirSkeleton = scanSkeleton{}
}

func (c *ScanCache) currentTime() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

func (c *ScanCache) readSlot(slot scanSlot, capturedAt time.Time) (string, string, error) {
	if curInfo, statErr := os.Lstat(slot.path); statErr == nil && curInfo.Mode().IsRegular() {
		if prev, ok := c.files[slot.entry.name]; ok && state.SameVersion(prev.info, curInfo) && state.VersionSettled(curInfo, capturedAt) {
			return prev.title, prev.status, prev.err
		}
	}
	c.fileReads++
	data, info, readErr := regularContentsInfo(slot.path)
	if readErr != nil {
		delete(c.files, slot.entry.name)
		return "", "", readErr
	}
	if data == nil {
		delete(c.files, slot.entry.name)
		return "", "", errors.New("task disappeared while reading")
	}
	var title, status string
	var parseErr error
	if !utf8.Valid(data) {
		parseErr = errors.New("task must be UTF-8")
	} else {
		title, status, parseErr = parseTaskRecordBytes(data, slot.id, slot.base)
	}
	if info != nil && state.VersionSettled(info, capturedAt) {
		if c.files == nil {
			c.files = map[string]cachedTaskEntry{}
		}
		c.files[slot.entry.name] = cachedTaskEntry{info: info, title: title, status: status, err: parseErr}
	} else {
		delete(c.files, slot.entry.name)
	}
	return title, status, parseErr
}

// ScanSummaries scans unarchived tasks in store, reusing cached metadata for
// unchanged files. Returned Task values omit Content.
func (c *ScanCache) ScanSummaries(store *Store) ([]Task, error) {
	if store.prospective {
		if c.prospective && c.prefix == store.Prefix && c.path == store.Path && c.revision == store.revision {
			return slices.Clone(c.prospTasks), c.prospErr
		}
		tasks, err := store.ScanSummaries(false)
		c.prospective = true
		c.prefix = store.Prefix
		c.path = store.Path
		c.revision = store.revision
		c.prospTasks = tasks
		c.prospErr = err
		c.clearDirCache()
		c.files = nil
		return slices.Clone(tasks), err
	}

	if c.prospective || c.prefix != store.Prefix || c.path != store.Path {
		c.prospective = false
		c.prefix = store.Prefix
		c.path = store.Path
		c.revision = git.ID{}
		c.prospTasks = nil
		c.prospErr = nil
		c.clearDirCache()
		c.files = nil
	}

	capturedAt := c.currentTime()
	var skeleton scanSkeleton
	dirHit := false
	curDir, lstatErr := os.Lstat(store.Path)
	if lstatErr == nil && curDir.IsDir() && c.dirInfo != nil && state.SameVersion(c.dirInfo, curDir) && state.VersionSettled(curDir, capturedAt) {
		skeleton = c.dirSkeleton
		dirHit = true
	} else {
		if c.beforeReadDir != nil {
			c.beforeReadDir()
		}
		c.dirReads++
		entries, dirInfo, err := store.readFilesystemEntriesInfo("")
		if err != nil {
			c.clearDirCache()
			return nil, err
		}
		c.skeletonBuilds++
		skeleton = store.buildScanSkeleton(entries, nil)
		if dirInfo != nil && lstatErr == nil && curDir.IsDir() && state.SameVersion(curDir, dirInfo) && state.VersionSettled(dirInfo, capturedAt) {
			c.dirInfo = dirInfo
			c.dirSkeleton = skeleton
		} else {
			c.clearDirCache()
		}
	}

	if !dirHit && len(c.files) > 0 {
		seenFiles := make(map[string]struct{}, len(skeleton.slots))
		for _, slot := range skeleton.slots {
			seenFiles[slot.entry.name] = struct{}{}
		}
		for name := range c.files {
			if _, ok := seenFiles[name]; !ok {
				delete(c.files, name)
			}
		}
	}

	tasks := make([]Task, 0, len(skeleton.slots))
	var failures []error
	for _, slot := range skeleton.slots {
		title, status, err := c.readSlot(slot, capturedAt)
		if err != nil {
			if failures == nil && len(skeleton.failures) > 0 {
				failures = append(make([]error, 0, len(skeleton.failures)+1), skeleton.failures...)
			}
			failures = append(failures, fmt.Errorf("%s: %w", slot.path, err))
			continue
		}
		tasks = append(tasks, Task{
			Number:   slot.number,
			Title:    title,
			Status:   status,
			Path:     slot.path,
			Archived: slot.archived,
		})
	}
	if len(failures) == 0 {
		return tasks, skeleton.staticErr
	}
	return tasks, errors.Join(failures...)
}

type taskEntry struct {
	name      string
	tree      git.TreeEntry
	directory bool
}

// entries reads one literal directory in the filesystem (zero revision)
// or the given commit. A missing archive directory is an empty result.
func (store *Store) entries(dir string, revision git.ID) ([]taskEntry, error) {
	var result []taskEntry
	if revision != (git.ID{}) {
		var entries []git.TreeEntry
		var err error
		if dir == "" {
			entries, err = store.Repository.Tree(revision)
		} else {
			entries, err = store.Repository.TreeAt(revision, dir)
			if git.HasCode(err, git.NotFound) {
				if parent := filepath.Dir(dir); parent != "." {
					entry, err := store.Repository.Entry(revision, parent)
					if err != nil && !git.HasCode(err, git.NotFound) {
						return nil, err
					}
					if err == nil && entry.Mode != 0040000 {
						return nil, fmt.Errorf("archive directory is obstructed in tasks: %s", parent)
					}
				}
				return nil, nil
			}
		}
		if err != nil {
			return nil, err
		}
		for _, entry := range entries {
			result = append(result, taskEntry{name: filepath.Join(dir, entry.Name), tree: entry, directory: entry.Mode == 0040000})
		}
	} else {
		entries, _, err := store.readFilesystemEntriesInfo(dir)
		if err != nil {
			return nil, err
		}
		result = entries
	}
	return result, nil
}

func (store *Store) openFilesystemDir(dir string) (*os.File, os.FileInfo, error) {
	if dir != "" {
		if err := metadataParents(store.Path, dir, "archive", nil); err != nil {
			return nil, nil, err
		}
	}
	if dir == "" {
		return state.OpenDirectoryFollowingInfo(store.Path)
	}
	f, info, err := state.OpenDirectoryInfo(filepath.Join(store.Path, dir))
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil, nil
	}
	return f, info, err
}

func (store *Store) readFilesystemEntriesInfo(dir string) ([]taskEntry, os.FileInfo, error) {
	return store.readFilesystemEntries(dir, true)
}

func (store *Store) readFilesystemEntries(dir string, sortEntries bool) ([]taskEntry, os.FileInfo, error) {
	f, info, err := store.openFilesystemDir(dir)
	if err != nil || f == nil {
		return nil, info, err
	}
	defer f.Close()
	dirEntries, err := f.ReadDir(-1)
	if err != nil {
		return nil, nil, err
	}
	if sortEntries {
		slices.SortFunc(dirEntries, func(a, b os.DirEntry) int {
			return strings.Compare(a.Name(), b.Name())
		})
	}
	result := make([]taskEntry, 0, len(dirEntries))
	for _, entry := range dirEntries {
		result = append(result, taskEntry{name: filepath.Join(dir, entry.Name()), directory: entry.IsDir()})
	}
	return result, info, nil
}

// readFilesystemTicketEntries scans one directory for a single ticket number
// without sorting entries or allocating taskEntry structs for unrelated files.
func (store *Store) readFilesystemTicketEntries(dir string, number int) ([]taskEntry, error) {
	f, _, err := store.openFilesystemDir(dir)
	if err != nil || f == nil {
		return nil, err
	}
	defer f.Close()
	names, err := f.Readdirnames(-1)
	if err != nil {
		return nil, err
	}
	prefix := store.Prefix.ID(number) + " "
	var result []taskEntry
	for _, name := range names {
		if !strings.HasPrefix(name, prefix) || !strings.HasSuffix(name, ".md") {
			continue
		}
		if ticketPrefix, n, _, ok := parseTicketBase(name); ok && ticketPrefix == store.Prefix && n == number {
			result = append(result, taskEntry{name: filepath.Join(dir, name)})
		}
	}
	return result, nil
}

func (store *Store) readTaskEntry(entry taskEntry, committed, smudge bool) ([]byte, error) {
	var data []byte
	var err error
	if !committed {
		data, err = regularContents(filepath.Join(store.Path, entry.name))
	} else if entry.tree.Mode != 0100644 && entry.tree.Mode != 0100755 {
		return nil, errors.New("task must be a regular file")
	} else if smudge {
		err = store.withProspectiveView(func(view *git.Repository) error {
			data, err = view.WorktreeBlob(entry.name, entry.tree.ID)
			return err
		})
	} else {
		data, err = store.Repository.Blob(entry.tree.ID)
	}
	if err != nil {
		return nil, err
	}
	if data == nil {
		return nil, errors.New("task disappeared while reading")
	}
	if !utf8.Valid(data) {
		return nil, errors.New("task must be UTF-8")
	}
	return data, nil
}
