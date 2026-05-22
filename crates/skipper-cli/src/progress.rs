use std::sync::Mutex;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use skipper_store::Progress;

/// TTY progress reporter backed by `indicatif`. Maintains a single bar that
/// is reconfigured at phase boundaries:
///
/// - Phases that call `set_total(n)` show a determinate bar with ETA.
/// - Phases that never set a total show an indeterminate spinner with elapsed
///   time. `scip:gen` is the obvious case — rust-analyzer is a subprocess.
pub struct IndicatifProgress {
    bar: Mutex<ProgressBar>,
}

impl IndicatifProgress {
    pub fn new() -> Self {
        Self {
            bar: Mutex::new(make_spinner("starting…")),
        }
    }
}

impl Default for IndicatifProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress for IndicatifProgress {
    fn phase(&self, name: &str) {
        let mut guard = self.bar.lock().unwrap_or_else(|e| e.into_inner());
        // Finish-and-clear the previous bar so its line gets replaced cleanly
        // (rather than left as a stale "100%" above the new bar).
        guard.finish_and_clear();
        *guard = make_spinner(name);
    }

    fn set_total(&self, total: u64) {
        let mut guard = self.bar.lock().unwrap_or_else(|e| e.into_inner());
        // Convert the current spinner into a determinate bar at the same
        // prefix (phase name). `indicatif` doesn't support in-place style
        // promotion, so we recreate the bar carrying the prefix forward.
        let prefix = guard.prefix();
        guard.finish_and_clear();
        let bar = ProgressBar::new(total);
        bar.set_style(determinate_style());
        bar.set_prefix(prefix);
        *guard = bar;
    }

    fn tick(&self, delta: u64) {
        let guard = self.bar.lock().unwrap_or_else(|e| e.into_inner());
        guard.inc(delta);
    }

    fn finish(&self, msg: &str) {
        let guard = self.bar.lock().unwrap_or_else(|e| e.into_inner());
        guard.finish_with_message(msg.to_owned());
    }
}

fn make_spinner(phase: &str) -> ProgressBar {
    let bar = ProgressBar::new_spinner();
    bar.set_style(spinner_style());
    bar.set_prefix(phase.to_owned());
    // Keep the spinner animating even when no `tick` calls arrive (e.g. while
    // the rust-analyzer subprocess runs). 100ms matches indicatif's default
    // animation cadence.
    bar.enable_steady_tick(Duration::from_millis(100));
    bar
}

fn spinner_style() -> ProgressStyle {
    ProgressStyle::with_template("{spinner:.cyan} [{prefix}] {elapsed_precise} {msg}")
        .expect("static template compiles")
        .tick_chars("⠁⠂⠄⡀⢀⠠⠐⠈ ")
}

fn determinate_style() -> ProgressStyle {
    ProgressStyle::with_template(
        "  [{prefix}] {bar:30.cyan/blue} {pos}/{len} ({eta}) {msg}",
    )
    .expect("static template compiles")
    .progress_chars("=> ")
}
