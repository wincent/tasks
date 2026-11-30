//go:build darwin || linux

package state

import (
	"os"
	"time"
)

// RacyStatMargin is the minimum age a directory's mtime and ctime must have
// relative to a capture timestamp before its stat metadata is safe to cache
// across polls. It stays well above Linux CLOCK_REALTIME_COARSE granularity
// (~4ms at 250 Hz, 10ms at 100 Hz) while remaining below the watch poll
// intervals (250ms active, 1s idle) so a quiet directory settles into the
// cache on the next watch tick.
const RacyStatMargin = 100 * time.Millisecond

// SameVersion catches replacement and in-place edits, including edits that
// restore the old content and mtime while an editor or launcher is unlocked.
func SameVersion(a, b os.FileInfo) bool {
	if a == nil || b == nil {
		return a == nil && b == nil
	}
	before, ok := statCtime(a)
	if !ok {
		return false
	}
	after, ok := statCtime(b)
	if !ok {
		return false
	}
	return os.SameFile(a, b) && a.Size() == b.Size() && a.ModTime() == b.ModTime() && before == after
}

// VersionSettled reports whether info's mtime and ctime are strictly older than
// capturedAt by at least RacyStatMargin. Directory listings captured within the
// racy-stat window (or with timestamps at/after capturedAt) must not be cached
// across polls because a same-tick mutation can preserve (dev, ino, size,
// mtime, ctime).
func VersionSettled(info os.FileInfo, capturedAt time.Time) bool {
	if info == nil || capturedAt.IsZero() {
		return false
	}
	ct, ok := statCtime(info)
	if !ok {
		return false
	}
	cutoff := capturedAt.Add(-RacyStatMargin)
	ctime := time.Unix(int64(ct.Sec), int64(ct.Nsec))
	return info.ModTime().Before(cutoff) && ctime.Before(cutoff)
}
