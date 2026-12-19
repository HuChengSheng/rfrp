//! Negotiate a CONNECT request without resolving the target on the client.
use anyhow::{bail, ensure, Result};
use std::net::IpAddr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug)]
pub enum Refused {
    Method,
    Authentication,
    Connect(u8),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Method => f.write_str("SOCKS5 method negotiation rejected"),
            Self::Authentication => f.write_str("SOCKS5 authentication rejected"),
            Self::Connect(code) => write!(f, "SOCKS5 CONNECT refused with code {code}"),
        }
    }
}
impl std::error::Error for Refused {}

pub async fn connect(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    host: &str,
    port: u16,
    credentials: Option<(&[u8], &[u8])>,
    allow_anonymous: bool,
) -> Result<()> {
    let methods: &[u8] = match credentials {
        Some((user, password)) => {
            ensure!(
                (1..=255).contains(&user.len()) && password.len() <= 255,
                "invalid SOCKS5 credential length"
            );
            if allow_anonymous {
                &[5, 2, 0, 2]
            } else {
                &[5, 1, 2]
            }
        }
        None => &[5, 1, 0],
    };
    socket.write_all(methods).await?;
    socket.flush().await?;
    let mut reply = [0; 2];
    socket.read_exact(&mut reply).await?;
    match (reply, credentials) {
        ([5, 0], None) => {}
        ([5, 0], Some(_)) if allow_anonymous => {}
        ([5, 2], Some((user, password))) => {
            let mut auth =
                zeroize::Zeroizing::new(Vec::with_capacity(user.len() + password.len() + 3));
            auth.extend_from_slice(&[1, user.len() as u8]);
            auth.extend_from_slice(user);
            auth.push(password.len() as u8);
            auth.extend_from_slice(password);
            socket.write_all(&auth).await?;
            socket.flush().await?;
            socket.read_exact(&mut reply).await?;
            ensure!(reply == [1, 0], Refused::Authentication);
        }
        _ => bail!(Refused::Method),
    }
    let mut request = vec![5, 1, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend(ip.octets());
        }
        Err(_) => {
            ensure!(
                (1..=255).contains(&host.len()),
                "invalid SOCKS5 destination length"
            );
            request.extend([3, host.len() as u8]);
            request.extend(host.as_bytes());
        }
    }
    request.extend(port.to_be_bytes());
    socket.write_all(&request).await?;
    socket.flush().await?;
    let mut header = [0; 4];
    socket.read_exact(&mut header).await?;
    ensure!(header[0] == 5 && header[2] == 0, "invalid SOCKS5 response");
    ensure!(header[1] == 0, Refused::Connect(header[1]));
    let len = match header[3] {
        1 => 4,
        3 => {
            let len = socket.read_u8().await?;
            ensure!(len != 0, "empty SOCKS5 reply address");
            len as usize
        }
        4 => 16,
        _ => bail!("invalid SOCKS5 reply address"),
    };
    let mut bound = [0u8; 257];
    socket.read_exact(&mut bound[..len + 2]).await?;
    Ok(())
}
