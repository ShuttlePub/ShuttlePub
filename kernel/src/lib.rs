//! The domain: the aggregates of the producers that federate with this
//! service and of the Notes they send, their commands and events, the values
//! they are made of, the codec their events are stored with, and the ports
//! that are not external services (the local actor, HTTP signature
//! verification).
//!
//! Modules follow the domain's groupings: `community` (this service itself),
//! `producer` (a service that asked to federate), `intake` (checking what
//! arrives), `note` (a Note that arrived). `id` holds the identifiers more than
//! one of them uses; `codec` the JSON codec the events are stored with.
pub mod codec;
pub mod community;
pub mod error;
pub mod id;
pub mod intake;
pub mod note;
pub mod producer;

pub use error::KernelError;
/// The time library of every crate: points in time are `jiff::Timestamp`s and
/// lengths of time jiff's duration types. The other crates use it from here
/// rather than depending on it themselves.
pub use jiff;
