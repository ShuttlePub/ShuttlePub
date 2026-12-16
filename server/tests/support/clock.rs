//! The clock an in-process application is assembled with, and the time it
//! reads.
//!
//! Every in-process application reads [`test_now`], and every request is
//! dated [`test_now`] unless a test dates it otherwise, so how far a `Date`
//! is from the receiver's clock is what the test wrote, however long the test
//! takes to run. The binary reads the system clock; a request sent to it is
//! dated with the system's time.

use std::time::{Duration, SystemTime};

use port::clock::Clock;

/// The time the in-process application's clock reads. Whole seconds: an
/// HTTP date has one-second resolution, so a `Date` written from this time
/// reads back as exactly this time.
pub fn test_now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000)
}

/// A clock that always reads the time it was made with.
pub struct FixedClock(pub SystemTime);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}
