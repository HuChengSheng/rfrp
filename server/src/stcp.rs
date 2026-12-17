//! Registration and user permissions for private services.
use crate::{admin::ProxyType, work::Dialer};
use anyhow::{ensure, Context, Result};
use frp_wire::{v1, work_v1};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, net::SocketAddr, sync::{Arc, Mutex}};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use crate::transport::Stream;

#[derive(Clone, Default)]
pub struct Listeners {
    services: Arc<Mutex<HashMap<String, Arc<Service>>>>,
    pub rendezvous: crate::xtcp::Coordinator,
}

struct Service {
    dial: Dialer,
    secret: String,
    stream_key: [u8; 16],
    allow_users: Vec<String>,
}

pub struct Lease {
    registry: Listeners,
    service: Arc<Service>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let name = &self.service.dial.name;
        let mut entries = self.registry.services.lock().unwrap();
        if entries.get(name).is_some_and(|active| Arc::ptr_eq(active, &self.service)) {
            entries.remove(name);
        }
    }
}

#[derive(Deserialize)]
struct Request<'a> {
    run_id: &'a str,
    proxy_name: &'a str,
    timestamp: i64,
    sign_key: &'a str,
    #[serde(default)]
    use_encryption: bool,
    #[serde(default)]
    use_compression: bool,
}

impl Listeners {
    pub fn register(&self, dial: Dialer, owner: &str, secret: &str, mut allow_users: Vec<String>) -> Result<Lease> {
        if allow_users.is_empty() {
            allow_users.push(owner.to_owned());
        }
        let service = Arc::new(Service {
            dial, secret: secret.to_owned(), stream_key: v1::stream_key(secret.as_bytes()), allow_users,
        });
        let mut entries = self.services.lock().unwrap();
        ensure!(!entries.contains_key(&service.dial.name), "private listener already registered");
        entries.insert(service.dial.name.clone(), service.clone());
        Ok(Lease { registry: self.clone(), service })
    }

    fn published(&self, name: &str) -> Option<Arc<Service>> {
        self.services.lock().unwrap().get(name)
            .filter(|s| s.dial.registration.get().is_some()).cloned()
    }

    pub fn xtcp_target(&self, name: &str, user: &str, signature: Option<(i64, &str)>) -> Result<Dialer> {
        let service = self.published(name)
            .filter(|service| service.dial.kind == ProxyType::Xtcp)
            .context("XTCP provider unavailable")?;
        ensure!(service.allows(user), "XTCP visitor not allowed");
        if let Some((timestamp, key)) = signature {
            ensure!(v1::verify_token(&service.secret, timestamp, key), "XTCP authentication failed");
        }
        Ok(service.dial.clone())
    }

    pub fn admit(&self, msg: &Value, run: &str, user: &str, slots: &Arc<Semaphore>) -> Result<Admission> {
        let req = Request::deserialize(msg).map_err(|_| anyhow::anyhow!("invalid NewVisitorConn"))?;
        ensure!(req.run_id == run, "visitor connection does not match the current session");
        let name = req.proxy_name;
        let service = self.published(name)
            .filter(|service| matches!(service.dial.kind, ProxyType::Stcp | ProxyType::Sudp))
            .with_context(|| format!("custom listener for [{name}] doesn't exist"))?;
        ensure!(v1::verify_token(&service.secret, req.timestamp, req.sign_key),
                "visitor connection of [{name}] auth failed");
        ensure!(service.allows(user),
                "visitor connection of [{name}] user [{user}] not allowed");
        let slot = slots.clone().try_acquire_owned().context("visitor session flow limit reached")?;
        Ok(Admission { service, encryption: req.use_encryption, compression: req.use_compression, _slot: slot })
    }
}

impl Service {
    fn allows(&self, user: &str) -> bool {
        self.allow_users.iter().any(|allowed| allowed == user || allowed == "*")
    }
}

pub struct Admission {
    service: Arc<Service>,
    encryption: bool,
    compression: bool,
    _slot: OwnedSemaphorePermit,
}

impl Admission {
    pub async fn relay(self, stream: Stream, peer: SocketAddr, local: SocketAddr,
                       visitor_format: frp_wire::session::Format, visitor_lifecycle: Option<crate::embedded::Lifecycle>) -> Result<()> {
        let dial = &self.service.dial;
        let datagram = dial.kind == ProxyType::Sudp;
        let _visitor = visitor_lifecycle.as_ref().filter(|_| !datagram).map(|l| l.enter()).transpose()?;
        let (work, _scope) = match &visitor_lifecycle {
            Some(l) => tokio::select! {
                biased;
                _ = l.draining.cancelled() => return Ok(()),
                result = dial.open_tracked(peer, Some(local)) => result?,
            },
            None => dial.open_tracked(peer, Some(local)).await?,
        };
        let key = self.encryption.then_some(self.service.stream_key);
        let mut visitor = work_v1::wrap(stream, self.compression, key).compat();
        let mut provider = work.compat();
        let mut alive = dial.alive.clone();
        // With v1 on both sides, SUDP endpoints encode complete UDPPacket
        // frames (including the visitor's source address) inside this stream.
        // As in frps, each visitor stream gets its own provider work stream.
        let relay = async {
            if dial.kind == ProxyType::Sudp {
                if visitor_format == dial.pool.format {
                    relay_sudp(&mut visitor, &mut provider).await
                } else {
                    use futures::AsyncReadExt;
                    let (vr, vw) = visitor.into_inner().split();
                    let (pr, pw) = provider.into_inner().split();
                    tokio::select! {
                        r = translate_sudp(vr, pw, visitor_format, dial.pool.format) => r,
                        r = translate_sudp(pr, vw, dial.pool.format, visitor_format) => r,
                    }.map_err(std::io::Error::other)
                }
            } else {
                tokio::io::copy_bidirectional(&mut visitor, &mut provider).await.map(|_| ())
            }
        };
        tokio::select! {
            _ = alive.changed(), if datagram => {}
            _ = async { visitor_lifecycle.as_ref().unwrap().draining.cancelled().await },
                if datagram && visitor_lifecycle.is_some() => {}
            // An established STCP stream can finish after CloseProxy. The
            // provider control session still bounds independent work sockets.
            _ = dial.pool.source.closed() => {}
            result = relay => { result?; }
        }
        Ok(())
    }
}

async fn translate_sudp(mut from: impl futures::AsyncRead + Unpin, mut to: impl futures::AsyncWrite + Unpin,
                        source: frp_wire::session::Format, dest: frp_wire::session::Format) -> Result<()> {
    loop {
        let msg = source.receive_udp(&mut from).await?;
        dest.send_udp(&mut to, msg).await?;
    }
}

async fn relay_sudp(
    visitor: impl AsyncRead + AsyncWrite + Unpin,
    provider: impl AsyncRead + AsyncWrite + Unpin,
) -> std::io::Result<()> {
    // A SUDP tunnel has one reader and one writer for its whole association.
    // Either EOF ends it, including when its peer is otherwise idle.
    let (mut visitor_read, mut visitor_write) = tokio::io::split(visitor);
    let (mut provider_read, mut provider_write) = tokio::io::split(provider);
    tokio::select! {
        copied = tokio::io::copy(&mut visitor_read, &mut provider_write) => copied?,
        copied = tokio::io::copy(&mut provider_read, &mut visitor_write) => copied?,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{admin::State, work::Pool};
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::{mpsc, watch};

    #[tokio::test]
    async fn sudp_one_sided_eof_releases_an_idle_work_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut visitor, gateway_in) = tokio::io::duplex(64);
        let (gateway_out, mut provider) = tokio::io::duplex(64);
        let relay = tokio::spawn(relay_sudp(gateway_in, gateway_out));
        visitor.write_all(b"data").await.unwrap();
        let mut buf = [0; 4];
        provider.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"data");
        visitor.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), relay).await.unwrap().unwrap().unwrap();
        assert_eq!(provider.read(&mut buf).await.unwrap(), 0);
    }

    fn dialer(name: &str) -> Dialer {
        Dialer {
            totals: None,
            backend: None,
            registration: Arc::new(std::sync::OnceLock::from(crate::work::Registration { id: 1, port: None })),
            meter: None,
            name: name.into(),
            kind: ProxyType::Stcp,
            use_compression: false,
            use_encryption: false,
            limiter: None,
            pool: Pool {
                reports: None,
                lifecycle: None,
                hooks: None,
                format: Default::default(),
                source: crate::work::Source::Frp(mpsc::channel(1).0),
                wait: Duration::from_secs(1),
                capacity: Arc::new(Semaphore::new(1)),
                state: State::default(),
                run: "owner-run".into(),
                client_id: Arc::from("owner-client"),
                work_key: [0; 16],
            },
            alive: watch::channel(()).1,
        }
    }

    fn request(run: &str, key: &str) -> Value {
        json!({"proxy_name":"owner.echo","run_id":run,"timestamp":123,"sign_key":v1::token_key(key, 123)})
    }

    #[test]
    fn private_visitors_wait_for_a_mapping_id() {
        let registry = Listeners::default();
        let mut provider = dialer("owner.echo");
        provider.registration = Default::default();
        let registration = provider.registration.clone();
        let _lease = registry.register(provider, "owner", "shared", vec![]).unwrap();
        let slots = Arc::new(Semaphore::new(1));
        let visit = || registry.admit(&request("visitor", "shared"), "visitor", "owner", &slots);
        assert!(visit().is_err());
        assert_eq!(slots.available_permits(), 1);
        registration.set(crate::work::Registration { id: 3, port: None }).unwrap();
        assert!(visit().is_ok());
    }

    #[test]
    fn xtcp_direct_and_precheck_use_the_same_allow_list() {
        for (users, caller, allowed) in [
            (vec![], "owner", true), (vec![], "other", false),
            (vec!["reader"], "reader", true), (vec!["reader"], "owner", false),
            (vec!["*"], "other", true),
        ] {
            let registry = Listeners::default();
            let mut provider = dialer("owner.echo");
            provider.kind = ProxyType::Xtcp;
            let _lease = registry.register(provider,"owner","shared", users.into_iter().map(String::from).collect()).unwrap();
            let key = v1::token_key("shared", 123);
            assert_eq!(registry.xtcp_target("owner.echo",caller,Some((123,&key))).is_ok(),allowed);
            assert_eq!(registry.xtcp_target("owner.echo",caller,None).is_ok(),allowed);
            assert!(registry.xtcp_target("owner.echo",caller,Some((123,"bad"))).is_err());
        }
    }

    #[test]
    fn xtcp_checks_user_and_secret_on_full_negotiation_and_isolates_private_transports() {
        let registry = Listeners::default();
        let mut provider = dialer("owner.echo");
        provider.kind = ProxyType::Xtcp;
        let lease = registry.register(provider, "owner", "shared", vec![]).unwrap();
        assert!(registry.xtcp_target("owner.echo", "owner", None).is_ok());
        let key = v1::token_key("shared", 123);
        assert!(registry.xtcp_target("owner.echo", "owner", Some((123, &key))).is_ok());
        assert!(registry.xtcp_target("owner.echo", "other", Some((123, &key))).is_err());
        assert!(registry.xtcp_target("owner.echo", "owner", Some((123, "wrong"))).is_err());
        assert!(registry.admit(&request("r", "shared"), "r", "owner", &Arc::new(Semaphore::new(1))).is_err());
        drop(lease);
        let _stcp = registry.register(dialer("owner.echo"), "owner", "shared", vec![]).unwrap();
        assert!(registry.xtcp_target("owner.echo", "owner", None).is_err());
    }

    #[test]
    fn admission_binds_session_user_and_secret_before_using_capacity() {
        let registry = Listeners::default();
        let _lease = registry.register(dialer("owner.echo"), "owner", "shared", vec![]).unwrap();
        let slots = Arc::new(Semaphore::new(1));
        for (presented, user, secret) in [
            ("second", "owner", "shared"), ("", "owner", "shared"),
            ("first", "other", "shared"), ("first", "owner", "incorrect"),
        ] {
            assert!(registry.admit(&request(presented, secret), "first", user, &slots).is_err());
            assert_eq!(slots.available_permits(), 1);
        }
        let active = registry.admit(&request("first", "shared"), "first", "owner", &slots).unwrap();
        assert_eq!(slots.available_permits(), 0);
        assert!(registry.admit(&request("first", "shared"), "first", "owner", &slots).is_err());
        drop(active);
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn withdrawing_registration_releases_name_without_reusing_old_policy() {
        let registry = Listeners::default();
        let slots = Arc::new(Semaphore::new(2));
        let old = registry.register(dialer("owner.echo"), "owner", "old", vec!["*".into()]).unwrap();
        let old_visit = registry.admit(&request("r", "old"), "r", "first", &slots).unwrap();
        assert!(registry.register(dialer("owner.echo"), "owner", "other", vec![]).is_err());
        drop(old);
        assert!(registry.admit(&request("r", "old"), "r", "first", &slots).is_err());
        let _new = registry.register(dialer("owner.echo"), "owner", "new", vec!["second".into()]).unwrap();
        drop(old_visit);
        assert!(registry.admit(&request("r", "new"), "r", "first", &slots).is_err());
        assert!(registry.admit(&request("r", "old"), "r", "second", &slots).is_err());
        assert!(registry.admit(&request("r", "new"), "r", "second", &slots).is_ok());
    }
}
