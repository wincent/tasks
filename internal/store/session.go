package store

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
)

type checkoutIdentity struct {
	dirInfo           os.FileInfo
	dotGitInfo        os.FileInfo
	gitDirInfo        os.FileInfo
	gitdirLinkInfo    os.FileInfo
	commondirLinkInfo os.FileInfo
	commonDirInfo     os.FileInfo
}

type refFileWitness struct {
	info os.FileInfo // nil means ENOENT
}

func captureRefFile(path string) (refFileWitness, bool) {
	info, err := os.Lstat(path)
	if errors.Is(err, os.ErrNotExist) {
		return refFileWitness{}, true
	}
	if err != nil || !info.Mode().IsRegular() {
		return refFileWitness{}, false
	}
	return refFileWitness{info: info}, true
}

func (w refFileWitness) same(other refFileWitness) bool {
	if w.info == nil || other.info == nil {
		return w.info == nil && other.info == nil
	}
	return state.SameVersion(w.info, other.info)
}

func (w refFileWitness) settled(capturedAt time.Time) bool {
	return w.info == nil || state.VersionSettled(w.info, capturedAt)
}

type checkoutRefState struct {
	configInfo     os.FileInfo
	refsDirInfo    os.FileInfo
	headsDirInfo   os.FileInfo
	targetDirs     []os.FileInfo
	headFile       refFileWitness
	tasksRefFile   refFileWitness
	targetRefFile  refFileWitness
	packedRefsFile refFileWitness
}

func captureCheckoutRefState(gitDir, commonDir, targetBranch string) (checkoutRefState, bool) {
	configInfo, err := os.Lstat(filepath.Join(commonDir, "config"))
	if err != nil || !configInfo.Mode().IsRegular() {
		return checkoutRefState{}, false
	}
	refsDirInfo, err := os.Lstat(filepath.Join(commonDir, "refs"))
	if err != nil || !refsDirInfo.IsDir() {
		return checkoutRefState{}, false
	}
	headsDir := filepath.Join(commonDir, "refs", "heads")
	headsDirInfo, err := os.Lstat(headsDir)
	if err != nil || !headsDirInfo.IsDir() {
		return checkoutRefState{}, false
	}
	var targetDirs []os.FileInfo
	if strings.Contains(targetBranch, "/") {
		parts := strings.Split(targetBranch, "/")
		cur := headsDir
		for _, part := range parts[:len(parts)-1] {
			cur = filepath.Join(cur, part)
			info, err := os.Lstat(cur)
			if errors.Is(err, os.ErrNotExist) {
				targetDirs = append(targetDirs, nil)
				break
			}
			if err != nil || !info.IsDir() {
				return checkoutRefState{}, false
			}
			targetDirs = append(targetDirs, info)
		}
	}
	headFile, ok := captureRefFile(filepath.Join(gitDir, "HEAD"))
	if !ok || headFile.info == nil {
		return checkoutRefState{}, false
	}
	tasksRefFile, ok := captureRefFile(filepath.Join(headsDir, "tasks"))
	if !ok {
		return checkoutRefState{}, false
	}
	targetRefFile, ok := captureRefFile(filepath.Join(headsDir, filepath.FromSlash(targetBranch)))
	if !ok {
		return checkoutRefState{}, false
	}
	packedRefsFile, ok := captureRefFile(filepath.Join(commonDir, "packed-refs"))
	if !ok {
		return checkoutRefState{}, false
	}
	return checkoutRefState{
		configInfo:     configInfo,
		refsDirInfo:    refsDirInfo,
		headsDirInfo:   headsDirInfo,
		targetDirs:     targetDirs,
		headFile:       headFile,
		tasksRefFile:   tasksRefFile,
		targetRefFile:  targetRefFile,
		packedRefsFile: packedRefsFile,
	}, true
}

func (a checkoutRefState) same(b checkoutRefState) bool {
	if !state.SameVersion(a.configInfo, b.configInfo) ||
		!os.SameFile(a.refsDirInfo, b.refsDirInfo) ||
		!os.SameFile(a.headsDirInfo, b.headsDirInfo) ||
		len(a.targetDirs) != len(b.targetDirs) {
		return false
	}
	for i := range a.targetDirs {
		if a.targetDirs[i] == nil || b.targetDirs[i] == nil {
			if a.targetDirs[i] != nil || b.targetDirs[i] != nil {
				return false
			}
			continue
		}
		if !os.SameFile(a.targetDirs[i], b.targetDirs[i]) {
			return false
		}
	}
	return a.headFile.same(b.headFile) &&
		a.tasksRefFile.same(b.tasksRefFile) &&
		a.targetRefFile.same(b.targetRefFile) &&
		a.packedRefsFile.same(b.packedRefsFile)
}

func (a checkoutRefState) settled(capturedAt time.Time) bool {
	return state.VersionSettled(a.configInfo, capturedAt) &&
		a.headFile.settled(capturedAt) &&
		a.tasksRefFile.settled(capturedAt) &&
		a.targetRefFile.settled(capturedAt) &&
		a.packedRefsFile.settled(capturedAt)
}

type sessionStore struct {
	store           *Store
	commonDir       string
	identity        checkoutIdentity
	validatedHead   git.ID
	validatedTarget string
	refState        *checkoutRefState
}

func captureCheckoutIdentity(st *Store, commonDir string) (checkoutIdentity, bool) {
	dirInfo, err := os.Lstat(st.Path)
	if err != nil {
		return checkoutIdentity{}, false
	}
	dotGitInfo, err := os.Lstat(filepath.Join(st.Path, ".git"))
	if err != nil || !dotGitInfo.Mode().IsRegular() {
		return checkoutIdentity{}, false
	}
	gitDirInfo, err := os.Lstat(st.Paths.GitDir)
	if err != nil {
		return checkoutIdentity{}, false
	}
	gitdirLinkInfo, err := os.Lstat(filepath.Join(st.Paths.GitDir, "gitdir"))
	if err != nil || !gitdirLinkInfo.Mode().IsRegular() {
		return checkoutIdentity{}, false
	}
	commondirLinkInfo, err := os.Lstat(filepath.Join(st.Paths.GitDir, "commondir"))
	if err != nil || !commondirLinkInfo.Mode().IsRegular() {
		return checkoutIdentity{}, false
	}
	commonDirInfo, err := os.Lstat(commonDir)
	if err != nil {
		return checkoutIdentity{}, false
	}
	return checkoutIdentity{
		dirInfo:           dirInfo,
		dotGitInfo:        dotGitInfo,
		gitDirInfo:        gitDirInfo,
		gitdirLinkInfo:    gitdirLinkInfo,
		commondirLinkInfo: commondirLinkInfo,
		commonDirInfo:     commonDirInfo,
	}, true
}

func (o *sessionStore) sameCheckout() bool {
	curDir, err := os.Lstat(o.store.Path)
	if err != nil || !os.SameFile(o.identity.dirInfo, curDir) {
		return false
	}
	curDotGit, err := os.Lstat(filepath.Join(o.store.Path, ".git"))
	if err != nil || !state.SameVersion(o.identity.dotGitInfo, curDotGit) {
		return false
	}
	curGitDir, err := os.Lstat(o.store.Paths.GitDir)
	if err != nil || !os.SameFile(o.identity.gitDirInfo, curGitDir) {
		return false
	}
	curGitdirLink, err := os.Lstat(filepath.Join(o.store.Paths.GitDir, "gitdir"))
	if err != nil || !state.SameVersion(o.identity.gitdirLinkInfo, curGitdirLink) {
		return false
	}
	curCommondirLink, err := os.Lstat(filepath.Join(o.store.Paths.GitDir, "commondir"))
	if err != nil || !state.SameVersion(o.identity.commondirLinkInfo, curCommondirLink) {
		return false
	}
	curCommonDir, err := os.Lstat(o.commonDir)
	if err != nil || !os.SameFile(o.identity.commonDirInfo, curCommonDir) {
		return false
	}
	return true
}

func (o *sessionStore) borrow() *Store {
	view := *o.store
	view.borrowed = true
	return &view
}

type storeCache struct {
	opened    *sessionStore
	retired   []*Store
	opens     int
	refChecks int
	now       func() time.Time
}

func (c *storeCache) currentTime() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

func (c *storeCache) retireStore() {
	if c.opened != nil {
		c.retired = append(c.retired, c.opened.store)
		c.opened = nil
	}
}

func (c *storeCache) closeStores() {
	c.retireStore()
	for _, st := range c.retired {
		st.Close()
	}
	c.retired = nil
}

func (c *storeCache) adoptStore(opened openedStore) *Store {
	c.opens++
	id, ok := captureCheckoutIdentity(opened.store, opened.commonDir)
	if !ok {
		return opened.store
	}
	c.retireStore()
	c.opened = &sessionStore{
		store:           opened.store,
		commonDir:       opened.commonDir,
		identity:        id,
		validatedHead:   opened.headID,
		validatedTarget: opened.targetBranch,
	}
	return c.opened.borrow()
}

// reusableStore returns a borrowed view of the cached open tasks checkout
// after verifying that its filesystem registration, HEAD, and history
// independence still hold. Any filesystem identity change retires the cached
// handle so callers fall back to a full fresh open.
func (c *storeCache) reusableStore() (*Store, bool, error) {
	o := c.opened
	if o == nil {
		return nil, false, nil
	}
	if !o.sameCheckout() {
		c.retireStore()
		return nil, false, nil
	}
	capturedAt := c.currentTime()
	if o.refState != nil {
		if cur, ok := captureCheckoutRefState(o.store.Paths.GitDir, o.commonDir, o.validatedTarget); ok && o.refState.same(cur) && cur.settled(capturedAt) {
			return o.borrow(), true, nil
		}
		o.refState = nil
	}
	c.refChecks++
	before, beforeOK := captureCheckoutRefState(o.store.Paths.GitDir, o.commonDir, o.validatedTarget)
	head, err := o.store.Repository.Head()
	if err != nil {
		c.retireStore()
		return nil, false, err
	}
	if head.Branch != Branch || head.ID == (git.ID{}) {
		c.retireStore()
		return nil, false, fmt.Errorf("%s must have the committed tasks branch checked out; preserve its edits before switching branches", o.store.Path)
	}
	targetBranch := o.validatedTarget
	if head.ID != o.validatedHead {
		targetBranch, err = targetBranchAt(o.store.Repository, head.ID)
		if err != nil {
			c.retireStore()
			return nil, false, err
		}
	}
	if err := checkHistoryIndependence(o.store.Repository, o.commonDir, head.ID, targetBranch); err != nil {
		c.retireStore()
		return nil, false, err
	}
	sameTarget := targetBranch == o.validatedTarget
	o.validatedHead = head.ID
	o.validatedTarget = targetBranch
	if beforeOK && sameTarget {
		if after, afterOK := captureCheckoutRefState(o.store.Paths.GitDir, o.commonDir, targetBranch); afterOK && before.same(after) && after.settled(capturedAt) {
			o.refState = &after
		}
	}
	return o.borrow(), true, nil
}

// Session serializes task number allocation and metadata edits across worktrees.
// Acquire any waiting workflow locks before opening a session.
type Session struct {
	Repository *git.Repository
	Directory  string
	lock       *state.Lock
	ctx        context.Context
	storeCache
}

func Begin(ctx context.Context, repository *git.Repository) (*Session, error) {
	paths, err := repository.Paths()
	if err != nil {
		return nil, err
	}
	directory := filepath.Join(paths.CommonDir, "tasks")
	if err := os.Mkdir(directory, 0700); err != nil && !errors.Is(err, os.ErrExist) {
		return nil, err
	}
	info, err := os.Lstat(directory)
	if err != nil {
		return nil, err
	}
	if !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return nil, errors.New("task state must be a real directory")
	}
	lock, err := state.Acquire(ctx, filepath.Join(directory, "lock"))
	if err != nil {
		return nil, err
	}
	return &Session{Repository: repository, Directory: directory, lock: lock, ctx: ctx}, nil
}

func (s *Session) Close() error {
	s.closeStores()
	if s.lock == nil {
		return nil
	}
	err := s.lock.Close()
	s.lock = nil
	return err
}

func (s *Session) openStore() (*Store, error) {
	if opened, ok, err := s.reusableStore(); err != nil {
		return nil, err
	} else if ok {
		return opened, nil
	}
	opened, err := openDetailed(s.Repository)
	if err != nil {
		return nil, err
	}
	return s.adoptStore(opened), nil
}

func (s *Session) check() error {
	if s.lock == nil {
		return errors.New("task metadata session is closed")
	}
	return s.ctx.Err()
}

// CommitFiles commits only selected task files under the session's metadata
// lock. It reserves the real index, prepares distinct commit and user indexes,
// and holds verification ref locks until task ref publication. The index
// reservation remains held during installation, and it never runs hooks or
// subprocesses. Callers must acquire any task-lifetime/integration locks before
// opening the session.
func (s *Session) CommitFiles(changes map[string][]byte, options CommitOptions) (git.ID, error) {
	if err := s.check(); err != nil {
		return git.ID{}, err
	}
	return s.commitFiles(changes, options)
}
