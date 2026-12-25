//! Session ownership and module boundaries.

#[cfg(not(target_os = "android"))]
pub mod controller;
pub(crate) mod device_session;
pub(crate) mod host_client;
pub(crate) mod presence;
pub(crate) mod resident;

pub(crate) mod negotiation;
