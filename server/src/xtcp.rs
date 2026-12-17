//! XTCP rendezvous. Data streams and fallback are owned by the endpoints.
mod history;
mod feedback;
use feedback::Attempt;
pub use feedback::Feedback;
use history::{History, Path};
use frp_wire::xtcp::{CandidateKind, confirmed_step, regular_next};
use crate::{stcp::Listeners, work::Dialer};
use anyhow::{ensure, Context, Result};
use futures::io::AsyncWriteExt;
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::SocketAddrV4,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    time::timeout,
};

pub const PER_SESSION: usize = 32;
const MAX_PENDING: usize = 256;
const DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct Coordinator(Arc<Mutex<State>>);

struct State {
    pending: HashMap<String, Pending>,
    history: History,
}

impl Default for Coordinator {
    fn default() -> Self {
        Self::new(Duration::from_secs(7 * 24 * 3600))
    }
}

struct Answer {
    peer: Offer,
    behavior: Value,
    attempt: Attempt,
}

pub struct Response {
    body: Value,
    attempt: Option<Attempt>,
}

impl Response {
    pub async fn send<W: futures::io::AsyncWrite + Unpin>(self, writer: &mut frp_wire::session::Writer<W>) -> Result<()> {
        writer.send(b'm', self.body).await?;
        if let Some(attempt) = self.attempt {
            attempt.sent();
        }
        Ok(())
    }
}

struct Pending {
    proxy: String,
    owner_run: String,
    alive: watch::Receiver<()>,
    protocol: String,
    scope: [u8; 32],
    visitor: Candidates,
    reply: Option<oneshot::Sender<Answer>>,
}

struct Ticket {
    registry: Coordinator,
    sid: String,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.registry.0.lock().unwrap().pending.remove(&self.sid);
    }
}

#[derive(Deserialize)]
struct Candidates {
    mapped_addrs: Vec<SocketAddrV4>,
    #[serde(default)]
    rfrp_pinned_peer: bool,
    #[serde(default)]
    rfrp_learn_peer_port: bool,
    #[serde(default)]
    rfrp_peer_challenge: bool,
    #[serde(default)]
    rfrp_multi_listen: bool,
    #[serde(default)]
    rfrp_confirmed_step: bool,
    #[serde(default)]
    rfrp_pair_listener: bool,
    #[serde(default)]
    assisted_addrs: Vec<SocketAddrV4>,
}

impl Candidates {
    fn parse(req: &Value) -> Result<Self> {
        let mut addresses = Self::deserialize(req).context("invalid XTCP IPv4 candidates")?;
        ensure!(!addresses.rfrp_pair_listener || ((addresses.rfrp_multi_listen || addresses.rfrp_confirmed_step)
                && addresses.assisted_addrs.is_empty()), "invalid XTCP listener pairing capability");
        ensure!([addresses.rfrp_pinned_peer, addresses.rfrp_learn_peer_port, addresses.rfrp_multi_listen,
                 addresses.rfrp_peer_challenge, addresses.rfrp_confirmed_step]
                .into_iter().filter(|flag| *flag).count() <= 1,
                "conflicting XTCP peer address policies");
        if addresses.rfrp_confirmed_step {
            ensure!(addresses.assisted_addrs.is_empty()
                    && frp_wire::xtcp::confirmed_step(&addresses.mapped_addrs).is_some(),
                    "invalid XTCP step observations");
        }
        if addresses.rfrp_multi_listen {
            ensure!(frp_wire::xtcp::valid_listener_set(&addresses.mapped_addrs),
                    "invalid XTCP multi-listener candidates");
        }
        ensure!(
            (1..=16).contains(&addresses.mapped_addrs.len())
                && addresses.assisted_addrs.len() <= 16,
            "invalid XTCP candidate count"
        );
        for addr in addresses
            .mapped_addrs
            .iter()
            .chain(&addresses.assisted_addrs)
        {
            ensure!(
                addr.port() > 0
                    && !addr.ip().is_unspecified()
                    && !addr.ip().is_multicast()
                    && !addr.ip().is_broadcast(),
                "XTCP requires a unicast endpoint"
            );
        }
        // Keep every observation until classification. Compacting here can
        // make an ambiguous list of three or more observations look like two.
        addresses.assisted_addrs.dedup();
        Ok(addresses)
    }

    // The range belongs to the current STUN observations, never the path
    // history. Only one address with exactly two nearby mappings qualifies.
    fn regular_range(&self) -> Option<(u16, u16)> {
        let [first, last] = self.mapped_addrs.as_slice() else { return None };
        let delta = first.port().abs_diff(last.port());
        if first.ip() != last.ip() || !(1..=5).contains(&delta) {
            return None;
        }
        let radius = delta + 5;
        Some((last.port().saturating_sub(radius).max(1), last.port().saturating_add(radius)))
    }

    fn ordinary(&self) -> bool {
        !(self.rfrp_confirmed_step || self.rfrp_multi_listen || self.rfrp_pinned_peer
            || self.rfrp_learn_peer_port || self.rfrp_peer_challenge)
    }

    // A stock peer cannot derive the fourth mapping. Select the two
    // destinations together, after choosing the mode from the raw data.
    // The first peer datagram on each side must use its next allocation.
    fn offers(&self, other: &Self) -> (Offer, Offer) {
        if other.rfrp_confirmed_step && !self.rfrp_confirmed_step {
            let (theirs, ours) = other.offers(self);
            return (ours, theirs);
        }
        if self.rfrp_confirmed_step && other.ordinary() {
            if let Some(step) = confirmed_step(&self.mapped_addrs) {
                if let Some(small) = regular_next(&other.mapped_addrs) {
                    return (Offer::single(step, CandidateKind::PredictedStep),
                            Offer::single(small, CandidateKind::PredictedRegular));
                }
                if matches!(other.mapped_addrs.as_slice(), [_] | [_, _])
                    && other.mapped_addrs.first() == other.mapped_addrs.last()
                {
                    return (Offer::single(step, CandidateKind::PredictedStep), other.measured());
                }
            }
        }
        (self.measured(), other.measured())
    }

    fn measured(&self) -> Offer {
        let kind = if self.rfrp_confirmed_step { CandidateKind::Step }
            else if self.rfrp_multi_listen { CandidateKind::Listeners }
            else { CandidateKind::Observed };
        let mut mapped_addrs = self.mapped_addrs.clone();
        mapped_addrs.dedup();
        Offer { mapped_addrs, assisted_addrs: self.assisted_addrs.clone(), kind, listener_index: None }
    }
}

struct Offer {
    mapped_addrs: Vec<SocketAddrV4>,
    assisted_addrs: Vec<SocketAddrV4>,
    kind: CandidateKind,
    listener_index: Option<usize>,
}

impl Offer {
    fn single(peer: SocketAddrV4, kind: CandidateKind) -> Self {
        Self { mapped_addrs: vec![peer], assisted_addrs: Vec::new(), kind, listener_index: None }
    }

    fn response(self, transaction: &str, sid: &str, protocol: &str, behavior: Value) -> Value {
        let mut response = json!({"transaction_id":transaction, "sid":sid, "protocol":protocol,
            "candidate_addrs":self.mapped_addrs, "assisted_addrs":self.assisted_addrs,
            "rfrp_candidate_kind":self.kind, "detect_behavior":behavior});
        if let Some(index) = self.listener_index {
            response["rfrp_listener_index"] = index.into();
        }
        response
    }
}

fn field<'a>(req: &'a Value, key: &str) -> Result<&'a str> {
    req[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)
        .with_context(|| format!("invalid XTCP {key}"))
}

pub fn reply(req: &Value, result: Result<Response>, detailed: bool) -> Response {
    result.unwrap_or_else(|error| {
        Response { body: json!({
            "transaction_id":field(req, "transaction_id").unwrap_or(""),
            "error":if detailed { error.to_string() } else { "XTCP negotiation failed".to_owned() }
        }), attempt: None }
    })
}

/// Called on the authenticated visitor control stream. The owning session
/// drops the future and its ticket if the visitor disconnects.
pub async fn visit(registry: &Listeners, user: &str, req: &Value) -> Result<Response> {
    let transaction = field(req, "transaction_id")?;
    let name = field(req, "proxy_name")?;
    if req["pre_check"] == true {
        registry.xtcp_target(name, user, None)?;
        return Ok(Response { body: json!({"transaction_id":transaction}), attempt: None });
    }
    let timestamp = req["timestamp"]
        .as_i64()
        .context("missing XTCP timestamp")?;
    let dial = registry.xtcp_target(name, user, Some((timestamp, field(req, "sign_key")?)))?;
    let protocol = field(req, "protocol")?;
    ensure!(
        matches!(protocol, "quic" | "kcp"),
        "unsupported XTCP protocol"
    );
    let visitor = Candidates::parse(req)?;
    let (ticket, response) = registry.rendezvous.reserve(&dial, user, protocol, visitor)?;
    let exchange = async {
        // NatHoleSid uses a plain v1 work frame. Compression/encryption settings
        // on an XTCP proxy apply to peer data streams, not this gateway notice.
        {
            let (mut stream, _permit, _) = dial.open_raw(None, None).await?;
            dial.pool.format.send(&mut stream, b'5', json!({"sid":ticket.sid})).await?;
            // A bare drop resets yamux and can discard the buffered notification on frpc.
            stream.close().await?;
        }
        let Answer { peer, behavior, attempt } = response.await.context("XTCP provider disconnected")?;
        Ok(Response {
            body: peer.response(transaction, &ticket.sid, protocol, behavior),
            attempt: Some(attempt),
        })
    };
    let mut alive = dial.alive.clone();
    tokio::select! {
        biased;
        _ = alive.changed() => anyhow::bail!("XTCP provider withdrawn"),
        result = timeout(DEADLINE, exchange) => result.context("XTCP coordination timed out")?,
    }
}

impl Coordinator {
    pub fn new(retention: Duration) -> Self {
        Self(Arc::new(Mutex::new(State {
            pending: HashMap::new(),
            history: History::new(retention),
        })))
    }

    pub async fn prune(&self) {
        while self.0.lock().unwrap().history.prune_batch() {
            tokio::task::yield_now().await;
        }
    }

    pub fn report(&self, req: &Value, run: &str) -> Option<(bool, u8, usize)> {
        let sid = field(req, "sid").ok()?;
        // frpc omits the success field on failure (Go omitempty).
        let success = match req.get("success") {
            None => false,
            Some(value) => value.as_bool()?,
        };
        let (mode, index) = self.0.lock().unwrap().history.report(sid, run, success)?;
        Some((success, mode, index))
    }

    fn reserve(
        &self,
        dial: &Dialer,
        user: &str,
        protocol: &str,
        visitor: Candidates,
    ) -> Result<(Ticket, oneshot::Receiver<Answer>)> {
        // Isolate visitors and proxies sharing the same NAT without retaining
        // arbitrarily long user names in the history.
        let scope = Sha256::new()
            .chain_update(dial.name.len().to_be_bytes())
            .chain_update(dial.name.as_bytes())
            .chain_update(user.as_bytes())
            .finalize().into();
        let mut state = self.0.lock().unwrap();
        let entries = &mut state.pending;
        ensure!(
            entries.len() < MAX_PENDING,
            "XTCP coordination capacity reached"
        );
        let id = format!("{:016x}{:016x}", OsRng.next_u64(), OsRng.next_u64());
        let (reply, rx) = oneshot::channel();
        ensure!(!entries.contains_key(&id), "XTCP session ID collision");
        entries.insert(
            id.clone(),
            Pending {
                proxy: dial.name.clone(),
                owner_run: dial.pool.run.clone(),
                alive: dial.alive.clone(),
                protocol: protocol.to_owned(),
                scope,
                visitor,
                reply: Some(reply),
            },
        );
        Ok((
            Ticket {
                registry: self.clone(),
                sid: id,
            },
            rx,
        ))
    }

    pub fn answer(&self, req: &Value, run: &str, feedback: Feedback) -> Result<Response> {
        let sid = field(req, "sid")?;
        let name = field(req, "proxy_name")?;
        let transaction = field(req, "transaction_id")?;
        let provider = Candidates::parse(req)?;
        let mut state = self.0.lock().unwrap();
        let State { pending, history } = &mut *state;
        let entry = pending.get_mut(sid).context("unknown XTCP session")?;
        ensure!(
            entry.owner_run == run && entry.proxy == name && entry.alive.has_changed().is_ok(),
            "XTCP response does not match its registered provider"
        );
        let reply = entry
            .reply
            .take()
            .context("XTCP session already answered")?;
        ensure!(!reply.is_closed(), "XTCP visitor disconnected");
        let choice = history.select(Path::new(entry.scope, &provider, &entry.visitor));
        let (provider_plan, visitor_plan) = choice.plans(&provider, &entry.visitor);
        let (mut provider_offer, mut visitor_offer) = provider.offers(&entry.visitor);
        if let Some(index) = choice.listener_pair(&provider, &entry.visitor) {
            provider_offer.listener_index = Some(index);
            visitor_offer.listener_index = Some(index);
        }
        let attempt = Attempt::new(feedback, &entry.protocol);
        reply
            .send(Answer { peer: provider_offer, behavior: visitor_plan, attempt: attempt.clone() })
            .map_err(|_| anyhow::anyhow!("XTCP visitor disconnected"))?;
        history.expect(sid, run, entry.alive.clone(), choice, attempt.clone());
        Ok(Response {
            body: visitor_offer.response(transaction, sid, &entry.protocol, provider_plan),
            attempt: Some(attempt),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admin::{ProxyType, State},
        work::Pool,
    };
    use tokio::sync::{mpsc, Semaphore};

    #[tokio::test(start_paused = true)]
    async fn answers_are_single_use_and_bound_to_the_live_provider() {
        let registry = Coordinator::default();
        let feedback = Feedback::default();
        let (owner, alive) = watch::channel(());
        let dial = Dialer {
            totals: None,
            backend: None,
            registration: Default::default(),
            meter: None,
            name: "app".into(),
            kind: ProxyType::Xtcp,
            use_compression: false,
            use_encryption: false,
            limiter: None,
            alive,
            pool: Pool {
                reports: None,
                lifecycle: None,
                hooks: None,
                format: Default::default(),
                work_key: [0; 16],
                source: crate::work::Source::Frp(mpsc::channel(1).0),
                wait: DEADLINE,
                capacity: Arc::new(Semaphore::new(1)),
                state: State::default(),
                run: "provider".into(),
                client_id: Arc::from("client"),
            },
        };
        let addr = json!({"mapped_addrs":["127.0.0.1:9000"]});
        let (ticket, mut rx) = registry
            .reserve(&dial, "reader", "quic", Candidates::parse(&addr).unwrap())
            .unwrap();
        let make_answer = |sid: &str, name: &str| {
            json!({"proxy_name":name, "transaction_id":"reply",
            "sid":sid, "mapped_addrs":["127.0.0.1:8000"]})
        };
        let req = make_answer(&ticket.sid, "app");
        assert!(registry.answer(&req, "different session", feedback.clone()).is_err());
        assert!(registry
            .answer(&make_answer(&ticket.sid, "other"), "provider", feedback.clone())
            .is_err());
        let resp = registry.answer(&req, "provider", feedback.clone()).unwrap();
        assert_eq!(resp.body["detect_behavior"]["role"], "sender");
        assert_eq!(resp.body["candidate_addrs"], addr["mapped_addrs"]);
        resp.attempt.unwrap().sent();
        assert_eq!(feedback.snapshot()["attempts"], 0);
        let report = json!({"sid":req["sid"],"success":true});
        assert_eq!(registry.report(&report, "provider"), None);
        let answer = rx.try_recv().unwrap();
        answer.attempt.sent();
        assert_eq!(feedback.snapshot(), json!({"source":"provider","attempts":1,
            "successes":0,"failures":0,"last_report":null}));
        assert_eq!(answer.peer.mapped_addrs[0].port(), 8000);
        assert_eq!(answer.behavior["role"], "receiver");
        assert!(registry.answer(&req, "provider", feedback.clone()).is_err());
        drop(ticket);
        tokio::time::advance(Duration::from_millis(207)).await;
        assert_eq!(registry.report(&report, "other"), None);
        assert_eq!(registry.report(&json!({"sid":req["sid"],"success":"true"}), "provider"), None);
        assert_eq!(registry.report(&report, "provider"), Some((true, 0, 0)));
        assert_eq!(registry.report(&report, "provider"), None);
        assert_eq!(feedback.snapshot(), json!({"source":"provider","attempts":1,
            "successes":1,"failures":0,"last_report":{"success":true,"protocol":"quic",
            "mode":0,"index":0,"elapsed_ms":207}}));
        let dispatch = |user| {
            let (ticket, mut rx) = registry
                .reserve(&dial, user, "kcp", Candidates::parse(&addr).unwrap())
                .unwrap();
            let provider = registry.answer(&make_answer(&ticket.sid, "app"), "provider", feedback.clone()).unwrap();
            rx.try_recv().unwrap().attempt.sent();
            provider.attempt.unwrap().sent();
            json!({"sid":ticket.sid})
        };
        let failure = dispatch("reader");
        assert_eq!(registry.report(&failure, "provider"), Some((false, 0, 0)));
        assert_eq!(registry.report(&failure, "provider"), None);
        let expired = dispatch("reader");
        tokio::time::advance(Duration::from_secs(45)).await;
        assert_eq!(registry.report(&expired, "provider"), None);
        let late_report = dispatch("another-reader");
        let (pending, mut late_response) = registry
            .reserve(&dial, "reader", "quic", Candidates::parse(&addr).unwrap())
            .unwrap();
        drop(owner);
        assert_eq!(registry.report(&late_report, "provider"), None);
        assert_eq!(feedback.snapshot(), json!({"source":"provider","attempts":4,
            "successes":1,"failures":1,"last_report":{"success":false,"protocol":"kcp",
            "mode":0,"index":0,"elapsed_ms":0}}));
        assert!(registry
            .answer(&make_answer(&pending.sid, "app"), "provider", feedback)
            .is_err());
        assert!(matches!(
            late_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(pending);
        assert!(registry.0.lock().unwrap().pending.is_empty());
    }
}
