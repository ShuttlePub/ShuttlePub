use std::time::SystemTime;

/// Tells the current time: when a request's `Date` is compared against, when
/// an outgoing request is dated, and when a post is received.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> SystemTime;
}

pub trait DependOnClock: Send + Sync + 'static {
    type Clock: Clock + ?Sized;
    fn clock(&self) -> &Self::Clock;
}
