//! Native rfrp TCP transport and authenticated session protocol.
pub mod codec;
pub mod diagnostics;
mod renewal;
#[cfg(feature = "identity-cli")]
pub mod identity;
#[cfg(any(unix, windows))]
pub mod local;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows;
pub mod scram;
pub mod config;
pub mod metrics;
pub mod session;
pub mod tls;
pub mod token;
pub mod web_auth;
pub mod private_file;
mod visitor_tls;
