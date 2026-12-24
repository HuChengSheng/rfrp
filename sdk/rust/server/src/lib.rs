//! Run an rfrp gateway on the host application's Tokio runtime.
//!
//! See the [v0.3.1 gateway guide](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server)
//! for a runnable example and a loopback configuration.
//!
//! Use [`NativeGateway::load`] with a native configuration and the dashboard disabled. TLS 1.3 is the default.
//! Use [`NativeGateway::private_policy`] to preview and apply access rule changes while serving.
//! Use [`NativeGateway::users`] to review and apply account changes.
//! Use [`NativeGateway::shared_routes`] to update routing on existing gateway ports.
//! Use [`NativeGateway::site_certificates`] to rotate HTTPS and TLS CONNECT identities.
//! Load a trusted frp configuration with [`Gateway::load_frp`]. Obtain an
//! [`Observer`] before starting [`Gateway::serve_network`], [`Gateway::serve`]
//! or [`Gateway::serve_pool`]. The caller owns the serving future and can
//! drop it to stop the gateway.
//!
//! The native gateway accepts an optional public-key-only `[ssh]` listener.
//! For frp mode require TLS and a non-empty token or OIDC. Leave the frp SSH,
//! HTTP management and metrics listeners disabled.
//!
//! ```no_run
//! use rfrp_server::Gateway;
//!
//! # async fn run(stop: impl std::future::Future<Output = ()>) -> anyhow::Result<()> {
//! let gateway = Gateway::load_frp("frps.toml").await?;
//! let observer = gateway.observer();
//! tokio::select! {
//!     result = gateway.serve_network() => result,
//!     _ = stop => Ok(()),
//! }
//! # }
//! ```
#![forbid(unsafe_code)]

pub use rfrps::{
    virtual_link, virtual_pool, Users, DrainOutcome, Gateway, NativeGateway, Observer, PrivatePolicy, SharedRoutes, SiteCertificates, VirtualIncoming, VirtualLease,
    VirtualPool,
};
