use std::time::Duration;

use gpui_scheduler::Instant;
use itertools::Itertools;
use smallvec::SmallVec;

#[cfg(feature = "profiler")]
use crate::action::Action;

#[doc(hidden)]
#[derive(Clone)]
pub struct ActionStatistics {
    runtime_to_beat: Duration,

    longest_runtimes: heapless::Vec<ActionTiming, 5>,
    running: SmallVec<[(&'static str, Instant); 4]>,
}

impl std::fmt::Debug for ActionStatistics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct RunningActions<'a>(&'a [(&'static str, Instant)]);

        impl std::fmt::Debug for RunningActions<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_list()
                    .entries(self.0.iter().map(|&(id, started)| (id, started.elapsed())))
                    .finish()
            }
        }

        f.debug_struct("ActionStatistics")
            .field("runtime_to_beat", &self.runtime_to_beat)
            .field("longest_runtimes", &self.longest_runtimes)
            .field("running", &RunningActions(&self.running))
            .finish()
    }
}

impl std::fmt::Display for ActionStatistics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Actions that blocked the longest\n")?;
        for action in self
            .longest_runtimes(true)
            .sorted_by_key(|action| action.runtime())
            .rev()
        {
            f.write_fmt(format_args!(
                "{:<20} - {}",
                format!("{:?}", action.runtime()), // impl dbg does not support alignment
                action.name
            ))?;
            writeln!(f)?;
        }
        Ok(())
    }
}

impl Default for ActionStatistics {
    fn default() -> Self {
        Self::new()
    }
}

impl ActionStatistics {
    const fn new() -> Self {
        Self {
            // This keeps more calls on the fast path by only tracking
            // problematic polls
            runtime_to_beat: Duration::from_micros(100),
            longest_runtimes: heapless::Vec::new(),
            running: SmallVec::new_const(),
        }
    }

    pub fn take(&mut self) -> Self {
        let taken = std::mem::take(self);
        self.running = taken.running.clone();
        taken
    }

    pub fn is_empty(&self) -> bool {
        self.longest_runtimes.is_empty()
    }

    #[cfg(feature = "profiler")]
    pub fn update_running_action(&mut self, action: &'static str, started: Instant) {
        self.running.push((action, started));
    }
    #[cfg(not(feature = "profiler"))]
    pub fn update_running_action(&mut self, _action: &'static str, _started: Instant) {}

    #[cfg(feature = "profiler")]
    pub fn save_action_timing(&mut self, now: Instant) {
        let Some((action, started)) = self.running.pop() else {
            // Actions are ran only on the foreground executor and therefore
            // sequentially _except_ in tests where they can run concurrently.
            //
            // When ran sequentially self.running will always be non-empty. When ran
            // concurrently that is no longer true. But that is fine, we do not
            // need to track action timings in tests.
            std::hint::cold_path();
            return;
        };

        let timing = ActionTiming {
            name: action,
            start: started,
            end: now,
        };

        let runtime = timing.duration();
        if runtime >= self.runtime_to_beat {
            std::hint::cold_path(); // most actions are not the worst, optimize for that

            if self.longest_runtimes.is_full()
                && let Some(to_replace) = self
                    .longest_runtimes
                    .iter_mut()
                    .min_by_key(|action| action.runtime())
            {
                *to_replace = timing;
            } else {
                self.longest_runtimes
                    .push(timing)
                    .expect("just checked it is not full");
            };

            // Every action qualifies until the list is full.
            if self.longest_runtimes.is_full() {
                self.runtime_to_beat = self
                    .longest_runtimes
                    .iter()
                    .map(|action| action.runtime())
                    .min()
                    .expect("never empty");
            }
        }
    }
    #[cfg(not(feature = "profiler"))]
    pub fn save_action_timing(&mut self, _now: Instant) {}

    pub fn longest_runtimes(&self, include_running: bool) -> impl Iterator<Item = ActionTiming> {
        let running = if include_running {
            self.running.as_slice()
        } else {
            &[]
        };
        let running_timings = (!running.is_empty()).then(|| {
            let now = Instant::now();
            running
                .iter()
                .copied()
                .map(move |(name, start)| ActionTiming {
                    name,
                    start,
                    end: now,
                })
        });
        self.longest_runtimes
            .iter()
            .copied()
            .chain(running_timings.into_iter().flatten())
    }
}

#[doc(hidden)]
/// Unstable timing data for profiler consumers.
#[derive(Copy, Clone)]
pub struct ActionTiming {
    pub name: &'static str,
    pub start: Instant,
    pub end: Instant,
}

impl core::fmt::Debug for ActionTiming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionTiming")
            .field("name", &self.name)
            .field("runtime", &self.runtime())
            .finish()
    }
}

impl ActionTiming {
    pub fn duration(&self) -> Duration {
        self.end.saturating_duration_since(self.start)
    }
}

impl ActionTiming {
    #[doc(hidden)]
    pub fn runtime(&self) -> Duration {
        self.duration()
    }
}

// The profiler is careful to never block when the lock is held, therefore a
// spinlock is optimal.
#[cfg(feature = "profiler")]
static ACTION_STATISTICS: spin::Mutex<ActionStatistics> =
    const { spin::Mutex::new(ActionStatistics::new()) };

#[doc(hidden)]
#[cfg(feature = "profiler")]
pub(crate) fn update_running_action(
    action: &(dyn Action + 'static),
    started: Instant,
    cx: &mut crate::App,
) -> &'static str {
    let action = action.type_id();
    let action = cx.actions.try_resolve_action(&action).unwrap_or("un-named");
    ACTION_STATISTICS
        .lock()
        .update_running_action(action, started);
    action
}

#[doc(hidden)]
#[cfg(feature = "profiler")]
pub(crate) fn save_action_timing(ended: Instant) {
    ACTION_STATISTICS.lock().save_action_timing(ended);
}

#[doc(hidden)]
#[cfg(feature = "profiler")]
pub fn take_action_stats() -> ActionStatistics {
    ACTION_STATISTICS.lock().take()
}

#[doc(hidden)]
#[cfg(not(feature = "profiler"))]
pub fn take_action_stats() -> ActionStatistics {
    ActionStatistics::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_timing_runtime_saturates_when_end_precedes_start() {
        let end = Instant::now();
        let start = end + Duration::from_millis(10);
        let timing = ActionTiming {
            name: "reversed",
            start,
            end,
        };

        assert_eq!(timing.duration(), Duration::ZERO);
        assert_eq!(timing.runtime(), Duration::ZERO);
        assert!(format!("{timing:?}").contains("reversed"));
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn the_longest_actions_are_kept() {
        let start = Instant::now();
        let mut statistics = ActionStatistics::new();
        for runtime in [1000, 200, 300, 400, 500, 600] {
            statistics.update_running_action("action", start);
            statistics.save_action_timing(start + Duration::from_millis(runtime));
        }
        let mut kept: Vec<u128> = statistics
            .longest_runtimes(false)
            .map(|action| action.runtime().as_millis())
            .collect();
        kept.sort_unstable();
        assert_eq!(kept, [300, 400, 500, 600, 1000]);
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn nested_action_dispatch_preserves_outer_completed_timing() {
        let mut stats = ActionStatistics::default();
        let base = Instant::now();

        stats.update_running_action("outer", base);
        stats.update_running_action("inner", base + Duration::from_millis(1));
        stats.save_action_timing(base + Duration::from_millis(3));
        stats.save_action_timing(base + Duration::from_millis(10));

        let completed: Vec<(&'static str, Duration)> = stats
            .longest_runtimes(false)
            .map(|timing| (timing.name, timing.runtime()))
            .collect();
        assert_eq!(
            completed,
            vec![
                ("inner", Duration::from_millis(2)),
                ("outer", Duration::from_millis(10)),
            ]
        );
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn nested_actions_record_outer_and_inner_timings() {
        let mut stats = ActionStatistics::default();
        let base = Instant::now();

        stats.update_running_action("outer", base);
        stats.update_running_action("inner", base + Duration::from_millis(1));

        let active_names: Vec<&'static str> = stats
            .longest_runtimes(true)
            .map(|timing| timing.name)
            .collect();
        assert_eq!(active_names, vec!["outer", "inner"]);
        assert!(stats.longest_runtimes(false).next().is_none());

        let debug = format!("{stats:?}");
        assert!(
            debug.contains("outer"),
            "debug output missing outer: {debug}"
        );
        assert!(
            debug.contains("inner"),
            "debug output missing inner: {debug}"
        );

        stats.save_action_timing(base + Duration::from_millis(3));
        let completed_after_inner: Vec<(&'static str, Duration)> = stats
            .longest_runtimes(false)
            .map(|timing| (timing.name, timing.runtime()))
            .collect();
        assert_eq!(
            completed_after_inner,
            vec![("inner", Duration::from_millis(2))]
        );
        let active_after_inner: Vec<&'static str> = stats
            .longest_runtimes(true)
            .map(|timing| timing.name)
            .collect();
        assert_eq!(active_after_inner, vec!["inner", "outer"]);

        stats.save_action_timing(base + Duration::from_millis(10));
        let completed_all: Vec<(&'static str, Duration)> = stats
            .longest_runtimes(false)
            .map(|timing| (timing.name, timing.runtime()))
            .collect();
        assert_eq!(
            completed_all,
            vec![
                ("inner", Duration::from_millis(2)),
                ("outer", Duration::from_millis(10)),
            ]
        );
        assert_eq!(stats.longest_runtimes(true).count(), 2);
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn take_preserves_running_action_stack() {
        let mut stats = ActionStatistics::default();
        let base = Instant::now();

        stats.update_running_action("outer", base);
        stats.update_running_action("inner", base + Duration::from_millis(1));

        let snapshot = stats.take();
        let snapshot_names: Vec<&'static str> = snapshot
            .longest_runtimes(true)
            .map(|timing| timing.name)
            .collect();
        assert_eq!(snapshot_names, vec!["outer", "inner"]);

        stats.save_action_timing(base + Duration::from_millis(2));
        stats.save_action_timing(base + Duration::from_millis(6));

        let completed: Vec<(&'static str, Duration)> = stats
            .longest_runtimes(false)
            .map(|timing| (timing.name, timing.runtime()))
            .collect();
        assert_eq!(
            completed,
            vec![
                ("inner", Duration::from_millis(1)),
                ("outer", Duration::from_millis(6)),
            ]
        );
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn deeply_nested_actions_spill_beyond_inline_stack_and_unwind() {
        let mut stats = ActionStatistics::default();
        let base = Instant::now();
        let names = ["level_0", "level_1", "level_2", "level_3", "level_4"];

        for (index, name) in names.iter().enumerate() {
            stats.update_running_action(name, base + Duration::from_millis(index as u64));
        }

        let snapshot = stats.take();
        let snapshot_names: Vec<&'static str> = snapshot
            .longest_runtimes(true)
            .map(|timing| timing.name)
            .collect();
        assert_eq!(snapshot_names, names);

        for index in (0..names.len()).rev() {
            let offset = (names.len() * 2 - index) as u64;
            stats.save_action_timing(base + Duration::from_millis(offset));
        }

        let completed: Vec<(&'static str, Duration)> = stats
            .longest_runtimes(false)
            .map(|timing| (timing.name, timing.runtime()))
            .collect();
        assert_eq!(
            completed,
            vec![
                ("level_4", Duration::from_millis(2)),
                ("level_3", Duration::from_millis(4)),
                ("level_2", Duration::from_millis(6)),
                ("level_1", Duration::from_millis(8)),
                ("level_0", Duration::from_millis(10)),
            ]
        );
        assert_eq!(stats.longest_runtimes(true).count(), 5);
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn save_action_timing_on_empty_stack_is_noop() {
        let mut stats = ActionStatistics::default();
        let base = Instant::now();

        stats.save_action_timing(base);
        assert!(stats.is_empty());

        stats.update_running_action("only", base);
        stats.save_action_timing(base + Duration::from_millis(1));
        stats.save_action_timing(base + Duration::from_millis(2));
        assert_eq!(stats.longest_runtimes(false).count(), 1);
    }

    #[cfg(feature = "profiler")]
    #[test]
    fn future_start_saturates_in_save_display_and_debug() {
        let mut stats = ActionStatistics::default();
        let future_start = Instant::now() + Duration::from_secs(60);

        stats.update_running_action("virtual_clock", future_start);
        let display = format!("{stats}");
        assert!(display.contains("virtual_clock"));
        let debug = format!("{stats:?}");
        assert!(debug.contains("virtual_clock"));

        stats.save_action_timing(Instant::now());
        assert!(stats.is_empty());
    }
}
