//! Run an rfrp gateway on the host application's Tokio runtime.
//!
//! See the [gateway guide](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server)
//! for a runnable example and a loopback configuration.
//!
//! Load a trusted frp configuration with [`Gateway::load_frp`]. Obtain an
//! [`Observer`] before starting [`Gateway::serve_network`], [`Gateway::serve`]
//! or [`Gateway::serve_pool`]. The caller owns the serving future and can
//! drop it to stop the gateway.
//!
//! Require TLS and a non-empty token or OIDC. Leave SSH, HTTP management and
//! metrics listeners disabled. Only the server SDK is needed for network peers.
//!
//! ```no_run
//! use rfrp_server::Gateway;
//!
//! # async fn run(stop: impl std::future::Future<Output = ()>) -> anyhow::Result<()> {
//! let gateway = Gateway::load_frp("gateway.toml").await?;
//! let observer = gateway.observer();
//! tokio::select! {
//!     result = gateway.serve_network() => result,
//!     _ = stop => Ok(()),
//! }
//! # }
//! ```
#![forbid(unsafe_code)]

pub use rfrps::{
    virtual_link, virtual_pool, DrainOutcome, Gateway, Observer, VirtualIncoming, VirtualLease,
    VirtualPool,
};
