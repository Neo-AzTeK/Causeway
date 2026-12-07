//! Time the title did not get because the host held one of its threads far
//! longer than the console would (pipelines made while a draw waits, or by
//! the pipeline workers while the title waits them out, each submission's
//! preparation, wait and copy-back, target dumps), kept out of the title's
//! long sleeps.
//!
//! A title may watch itself: a thread that sleeps a second at a time, and
//! ends the process after enough sleeps with no sign of life, unless one
//! lasted so much longer than asked that the console must have suspended
//! the title meanwhile. Here [`sleep`] lasts until the asked time has
//! passed *besides* the time [`hold`]s cost, so such a thread sees a long
//! stall of ours as a suspend, and still catches a title that hangs by
//! itself. Holds add up, however short each is and whatever the gaps
//! between them.
//!
//! Held time counts only once no frame was presented for [`GRACE`]: what a
//! frame normally waits for, slow frames included, changes no sleep.
//!
//! shortcut: only the `Sleep` import is covered. A title thread that waits
//! with a time-out in another way (`SleepEx`, waits on objects), or that
//! compares clock readings instead of counting sleeps, still sees the time
//! the host took.

use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long after a present held time starts to count.
const GRACE: Duration = Duration::from_secs(5);

/// Shorter sleeps are polls, which the title's loading threads do all the
/// time: never lengthened.
const LONG: Duration = Duration::from_millis(500);

/// A sleep lengthened by at least this much is logged.
const LOGGED: Duration = Duration::from_secs(1);

struct Clock {
    /// Holds in force.
    holds: u32,
    /// Since when any has been in force (or since the last present, if
    /// later).
    since: Option<Instant>,
    presented: Instant,
    /// Held time counted before `since`.
    counted: Duration,
}

static CLOCK: LazyLock<Mutex<Clock>> = LazyLock::new(|| Mutex::new(Clock::new(Instant::now())));

fn clock() -> MutexGuard<'static, Clock> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Clock {
    fn new(now: Instant) -> Clock {
        Clock {
            holds: 0,
            since: None,
            presented: now,
            counted: Duration::ZERO,
        }
    }

    /// All the held time counted up to `now`; never less than before.
    fn held(&self, now: Instant) -> Duration {
        let Some(since) = self.since else {
            return self.counted;
        };
        self.counted + now.saturating_duration_since(since.max(self.presented + GRACE))
    }

    fn hold(&mut self, now: Instant) {
        if self.holds == 0 {
            self.since = Some(now);
        }
        self.holds += 1;
    }

    fn release(&mut self, now: Instant) {
        self.holds -= 1;
        if self.holds == 0 {
            self.counted = self.held(now);
            self.since = None;
        }
    }

    fn presented(&mut self, now: Instant) {
        if self.since.is_some() {
            self.counted = self.held(now);
            self.since = Some(now);
        }
        self.presented = now;
    }
}

/// The host holds a title thread until this is dropped.
#[must_use = "the hold ends when it is dropped"]
pub(crate) struct Hold(());

/// Counts the time until the returned hold is dropped as time the title did
/// not get. Holds nest, and those of several threads count once. Never run
/// title code while holding one: a long title sleep on the holding thread
/// would wait for itself.
pub(crate) fn hold() -> Hold {
    let mut clock = clock();
    clock.hold(Instant::now());
    Hold(())
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut clock = clock();
        clock.release(Instant::now());
    }
}

/// Whether any hold is in force (tests).
#[cfg(test)]
pub(crate) fn holding() -> bool {
    clock().holds > 0
}

/// Holds in force, held time counted so far and time since the last
/// present, for a log line.
#[cfg(feature = "diagnostics")]
pub(crate) fn state() -> String {
    let clock = clock();
    let now = Instant::now();
    format!(
        "{} holds, {:.1} s held, last present {:.1} s ago",
        clock.holds,
        clock.held(now).as_secs_f64(),
        now.saturating_duration_since(clock.presented).as_secs_f64()
    )
}

/// The title presented a frame.
pub(crate) fn presented() {
    let mut clock = clock();
    clock.presented(Instant::now());
}

/// The title's `Sleep(ms)`: `host` sleeps, and a long sleep goes on for as
/// long as holds cost meanwhile.
pub fn sleep(ms: u32, host: impl Fn(u32)) {
    let more = lengthened(
        ms,
        || {
            let clock = clock();
            clock.held(Instant::now())
        },
        host,
    );
    if more >= LOGGED {
        tracing::info!(
            ms,
            more_ms = more.as_millis() as u64,
            "a title sleep lasted longer: the host held the title meanwhile"
        );
    }
}

/// [`sleep`] with `held` giving the held time so far; returns by how much
/// it was lengthened.
fn lengthened(ms: u32, held: impl Fn() -> Duration, host: impl Fn(u32)) -> Duration {
    // u32::MAX sleeps forever.
    if Duration::from_millis(ms.into()) < LONG || ms == u32::MAX {
        host(ms);
        return Duration::ZERO;
    }
    let before = held();
    let mut given = before;
    let mut told = false;
    host(ms);
    loop {
        let now = held();
        let owed = now.saturating_sub(given);
        if owed.is_zero() {
            return given - before;
        }
        given = now;
        // Told as it starts too: a title that ends itself meanwhile never
        // logs the sleep's end.
        if !told && given - before >= LOGGED {
            told = true;
            tracing::info!(
                ms,
                thread = ?std::thread::current().id(),
                "a title sleep is being lengthened: the host holds the title"
            );
        }
        // Rounded up: the asked time must have passed besides.
        let owed_ms = owed.as_micros().div_ceil(1000);
        host(owed_ms.min(u128::from(u32::MAX - 1)) as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const SEC: Duration = Duration::from_secs(1);

    /// A clock, and a time from which its holds count.
    fn stalled() -> (Clock, Instant) {
        let start = Instant::now();
        (Clock::new(start), start + GRACE)
    }

    #[test]
    fn held_time_counts_only_after_the_grace() {
        let start = Instant::now();
        let mut c = Clock::new(start);
        c.hold(start);
        assert_eq!(c.held(start + GRACE), Duration::ZERO);
        assert_eq!(c.held(start + GRACE + SEC), SEC);
        c.release(start + GRACE + SEC);
        assert_eq!(c.held(start + GRACE + 9 * SEC), SEC);
    }

    #[test]
    fn a_present_starts_the_grace_again_and_keeps_what_was_counted() {
        let (mut c, t) = stalled();
        c.hold(t);
        c.presented(t + SEC);
        assert_eq!(c.held(t + SEC + GRACE), SEC);
        assert_eq!(c.held(t + 2 * SEC + GRACE), 2 * SEC);
    }

    #[test]
    fn overlapping_holds_count_once() {
        let (mut c, t) = stalled();
        c.hold(t);
        c.hold(t + SEC);
        c.release(t + 2 * SEC);
        c.release(t + 3 * SEC);
        assert_eq!(c.held(t + 4 * SEC), 3 * SEC);
    }

    /// How long a title sleep of 1 s lasts on simulated time, in a stall of
    /// 60 s where the first `hold_ms` of every `every_ms` are held.
    fn slept(hold_ms: u64, every_ms: u64) -> Duration {
        const STEP: Duration = Duration::from_millis(1);
        let (clock, start) = stalled();
        let clock = RefCell::new(clock);
        let now = Cell::new(start);
        let host = |ms: u32| {
            for _ in 0..ms {
                let passed = (now.get() - start).as_millis() as u64;
                let holds = passed < 60_000 && passed % every_ms < hold_ms;
                let mut clock = clock.borrow_mut();
                match (holds, clock.holds) {
                    (true, 0) => clock.hold(now.get()),
                    (false, 1) => clock.release(now.get()),
                    _ => {}
                }
                now.set(now.get() + STEP);
            }
        };
        lengthened(1000, || clock.borrow().held(now.get()), host);
        now.get() - start
    }

    /// Pipelines made one after the other while a frame waits, each wait too
    /// short to lengthen a sleep much by itself: a watchdog must still see
    /// one long sleep, not many short ones.
    #[test]
    fn short_holds_with_gaps_add_up_in_one_sleep() {
        let lasted = slept(1400, 1500);
        assert!(lasted > 10 * SEC, "{lasted:?}");
    }

    #[test]
    fn a_sleep_with_no_hold_lasts_what_was_asked() {
        assert_eq!(slept(0, 1000), SEC);
    }

    #[test]
    fn a_sleep_ends_once_the_asked_time_passed_besides_the_hold() {
        assert_eq!(slept(3000, 60_000), 4 * SEC);
    }

    #[test]
    fn polls_and_endless_sleeps_are_never_lengthened() {
        for ms in [0, 1, 499, u32::MAX] {
            let calls = Cell::new(0u32);
            let held = || 60 * SEC * calls.get();
            let more = lengthened(ms, held, |asked| {
                assert_eq!(asked, ms);
                calls.set(calls.get() + 1);
            });
            assert_eq!((calls.get(), more), (1, Duration::ZERO));
        }
    }
}
