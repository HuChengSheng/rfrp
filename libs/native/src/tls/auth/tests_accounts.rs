//! Account selection and credential isolation over a real TLS connection.
use super::*;
use crate::config::ClientConfig;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
use std::{fs, time::Duration};
use tokio_rustls::rustls::HandshakeKind;

// Read a response so rustls processes post-handshake NewSessionTicket messages.
// Only observe work TLS here. The session tests exercise the actual work proof.
async fn handshake(
    server: &Server,
    client: &Client,
    cfg: &ClientConfig,
    work: bool,
) -> Result<HandshakeKind> {
    let (tx, rx) = tokio::io::duplex(64 * 1024);
    let accept = async {
        let mut wire = if work {
            server.acceptor()?.accept(rx).await?
        } else {
            let (wire, identity) = server.accept(rx).await?;
            assert!(matches!(identity, Identity::Account { .. }));
            wire
        };
        wire.write_u8(1).await?;
        wire.flush().await?;
        Ok::<_, anyhow::Error>(wire)
    };
    let (server_wire, mut client_wire) = tokio::try_join!(accept, client.open(tx, cfg, work))?;
    assert_eq!(client_wire.read_u8().await?, 1);
    let tls = client_wire.get_ref().1;
    assert_eq!(tls.handshake_kind(), server_wire.get_ref().1.handshake_kind());
    assert_eq!(
        Certificate::from_peer(tls.peer_certificates().unwrap()).unwrap().fingerprint(),
        server.current().fingerprint()
    );
    Ok(tls.handshake_kind().unwrap())
}

#[tokio::test]
async fn automatic_tickets_follow_the_control_session_and_gateway_leaf() -> Result<()> {
    let auth = format!("[auth]\ntoken='{}'", *crate::token::generate()?);
    let server = Server::new(&ServerConfig::parse(Path::new("server.toml"), &auth)?)?;
    let cfg = ClientConfig::parse(Path::new("client.toml"),
        &format!("server='localhost:7443'\nclient_id='studio'\n{auth}"))?;
    let client = Client::new(&cfg, None)?;
    assert_eq!(server.acceptor()?.config().send_tls13_tickets, 2);
    assert_eq!(server.acceptor()?.config().max_early_data_size, 0);
    assert!(!client.connector.config().enable_early_data);
    assert_eq!(handshake(&server, &client, &cfg, false).await?, HandshakeKind::Full);
    for _ in 0..4 {
        assert_eq!(handshake(&server, &client, &cfg, true).await?, HandshakeKind::Resumed);
    }
    // Both peers derive a fresh channel binding on every resumed connection.
    let binding = || async {
        let (tx, rx) = tokio::io::duplex(64 * 1024);
        let acceptor = server.acceptor()?;
        let (s, c) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(acceptor.accept(rx).await?) },
            client.open(tx, &cfg, true)
        )?;
        assert_eq!(c.get_ref().1.handshake_kind(), Some(HandshakeKind::Resumed));
        let label = b"rfrp-test-channel-binding";
        let exported = c.get_ref().1.export_keying_material([0; 32], label, None)?;
        ensure!(exported == s.get_ref().1.export_keying_material([0; 32], label, None)?);
        Ok::<_, anyhow::Error>(exported)
    };
    let (a, b) = tokio::try_join!(binding(), binding())?;
    assert!(a != b);
    let fresh = Client::new(&cfg, None)?;
    assert_eq!(handshake(&server, &fresh, &cfg, false).await?, HandshakeKind::Full);
    // Even a peer with a valid ticket cannot use the resumed path for login.
    let (tx, rx) = tokio::io::duplex(64 * 1024);
    let attempt = async {
        let mut wire = fresh.open(tx, &cfg, true).await?;
        assert_eq!(wire.get_ref().1.handshake_kind(), Some(HandshakeKind::Resumed));
        wire.write_u8(scram::TOKEN).await?;
        wire.flush().await?;
        Ok::<_, anyhow::Error>(wire)
    };
    let (result, sent) = tokio::join!(server.accept(rx), attempt);
    sent?;
    assert!(result.err().unwrap().to_string().contains("requires work authorization"));
    let Live::Automatic(live) = &server.live else { unreachable!() };
    let now = OffsetDateTime::now_utc();
    live.write().unwrap().end = now.unix_timestamp() + RENEW;
    server.rotate(now)?;
    assert_eq!(handshake(&server, &client, &cfg, true).await?, HandshakeKind::Full);
    assert_eq!(handshake(&server, &client, &cfg, true).await?, HandshakeKind::Resumed);
    Ok(())
}

#[test]
fn other_transports_do_not_issue_work_tickets() -> Result<()> {
    for protocol in ["websocket", "wss", "quic"] {
        let cfg = ServerConfig::parse(Path::new("server.toml"), &format!(
            "[transport]\nprotocol='{protocol}'\n[auth]\ntoken='{}'", *crate::token::generate()?))?;
        assert_eq!(Server::new(&cfg)?.acceptor()?.config().send_tls13_tickets, 0);
    }
    Ok(())
}

async fn authenticate(server: &Server, cfg: &ClientConfig) -> Result<Identity> {
    let client = Client::new(cfg, Client::roots(cfg)?)?;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (result, _) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(server.accept(server_io), client.connect(client_io, cfg))
    })
    .await?;
    Ok(result?.1)
}

#[test]
fn account_names_do_not_alias_global_access() {
    let long = "a".repeat(64);
    for name in ["admin", "shared", "A", "U", "Office.a", &long] {
        let id = AccountId::User(name.to_owned());
        assert_ne!(id.scram_name(), AccountId::Global.scram_name());
        assert_eq!(Some(id.clone()), AccountId::from_scram(&id.scram_name()));
        assert_eq!(id.name(), Some(name));
    }
    for raw in ["", "admin", "shared", "U", "AA", "U*", &format!("U{long}a")] {
        assert!(AccountId::from_scram(raw).is_none());
    }
    assert_eq!(AccountId::from_scram("A"), Some(AccountId::Global));
}

#[tokio::test]
async fn one_bound_scram_proof_selects_the_account_not_the_instance() -> Result<()> {
    let name = "a".repeat(64);
    let admin = crate::token::generate()?;
    let user = crate::token::generate()?;
    let cfg = ServerConfig::parse(
        Path::new("rfrps.toml"),
        &format!(
        "[auth]\ntoken='{}'\n[auth.users.{name}]\ntoken='{}'\n[auth.users.admin]\nenabled=false",
        admin.as_str(), user.as_str()),
    )?;
    let server = Server::new(&cfg)?;
    for (requested, secret, accepted) in [
        (Some(name.as_str()), user.as_str(), true),
        (Some(name.as_str()), admin.as_str(), false),
        (None, user.as_str(), false),
        (None, admin.as_str(), true),
        (Some("shared"), admin.as_str(), false),
        (Some("admin"), admin.as_str(), false),
    ] {
        let selection = requested.map_or(String::new(), |n| format!("name='{n}'\n"));
        let cfg = ClientConfig::parse(
            Path::new("rfrpc.toml"),
            &format!(
                "server='localhost:7443'\nclient_id='admin'\n[auth]\n{selection}token='{secret}'"
            ),
        )?;
        let result = authenticate(&server, &cfg).await;
        if accepted {
            assert!(
                matches!(result?, Identity::Account { account, instance, oidc: None }
                if account.name() == requested && instance == "admin")
            );
        } else {
            assert!(result.is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn account_token_is_byte_exact_at_both_size_limits() -> Result<()> {
    let short = "0123456789abcdeＫ";
    let long = format!("{}尾", "x".repeat(509));
    assert_eq!(short.chars().count(), 16);
    assert_eq!(long.len(), crate::token::MAX_KEY_BYTES);
    for (token, different) in [(short, "0123456789abcdeK"), (&long, short)] {
        let cfg = ServerConfig::parse(
            Path::new("rfrps.toml"),
            &format!("[auth.users.test]\ntoken='{token}'"),
        )?;
        let server = Server::new(&cfg)?;
        for candidate in [token, different] {
            let cfg = ClientConfig::parse(
                Path::new("rfrpc.toml"),
                &format!("server='localhost:7443'\n[auth]\nname='test'\ntoken='{candidate}'"),
            )?;
            assert_eq!(
                authenticate(&server, &cfg).await.is_ok(),
                candidate == token
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn client_leaf_matches_only_its_account_on_mixed_and_strict_listeners() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate()?;
    let ca = params.self_signed(&ca_key)?;
    fs::write(dir.join("ca.pem"), ca.pem())?;
    for (name, usage) in [
        ("gateway", ExtendedKeyUsagePurpose::ServerAuth),
        ("office", ExtendedKeyUsagePurpose::ClientAuth),
        ("other", ExtendedKeyUsagePurpose::ClientAuth),
    ] {
        let mut params = CertificateParams::new(vec!["edge.test".to_owned()])?;
        params.extended_key_usages = vec![usage];
        let key = KeyPair::generate()?;
        let leaf = params.signed_by(&key, &ca, &ca_key)?;
        fs::write(dir.join(format!("{name}.pem")), leaf.pem())?;
        fs::write(dir.join(format!("{name}.key")), key.serialize_pem())?;
    }
    let fp = account_fingerprint(&dir.join("office.pem"))?;
    let leaf = fs::read_to_string(dir.join("office.pem"))?;
    for data in [
        format!("{leaf}{leaf}"),
        format!("{leaf}{}", ca_key.serialize_pem()),
        ca.pem(),
        fs::read_to_string(dir.join("gateway.pem"))?,
        format!("{leaf}-----BEGIN CERTIFICATE-----\n"),
    ] {
        fs::write(dir.join("bad.pem"), data)?;
        assert!(account_fingerprint(&dir.join("bad.pem")).is_err());
    }
    let path = dir.join("server.toml");
    let tls =
        "[tls]\nmode='file'\ncert_file='gateway.pem'\nkey_file='gateway.key'\nca_file='ca.pem'\n";
    let user = "[auth.users.office]\nmethod='mtls'\n";
    let strict = ServerConfig::parse(&path, &format!("{tls}{user}cert_file='office.pem'"))?;
    let strict = Server::new(&strict)?;
    assert!(strict.require_cert);
    let key = crate::token::generate()?;
    let mixed = ServerConfig::parse(
        &path,
        &format!(
            "{tls}[auth]\ntoken='{}'\n{user}fingerprint='{}'",
            key.as_str(),
            hex::encode(fp)
        ),
    )?;
    let mixed = strict.with_users(mixed.auth.as_ref().unwrap())?;
    let id = AccountId::User("office".to_owned());
    assert!(Arc::ptr_eq(
        strict.grant(&id).unwrap(),
        mixed.grant(&id).unwrap()
    ));
    assert!(!mixed.require_cert);
    let configure = |auth: &str| {
        ClientConfig::parse(&dir.join("client.toml"), &format!(
        "server='edge.test:7443'\nclient_id='test'\n[tls]\nmode='file'\nca_file='ca.pem'\n[auth]\n{auth}"))
    };
    let token = configure(&format!("token='{}'", key.as_str()))?;
    for server in [&strict, &mixed] {
        assert_eq!(server.acceptor()?.config().send_tls13_tickets, 0);
    }
    let token_client = Client::new(&token, Client::roots(&token)?)?;
    for work in [false, true] {
        assert_eq!(handshake(&mixed, &token_client, &token, work).await?, HandshakeKind::Full);
    }
    let token_only = format!(
        "gateway_ca_file='ca.pem'\n[tls]\ncert_file='gateway.pem'\nkey_file='gateway.key'\n[auth]\ntoken='{}'",
        key.as_str()
    );
    let settings = ServerConfig::parse(&path, &token_only)?;
    let file = Server::new(&settings)?;
    assert_eq!(handshake(&file, &token_client, &token, false).await?, HandshakeKind::Full);
    assert_eq!(handshake(&file, &token_client, &token, true).await?, HandshakeKind::Resumed);
    assert!(authenticate(&strict, &token).await.is_err());
    assert!(matches!(
        authenticate(&mixed, &token).await?,
        Identity::Account {
            account: AccountId::Global,
            ..
        }
    ));
    let cert = |label: &str, name: &str| {
        configure(&format!(
            "method='mtls'\nname='{name}'\ncert_file='{label}.pem'\nkey_file='{label}.key'"
        ))
    };
    let old = mixed.current();
    let mut replacement = CertificateParams::new(vec!["edge.test".into()])?;
    replacement.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate()?;
    fs::write(
        dir.join("gateway.pem"),
        replacement.signed_by(&key, &ca, &ca_key)?.pem(),
    )?;
    fs::write(dir.join("gateway.key"), key.serialize_pem())?;
    let replaced = file.with_identity(ServerIdentity::load_accounts(
        settings.tls.as_ref().unwrap(), settings.gateway_ca_file.as_deref(), true, Protocol::Tcp,
    )?)?;
    assert_ne!(file.current().fingerprint(), replaced.current().fingerprint());
    assert_eq!(handshake(&replaced, &token_client, &token, true).await?, HandshakeKind::Full);
    assert_eq!(handshake(&replaced, &token_client, &token, true).await?, HandshakeKind::Resumed);
    let identity = ServerIdentity::load_accounts(
        &TlsFiles {
            cert_file: dir.join("gateway.pem"),
            key_file: dir.join("gateway.key"),
            ca_file: dir.join("ca.pem"),
            mode: Some("file".into()),
            use_system_ca: false,
        },
        None,
        true,
        Protocol::Tcp,
    )?;
    let rotated = mixed.with_identity(identity)?;
    assert_ne!(old.fingerprint(), rotated.current().fingerprint());
    assert!(Arc::ptr_eq(
        mixed.grant(&id).unwrap(),
        rotated.grant(&id).unwrap()
    ));
    assert!(matches!(
        authenticate(&rotated, &token).await?,
        Identity::Account {
            account: AccountId::Global,
            ..
        }
    ));
    for server in [&strict, &mixed, &rotated] {
        assert!(
            matches!(authenticate(server, &cert("office", "office")?).await?,
            Identity::Account { account, .. } if account == id)
        );
        assert!(authenticate(server, &cert("office", "admin")?)
            .await
            .is_err());
        assert!(authenticate(server, &cert("other", "office")?)
            .await
            .is_err());
    }
    // A reconnect reuses the exact startup roots unless explicitly opted
    // into strict, complete CA bundle reloads.
    let mut pinned = cert("office", "office")?;
    let captured = Client::roots(&pinned)?;
    fs::write(
        dir.join("ca.pem"),
        format!("{}-----BEGIN CERTIFICATE-----\n", ca.pem()),
    )?;
    pinned.reload_ca_on_reconnect = true;
    assert!(Client::roots(&pinned).is_err());
    pinned.reload_ca_on_reconnect = false;
    fs::remove_file(dir.join("ca.pem"))?;
    let reconnect = Client::new(&pinned, captured)?;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let ((_, identity), _) = tokio::try_join!(
        strict.accept(server_io),
        reconnect.connect(client_io, &pinned)
    )?;
    assert!(matches!(identity, Identity::Account { account, .. } if account == id));
    assert!(Client::new(&pinned, None).is_err());
    Ok(())
}
