//! HTTP/1.1 and HTTP/2 vhosts with optional termination, plus separate TLS passthrough.
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Only standalone management can rotate web certificates."))]
pub(crate) mod termination;
mod not_found;
mod connect;
pub(crate) use not_found::response as not_found_response;
mod upstream;
use rfrp_http::interim;
mod http2;
mod trailers;
mod websocket;

use crate::http_policy::{self, Credentials, Policy};
use crate::{config::Config, work::Dialer, TIMEOUT};
use frp_wire::http_headers::{has_token, strip_hop, upgrade_protocol};
use anyhow::{ensure, Context, Result};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use hyper::{
    body::{Body as _, Bytes, Incoming},
    header,
    Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as _,
    io::Cursor,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_util::compat::FuturesAsyncReadCompatExt;

type Key = (bool, String, String);
// frps gives HTTP and HTTPS independent group namespaces.
type GroupId = (bool, String);
type Body = UnsyncBoxBody<Bytes, anyhow::Error>;

#[derive(Clone, Default)]
pub struct Routes(Arc<Mutex<Table>>);

#[derive(Default)]
struct Table {
    paths: HashMap<Key, BTreeMap<String, Arc<Route>>>,
    groups: HashMap<GroupId, VhostGroup>,
}

struct Route {
    backends: Backends,
    policy: Arc<Policy>,
}

enum Backends {
    Single(Arc<Dialer>),
    Shared(Arc<Mutex<RoundRobin>>),
}

impl Backends {
    fn choose(&self) -> Option<Arc<Dialer>> {
        match self {
            Self::Single(dial) => dial.registration.get().map(|_| dial.clone()),
            Self::Shared(members) => members.lock().unwrap().choose(),
        }
    }
}

#[derive(Default)]
struct RoundRobin {
    members: Vec<Arc<Dialer>>,
    index: usize,
}

impl RoundRobin {
    fn choose(&mut self) -> Option<Arc<Dialer>> {
        // A newly inserted backend becomes selectable only after its
        // mapping ID is published. Keep existing group members available.
        for _ in 0..self.members.len() {
            self.index = self.index.wrapping_add(1);
            let member = &self.members[self.index % self.members.len()];
            if member.registration.get().is_some() {
                return Some(member.clone());
            }
        }
        None
    }
}

pub struct GroupSpec<'a> {
    pub name: &'a str,
    pub key: &'a str,
    pub domain: String,
}

struct VhostGroup {
    domain: String,
    location: String,
    key_hash: [u8; 32],
    policy: Arc<Policy>,
    members: Arc<Mutex<RoundRobin>>,
}

pub struct Lease {
    routes: Routes,
    keys: Vec<Key>,
    locations: Vec<String>,
    membership: Option<(GroupId, Arc<Dialer>)>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut table = self.routes.0.lock().unwrap();
        if let Some((name, member)) = &self.membership {
            let group = table.groups.get(name).expect("registered vhost group");
            let mut state = group.members.lock().unwrap();
            state.members.retain(|dial| !Arc::ptr_eq(dial, member));
            if !state.members.is_empty() {
                return;
            }
            drop(state);
            table.groups.remove(name);
        }
        let map = &mut table.paths;
        for key in &self.keys {
            if let Some(paths) = map.get_mut(key) {
                for location in &self.locations {
                    paths.remove(location);
                }
                if paths.is_empty() {
                    map.remove(key);
                }
            }
        }
    }
}
pub(crate) const MAX_ROUTE_COMBINATIONS: usize = 1024;

pub fn domain(raw: &str) -> Result<String> {
    let name = raw.strip_suffix('.').unwrap_or(raw);
    ensure!(
        !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|l| !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')),
        "expected an exact DNS name"
    );
    Ok(name.to_ascii_lowercase())
}
pub fn domain_pattern(raw: &str) -> Result<String> {
    if raw == "*" {
        return Ok(raw.to_owned());
    }
    if let Some(suffix) = raw.strip_prefix("*.") {
        return Ok(format!("*.{}", domain(suffix)?));
    }
    domain(raw)
}

/// Resolve and validate the whole registration before publishing any route.
pub fn registration_domains(custom: &[String], subdomain: &str, base: &str) -> Result<Vec<String>> {
    ensure!(custom.len() <= 64, "too many custom domains");
    let mut domains = Vec::new();
    for raw in custom.iter().filter(|s| !s.is_empty()) {
        let name = domain_pattern(raw)?;
        let in_reserved_zone = !base.is_empty()
            && name
                .strip_suffix(base)
                .is_some_and(|prefix| prefix.ends_with('.'));
        ensure!(
            !in_reserved_zone,
            "custom domain [{raw}] should not belong to subdomain host [{base}]"
        );
        domains.push(name);
    }
    domains.sort();
    domains.dedup();
    if !subdomain.is_empty() {
        ensure!(
            !base.is_empty(),
            "subdomain is not supported because this feature is not enabled in server"
        );
        ensure!(
            !subdomain.contains(['.', '*']),
            "'.' and '*' are not supported in subdomain"
        );
        domains.push(domain(&format!("{subdomain}.{base}"))?);
    }
    ensure!(
        !domains.is_empty(),
        "subdomain and custom domains should not be both empty"
    );
    Ok(domains)
}

impl Routes {
    pub fn register(
        &self,
        tls: bool,
        domains: &[String],
        locations: &[String],
        dial: Dialer,
        policy: Policy,
        group: Option<GroupSpec<'_>>,
    ) -> Result<(Lease, Arc<Policy>)> {
        ensure!(
            domains.len().saturating_mul(locations.len()) <= MAX_ROUTE_COMBINATIONS,
            "too many domain/location combinations for one proxy"
        );
        ensure!(
            locations.iter().collect::<HashSet<_>>().len() == locations.len(),
            "duplicate location in proxy registration"
        );
        let keys: Vec<_> = domains
            .iter()
            .map(|s| (tls, s.clone(), policy.route_user.clone()))
            .collect();
        let dial = Arc::new(dial);
        let policy = Arc::new(policy);
        let mut table = self.0.lock().unwrap();
        let group_id = group.as_ref().map(|g| (tls, g.name.to_owned()));
        let membership = group_id.as_ref().map(|id| (id.clone(), dial.clone()));
        let lease = |keys, membership| Lease {
            routes: self.clone(),
            keys,
            locations: locations.to_vec(),
            membership,
        };
        if let (Some(spec), Some(id)) = (&group, &group_id) {
            ensure!(
                keys.len() == 1 && locations.len() == 1,
                "group params invalid"
            );
            if let Some(existing) = table.groups.get(id) {
                // Check the group's secret before comparing any member policy.
                let hash: [u8; 32] = Sha256::digest(spec.key.as_bytes()).into();
                ensure!(bool::from(existing.key_hash.ct_eq(&hash)), "group auth failed");
                ensure!(
                    existing.domain == spec.domain
                        && existing.location == locations[0]
                        && existing.policy.same_group_policy(&policy),
                    "group params invalid"
                );
                existing.members.lock().unwrap().members.push(dial);
                return Ok((lease(keys, membership), existing.policy.clone()));
            }
        }
        ensure!(
            keys.iter().all(|key| table
                .paths
                .get(key)
                .is_none_or(|paths| locations.iter().all(|p| !paths.contains_key(p)))),
            "domain already registered"
        );
        let backends = if let (Some(spec), Some(id)) = (group, group_id) {
            let members = Arc::new(Mutex::new(RoundRobin {
                members: vec![dial],
                index: 0,
            }));
            table.groups.insert(
                id,
                VhostGroup {
                    domain: spec.domain,
                    location: locations[0].clone(),
                    key_hash: Sha256::digest(spec.key.as_bytes()).into(),
                    policy: policy.clone(),
                    members: members.clone(),
                },
            );
            Backends::Shared(members)
        } else {
            Backends::Single(dial)
        };
        let route = Arc::new(Route {
            backends,
            policy: policy.clone(),
        });
        for key in &keys {
            let paths = table.paths.entry(key.clone()).or_default();
            for location in locations {
                paths.insert(location.clone(), route.clone());
            }
        }
        Ok((lease(keys, membership), policy))
    }
    fn find(&self, tls: bool, name: &str, path: &[u8], user: &str) -> Option<Arc<Route>> {
        let host = domain(name).ok()?;
        let table = self.0.lock().unwrap();
        let map = &table.paths;
        let lookup = |candidate: String| {
            let by_user = |user: &str| {
                map.get(&(tls, candidate.clone(), user.to_owned()))?
                    .iter()
                    .rev()
                    .find(|(prefix, _)| path.starts_with(prefix.as_bytes()))
                    .map(|(_, d)| d.clone())
            };
            if !user.is_empty() {
                if let Some(route) = by_user(user) {
                    return Some(route);
                }
            }
            by_user("")
        };
        if let Some(dial) = lookup(host.clone()) {
            return Some(dial);
        }
        let mut labels = host.as_str();
        while let Some((_, suffix)) = labels.split_once('.') {
            if !suffix.contains('.') {
                break;
            }
            if let Some(dial) = lookup(format!("*.{suffix}")) {
                return Some(dial);
            }
            labels = suffix;
        }
        lookup("*".to_owned())
    }
    pub fn find_connect(
        &self,
        host: &str,
        credentials: Option<&Credentials>,
    ) -> Option<(Arc<Policy>, Arc<Dialer>)> {
        let user = credentials.and_then(Credentials::user).unwrap_or_default();
        let route = self.find(false, host, b"", user)?;
        Some((route.policy.clone(), route.backends.choose()?))
    }
    pub async fn serve(
        self, socket: impl frp_wire::websocket::TransportIo + 'static,
        (peer, local): crate::transport::Addresses, tls: bool, config: Arc<Config>,
        slot: OwnedSemaphorePermit,
    ) -> Result<()> {
        if tls {
            let _slot = slot;
            https(socket, peer, local, self).await
        } else if let Some(settings) = &config.vhost_tls {
            let acceptor = settings.identity.as_ref().context("missing vhost TLS identity")?.acceptor();
            let socket = timeout(TIMEOUT, acceptor.accept(socket)).await.context("vhost TLS timeout")??;
            let session = socket.get_ref().1;
            let sni = domain(session.server_name().context("missing vhost SNI")?)?;
            let h2 = session.alpn_protocol() == Some(b"h2");
            http(socket, peer, self, config, slot, Some((sni, h2))).await
        } else {
            http(socket, peer, self, config, slot, None).await
        }
    }

    pub async fn listen(self, listener: TcpListener, tls: bool, config: Arc<Config>) -> Result<()> {
        let capacity = Arc::new(Semaphore::new(crate::shared_port::VHOST_LIMIT));
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                conn=crate::accept_tcp(&listener, &config.log)=>{
                    let (socket,peer)=conn?;
                    let local = match socket.local_addr() {
                        Ok(addr) => addr,
                        Err(error) => {
                            config.log.warn(format_args!("vhost local address unavailable: {error}"));
                            continue;
                        }
                    };
                    let Ok(slot)=capacity.clone().try_acquire_owned() else {continue};
                    let routes=self.clone();
                    let config=config.clone();
                    tasks.spawn(async move{
                        let result = routes.serve(socket, (peer, local), tls, config.clone(), slot).await;
                        if let Err(e)=result {config.log.warn(format_args!("vhost connection ended: {e}"));}
                    });
                }
                Some(_)=tasks.join_next(),if !tasks.is_empty()=>{}
            }
        }
    }
}

async fn https(mut socket: impl frp_wire::websocket::TransportIo, peer: SocketAddr, local: SocketAddr, routes: Routes) -> Result<()> {
    // Record bytes consumed during routing. The backend terminates TLS and
    // must receive the entire original handshake, including fragmented records.
    let (host, prefix) = timeout(TIMEOUT, async {
        let mut prefix = Vec::new();
        let mut acceptor = tokio_rustls::rustls::server::Acceptor::default();
        loop {
            let mut buf = [0; 4096];
            let n = socket.read(&mut buf).await?;
            ensure!(
                n > 0 && prefix.len() + n <= 65536,
                "invalid or oversized TLS ClientHello"
            );
            prefix.extend_from_slice(&buf[..n]);
            let mut data = Cursor::new(&buf[..n]);
            while data.position() < n as u64 {
                ensure!(acceptor.read_tls(&mut data)? > 0, "invalid TLS record");
                if let Some(hello) = acceptor
                    .accept()
                    .map_err(|_| anyhow::anyhow!("invalid TLS ClientHello"))?
                {
                    let host = hello.client_hello().server_name().map(str::to_owned);
                    return Ok::<_, anyhow::Error>((host, prefix));
                }
            }
        }
    })
    .await??;
    let Some(route) = host.as_deref().and_then(|name| routes.find(true, name, b"", "")) else {
        // Like frps v0.72.0, reject unmatched names before presenting any
        // certificate. TLS alert record, version 0x0303, fatal unrecognized_name.
        const UNKNOWN_SNI: [u8; 7] = [21, 3, 3, 0, 2, 2, 112];
        timeout(TIMEOUT, socket.write_all(&UNKNOWN_SNI)).await??;
        anyhow::bail!("unknown SNI");
    };
    let dial = route
        .backends
        .choose()
        .context("route has no active member")?;
    let (work, _scope) = dial.open_tracked(peer, Some(local)).await?;
    let mut work = work.compat();
    dial.write_payload(async {
        work.write_all(&prefix).await?;
        work.flush().await?;
        Ok(())
    }).await?;
    tokio::select! {
        _ = dial.pool.source.closed() => {}
        result = tokio::io::copy_bidirectional(&mut socket, &mut work) => { result?; }
    }
    Ok(())
}

fn error(code: StatusCode) -> Response<Body> {
    Response::builder()
        .status(code)
        .body(
            Full::new(Bytes::from_static(
                code.canonical_reason()
                    .unwrap_or("request failed")
                    .as_bytes(),
            ))
            .map_err(|never| match never {})
            .boxed_unsync(),
        )
        .unwrap()
}
async fn http(
    mut socket: impl frp_wire::websocket::TransportIo + 'static, peer: SocketAddr,
    routes: Routes, config: Arc<Config>, slot: OwnedSemaphorePermit,
    tls: Option<(String, bool)>,
) -> Result<()> {
    // A fragmented h2 preface can already look like a malformed HTTP/1
    // request line. Decide only on a mismatch or the full 24-byte preface.
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut prefix = [0; PREFACE.len()];
    let mut used = 0;
    while used < prefix.len() && PREFACE.starts_with(&prefix[..used]) {
        let n = tokio::time::timeout_at(deadline, socket.read(&mut prefix[used..]))
            .await.context("vhost protocol detection timed out")??;
        if n == 0 { return Ok(()); }
        used += n;
    }
    let h2 = &prefix[..used] == PREFACE;
    if let Some((_, negotiated)) = &tls {
        ensure!(h2 == *negotiated, "vhost protocol disagrees with TLS ALPN");
    }
    let sni = tls.map(|(name, _)| Arc::<str>::from(name));
    let (read, write) = tokio::io::split(socket);
    let read = Cursor::new(prefix).take(used as u64).chain(read);
    let slot = Arc::new(slot);
    if h2 {
        return http2::serve(tokio::io::join(read, write), peer, routes, config, slot, sni, deadline).await;
    }
    let (hints, write) = interim::channel(write, true);
    let socket = TokioIo::new(tokio::io::join(read, write));
    let headers = Arc::new(Notify::new());
    let first_request = headers.clone();
    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
        first_request.notify_one();
        let routes = routes.clone();
        let config = config.clone();
        let slot = slot.clone();
        let sni = sni.clone();
        let hints = hints.clone().filter(|_| req.version() == hyper::Version::HTTP_11)
            .map(interim::Target::Http1);
        async move {
            if req.method() == hyper::Method::CONNECT {
                if sni.is_some() { return Ok(error(StatusCode::METHOD_NOT_ALLOWED)); }
                return connect::prepare(req, &routes, &config).await;
            }
            let req = req.map(|body| body.map_err(anyhow::Error::from).boxed_unsync());
            Ok(request(req, peer, routes, &config, slot, sni.as_deref(), hints).await)
        }
    });
    let connection = async move {
        {
            let mut connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(TIMEOUT)
                .max_buf_size(65536)
                .serve_connection(socket, service).with_upgrades();
            if let Err(err) = (&mut connection).await {
                // Only a locally authorized CONNECT can end the HTTP service
                // with a handoff. A parse or network failure never opens work.
                let Some(plan) = err.source().and_then(|cause| cause.downcast_ref::<connect::Handoff>())
                    else { return Err(err.into()) };
                let parts = connection.into_parts().context("CONNECT missing HTTP socket")?;
                // Keep the service (and its vhost permit) until this relay ends.
                let _service = parts.service;
                let tunnel = plan.begin(peer, parts.read_buf).await?;
                // The service result owns the rebuilt headers, including the
                // proxy credentials. Release it before the long-lived relay.
                drop(err);
                connect::relay(parts.io.into_inner(), tunnel).await?;
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(connection);
    // Bound the initial request including protocol detection.
    // Do not apply that deadline to body transfers or subsequent streams.
    tokio::select! {
        result = &mut connection => result,
        result = tokio::time::timeout_at(deadline, headers.notified()) => {
            result.context("vhost request headers timed out")?;
            connection.await
        }
    }?;
    Ok(())
}
async fn request(
    mut req: Request<Body>,
    peer: SocketAddr,
    routes: Routes,
    config: &Config,
    slot: Arc<OwnedSemaphorePermit>,
    sni: Option<&str>,
    hints: Option<interim::Target>,
) -> Response<Body> {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let header_host = hosts
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<hyper::http::uri::Authority>().ok());
    // HTTP/2 :authority supplies the origin host. Only an HTTP/1 absolute
    // request target selects forward-proxy credentials and absolute-form.
    let visitor_version = req.version();
    let h2 = visitor_version == hyper::Version::HTTP_2;
    let absolute = !h2 && req.uri().authority().is_some();
    let scheme = if sni.is_some() { "https" } else { "http" };
    // A terminated origin is never a forward proxy. Check every stream of a
    // multiplexed connection before looking up the mapping or opening work.
    if let Some(name) = sni {
        if absolute || (h2 && req.uri().authority().is_none())
            || (req.headers().contains_key(header::HOST) && header_host.is_none()) {
            return error(StatusCode::BAD_REQUEST);
        }
        if req.uri().authority().into_iter().chain(header_host.as_ref()).any(|authority| {
            authority.as_str().contains('@') || domain(authority.host()).as_deref().ok() != Some(name)
        }) {
            return error(StatusCode::MISDIRECTED_REQUEST);
        }
    }
    let Some(host) = req.uri().authority().cloned().or(header_host) else {
        return error(StatusCode::BAD_REQUEST);
    };
    if hosts.next().is_some()
        || host.as_str().contains('@')
        || ((absolute || h2) && req.uri().scheme_str() != Some(scheme))
    {
        return error(StatusCode::BAD_REQUEST);
    }
    let raw_path = req.uri().path().as_bytes();
    if raw_path.iter().enumerate().any(|(i, &b)| {
        b == b'%'
            && !raw_path
                .get(i + 1..i + 3)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
    }) {
        return error(StatusCode::BAD_REQUEST);
    }
    let path: Vec<u8> = percent_encoding::percent_decode(raw_path).collect();
    let origin_auth = Credentials::parse(req.headers().get(header::AUTHORIZATION));
    let proxy_header = req.headers().get(header::PROXY_AUTHORIZATION);
    let proxy_auth = Credentials::parse(proxy_header);
    let route_auth = if absolute && proxy_header.is_some() {
        proxy_auth.as_ref()
    } else {
        origin_auth.as_ref()
    };
    let user = route_auth.and_then(Credentials::user).unwrap_or("");
    let Some(route) = routes.find(false, host.host(), &path, user) else {
        return not_found::response(&config.custom_404_page, &config.log).await;
    };
    let credentials = if absolute {
        proxy_auth.as_ref()
    } else {
        origin_auth.as_ref()
    };
    if !route.policy.permits(credentials) {
        let (status, challenge) = if absolute {
            (
                StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                header::PROXY_AUTHENTICATE,
            )
        } else {
            (StatusCode::UNAUTHORIZED, header::WWW_AUTHENTICATE)
        };
        let mut result = error(status);
        result.headers_mut().insert(
            challenge,
            header::HeaderValue::from_static("Basic realm=\"Restricted\""),
        );
        return result;
    }
    // Go's proxy mode preserves absolute-form and uses the rewritten Host as
    // authority. The physical destination is still the registered work stream.
    let Ok(path) = rfrp_http::backend_path(req.uri()) else {
        return error(StatusCode::BAD_REQUEST);
    };
    let mut uri = hyper::Uri::builder();
    if absolute {
        let authority = route.policy.host.as_ref()
            .map(|value| value.to_str().expect("validated authority")).unwrap_or(host.as_str());
        uri = uri.scheme("http").authority(authority);
    }
    let Ok(uri) = uri.path_and_query(path).build() else { return error(StatusCode::BAD_REQUEST) };
    *req.uri_mut() = uri;
    if h2 { *req.version_mut() = hyper::Version::HTTP_11; }
    let Some(dial) = route.backends.choose() else {
        return not_found::response(&config.custom_404_page, &config.log).await;
    };
    let extended = req.extensions().get::<h2::ext::Protocol>().is_some();
    let upgrade = if extended {
        if websocket::rewrites_handshake(&route.policy.request_headers)
            || websocket::rewrites_handshake(&route.policy.response_headers) {
            return error(StatusCode::BAD_GATEWAY);
        }
        Some(header::HeaderValue::from_static("websocket"))
    } else { upgrade_protocol(req.headers()) };
    let downstream = (upgrade.is_some() && !extended).then(|| hyper::upgrade::on(&mut req));
    let accepts_trailers = upgrade.is_none() && visitor_version != hyper::Version::HTTP_10
        && has_token(req.headers(), header::TE, "trailers");
    let may_upload = upgrade.is_none() && visitor_version != hyper::Version::HTTP_10
        && !req.body().is_end_stream() && (h2 || req.headers().contains_key(header::TRANSFER_ENCODING));
    let upload = trailers::Declared::prepare(req.headers_mut(), &route.policy.request_headers, may_upload);
    // A known HTTP/2 data length does not include its trailing HEADERS.
    // Force chunk framing on the HTTP/1 work stream even with an exact size hint.
    if req.headers().contains_key(header::TRAILER)
        || (h2 && may_upload && !req.headers().contains_key(header::CONTENT_LENGTH)) {
        req.headers_mut().insert(header::TRANSFER_ENCODING, header::HeaderValue::from_static("chunked"));
    }
    if accepts_trailers {
        req.headers_mut().insert(header::TE, header::HeaderValue::from_static("trailers"));
    }
    let original_host = header::HeaderValue::from_str(host.as_str()).unwrap();
    req.headers_mut()
        .insert("x-forwarded-host", original_host.clone());
    req.headers_mut().insert(
        header::HOST,
        route.policy.host.clone().unwrap_or(original_host),
    );
    req.headers_mut()
        .insert("x-forwarded-for", peer.ip().to_string().parse().unwrap());
    req.headers_mut().insert(
        "x-forwarded-proto",
        header::HeaderValue::from_static(scheme),
    );
    http_policy::apply(req.headers_mut(), &route.policy.request_headers);
    let challenge = if extended {
        let Some(challenge) = websocket::Challenge::prepare(&mut req) else {
            return error(StatusCode::BAD_REQUEST);
        };
        Some(challenge)
    } else { None };
    if let Some(protocol) = &upgrade {
        req.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("upgrade"),
        );
        req.headers_mut().insert(header::UPGRADE, protocol.clone());
    } else {
        req.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static(if accepts_trailers { "close, TE" } else { "close" }),
        );
    }
    let upstream = async {
        // frps HTTP routing supplies the visitor address only in StartWorkConn.
        let (work, scope) = dial.open_http(peer, crate::work::HttpFlow::Request(visitor_version)).await?;
        let scope = Arc::new(scope);
        let hints = hints.map(|tx| interim::observe(&mut req, tx));
        let Some(mut response) = upstream::send(work, req, upload, config.http_header_timeout(), scope.clone(),
                                                dial.pool.session_closed()).await? else {
            return Ok(Response::builder()
                .status(StatusCode::GATEWAY_TIMEOUT)
                .body(Full::new(Bytes::new()).map_err(|never| match never {}).boxed_unsync())?);
        };
        drop(hints);
        if let Some(challenge) = challenge {
            // Any 2xx would instruct the peer to open the H2 tunnel. Only a
            // verified backend 101 may be converted to a successful response.
            if response.status().is_success()
                || (response.status() == StatusCode::SWITCHING_PROTOCOLS && !challenge.accepts(&response)) {
                return Ok(error(StatusCode::BAD_GATEWAY));
            }
            response.headers_mut().remove(header::SEC_WEBSOCKET_ACCEPT);
            response.headers_mut().remove(header::SEC_WEBSOCKET_KEY);
        }
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let selected =
                upgrade_protocol(response.headers()).context("invalid upstream upgrade")?;
            let offered = upgrade.context("unexpected upstream upgrade")?;
            ensure!(
                offered.to_str()?.split(',').any(|s| s
                    .trim()
                    .eq_ignore_ascii_case(selected.to_str().unwrap_or(""))),
                "upstream selected an unoffered protocol"
            );
            let up = hyper::upgrade::on(&mut response);
            strip_hop(response.headers_mut());
            if extended {
                *response.status_mut() = StatusCode::OK;
                *response.version_mut() = hyper::Version::HTTP_2;
                response.extensions_mut().insert(http2::Tunnel { up, dial, scope });
                http_policy::apply(response.headers_mut(), &route.policy.response_headers);
                return Ok(response.map(|body| body.map_err(anyhow::Error::from).boxed_unsync()));
            }
            let down = downstream.context("missing client upgrade")?;
            response.headers_mut().insert(header::CONNECTION, header::HeaderValue::from_static("upgrade"));
            response.headers_mut().insert(header::UPGRADE, selected);
            http_policy::apply(response.headers_mut(), &route.policy.response_headers);
            let closed = dial.pool.session_closed();
            tokio::spawn(async move {
                // Hyper returns from serve_connection on a successful upgrade.
                // Hold the listener permit until the upgraded stream closes.
                let _slot = slot;
                tokio::select! {
                    _ = closed => {}
                    _ = async {
                        if let Ok(Ok((a, b))) = timeout(TIMEOUT, async { tokio::try_join!(down, up) }).await {
                            scope.upgraded();
                            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
                        }
                    } => {}
                }
            });
            return Ok(response.map(|body| body.map_err(anyhow::Error::from).boxed_unsync()));
        }
        let (mut parts, body) = response.into_parts();
        let may_reply = (h2 || accepts_trailers) && !body.is_end_stream()
            && parts.headers.contains_key(header::TRANSFER_ENCODING);
        let declared = trailers::Declared::prepare(&mut parts.headers, &route.policy.response_headers, may_reply);
        http_policy::apply(&mut parts.headers, &route.policy.response_headers);
        let body = body.map_frame(move |frame| declared.filter(frame)).map_err(anyhow::Error::from).boxed_unsync();
        Ok::<_, anyhow::Error>(Response::from_parts(parts, body))
    };
    match upstream.await {
        Ok(response) => response,
        Err(_) if extended => error(StatusCode::BAD_GATEWAY),
        Err(_) => not_found::response(&config.custom_404_page, &config.log).await,
    }
}

