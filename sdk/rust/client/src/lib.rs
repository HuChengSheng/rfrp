//! Embed an rfrp client using the host application's Tokio runtime.
//!
//! See the [v0.3.0 client guide](https://github.com/HuChengSheng/rfrp/tree/v0.3.0/sdk/rust/client)
//! for a runnable example and a loopback configuration.
//!
//! Use [`NativeClient::start`] with an existing native configuration. TLS 1.3 is the default.
//! [`NativeClient::status`] reads local state. [`NativeClient::health`] also queries gateway route health.
//! Use [`Client::start_frp`] with a trusted frp configuration or
//! [`Client::start_virtual`] with an in-process gateway. Wait for
//! [`Client::wait_applied`] to observe local application of a route update.
//! Check [`Client::status`] for remote registration failures.
//! Finish with [`Client::drain`] or [`Client::close`].
//!
//! The frp configuration must enable TLS with a trusted gateway CA and use a
//! non-empty token or OIDC. Leave management listeners, Store and VirtualNet
//! disabled. A successful start can precede login and proxy registration.
//!
//! ```no_run
//! use rfrp_client::Client;
//! use std::time::Duration;
//!
//! # async fn run(stop: impl std::future::Future<Output = ()>) -> anyhow::Result<()> {
//! let mut client = Client::start_frp("frpc.toml").await?;
//! tokio::time::timeout(Duration::from_secs(15), client.wait_applied(1)).await??;
//! stop.await;
//! let outcome = client.drain(Duration::from_secs(5)).await?;
//! # Ok(())
//! # }
//! ```
#![forbid(unsafe_code)]

pub use rfrpc::{virtual_link, VirtualConnector, VirtualListener};
pub use rfrpc::{AccessPath, Client, Compression, DrainOutcome, NativeClient, ServiceKind, StoreEdit, StoreEntry};
