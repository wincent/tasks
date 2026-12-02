package git

// Opt-in, handle-local diagnostics for configuration operation regressions. The
// repository mutex protects these counters; ordinary handles leave work nil.
type configurationWork struct {
	locations, captures, reads, evaluations, copies, assemblies, nativeRecords, paths uint64
}
