package cli

import (
	"context"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

func init() {
	commands.register(commandSpec{
		name: "cleanup", min: 0, max: 1, numbered: true,
		autoCorrect: func(a arguments) bool { return !a.flags["--apply"] },
		options:     map[string]optionKind{"--apply": flagOption},
		usage:       "[NUMBER] [--apply]",
		summary:     "Preview removal of merged task checkouts and branches.",
		details: `Omit NUMBER to consider all tasks. Run from outside any checkout you want
to remove. The recorded topic (the configured default_target_branch, or main
by default) must contain the task tip or remain unchanged after a conflict-free
merge of the task tip. This applies even to archived tasks. Missing topics,
branches in use, and saved sessions are kept.

Options:
  --apply  Remove eligible branches and checkouts (including ignored files).`,
		run: cleanupTask,
	})
}

func cleanupTask(ctx context.Context, cwd string, repo *git.Repository, a arguments, streams IO) error {
	paths, err := a.repositoryPaths(repo)
	if err != nil {
		return err
	}
	apply := a.flags["--apply"]
	pass := &cleanupPass{repo: repo, prefix: a.prefix, apply: apply}
	defer pass.close()
	selectDestination := func(n int) (cleanupTarget, error) {
		if !apply {
			return pass.destination(n)
		}
		return pass.destinationForApply(n)
	}
	directory := stateDirectory(paths)
	if apply {
		directory, err = ensureOperationStateDirectory(directory)
		if err != nil {
			return err
		}
	}
	entries, err := pass.checkouts()
	if err != nil {
		return err
	}
	refs, err := repo.References("refs/heads/task/" + strings.ToLower(string(a.prefix)) + "-")
	if err != nil {
		return err
	}
	matches := func(n int) bool { return n != 0 && (a.number() == 0 || a.number() == n) }
	branches := make([]string, 0, len(refs))
	for name := range refs {
		if matches(taskBranchNumber(a.prefix, name)) {
			branches = append(branches, name)
		}
	}
	slices.Sort(branches)
	if !apply {
		pass.setPreviewCandidates(entries, branches, matches)
	}
	p := streams.presentation(streams.Out)
	previewRemovals := 0
	attempt := func(n int, label string, clean func() error) bool {
		err := func() error {
			if apply {
				lock, err := taskLock(directory, a.prefix, n)
				if err != nil {
					return err
				}
				defer lock.Close()
			} else {
				held, err := lockHeld(taskLockPath(directory, a.prefix, n))
				if err != nil {
					return err
				}
				if held {
					return errors.New("task is running")
				}
			}
			return clean()
		}()
		display := p.inline(label)
		switch {
		case err != nil:
			fmt.Fprintf(streams.Out, "Keep %s: %s\n", display, p.text(err.Error()))
		case apply:
			fmt.Fprintln(streams.Out, "Removed", display)
		default:
			fmt.Fprintln(streams.Out, "Would remove", display)
			previewRemovals++
		}
		return err == nil
	}
	// In preview, simulate removal only for checkouts that passed all checks.
	// Apply must instead inspect actual registrations before deleting a ref.
	retained := make([]checkout, 0, len(entries))
	for _, entry := range entries {
		if err := ctx.Err(); err != nil {
			return err
		}
		n := taskBranchNumber(a.prefix, entry.Head.Branch)
		if !matches(n) || entry.Name == "" || !attempt(n, entry.Paths.WorkDir, func() error {
			target, err := selectDestination(n)
			if err != nil {
				return err
			}
			return cleanMergedWithPreview(repo, entry, cwd, a.prefix, target, apply, pass)
		}) {
			retained = append(retained, entry)
		}
	}
	for _, name := range branches {
		if err := ctx.Err(); err != nil {
			return err
		}
		n := taskBranchNumber(a.prefix, name)
		attempt(n, "branch "+strings.TrimPrefix(name, "refs/heads/"), func() error {
			target, err := selectDestination(n)
			if err != nil {
				return err
			}
			return cleanMergedBranch(repo, name, refs[name], retained, a.prefix, target, apply, pass)
		})
	}
	if previewRemovals > 0 && terminal.IsTerminal(streams.Err) {
		removal := "removal"
		if previewRemovals > 1 {
			removal = "removals"
		}
		fmt.Fprintf(streams.Err, "Run `tasks cleanup --apply` to perform %s.\n", removal)
	}
	return nil
}

type cachedCleanupTarget struct {
	target cleanupTarget
	err    error
}

type cachedDestinationTip struct {
	id  git.ID
	err error
}

type tipCacheKey struct {
	dest          destination
	defaultTarget destination
}

type integratedCacheKey struct {
	source git.ID
	tip    git.ID
	dest   destination
}

type cachedWorktree struct {
	entry    checkout
	rawPath  string
	headInfo os.FileInfo
}

// cleanupPass caches per-pass state across a cleanupTask run. Indexed
// committed topic maps (keyed by immutable store.Branch OID) and validated
// worktree/store handles are reused across both preview and apply passes;
// destination tips, integration check results, full checkout snapshots, and
// retained branch reservations are cached only in preview mode while apply
// mode re-resolves destination tips, re-checks integration, and re-verifies
// mutable working-tree topics, registrations, and branch reservations at every
// mutation boundary.
type cleanupPass struct {
	repo                      *git.Repository
	prefix                    store.Prefix
	apply                     bool
	tips                      map[tipCacheKey]cachedDestinationTip
	integrated                map[integratedCacheKey]bool
	integratedChecks          int
	storeLoaded               bool
	tasks                     *store.Store
	storeErr                  error
	inspector                 *store.Inspector
	topicsLoaded              bool
	topicIndex                topicIndex
	topicsErr                 error
	committedTopics           map[git.ID]topicIndex
	committedTopicScans       int
	targets                   map[int]cachedCleanupTarget
	previewCandidates         []int
	previewBatchDone          bool
	previewReservationsLoaded bool
	previewReservations       branchReservations
	previewReservationScans   int
	snapshot                  *store.TicketSnapshot
	snapshotHead              git.ID
	cleanChecks               int
	primaryLoaded             bool
	primary                   git.Paths
	primaryCache              *cachedWorktree
	linkedCache               map[string]cachedWorktree
	entriesLoaded             bool
	entries                   []checkout
	checkoutOpens             int
	now                       func() time.Time
}

func (p *cleanupPass) currentTime() time.Time {
	if p.now != nil {
		return p.now()
	}
	return time.Now()
}

func (p *cleanupPass) close() {
	if p == nil {
		return
	}
	if p.tasks != nil {
		p.tasks.Close()
		p.tasks = nil
	}
	if p.inspector != nil {
		p.inspector.Close()
		p.inspector = nil
	}
}

func (p *cleanupPass) inspectStore() (*store.Store, error) {
	if p.inspector == nil {
		p.inspector = store.NewInspector(p.repo)
	}
	return p.inspector.Inspect(p.prefix)
}

func (p *cleanupPass) destinationForApply(n int) (cleanupTarget, error) {
	tasks, err := p.inspectStore()
	if err != nil {
		return cleanupTarget{}, err
	}
	defer tasks.Close()
	return cleanupDestinationWithStore(tasks, n)
}

func statRegularHead(gitDir string) os.FileInfo {
	if gitDir == "" {
		return nil
	}
	info, err := os.Lstat(filepath.Join(gitDir, "HEAD"))
	if err != nil || !info.Mode().IsRegular() {
		return nil
	}
	return info
}

func (p *cleanupPass) checkouts() ([]checkout, error) {
	entries, err := p.freshCheckouts()
	if err != nil {
		return nil, err
	}
	p.entries = entries
	p.entriesLoaded = true
	return entries, nil
}

func (p *cleanupPass) cachePrimary(head git.Head, capturedAt time.Time) checkout {
	entry := checkout{Paths: p.primary, Head: head}
	if headInfo := statRegularHead(p.primary.GitDir); headInfo != nil && state.VersionSettled(headInfo, capturedAt) {
		cached := entry
		cached.Head.ID = git.ID{}
		p.primaryCache = &cachedWorktree{entry: cached, headInfo: headInfo}
	} else {
		p.primaryCache = nil
	}
	return entry
}

// freshCheckouts returns current worktree entries, reusing cached entries when
// a worktree's HEAD file stat is unchanged and settled past state.RacyStatMargin.
// Because advancing a checked-out branch updates its ref without modifying HEAD,
// cache hits guarantee fresh Paths, Locked, Invalid, and Head.Branch, and
// intentionally zero Head.ID. Callers that need a verified HEAD OID must
// re-open the checkout.
func (p *cleanupPass) freshCheckouts() ([]checkout, error) {
	capturedAt := p.currentTime()
	var (
		paths git.Paths
		trees []git.Worktree
		err   error
	)
	if !p.primaryLoaded {
		paths, trees, err = p.repo.PathsAndWorktrees()
	} else {
		trees, err = p.repo.Worktrees()
	}
	if err != nil {
		return nil, err
	}
	inspectPaths := make([]string, 0, len(trees)+1)
	needPrimaryInspect := false
	useCachedPrimary := false
	if !p.primaryLoaded {
		if paths.GitDir == paths.CommonDir && paths.Bare {
			p.primary = paths
			p.primaryLoaded = true
		} else {
			needPrimaryInspect = true
			inspectPaths = append(inspectPaths, paths.CommonDir)
		}
	} else if !p.primary.Bare {
		curHead := statRegularHead(p.primary.GitDir)
		if p.primaryCache != nil && p.primaryCache.headInfo != nil && curHead != nil && state.SameVersion(p.primaryCache.headInfo, curHead) && state.VersionSettled(curHead, capturedAt) {
			useCachedPrimary = true
		} else {
			p.primaryCache = nil
			needPrimaryInspect = true
			inspectPaths = append(inspectPaths, p.primary.CommonDir)
		}
	}
	nextLinked := make(map[string]cachedWorktree, len(trees))
	cachedLinked := make([]bool, len(trees))
	linkedItems := make([]checkout, len(trees))
	for i, tree := range trees {
		item := checkout{Name: tree.Name, Locked: tree.Locked, Invalid: tree.InvalidReason, Paths: git.Paths{WorkDir: tree.Path}}
		if tree.InvalidReason == "" {
			if cached, ok := p.linkedCache[tree.Name]; ok && cached.rawPath == tree.Path && cached.headInfo != nil {
				if curHead := statRegularHead(cached.entry.Paths.GitDir); curHead != nil && state.SameVersion(cached.headInfo, curHead) && state.VersionSettled(curHead, capturedAt) {
					item = cached.entry
					item.Locked = tree.Locked
					item.Invalid = ""
					nextLinked[tree.Name] = cached
					cachedLinked[i] = true
					linkedItems[i] = item
					continue
				}
				delete(p.linkedCache, tree.Name)
			}
			inspectPaths = append(inspectPaths, tree.Path)
		}
		linkedItems[i] = item
	}
	var summaries []git.CheckoutSummary
	if len(inspectPaths) > 0 {
		summaries, err = p.repo.InspectCheckouts(inspectPaths)
		if err != nil {
			return nil, err
		}
	}
	result := make([]checkout, 0, len(trees)+1)
	summaryIdx := 0
	if useCachedPrimary {
		result = append(result, p.primaryCache.entry)
	} else if needPrimaryInspect {
		summary := summaries[summaryIdx]
		summaryIdx++
		if !p.primaryLoaded {
			p.primary = summary.Paths
			p.primaryLoaded = true
		}
		if !p.primary.Bare {
			p.checkoutOpens++
			if summary.HeadErr != nil {
				return nil, summary.HeadErr
			}
			result = append(result, p.cachePrimary(summary.Head, capturedAt))
		}
	}
	for i, tree := range trees {
		item := linkedItems[i]
		if tree.InvalidReason == "" && !cachedLinked[i] {
			summary := summaries[summaryIdx]
			summaryIdx++
			p.checkoutOpens++
			if summary.HeadErr != nil {
				return nil, summary.HeadErr
			}
			item.Paths, item.Head = summary.Paths, summary.Head
			if headInfo := statRegularHead(summary.Paths.GitDir); headInfo != nil && state.VersionSettled(headInfo, capturedAt) {
				cached := item
				cached.Head.ID = git.ID{}
				nextLinked[tree.Name] = cachedWorktree{entry: cached, rawPath: tree.Path, headInfo: headInfo}
			}
		}
		result = append(result, item)
	}
	p.linkedCache = nextLinked
	return result, nil
}

func (p *cleanupPass) destinationCheckout(dest destination) (*checkout, error) {
	if !p.apply {
		if !p.entriesLoaded {
			if _, err := p.checkouts(); err != nil {
				return nil, err
			}
		}
		return destinationCheckoutFromEntries(p.entries, dest)
	}
	entries, err := p.freshCheckouts()
	if err != nil {
		return nil, err
	}
	return destinationCheckoutFromEntries(entries, dest)
}

func (p *cleanupPass) requireUnrecordedDestinationForApply(expectedMetadata git.ID, ref string) error {
	tasks, err := p.inspectStore()
	if err != nil {
		return fmt.Errorf("cannot verify task destinations: %w", err)
	}
	defer tasks.Close()
	head, err := tasks.Head()
	if err != nil {
		return fmt.Errorf("cannot verify task destinations: %w", err)
	}
	if head.Branch != store.Branch || head.ID == (git.ID{}) {
		return fmt.Errorf("cannot verify task destinations: task checkout is not on the committed tasks branch")
	}
	if expectedMetadata != (git.ID{}) && head.ID != expectedMetadata {
		return fmt.Errorf("cannot verify task destinations: task metadata changed during cleanup; retry")
	}
	committed, ok := p.committedTopics[head.ID]
	if !ok {
		raw, err := tasks.CommittedTopics(head.ID)
		if err != nil {
			return fmt.Errorf("cannot verify task destinations: %w", err)
		}
		committed = indexRecordedTopics(raw)
		if p.committedTopics == nil {
			p.committedTopics = make(map[git.ID]topicIndex)
		}
		p.committedTopics[head.ID] = committed
		p.committedTopicScans++
	}
	working, err := tasks.WorkingTopics()
	if err != nil {
		return fmt.Errorf("cannot verify task destinations: %w", err)
	}
	if err := committed.check(ref); err != nil {
		return err
	}
	return checkUnrecordedDestination(working, ref)
}

func (p *cleanupPass) tip(dest, defaultTarget destination) (git.ID, error) {
	if p.apply {
		return dest.tip(p.repo, defaultTarget)
	}
	key := tipCacheKey{dest: dest, defaultTarget: defaultTarget}
	if cached, ok := p.tips[key]; ok {
		return cached.id, cached.err
	}
	id, err := dest.tip(p.repo, defaultTarget)
	if p.tips == nil {
		p.tips = make(map[tipCacheKey]cachedDestinationTip)
	}
	p.tips[key] = cachedDestinationTip{id: id, err: err}
	return id, err
}

func resolveDestinationTip(repo *git.Repository, defaultTarget, dest destination, pass *cleanupPass) (git.ID, error) {
	if pass != nil {
		return pass.tip(dest, defaultTarget)
	}
	return dest.tip(repo, defaultTarget)
}

func (p *cleanupPass) store() (*store.Store, error) {
	if !p.storeLoaded {
		p.tasks, p.storeErr = store.Inspect(p.repo, p.prefix)
		p.storeLoaded = true
	}
	return p.tasks, p.storeErr
}

func (p *cleanupPass) setPreviewCandidates(entries []checkout, branches []string, matches func(int) bool) {
	seen := make(map[int]struct{})
	var numbers []int
	add := func(n int) {
		if !matches(n) {
			return
		}
		if _, ok := seen[n]; ok {
			return
		}
		seen[n] = struct{}{}
		numbers = append(numbers, n)
	}
	for _, entry := range entries {
		if entry.Name != "" {
			add(taskBranchNumber(p.prefix, entry.Head.Branch))
		}
	}
	for _, name := range branches {
		add(taskBranchNumber(p.prefix, name))
	}
	p.previewCandidates = numbers
}

func (p *cleanupPass) destination(n int) (cleanupTarget, error) {
	if cached, ok := p.targets[n]; ok {
		return cached.target, cached.err
	}
	if !p.previewBatchDone && len(p.previewCandidates) > 0 {
		p.previewBatchDone = true
		p.resolvePreviewDestinations(p.previewCandidates)
		if cached, ok := p.targets[n]; ok {
			return cached.target, cached.err
		}
	}
	p.resolvePreviewDestinations([]int{n})
	cached := p.targets[n]
	return cached.target, cached.err
}

func (p *cleanupPass) resolvePreviewDestinations(numbers []int) {
	if len(numbers) == 0 {
		return
	}
	if p.targets == nil {
		p.targets = make(map[int]cachedCleanupTarget, len(numbers))
	}
	pending := make([]int, 0, len(numbers))
	for _, n := range numbers {
		if _, ok := p.targets[n]; !ok {
			pending = append(pending, n)
		}
	}
	if len(pending) == 0 {
		return
	}
	tasks, err := p.store()
	if err != nil {
		for _, n := range pending {
			p.targets[n] = cachedCleanupTarget{err: err}
		}
		return
	}
	if len(pending) == 1 && p.snapshot == nil && len(p.targets) == 0 {
		target, err := cleanupDestinationWithStore(tasks, pending[0])
		p.targets[pending[0]] = cachedCleanupTarget{target: target, err: err}
		p.cleanChecks++
		return
	}
	head, err := tasks.Head()
	if err != nil {
		for _, n := range pending {
			p.targets[n] = cachedCleanupTarget{err: err}
		}
		return
	}
	if head.Branch != store.Branch || head.ID == (git.ID{}) {
		err := errors.New("task checkout is not on the committed tasks branch")
		for _, n := range pending {
			p.targets[n] = cachedCleanupTarget{err: err}
		}
		return
	}
	defaultTarget, err := defaultTargetAt(tasks, head.ID)
	if err != nil {
		for _, n := range pending {
			p.targets[n] = cachedCleanupTarget{err: err}
		}
		return
	}
	if p.snapshot == nil || p.snapshotHead != head.ID {
		p.snapshot = tasks.TicketSnapshot(head.ID)
		p.snapshotHead = head.ID
	}
	type foundTask struct {
		number  int
		task    store.Task
		relPath string
	}
	results := make(map[int]cachedCleanupTarget, len(pending))
	var found []foundTask
	var relPaths []string
	for _, n := range pending {
		task, err := p.snapshot.Read(n)
		if errors.Is(err, store.ErrTaskNotFound) {
			results[n] = cachedCleanupTarget{target: cleanupTarget{destination: defaultTarget, defaultTarget: defaultTarget, metadata: head.ID}}
			continue
		}
		if err != nil {
			results[n] = cachedCleanupTarget{err: err}
			continue
		}
		rel := tasks.RelativePath(task)
		found = append(found, foundTask{number: n, task: task, relPath: rel})
		relPaths = append(relPaths, rel)
	}
	if len(relPaths) > 0 {
		p.cleanChecks++
		cleanErrs := tasks.CheckClean(relPaths)
		for _, item := range found {
			if cleanErr := cleanErrs[item.relPath]; cleanErr != nil {
				results[item.number] = cachedCleanupTarget{err: cleanErr}
				continue
			}
			dest, err := taskDestination(item.task.Content, defaultTarget)
			if err != nil {
				results[item.number] = cachedCleanupTarget{err: err}
				continue
			}
			results[item.number] = cachedCleanupTarget{target: cleanupTarget{destination: dest, defaultTarget: defaultTarget, metadata: head.ID}}
		}
	}
	anySucceeded := false
	for _, res := range results {
		if res.err == nil {
			anySucceeded = true
			break
		}
	}
	if anySucceeded {
		current, err := tasks.Head()
		if err == nil && current != head {
			err = errors.New("task metadata changed during destination selection; retry")
		}
		if err != nil {
			for n, res := range results {
				if res.err == nil {
					results[n] = cachedCleanupTarget{err: err}
				}
			}
		}
	}
	for n, res := range results {
		p.targets[n] = res
	}
}

func (p *cleanupPass) preparePreviewReservations(retained []checkout) {
	if p.apply || p.previewReservationsLoaded {
		return
	}
	p.previewReservations = collectBranchReservations(retained)
	p.previewReservationsLoaded = true
	p.previewReservationScans++
}

func (p *cleanupPass) checkPreviewBranchReservations(retained []checkout, name string) error {
	if p.apply {
		return checkBranchReservations(retained, name)
	}
	p.preparePreviewReservations(retained)
	return p.previewReservations.check(name)
}

// topicIndex maps lowercased full branch refs ("refs/heads/<topic>") to the
// lexicographically smallest task ID recording that destination.
type topicIndex map[string]string

func indexRecordedTopics(topics map[string]string) topicIndex {
	if len(topics) == 0 {
		return nil
	}
	index := make(topicIndex, len(topics))
	for topic, id := range topics {
		key := strings.ToLower(destination(topic).ref())
		if existing, ok := index[key]; !ok || id < existing {
			index[key] = id
		}
	}
	return index
}

func (idx topicIndex) check(ref string) error {
	if len(idx) == 0 {
		return nil
	}
	if id, ok := idx[strings.ToLower(ref)]; ok {
		return recordedDestinationError(id)
	}
	return nil
}

func recordedDestinationError(id string) error {
	return fmt.Errorf("branch is the recorded destination for %s; retarget that task first", id)
}

func (p *cleanupPass) requireUnrecordedDestination(ref string) error {
	if !p.topicsLoaded {
		tasks, err := p.store()
		if err != nil {
			p.topicsErr = fmt.Errorf("cannot verify task destinations: %w", err)
		} else {
			topics, err := tasks.RecordedTopics()
			if err != nil {
				p.topicsErr = fmt.Errorf("cannot verify task destinations: %w", err)
			} else {
				p.topicIndex = indexRecordedTopics(topics)
			}
		}
		p.topicsLoaded = true
	}
	if p.topicsErr != nil {
		return p.topicsErr
	}
	return p.topicIndex.check(ref)
}

func checkUnrecordedDestination(topics map[string]string, ref string) error {
	if len(topics) == 0 {
		return nil
	}
	rest, ok := strings.CutPrefix(strings.ToLower(ref), "refs/heads/")
	if !ok {
		return nil
	}
	var matched string
	found := false
	for topic, id := range topics {
		if strings.ToLower(topic) == rest {
			if !found || id < matched {
				matched = id
				found = true
			}
		}
	}
	if found {
		return recordedDestinationError(matched)
	}
	return nil
}

// Check records across all tickets, even for numbered or automatic cleanup.
func requireUnrecordedDestination(repo *git.Repository, prefix store.Prefix, ref string) error {
	tasks, err := store.Inspect(repo, prefix)
	if err != nil {
		return fmt.Errorf("cannot verify task destinations: %w", err)
	}
	defer tasks.Close()
	topics, err := tasks.RecordedTopics()
	if err != nil {
		return fmt.Errorf("cannot verify task destinations: %w", err)
	}
	return checkUnrecordedDestination(topics, ref)
}

type cleanupTarget struct {
	destination   destination
	defaultTarget destination
	metadata      git.ID
}

func cleanupDestination(repo *git.Repository, prefix store.Prefix, n int) (cleanupTarget, error) {
	tasks, err := store.Inspect(repo, prefix)
	if err != nil {
		return cleanupTarget{}, err
	}
	defer tasks.Close()
	return cleanupDestinationWithStore(tasks, n)
}

func cleanupDestinationWithStore(tasks *store.Store, n int) (cleanupTarget, error) {
	head, err := tasks.Head()
	if err != nil {
		return cleanupTarget{}, err
	}
	if head.Branch != store.Branch || head.ID == (git.ID{}) {
		return cleanupTarget{}, errors.New("task checkout is not on the committed tasks branch")
	}
	defaultTarget, err := defaultTargetAt(tasks, head.ID)
	if err != nil {
		return cleanupTarget{}, err
	}
	target := cleanupTarget{destination: defaultTarget, defaultTarget: defaultTarget, metadata: head.ID}

	task, err := tasks.Read(n)
	if !errors.Is(err, store.ErrTaskNotFound) {
		if err != nil {
			return cleanupTarget{}, err
		}
		if err := tasks.RequireClean(tasks.RelativePath(task)); err != nil {
			return cleanupTarget{}, err
		}
		target.destination, err = taskDestination(task.Content, defaultTarget)
		if err != nil {
			return cleanupTarget{}, err
		}
	}
	// Pin the revision even when no record exists: a commit can add one.
	current, err := tasks.Head()
	if err != nil {
		return cleanupTarget{}, err
	}
	if current != head {
		return cleanupTarget{}, errors.New("task metadata changed during destination selection; retry")
	}
	return target, nil
}

// Eligibility uses actual Git history, not the status written in Markdown.
// The caller holds the task lock whenever it requests removal.
func cleanMergedWithPreview(repo *git.Repository, entry checkout, cwd string, prefix store.Prefix, selected cleanupTarget, apply bool, pass *cleanupPass) error {
	dest := selected.destination
	n := taskBranchNumber(prefix, entry.Head.Branch)
	if entry.Name == "" || entry.Locked || entry.Invalid != "" || n == 0 {
		return errors.New("not an unlocked linked task checkout")
	}
	target, err := resolvePath(entry.Paths.WorkDir)
	if err != nil {
		return err
	}
	caller, err := resolvePath(cwd)
	if err != nil {
		return err
	}
	if inside(caller, target) {
		return errors.New("current directory is inside this checkout; run `tasks cleanup` elsewhere")
	}
	base, err := resolveDestinationTip(repo, selected.defaultTarget, dest, pass)
	if err != nil {
		return err
	}
	ok, err := cleanupIntegrated(repo, entry.Head.ID, base, dest, pass)
	if err != nil {
		return err
	}
	if !ok {
		return fmt.Errorf("branch is not merged into local %s", dest)
	}
	present, summary, err := openCheckout(entry)
	if err != nil {
		return err
	}
	defer present.Close()
	if summary.HeadErr != nil {
		return summary.HeadErr
	}
	if summary.Head != entry.Head {
		return errors.New("task checkout has changed")
	}
	audit, err := requireCleanAudit(present)
	if err != nil {
		return err
	}
	if audit.HasSkipWorktree {
		return errors.New("index has skip-worktree entries")
	}
	if audit.HasGitlink {
		return errors.New("checkout contains a submodule")
	}
	trees, err := repo.Worktrees()
	if err != nil {
		return err
	}
	for _, tree := range trees {
		if tree.Name != entry.Name && (inside(tree.Path, target) || inside(tree.Path, entry.Paths.WorkDir)) {
			return errors.New("checkout contains another registered worktree")
		}
	}
	if err := filepath.WalkDir(target, func(path string, item fs.DirEntry, readErr error) error {
		if readErr != nil {
			return readErr
		}
		if item.Name() != ".git" {
			return nil
		}
		if filepath.Dir(path) != target {
			return fmt.Errorf("nested Git repository at %s", filepath.Dir(path))
		}
		if item.IsDir() {
			return filepath.SkipDir
		}
		return nil
	}); err != nil {
		return err
	}
	leasePath := checkoutUseLockPath(stateDirectory(entry.Paths), prefix, n)
	if !apply {
		if pass != nil {
			if err := pass.requireUnrecordedDestination(entry.Head.Branch); err != nil {
				return err
			}
		} else if err := requireUnrecordedDestination(repo, prefix, entry.Head.Branch); err != nil {
			return err
		}
		probe, err := state.ProbeExclusiveLock(leasePath)
		if err != nil {
			return err
		}
		defer probe.Close()
		if probe.Held {
			return errors.New("checkout is in use by tasks sh or cleanup")
		}
		return nil
	}

	// Serialize removal with tasks merges and keep out new shell commands
	// until RemoveWorktree has rechecked and pruned the registration.
	directory, err := operationState(repo)
	if err != nil {
		return err
	}
	lease, err := state.TryLock(checkoutUseLockPath(directory, prefix, n))
	if errors.Is(err, state.ErrBusy) {
		return errors.New("checkout is in use by tasks sh or cleanup")
	}
	if err != nil {
		return err
	}
	defer lease.Close()
	lock, err := state.TryLock(filepath.Join(directory, "merge.lock"))
	if err != nil {
		return err
	}
	defer lock.Close()
	refs, err := repo.LockRefs(map[string]git.ID{
		entry.Head.Branch: entry.Head.ID, dest.ref(): base, store.Branch: selected.metadata,
	})
	if err != nil {
		return err
	}
	defer refs.Close()
	if pass != nil {
		if err := pass.requireUnrecordedDestinationForApply(selected.metadata, entry.Head.Branch); err != nil {
			return err
		}
	} else if err := requireUnrecordedDestination(repo, prefix, entry.Head.Branch); err != nil {
		return err
	}
	return repo.RemoveWorktree(entry.Name, entry.Paths, entry.Head, true)
}

func cleanupIntegrated(repo *git.Repository, source, tip git.ID, dest destination, pass *cleanupPass) (bool, error) {
	key := integratedCacheKey{source: source, tip: tip, dest: dest}
	if pass != nil && !pass.apply {
		if cached, ok := pass.integrated[key]; ok {
			return cached, nil
		}
	}
	if pass != nil {
		pass.integratedChecks++
	}
	ok, err := checkCleanupIntegrated(repo, source, tip, dest, pass)
	if err == nil && pass != nil && !pass.apply {
		if pass.integrated == nil {
			pass.integrated = make(map[integratedCacheKey]bool)
		}
		pass.integrated[key] = ok
	}
	return ok, err
}

func checkCleanupIntegrated(repo *git.Repository, source, tip git.ID, dest destination, pass *cleanupPass) (bool, error) {
	if reachable, err := repo.IsAncestor(source, tip); err != nil || reachable {
		return reachable, err
	}
	var entry *checkout
	var err error
	if pass != nil {
		entry, err = pass.destinationCheckout(dest)
	} else {
		entry, err = destinationCheckout(repo, dest)
	}
	if err != nil {
		return false, err
	}
	if entry != nil {
		opened, summary, err := openCheckout(*entry)
		if err != nil {
			return false, err
		}
		defer opened.Close()
		if summary.HeadErr != nil {
			return false, summary.HeadErr
		}
		if summary.Head.Branch != dest.ref() || summary.Head.ID != tip {
			return false, fmt.Errorf("local %s changed during cleanup", dest)
		}
		return opened.MergeWouldKeepTree(source, tip, dest.ref())
	}
	return repo.BranchMergeWouldKeepTree(source, tip, dest.ref())
}
