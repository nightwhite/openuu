//! One line in the app's log per connection attempt: when each step was reached, in milliseconds
//! from the start of the attempt. It names no address and no computer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

const STEPS: usize = 7;
const NAMES: [&str; STEPS] = [
    "socket",
    "challenge",
    "answer",
    "ice",
    "control",
    "video",
    "shown",
];

#[derive(Clone, Copy)]
pub(crate) enum Step {
    Socket = 0,
    Challenge = 1,
    Answer = 2,
    Ice = 3,
    Control = 4,
    Video = 5,
    Shown = 6,
}

pub(crate) struct Timeline {
    started: Instant,
    /// Milliseconds from `started` plus one, so that zero is a step not reached yet.
    reached: [AtomicU32; STEPS],
    logged: AtomicBool,
}

impl Timeline {
    pub(crate) fn starting(started: Instant) -> Arc<Self> {
        Arc::new(Self {
            started,
            reached: Default::default(),
            logged: AtomicBool::new(false),
        })
    }

    /// Records when `step` was first reached. A later time does not replace it.
    pub(crate) fn reach(&self, step: Step) {
        let ms = u32::try_from(self.started.elapsed().as_millis()).unwrap_or(u32::MAX - 1) + 1;
        let _ = self.reached[step as usize].compare_exchange(
            0,
            ms,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Forgets the steps from `from` on, as a retry starts over from there. The line is written again.
    pub(crate) fn restart_from(&self, from: Step) {
        for slot in &self.reached[from as usize..] {
            slot.store(0, Ordering::Relaxed);
        }
        self.logged.store(false, Ordering::Relaxed);
    }

    /// Writes the line once per attempt: when its picture is shown, or when it ends without one.
    pub(crate) fn log(&self, path: &str, result: &str) {
        if self.logged.swap(true, Ordering::Relaxed) {
            return;
        }
        let reached: [u32; STEPS] =
            std::array::from_fn(|i| self.reached[i].load(Ordering::Relaxed));
        eprintln!("[openuu-nsh] info connect {}", line(&reached, path, result));
    }
}

/// The fields of the line, in the order the steps are reached. `reached` holds what `reach` stores.
pub(crate) fn line(reached: &[u32; STEPS], path: &str, result: &str) -> String {
    let mut out = String::new();
    for (name, &value) in NAMES.iter().zip(reached) {
        match value {
            0 => out.push_str(&format!("{name}=- ")),
            ms => out.push_str(&format!("{name}={} ", ms - 1)),
        }
    }
    out.push_str(&format!("path={path} result={result}"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_has_each_step_in_order_and_names_nothing() {
        let reached = [13, 0, 58, 141, 0, 190, 0];
        assert_eq!(
            line(&reached, "direct", "shown"),
            "socket=12 challenge=- answer=57 ice=140 control=- video=189 shown=- path=direct result=shown"
        );
    }

    #[test]
    fn the_first_time_a_step_is_reached_is_the_one_kept() {
        let timeline = Timeline::starting(Instant::now());
        timeline.reach(Step::Ice);
        let first = timeline.reached[Step::Ice as usize].load(Ordering::Relaxed);
        timeline.reach(Step::Ice);
        assert_eq!(
            timeline.reached[Step::Ice as usize].load(Ordering::Relaxed),
            first
        );
        assert_ne!(first, 0);
    }

    #[test]
    fn a_retry_forgets_the_steps_from_its_start_on() {
        let timeline = Timeline::starting(Instant::now());
        timeline.reach(Step::Socket);
        timeline.reach(Step::Answer);
        timeline.log("direct", "failed");
        timeline.restart_from(Step::Answer);
        assert_ne!(
            timeline.reached[Step::Socket as usize].load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            timeline.reached[Step::Answer as usize].load(Ordering::Relaxed),
            0
        );
        assert!(!timeline.logged.load(Ordering::Relaxed));
    }

    #[test]
    fn the_line_is_written_once() {
        let timeline = Timeline::starting(Instant::now());
        timeline.log("relay", "failed");
        assert!(timeline.logged.load(Ordering::Relaxed));
        timeline.log("direct", "shown");
    }
}
