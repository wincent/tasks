package git

import (
	"fmt"
	"regexp"
	"strings"
)

// Sparse patterns use gitignore syntax with positive matches meaning inclusion.
// Unlike an ignore traversal, an included parent does not prevent a later rule
// from excluding a child. Match each ancestor, carrying its last decision down.
type sparseRule struct {
	match     *regexp.Regexp
	include   bool
	directory bool
}

type sparsePatterns struct {
	rules      []sparseRule
	ignoreCase bool
}

func sparseFoldASCII(value string) string {
	for i := 0; i < len(value); i++ {
		if value[i] >= 'A' && value[i] <= 'Z' {
			data := []byte(value)
			for j := i; j < len(data); j++ {
				if data[j] >= 'A' && data[j] <= 'Z' {
					data[j] += 'a' - 'A'
				}
			}
			return string(data)
		}
	}
	return value
}

func parseSparsePatterns(data string, ignoreCase bool) (sparsePatterns, error) {
	patterns := sparsePatterns{ignoreCase: ignoreCase}
	for number, line := range strings.Split(data, "\n") {
		line = strings.TrimSuffix(line, "\r")
		for strings.HasSuffix(line, " ") {
			n := len(line) - 2
			for n >= 0 && line[n] == '\\' {
				n--
			}
			if (len(line)-2-n)%2 != 0 {
				break
			}
			line = strings.TrimSuffix(line, " ")
		}
		if line == "" || line[0] == '#' {
			continue
		}
		include := true
		if line[0] == '!' {
			include = false
			line = line[1:]
		}
		if line == "" {
			continue
		}
		directory := strings.HasSuffix(line, "/")
		line = strings.TrimSuffix(line, "/")
		anchored := strings.Contains(line, "/")
		line = strings.TrimPrefix(line, "/")
		var pattern strings.Builder
		pattern.WriteString("(?s)")

		if anchored {
			pattern.WriteString("^")
		} else {
			pattern.WriteString("(^|/)")
		}
		for i := 0; i < len(line); i++ {
			switch line[i] {
			case '\\':
				i++
				if i == len(line) {
					return sparsePatterns{}, fmt.Errorf("sparse-checkout line %d: trailing escape", number+1)
				}
				pattern.WriteString(sparseLiteral(line[i], ignoreCase))
			case '*':
				if i+1 < len(line) && line[i+1] == '*' && (i == 0 || line[i-1] == '/') && (i+2 == len(line) || line[i+2] == '/') {
					i++
					if i+1 < len(line) {
						pattern.WriteString("(.*/)?")
						i++
					} else {
						pattern.WriteString(".*")
					}
				} else {
					pattern.WriteString("[^/]*")
				}
			case '?':
				pattern.WriteString("[^/]")
			case '[':
				class, end, ok := sparseBracket(line, i, ignoreCase)
				if !ok {
					pattern.WriteString("[^\\x00-\\x{10ffff}]")
					i = len(line)
					break
				}
				pattern.WriteString(class)
				i = end
			default:
				pattern.WriteString(sparseLiteral(line[i], ignoreCase))
			}
		}
		pattern.WriteString("$")
		compiled, err := regexp.Compile(pattern.String())
		if err != nil {
			return sparsePatterns{}, fmt.Errorf("sparse-checkout line %d: %w", number+1, err)
		}
		patterns.rules = append(patterns.rules, sparseRule{compiled, include, directory})
	}
	return patterns, nil
}

// Git wildmatch operates on bytes, not Unicode code points. Encode each raw
// byte as its corresponding Latin-1 rune so RE2 matches byte-for-byte, and
// fold ASCII uppercase bytes when ignoreCase is enabled. Pure ASCII strings
// without uppercase letters (or any pure ASCII when !ignoreCase) are already
// in this form and require no allocation.
func sparsePrepare(value string, ignoreCase bool) string {
	for i := 0; i < len(value); i++ {
		b := value[i]
		if b >= 0x80 || (ignoreCase && b >= 'A' && b <= 'Z') {
			var out strings.Builder
			if b >= 0x80 {
				out.Grow(2*len(value) - i)
			} else {
				out.Grow(len(value))
			}
			out.WriteString(value[:i])
			for j := i; j < len(value); j++ {
				c := value[j]
				if c >= 0x80 {
					out.WriteRune(rune(c))
				} else if ignoreCase && c >= 'A' && c <= 'Z' {
					out.WriteByte(c + ('a' - 'A'))
				} else {
					out.WriteByte(c)
				}
			}
			return out.String()
		}
	}
	return value
}

func (p sparsePatterns) matchLevel(candidate string, directory, included bool) bool {
	for i := len(p.rules) - 1; i >= 0; i-- {
		rule := p.rules[i]
		if rule.directory && !directory {
			continue
		}
		if rule.match.MatchString(candidate) {
			return rule.include
		}
	}
	return included
}

func (p sparsePatterns) includes(path string) bool {
	if len(p.rules) == 0 {
		return false
	}
	// Bytes >= 0x80 encode to multi-byte UTF-8 sequences with high bits set, so
	// '/' boundaries and ASCII uppercase letters are unchanged by encoding once.
	encoded := sparsePrepare(path, p.ignoreCase)
	included := false
	for start := 0; ; {
		slash := strings.IndexByte(encoded[start:], '/')
		directory := slash >= 0
		end := len(encoded)
		if directory {
			end = start + slash
		}
		included = p.matchLevel(encoded[:end], directory, included)
		if !directory {
			break
		}
		start = end + 1
	}
	return included
}

type sparseDirFrame struct {
	end      int
	included bool
}

// sparseMatcher caches ancestor-directory inclusion decisions across sorted
// index walks so sibling files under the same directory do not re-evaluate
// their parent prefixes.
type sparseMatcher struct {
	patterns sparsePatterns
	dirBuf   []byte
	frames   []sparseDirFrame
}

func newSparseMatcher(patterns sparsePatterns) sparseMatcher {
	return sparseMatcher{patterns: patterns}
}

func (m *sparseMatcher) includes(path string) bool {
	if len(m.patterns.rules) == 0 {
		return false
	}
	encoded := sparsePrepare(path, m.patterns.ignoreCase)

	dirLen := len(m.dirBuf)
	var start int
	var included bool
	if dirLen > 0 && len(encoded) >= dirLen && string(m.dirBuf) == encoded[:dirLen] {
		start = dirLen
		included = m.frames[len(m.frames)-1].included
	} else if dirLen > 0 {
		limit := min(len(encoded), dirLen)
		diff := 0
		for diff < limit && m.dirBuf[diff] == encoded[diff] {
			diff++
		}
		keep := len(m.frames)
		for keep > 0 && m.frames[keep-1].end >= diff {
			keep--
		}
		m.frames = m.frames[:keep]
		if keep > 0 {
			start = m.frames[keep-1].end + 1
			included = m.frames[keep-1].included
			m.dirBuf = m.dirBuf[:start]
		} else {
			m.dirBuf = m.dirBuf[:0]
		}
	}

	for {
		slash := strings.IndexByte(encoded[start:], '/')
		if slash < 0 {
			return m.patterns.matchLevel(encoded, false, included)
		}
		end := start + slash
		included = m.patterns.matchLevel(encoded[:end], true, included)
		m.dirBuf = append(m.dirBuf, encoded[start:end+1]...)
		m.frames = append(m.frames, sparseDirFrame{end: end, included: included})
		start = end + 1
	}
}
