//! Adapters: the remote HTTP client implementing the `port` traits (actor
//! lookup in `intake`, Accept delivery in `delivery`), HTTP signature
//! verification and signing, the development signing key, the local actor
//! (`community`) and the system clock; plus loading the settings from the
//! environment.
pub mod clock;
pub mod community;
pub mod config;
pub mod delivery;
pub mod error;
pub mod intake;
pub mod keys;
pub mod remote;
mod signature;

pub use error::DriverError;
