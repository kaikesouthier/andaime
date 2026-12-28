//! How many tokens all projects use together right now, for the top of "All work". It counts in memory only what
//! was used in the last minute; what was used in all is in the store.

use andaime_core::Usage;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// Over how many seconds the tokens of a minute are counted.
const MINUTE: i64 = 60;
/// Over how many seconds what is written is averaged. An answer is counted when it ends, so a second alone says nothing.
const WRITTEN_OVER: i64 = 30;

/// What was used in one second.
#[derive(Clone, Copy, Debug)]
struct Second {
    at: i64,
    read: u64,
    written: u64,
}

/// What the models read and write now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Speed {
    /// Tokens written in a second.
    pub written_per_sec: u64,
    /// Tokens read and written in a minute.
    pub per_min: u64,
}

/// The usage of the last minute, second by second.
#[derive(Debug)]
pub struct Meter {
    /// The second it began in: before a minute is over, it knows only a part of one.
    since: i64,
    seconds: Mutex<VecDeque<Second>>,
}

impl Meter {
    #[must_use]
    pub fn new(now_ms: i64) -> Self {
        Self { since: now_ms.div_euclid(1000), seconds: Mutex::default() }
    }

    /// Counts an answer that ended at `now_ms`.
    pub fn add(&self, now_ms: i64, usage: &Usage) {
        let at = now_ms.div_euclid(1000);
        let mut seconds = self.seconds.lock().unwrap_or_else(PoisonError::into_inner);
        while seconds.front().is_some_and(|s| s.at <= at - MINUTE) {
            seconds.pop_front();
        }
        match seconds.back_mut() {
            // A clock that was set back counts on in the second it had reached, so that the seconds stay in order.
            Some(last) if last.at >= at => {
                last.read = last.read.saturating_add(usage.input_tokens);
                last.written = last.written.saturating_add(usage.output_tokens);
            }
            _ => seconds.push_back(Second { at, read: usage.input_tokens, written: usage.output_tokens }),
        }
    }

    #[must_use]
    pub fn speed(&self, now_ms: i64) -> Speed {
        let now = now_ms.div_euclid(1000);
        let known = |over: i64| u64::try_from((now - self.since).clamp(1, over)).unwrap_or(1);
        let seconds = self.seconds.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut all, mut written) = (0_u64, 0_u64);
        for s in seconds.iter().filter(|s| s.at > now - MINUTE) {
            all = all.saturating_add(s.read).saturating_add(s.written);
            if s.at > now - WRITTEN_OVER {
                written = written.saturating_add(s.written);
            }
        }
        Speed {
            written_per_sec: written / known(WRITTEN_OVER),
            per_min: all.saturating_mul(MINUTE.unsigned_abs()) / known(MINUTE),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(read: u64, written: u64) -> Usage {
        Usage { input_tokens: read, output_tokens: written, ..Usage::default() }
    }

    #[test]
    fn a_minute_counts_and_what_is_older_does_not() {
        let meter = Meter::new(0);
        assert_eq!(meter.speed(500), Speed::default());
        for second in 0..120 {
            meter.add(second * 1000 + 1, &usage(1000, 40));
            meter.add(second * 1000 + 900, &usage(1000, 60));
        }
        assert_eq!(meter.speed(119_999), Speed { written_per_sec: 100, per_min: 60 * 2100 });
        // Nobody writes for a while.
        assert_eq!(meter.speed(149_000), Speed { written_per_sec: 0, per_min: 30 * 2100 });
        assert_eq!(meter.speed(400_000), Speed::default());
        assert!(meter.seconds.lock().unwrap().len() <= 60);
    }

    #[test]
    fn right_after_the_start_it_counts_by_the_time_it_knows() {
        let meter = Meter::new(1_000_000);
        meter.add(1_005_000, &usage(9_000, 1_000));
        assert_eq!(meter.speed(1_010_000), Speed { written_per_sec: 100, per_min: 60_000 });
    }

    #[test]
    fn a_clock_that_is_set_back_loses_nothing() {
        let meter = Meter::new(0);
        meter.add(70_000, &usage(0, 30));
        meter.add(65_000, &usage(0, 30));
        assert_eq!(meter.speed(70_000), Speed { written_per_sec: 2, per_min: 60 });
        assert_eq!(meter.seconds.lock().unwrap().len(), 1);
    }
}
