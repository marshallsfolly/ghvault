//! Staying under GitHub's rate limits, and waiting in a way that can be
//! cancelled.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{Error, Result};

/// GitHub allows 80 a minute and 500 an hour. The rest is left for whatever
/// else the user does on GitHub.
const PER_MINUTE: usize = 60;
const PER_HOUR: usize = 400;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;

/// Time, replaceable in tests.
pub trait Clock: Send + Sync {
    /// Milliseconds since 1970.
    fn now(&self) -> u64;
    fn sleep(&self, time: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        since.map_or(0, |d| d.as_millis() as u64)
    }

    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// Stops whatever is using it, from any thread.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
}

/// Shared by everything that uses one GitHub account.
pub struct Pacer {
    clock: Arc<dyn Clock>,
    /// When recent content-creating requests were, or will be, sent.
    created: Mutex<VecDeque<u64>>,
    /// Set when GitHub tells us to wait. Applies to every thread.
    paused_until: AtomicU64,
}

impl Pacer {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            created: Mutex::default(),
            paused_until: AtomicU64::new(0),
        }
    }

    pub fn now(&self) -> u64 {
        self.clock.now()
    }

    /// Waits until a request may be sent.
    pub fn wait_turn(&self, creates_content: bool, cancel: &Cancel) -> Result<()> {
        cancel.check()?;
        if creates_content {
            self.sleep_until(self.reserve(), cancel)?;
        }
        loop {
            let until = self.paused_until.load(Ordering::Relaxed);
            if until <= self.now() {
                return Ok(());
            }
            self.sleep_until(until, cancel)?;
        }
    }

    /// Claims the earliest time that keeps within both limits.
    fn reserve(&self) -> u64 {
        let mut created = self.created.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.now();
        while created.front().is_some_and(|t| t + HOUR <= now) {
            created.pop_front();
        }
        let after = |count: usize, window: u64| {
            let nth = created.len().checked_sub(count)?;
            created.get(nth).map(|t| t + window)
        };
        let at = now
            .max(after(PER_MINUTE, MINUTE).unwrap_or(0))
            .max(after(PER_HOUR, HOUR).unwrap_or(0));
        created.push_back(at);
        at
    }

    /// Holds back all requests, because GitHub asked us to.
    pub fn pause_until(&self, time: u64) {
        self.paused_until.fetch_max(time, Ordering::Relaxed);
    }

    pub fn sleep(&self, time: Duration, cancel: &Cancel) -> Result<()> {
        self.sleep_until(self.now() + time.as_millis() as u64, cancel)
    }

    fn sleep_until(&self, time: u64, cancel: &Cancel) -> Result<()> {
        loop {
            cancel.check()?;
            let left = time.saturating_sub(self.now());
            if left == 0 {
                return Ok(());
            }
            self.clock.sleep(Duration::from_millis(left.min(250)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeClock(AtomicU64);

    impl Clock for FakeClock {
        fn now(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
        fn sleep(&self, time: Duration) {
            self.0.fetch_add(time.as_millis() as u64, Ordering::Relaxed);
        }
    }

    #[test]
    fn never_exceeds_either_limit() {
        let pacer = Pacer::new(Arc::new(FakeClock::default()));
        let cancel = Cancel::default();
        let sent: Vec<u64> = (0..1000)
            .map(|_| {
                pacer.wait_turn(true, &cancel).unwrap();
                pacer.now()
            })
            .collect();
        for (window, limit) in [(MINUTE, PER_MINUTE), (HOUR, PER_HOUR)] {
            for (i, start) in sent.iter().enumerate() {
                let within = sent[i..].iter().take_while(|t| **t < start + window);
                assert!(within.count() <= limit);
            }
        }
        // It should not be much slower than the limit requires either.
        assert!(pacer.now() < 3 * HOUR);
    }

    #[test]
    fn a_pause_holds_back_reads_and_can_be_cancelled() {
        let pacer = Pacer::new(Arc::new(FakeClock::default()));
        pacer.pause_until(5000);
        pacer.wait_turn(false, &Cancel::default()).unwrap();
        assert!(pacer.now() >= 5000);

        let cancel = Cancel::default();
        cancel.cancel();
        assert_eq!(pacer.wait_turn(false, &cancel), Err(Error::Cancelled));
    }
}
