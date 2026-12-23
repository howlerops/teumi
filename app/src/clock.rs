//! One clock for both targets. `std::time::Instant::now` panics on wasm32
//! ("time not implemented on this platform"), so the target-neutral driver
//! reads time through [`Instant`]: milliseconds from `Date.now()` on the web,
//! and from a process-start anchor on native.

use std::ops::{Add, Sub};
use std::time::Duration;

/// A point in time, in milliseconds since an arbitrary origin. `now` is a
/// whole number of them on both targets, so sums are exact: with fractions,
/// `t + 2s + 2s` can come out a hair later than `t + 4s`.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct Instant(f64);

impl Instant {
    pub fn now() -> Self {
        Self(now_ms())
    }

    /// The time from `earlier` to this instant, zero if `earlier` is later.
    pub fn since(self, earlier: Instant) -> Duration {
        Duration::from_secs_f64(((self.0 - earlier.0) / 1000.0).max(0.0))
    }
}

impl Add<Duration> for Instant {
    type Output = Instant;

    fn add(self, rhs: Duration) -> Instant {
        Instant(self.0 + millis(rhs))
    }
}

impl Sub<Duration> for Instant {
    type Output = Instant;

    fn sub(self, rhs: Duration) -> Instant {
        Instant(self.0 - millis(rhs))
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_nanos() as f64 / 1e6
}

#[cfg(target_arch = "wasm32")]
fn now_ms() -> f64 {
    js_sys::Date::now()
}

#[cfg(not(target_arch = "wasm32"))]
fn now_ms() -> f64 {
    use std::sync::OnceLock;
    static ANCHOR: OnceLock<std::time::Instant> = OnceLock::new();
    ANCHOR.get_or_init(std::time::Instant::now).elapsed().as_millis() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_a_duration_moves_the_instant_forward() {
        let start = Instant::now();
        let later = start + Duration::from_millis(1500);
        assert!(later >= start + Duration::from_millis(1499));
        assert!(later > start);
    }

    #[test]
    fn steps_add_up_to_the_same_instant() {
        let two = Duration::from_secs(2);
        for _ in 0..200 {
            let start = Instant::now();
            assert_eq!(start + two + two, start + Duration::from_secs(4));
            std::thread::sleep(Duration::from_micros(37));
        }
    }

    #[test]
    fn the_clock_does_not_go_backwards() {
        let a = Instant::now();
        let b = Instant::now();
        assert!(b >= a);
    }
}
