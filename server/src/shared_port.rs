//! Dispatch TCP connections when bindPort is also a virtual-host listener.
use crate::config::Config;
use frp_wire::websocket;
use std::sync::Arc;
use tokio::sync::Semaphore;

pub const PREFIX_LEN: usize = b"GET ".len() + websocket::PATH.len();
pub const VHOST_LIMIT: usize = 256;

#[derive(Clone)]
pub struct SharedPorts {
    pub handshakes: Arc<Semaphore>,
    http: Option<Arc<Semaphore>>,
    https: Option<Arc<Semaphore>>,
}

impl SharedPorts {
    pub fn new(config: &Config, handshakes: Arc<Semaphore>) -> Self {
        let same_addr = config.proxy_ip() == config.bind_addr;
        let shared = |port| {
            (same_addr && port != 0 && port == config.bind_port)
                .then(|| Arc::new(Semaphore::new(VHOST_LIMIT)))
        };
        Self {
            handshakes,
            http: shared(config.http_port),
            https: shared(config.https_port),
        }
    }

    pub fn enabled(&self) -> bool {
        self.http.is_some() || self.https.is_some()
    }

    pub fn shares(&self, tls: bool) -> bool {
        if tls { self.https.is_some() } else { self.http.is_some() }
    }

    pub fn vhost(&self, prefix: &[u8; PREFIX_LEN]) -> Option<(bool, &Arc<Semaphore>)> {
        // frp's WebSocket upgrade takes priority over ordinary HTTP GETs.
        if prefix.starts_with(b"GET ") && &prefix[4..] == websocket::PATH.as_bytes() {
            return None;
        }
        // Unmarked TLS belongs to SNI routing. The 0x17 frp marker and
        // binary control frames continue to the transport decoder.
        if prefix[0] == 0x16 {
            return self.https.as_ref().map(|slots| (true, slots));
        }
        match &prefix[..3] {
            b"GET" | b"HEA" | b"POS" | b"PUT" | b"DEL" | b"CON" | b"OPT" | b"TRA"
            | b"PAT" | b"PRI" => self.http.as_ref().map(|slots| (false, slots)),
            _ => None,
        }
    }
}
