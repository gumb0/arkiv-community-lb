//! The answer times of one kind of request to one provider over about
//! the last hour: the fastest of them, and how many there were.

use std::{
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// How long one slot collects times.
const SLOT: Duration = Duration::from_mins(5);
/// Twelve slots of five minutes: the hour.
const SLOTS: u64 = 12;

/// The fastest time of the last hour, and how many times it is the
/// fastest of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub floor_ms: u32,
    pub count: u64,
}

/// The times recorded in one period of `SLOT`.
#[derive(Debug)]
struct Slot {
    /// Which period the slot holds, counted from `started`.
    /// `u64::MAX` means none yet.
    period: AtomicU64,
    fastest_ms: AtomicU32,
    count: AtomicU64,
}

/// The times of the last hour, kept as a fastest time and a count per
/// five-minute slot. A slot is used again an hour later, which is how
/// old times drop out. Atomics only: the Proxy records into it on
/// every answered request.
#[derive(Debug)]
pub struct RecentTimes {
    started: Instant,
    slots: [Slot; SLOTS as usize],
}

impl Default for RecentTimes {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            slots: std::array::from_fn(|_| Slot {
                period: AtomicU64::new(u64::MAX),
                fastest_ms: AtomicU32::new(u32::MAX),
                count: AtomicU64::new(0),
            }),
        }
    }
}

impl RecentTimes {
    pub fn record(&self, time: Duration) {
        self.record_at(self.period(), time);
    }

    /// `None` when nothing was recorded in the last hour. That is the
    /// eleven periods before the current one and what has passed of
    /// that one, so 55 to 60 minutes.
    pub fn summary(&self) -> Option<Summary> {
        self.summary_at(self.period())
    }

    fn period(&self) -> u64 {
        self.started.elapsed().as_secs() / SLOT.as_secs()
    }

    fn record_at(&self, period: u64, time: Duration) {
        let slot = &self.slots[(period % SLOTS) as usize];
        // The slot holds the period of an hour ago, so it starts
        // again.
        //
        // This is a race, left as it is: the slot's three values are
        // not changed in one step. Until the two stores below are
        // done, a time another thread records into the slot is lost,
        // and a reader gets the slot's values of an hour ago. It is
        // rare: a slot starts again once in five minutes, at its
        // first record, and another thread has to use the same slot
        // in the few instructions between. The times are only shown
        // in `/nodes`; nothing is decided from them.
        if slot.period.swap(period, Ordering::Relaxed) != period {
            slot.fastest_ms.store(u32::MAX, Ordering::Relaxed);
            slot.count.store(0, Ordering::Relaxed);
        }
        let millis = u32::try_from(time.as_millis()).unwrap_or(u32::MAX);
        slot.fastest_ms.fetch_min(millis, Ordering::Relaxed);
        slot.count.fetch_add(1, Ordering::Relaxed);
    }

    fn summary_at(&self, period: u64) -> Option<Summary> {
        let (mut floor_ms, mut count) = (u32::MAX, 0);
        for slot in &self.slots {
            // A slot keeps the times of the last period recorded into
            // it, however long ago: only the next record replaces
            // them. Its period number says how old they are. A slot
            // never recorded into holds `u64::MAX`, above any period.
            let held = slot.period.load(Ordering::Relaxed);
            if held <= period && period - held < SLOTS {
                floor_ms = floor_ms.min(slot.fastest_ms.load(Ordering::Relaxed));
                count += slot.count.load(Ordering::Relaxed);
            }
        }
        (count > 0).then_some(Summary { floor_ms, count })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn nothing_recorded_is_no_summary() {
        assert_eq!(RecentTimes::default().summary_at(0), None);
    }

    #[test]
    fn the_floor_is_the_fastest_and_the_count_is_all() {
        let times = RecentTimes::default();
        times.record_at(0, ms(120));
        times.record_at(0, ms(40));
        times.record_at(3, ms(95));
        let summary = Summary {
            floor_ms: 40,
            count: 3,
        };
        assert_eq!(times.summary_at(3), Some(summary));
    }

    #[test]
    fn a_time_is_seen_for_eleven_periods_and_gone_at_the_twelfth() {
        let times = RecentTimes::default();
        times.record_at(5, ms(40));
        assert!(times.summary_at(5 + SLOTS - 1).is_some());
        assert_eq!(times.summary_at(5 + SLOTS), None);
    }

    #[test]
    fn a_slot_that_comes_round_again_starts_from_nothing() {
        let times = RecentTimes::default();
        times.record_at(2, ms(40));
        times.record_at(2, ms(50));
        times.record_at(2 + SLOTS, ms(300));
        let summary = Summary {
            floor_ms: 300,
            count: 1,
        };
        assert_eq!(times.summary_at(2 + SLOTS), Some(summary));
    }

    #[test]
    fn older_slots_drop_out_one_by_one() {
        let times = RecentTimes::default();
        times.record_at(0, ms(40));
        times.record_at(6, ms(80));
        let later = Summary {
            floor_ms: 80,
            count: 1,
        };
        assert_eq!(times.summary_at(SLOTS), Some(later));
    }

    #[test]
    fn a_time_just_recorded_is_in_the_summary() {
        let times = RecentTimes::default();
        times.record(ms(40));
        let summary = Summary {
            floor_ms: 40,
            count: 1,
        };
        assert_eq!(times.summary(), Some(summary));
    }
}
