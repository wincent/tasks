package cli

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
)

// The caller holds the task lock in apply mode.
func cleanMergedBranch(repo *git.Repository, name string, ref git.Reference, retained []checkout, prefix store.Prefix, defaultTarget destination, selected cleanupTarget, apply bool, pass *cleanupPass) error {
	dest := selected.destination
	if ref.Symbolic != "" {
		return errors.New("symbolic branch refs are protected")
	}
	tip, err := resolveDestinationTip(repo, defaultTarget, dest, pass)
	if err != nil {
		return err
	}
	merged, err := cleanupIntegrated(repo, ref.ID, tip, dest, pass)
	if err != nil {
		return err
	}
	if !merged {
		return fmt.Errorf("branch is not merged into local %s", dest)
	}
	if !apply {
		if pass != nil {
			if err := pass.requireUnrecordedDestination(name); err != nil {
				return err
			}
			return pass.checkPreviewBranchReservations(retained, name)
		}
		if err := requireUnrecordedDestination(repo, prefix, name); err != nil {
			return err
		}
		return checkBranchReservations(retained, name)
	}

	// Keep the merge check and the metadata that selected its destination
	// valid through deletion.
	tx, err := repo.Prepare(name, git.ID{}, map[string]git.ID{
		name: ref.ID, dest.ref(): tip, store.Branch: selected.metadata,
	}, git.Signature{}, "")
	if err != nil {
		return err
	}
	defer tx.Close()
	if pass != nil {
		if err := pass.requireUnrecordedDestinationForApply(selected.metadata, name); err != nil {
			return err
		}
	} else if err := requireUnrecordedDestination(repo, prefix, name); err != nil {
		return err
	}
	var fresh []checkout
	if pass != nil {
		fresh, err = pass.freshCheckouts()
	} else {
		fresh, err = checkouts(repo)
	}
	if err != nil {
		return err
	}
	if err := checkBranchReservations(fresh, name); err != nil {
		return err
	}
	return tx.Commit()
}

type reservationKind uint8

const (
	reservationCheckedOut reservationKind = iota
	reservationRebaseHead
	reservationRebaseUpdate
	reservationBisect
)

func (k reservationKind) err(path string) error {
	switch k {
	case reservationCheckedOut:
		return fmt.Errorf("still checked out at %s", path)
	case reservationRebaseHead:
		return fmt.Errorf("rebase at %s still uses the branch", path)
	case reservationRebaseUpdate:
		return fmt.Errorf("rebase at %s will update the branch", path)
	case reservationBisect:
		return fmt.Errorf("bisect at %s still uses the branch", path)
	default:
		panic(fmt.Sprintf("unknown reservation kind %d", k))
	}
}

type branchReservations struct {
	byBranch map[string]error
	global   error
}

func collectBranchReservations(entries []checkout) branchReservations {
	var res branchReservations
	res.global = inspectBranchReservations(entries, func(branch string, kind reservationKind, path string) bool {
		if res.byBranch == nil {
			res.byBranch = make(map[string]error, len(entries))
		}
		if _, exists := res.byBranch[branch]; !exists {
			res.byBranch[branch] = kind.err(path)
		}
		return false
	})
	return res
}

func (r branchReservations) check(name string) error {
	if err, ok := r.byBranch[name]; ok {
		return err
	}
	return r.global
}

func checkBranchReservations(entries []checkout, name string) error {
	var matched error
	err := inspectBranchReservations(entries, func(branch string, kind reservationKind, path string) bool {
		if branch == name {
			matched = kind.err(path)
			return true
		}
		return false
	})
	if matched != nil {
		return matched
	}
	return err
}

// inspectBranchReservations walks entries in order, invoking reserve for each
// branch-specific reservation. Returning true from reserve stops the scan
// immediately. Any worktree-wide error that blocks checking further entries is
// returned directly.
func inspectBranchReservations(entries []checkout, reserve func(branch string, kind reservationKind, path string) bool) error {
	for _, entry := range entries {
		if entry.Invalid != "" {
			return fmt.Errorf("cannot check branch use in invalid worktree %s; inspect `git worktree list`", entry.Paths.WorkDir)
		}
		if entry.Head.Branch != "" && reserve(entry.Head.Branch, reservationCheckedOut, entry.Paths.WorkDir) {
			return nil
		}
		// Rebase and bisect detach HEAD but can still use the original branch.
		for _, rebase := range []string{"rebase-merge", "rebase-apply"} {
			dir := filepath.Join(entry.Paths.GitDir, rebase)
			info, err := os.Lstat(dir)
			if errors.Is(err, os.ErrNotExist) {
				continue
			}
			if err != nil {
				return err
			}
			if !info.IsDir() {
				return fmt.Errorf("cannot inspect rebase state at %s", dir)
			}
			data, err := readBranchReservation(filepath.Join(dir, "head-name"))
			if err != nil {
				return err
			}
			head := strings.TrimSpace(string(data))
			if !strings.HasPrefix(head, "refs/heads/") && head != "detached HEAD" {
				return fmt.Errorf("cannot determine the rebase branch at %s", entry.Paths.WorkDir)
			}
			if head != "detached HEAD" && reserve(head, reservationRebaseHead, entry.Paths.WorkDir) {
				return nil
			}
			stop, err := inspectRebaseUpdates(dir, reserve)
			if err != nil {
				return err
			}
			if stop {
				return nil
			}
		}
		path := filepath.Join(entry.Paths.GitDir, "BISECT_START")
		data, err := readBranchReservation(path)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return err
		}
		start := strings.TrimSpace(string(data))
		if start == "" || strings.ContainsAny(start, " \t\r\n") {
			return fmt.Errorf("cannot determine the bisect branch at %s", entry.Paths.WorkDir)
		}
		if strings.HasPrefix(start, "refs/heads/") {
			if reserve(start, reservationBisect, entry.Paths.WorkDir) {
				return nil
			}
		} else {
			if reserve(start, reservationBisect, entry.Paths.WorkDir) ||
				reserve("refs/heads/"+start, reservationBisect, entry.Paths.WorkDir) {
				return nil
			}
		}
	}
	return nil
}

func readBranchReservation(path string) ([]byte, error) {
	data, err := state.ReadRegular(path)
	if errors.Is(err, state.ErrNotRegularFile) {
		return nil, fmt.Errorf("cannot inspect branch reservation at %s", path)
	}
	return data, err
}

func inspectRebaseUpdates(dir string, reserve func(branch string, kind reservationKind, path string) bool) (bool, error) {
	path := filepath.Join(dir, "update-refs")
	data, err := readBranchReservation(path)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	if len(data) == 0 {
		return false, nil
	}
	// Git writes triples of ref name, original OID and new OID, one per line.
	lines := strings.Split(strings.TrimSuffix(string(data), "\n"), "\n")
	if len(lines)%3 != 0 {
		return false, fmt.Errorf("cannot inspect rebase ref updates at %s", path)
	}
	for i := 0; i < len(lines); i += 3 {
		if reserve(lines[i], reservationRebaseUpdate, dir) {
			return true, nil
		}
	}
	return false, nil
}
