use super::{Credentials, Destinations, DIAL_TIMEOUT};
use anyhow::{ensure, Context, Result};
use socks5_protocol::{Address, AuthMethod, AuthRequest, CommandReply, CommandResponse, Error, Version};
use std::{io, net::SocketAddr, time::Duration};
use tokio::{
    io::{copy_bidirectional, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream, sync::Semaphore, time::timeout,
};

pub struct Socks5 {
    credentials: Option<Credentials>,
    destinations: Destinations,
    slots: Option<Semaphore>,
}

impl Socks5 {
    pub fn frp(user: &str, password: &str) -> Self {
        Self { credentials: Credentials::configured(user, password), destinations: Destinations::frp(), slots: None }
    }

    pub fn frp_with_resolver(user: &str, password: &str, resolver: std::sync::Arc<dyn super::Resolver>) -> Self {
        Self { destinations: Destinations::frp_with_resolver(resolver), ..Self::frp(user, password) }
    }

    pub fn native(user: &str, password: &str, allowed: &[SocketAddr], limit: usize) -> Result<Self> {
        ensure!((1..=255).contains(&user.len()) && (1..=255).contains(&password.len()),
                "socks5 username and password must each contain 1 through 255 bytes");
        ensure!((1..=65535).contains(&limit), "socks5 max_connections must be 1 through 65535");
        Ok(Self { credentials: Credentials::configured(user, password), destinations: Destinations::native(allowed)?,
                  slots: Some(Semaphore::new(limit)) })
    }

    pub async fn serve(&self, mut work: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
        let permit = self.slots.as_ref().map(Semaphore::try_acquire).transpose();
        let backend = timeout(Duration::from_secs(30), self.negotiate(&mut work, permit.is_ok()))
            .await.context("socks5 handshake deadline")??;
        if let Some(mut backend) = backend {
            copy_bidirectional(&mut work, &mut backend).await?;
        }
        work.shutdown().await?;
        Ok(())
    }

    async fn negotiate(&self, work: &mut (impl AsyncRead + AsyncWrite + Unpin), admitted: bool) -> Result<Option<TcpStream>> {
        Version::read(&mut *work).await?;
        let methods = AuthRequest::read(&mut *work).await?;
        let method = if self.credentials.is_some() { AuthMethod::UsernamePassword } else { AuthMethod::Noauth };
        if !admitted || !methods.0.contains(&method) {
            work.write_all(&[5, 255]).await?;
            return Ok(None);
        }
        work.write_all(&[5, method.into()]).await?;
        work.flush().await?;
        if let Some(credentials) = &self.credentials {
            ensure!(work.read_u8().await? == 1, "invalid socks5 authentication version");
            let user = read_field(work).await?;
            let password = read_field(work).await?;
            let valid = credentials.matches(&user, &password);
            work.write_all(&[1, u8::from(!valid)]).await?;
            work.flush().await?;
            if !valid { return Ok(None); }
        }
        Version::read(&mut *work).await?;
        let command = work.read_u8().await?;
        let _reserved = work.read_u8().await?;
        let address = match Address::read(&mut *work).await {
            Ok(address) => address,
            Err(Error::InvalidAddressType(_)) => return refuse(work, CommandReply::AddressTypeNotSupported).await,
            Err(Error::InvalidDomain(_)) => return refuse(work, CommandReply::HostUnreachable).await,
            Err(error) => return Err(error.into()),
        };
        let result = timeout(DIAL_TIMEOUT, self.open(command, address)).await;
        let backend = match result {
            Ok(Ok(stream)) => stream,
            Ok(Err(reply)) => return refuse(work, reply).await,
            Err(_) => return refuse(work, CommandReply::HostUnreachable).await,
        };
        let response = CommandResponse::success(backend.local_addr()?.into());
        send_reply(work, response).await?;
        Ok(Some(backend))
    }

    async fn open(&self, command: u8, address: Address) -> Result<TcpStream, CommandReply> {
        let candidates = match address {
            Address::SocketAddr(addr) => vec![addr],
            Address::Domain(host, port) => {
                if host.is_empty() { return Err(CommandReply::HostUnreachable); }
                let mut addresses = self.destinations.lookup(host.as_str(), port).await
                    .map_err(|_| CommandReply::HostUnreachable)?;
                if addresses.is_empty() { return Err(CommandReply::HostUnreachable); }
                if self.slots.is_none() {
                    // The reference resolver returns a single IP, preferring IPv4 for a name.
                    let first = addresses.iter().find(|a| a.is_ipv4()).copied().unwrap_or(addresses[0]);
                    addresses = vec![first];
                }
                addresses
            }
        };
        if command != 1 { return Err(CommandReply::CommandNotSupported); }
        self.destinations.connect_resolved(candidates).await.map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => CommandReply::ConnectionNotAllowedByRuleset,
            io::ErrorKind::ConnectionRefused => CommandReply::ConnectionRefused,
            io::ErrorKind::NetworkUnreachable => CommandReply::NetworkUnreachable,
            _ => CommandReply::HostUnreachable,
        })
    }
}

async fn read_field(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut field = vec![0; usize::from(reader.read_u8().await?)];
    reader.read_exact(&mut field).await?;
    Ok(field)
}

async fn send_reply(work: &mut (impl AsyncWrite + Unpin), response: CommandResponse) -> Result<()> {
    let mut message = Vec::with_capacity(22);
    response.write(&mut message).await?;
    work.write_all(&message).await?;
    work.flush().await?;
    Ok(())
}

async fn refuse(work: &mut (impl AsyncWrite + Unpin), reply: CommandReply) -> Result<Option<TcpStream>> {
    send_reply(work, CommandResponse::reply_error(reply)).await?;
    Ok(None)
}
