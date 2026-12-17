//! One multiplexed HTTP/2 transport per configured bridge. The effective
//! HTTP authority never selects the TCP destination or TLS identity.
use super::*;
use hyper::client::conn::http2::{Builder, SendRequest};
use tokio::{net::TcpStream, sync::Mutex};
use tokio_rustls::{rustls::pki_types::ServerName, TlsConnector};

pub(super) struct Origin {
    hostname: String,
    port: u16,
    resolver: Option<Arc<dyn rfrp_proxy::Resolver>>,
    tls: Option<(ServerName<'static>, TlsConnector)>,
    sender: Mutex<Option<SendRequest<Upload>>>,
}

impl Origin {
    pub(super) fn new(addr: &Authority, tls: Option<ClientConfig>,
                      resolver: Option<Arc<dyn rfrp_proxy::Resolver>>) -> Result<Self> {
        let hostname = addr.host().trim_start_matches('[').trim_end_matches(']').to_owned();
        let port = addr.port_u16().unwrap_or(if tls.is_some() { 443 } else { 80 });
        ensure!(port != 0, "invalid HTTP/2 origin port");
        let tls = if let Some(mut cfg) = tls {
            let name = ServerName::try_from(hostname.clone()).context("invalid HTTPS origin name")?;
            cfg.alpn_protocols = vec![b"h2".to_vec()];
            Some((name, TlsConnector::from(Arc::new(cfg))))
        } else { None };
        Ok(Self { hostname, port, resolver, tls, sender: Mutex::new(None) })
    }

    pub(super) fn scheme(&self) -> Scheme {
        if self.tls.is_some() { Scheme::HTTPS } else { Scheme::HTTP }
    }

    async fn checkout(&self) -> Result<SendRequest<Upload>> {
        // Serialize only connection establishment. Drop the lock before
        // sending headers or polling any request/response body.
        let mut slot = self.sender.lock().await;
        if let Some(sender) = slot.as_ref().filter(|s| !s.is_closed()) {
            return Ok(sender.clone());
        }
        let tcp = match &self.resolver {
            Some(dns) => {
                let peers = dns.lookup(&self.hostname, self.port).await?;
                TcpStream::connect(peers.as_slice()).await?
            }
            None => TcpStream::connect((self.hostname.as_str(), self.port)).await?,
        };
        tcp.set_nodelay(true)?;
        let sender = if let Some((name, connector)) = &self.tls {
            let tls = connector.connect(name.clone(), tcp).await?;
            ensure!(tls.get_ref().1.alpn_protocol() == Some(b"h2"), "HTTPS origin did not negotiate h2");
            Self::handshake(tls).await?
        } else {
            Self::handshake(tcp).await?
        };
        *slot = Some(sender.clone());
        Ok(sender)
    }

    async fn handshake(io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Result<SendRequest<Upload>> {
        let (sender, driver) = Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .max_header_list_size(64 * 1024)
            .initial_max_send_streams(128)
            .handshake(TokioIo::new(io)).await?;
        // Hyper terminates the driver when all senders and streams drop.
        tokio::spawn(async move { let _ = driver.await; });
        Ok(sender)
    }

    pub(super) async fn request(&self, req: Request<Upload>) -> Result<Response<Incoming>> {
        let mut sender = timeout(Duration::from_secs(10), self.checkout())
            .await.context("HTTP/2 origin connect timeout")??;
        // No implicit replay, even if the peer closes during upload.
        let response = timeout(Duration::from_secs(60), sender.send_request(req))
            .await.context("HTTP/2 origin response header timeout")??;
        Ok(response)
    }
}
