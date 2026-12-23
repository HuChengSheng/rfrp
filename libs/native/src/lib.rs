//! Native rfrp TCP transport and authenticated session protocol.
mod bandwidth;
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
mod dial;
mod ingress;
mod private;
pub mod metrics;
pub mod session;
pub mod tls;
pub mod token;
pub mod tun;
mod udp_socket;
mod vnet;
mod oidc;
pub mod web_auth;
pub mod private_file;
mod visitor_tls;
