/// Minimal progress sink so the ingestion pipeline can report ticks without
/// pulling in a TUI library. The CLI plugs in an `indicatif`-backed impl;
/// background callers (watcher, tests) use [`NoopProgress`].
pub trait Progress: Send + Sync {
    /// Switch to a named phase. Implementations typically swap the active
    /// progress bar / spinner. Phases used today:
    /// `scip:gen`, `scip:parse`, `db:write`, `db:swap`.
    fn phase(&self, name: &str);
    /// Total work units for the *current* phase. May be called multiple
    /// times per phase (re-uses the same bar).
    fn set_total(&self, total: u64);
    /// Advance the current phase by `delta` units.
    fn tick(&self, delta: u64);
    /// Finalize the current phase with a one-line summary message.
    fn finish(&self, msg: &str);
}

pub struct NoopProgress;

impl Progress for NoopProgress {
    fn phase(&self, _: &str) {}
    fn set_total(&self, _: u64) {}
    fn tick(&self, _: u64) {}
    fn finish(&self, _: &str) {}
}
