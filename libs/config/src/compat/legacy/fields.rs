use super::{span, Role, Section};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
enum Kind { Text, Number, PositiveOrDefault, Bool, List }
use Kind::*;
type Field = (&'static str, Kind);

fn boolean(raw: &str) -> Result<bool> {
    match raw {
        "1" | "t" | "T" | "true" | "TRUE" | "True" | "yes" | "YES" | "Yes" | "y" | "on" | "ON" | "On" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" | "no" | "NO" | "No" | "n" | "off" | "OFF" | "Off" => Ok(false),
        _ => bail!("invalid INI boolean"),
    }
}

fn set(out: &mut Value, (path, kind): Field, raw: &str) -> Result<()> {
    if raw.is_empty() { return Ok(()); }
    let value = match kind {
        Text => Value::from(raw),
        Number => Value::from(crate::compat::go_integer(raw)?),
        // The INI XTCP visitor treats nonpositive retry and fallback
        // values as unset. Let the normal visitor defaults supply them.
        PositiveOrDefault => {
            let number = crate::compat::go_integer(raw)?;
            if number <= 0 { return Ok(()); }
            Value::from(number)
        }
        Bool => Value::from(boolean(raw)?),
        List => Value::from(super::values::list(raw)),
    };
    let mut slot = out;
    for part in path.split('.') { slot = &mut slot[part]; }
    *slot = value;
    Ok(())
}

pub(super) fn server_plugin(name: &str, section: &Section) -> Result<Value> {
    let mut out = json!({"name": name});
    for field in [("addr", Text), ("path", Text), ("ops", List), ("tlsVerify", Bool)] {
        if let Some(raw) = section.get(field.0) {
            set(&mut out, field, raw)?;
        }
    }
    Ok(out)
}

fn common_field(role: Role, key: &str) -> Option<Field> {
    use Role::{Client, Server};
    Some(match (role, key) {
        (_, "log_file") => ("log.to", Text),
        (_, "log_level") => ("log.level", Text),
        (_, "log_max_days") => ("log.maxDays", Number),
        (_, "disable_log_color") => ("log.disablePrintColor", Bool),
        (_, "authentication_method") => ("auth.method", Text),
        (_, "token") => ("auth.token", Text),
        (_, "assets_dir") => ("webServer.assetsDir", Text),
        (_, "oidc_audience") => ("auth.oidc.audience", Text),
        (_, "tls_cert_file") => ("transport.tls.certFile", Text),
        (_, "tls_key_file") => ("transport.tls.keyFile", Text),
        (_, "tls_trusted_ca_file") => ("transport.tls.trustedCaFile", Text),
        (_, "tcp_mux") => ("transport.tcpMux", Bool),
        (_, "tcp_mux_keepalive_interval") => ("transport.tcpMuxKeepaliveInterval", Number),
        (_, "heartbeat_timeout") => ("transport.heartbeatTimeout", Number),
        (_, "quic_keepalive_period") => ("transport.quic.keepalivePeriod", Number),
        (_, "quic_max_idle_timeout") => ("transport.quic.maxIdleTimeout", Number),
        (_, "quic_max_incoming_streams") => ("transport.quic.maxIncomingStreams", Number),
        (_, "udp_packet_size") => ("udpPacketSize", Number),
        (Server, "bind_addr") => ("bindAddr", Text),
        (Server, "bind_port") => ("bindPort", Number),
        (Server, "dashboard_addr") => ("webServer.addr", Text),
        (Server, "dashboard_port") => ("webServer.port", Number),
        (Server, "enable_prometheus") => ("enablePrometheus", Bool),
        (Server, "dashboard_user") => ("webServer.user", Text),
        (Server, "dashboard_pwd") => ("webServer.password", Text),
        (Server, "kcp_bind_port") => ("kcpBindPort", Number),
        (Server, "quic_bind_port") => ("quicBindPort", Number),
        (Server, "proxy_bind_addr") => ("proxyBindAddr", Text),
        (Server, "vhost_http_port") => ("vhostHTTPPort", Number),
        (Server, "vhost_https_port") => ("vhostHTTPSPort", Number),
        (Server, "vhost_http_timeout") => ("vhostHTTPTimeout", Number),
        (Server, "tcpmux_httpconnect_port") => ("tcpmuxHTTPConnectPort", Number),
        (Server, "tcpmux_passthrough") => ("tcpmuxPassthrough", Bool),
        (Server, "subdomain_host") => ("subDomainHost", Text),
        (Server, "custom_404_page") => ("custom404Page", Text),
        (Server, "detailed_errors_to_client") => ("detailedErrorsToClient", Bool),
        (Server, "user_conn_timeout") => ("userConnTimeout", Number),
        (Server, "max_ports_per_client") => ("maxPortsPerClient", Number),
        (Server, "rfrp_max_proxies") => ("rfrpMaxProxies", Number),
        (Server, "rfrp_gateway_ca_file") => ("rfrpGatewayCAFile", Text),
        (Server, "rfrp_max_proxies_per_client") => ("rfrpMaxProxiesPerClient", Number),
        (Server, "rfrp_max_udp_sources_per_proxy") => ("rfrpMaxUdpSourcesPerProxy", Number),
        (Server, "rfrp_max_udp_sources_per_client") => ("rfrpMaxUdpSourcesPerClient", Number),
        (Server, "nat_hole_analysis_data_reserve_hours") => ("natholeAnalysisDataReserveHours", Number),
        (Server, "max_pool_count") => ("transport.maxPoolCount", Number),
        (Server, "tcp_keepalive") => ("transport.tcpKeepalive", Number),
        (Server, "tls_only") => ("transport.tls.force", Bool),
        (Server, "oidc_issuer") => ("auth.oidc.issuer", Text),
        (Server, "oidc_skip_expiry_check") => ("auth.oidc.skipExpiryCheck", Bool),
        (Server, "oidc_skip_issuer_check") => ("auth.oidc.skipIssuerCheck", Bool),
        (Client, "server_addr") => ("serverAddr", Text),
        (Client, "admin_addr") => ("webServer.addr", Text),
        (Client, "admin_port") => ("webServer.port", Number),
        (Client, "admin_user") => ("webServer.user", Text),
        (Client, "admin_pwd") => ("webServer.password", Text),
        (Client, "server_port") => ("serverPort", Number),
        (Client, "user") => ("user", Text),
        (Client, "nat_hole_stun_server") => ("natHoleStunServer", Text),
        (Client, "rfrp_stun_secondary") => ("rfrpStunSecondary", Text),
        (Client, "rfrp_stun_retry") => ("rfrpStunRetry", Bool),
        (Client, "rfrp_max_sudp_sources_per_client") => ("rfrpMaxSudpSourcesPerClient", Number),
        (Client, "login_fail_exit") => ("loginFailExit", Bool),
        (Client, "dial_server_timeout") => ("transport.dialServerTimeout", Number),
        (Client, "http_proxy") => ("transport.proxyURL", Text),
        (Client, "dns_server") => ("dnsServer", Text),
        (Client, "dial_server_keepalive") => ("transport.dialServerKeepalive", Number),
        (Client, "connect_server_local_ip") => ("transport.connectServerLocalIP", Text),
        (Client, "protocol") => ("transport.protocol", Text),
        (Client, "pool_count") => ("transport.poolCount", Number),
        (Client, "heartbeat_interval") => ("transport.heartbeatInterval", Number),
        (Client, "tls_enable") => ("transport.tls.enable", Bool),
        (Client, "tls_server_name") => ("transport.tls.serverName", Text),
        (Client, "disable_custom_tls_first_byte") => ("transport.tls.disableCustomTLSFirstByte", Bool),
        (Client, "oidc_client_id") => ("auth.oidc.clientID", Text),
        (Client, "oidc_client_secret") => ("auth.oidc.clientSecret", Text),
        (Client, "oidc_scope") => ("auth.oidc.scope", Text),
        (Client, "oidc_token_endpoint_url") => ("auth.oidc.tokenEndpointURL", Text),
        _ => return None,
    })
}

// Keep rejecting operational settings for features that have not been ported,
// even if another option also references one as an interpolation variable.
fn reserved_common(key: &str) -> bool {
    matches!(key, "dashboard_addr" | "dashboard_port" | "dashboard_user" | "dashboard_pwd"
        | "dashboard_tls_cert_file" | "dashboard_tls_key_file" | "dashboard_tls_mode"
        | "admin_addr" | "admin_port" | "admin_user" | "admin_pwd"
        | "log_file" | "log_way" | "log_level" | "log_max_days" | "disable_log_color"
        | "dns_server" | "http_proxy" | "pprof_enable"
        | "enable_prometheus" | "nat_hole_analysis_data_reserve_hours")
}

pub(super) fn common_key(role: Role, key: &str) -> bool {
    common_field(role, key).is_some() || reserved_common(key)
        || matches!(key, "authenticate_heartbeats" | "authenticate_new_work_conns")
        || (role == Role::Server && key == "allow_ports")
        || (role == Role::Client && (matches!(key, "start" | "includes")
            || key.starts_with("meta_") || key.starts_with("oidc_additional_")))
}

pub(super) fn common(section: &Section, role: Role) -> Result<Value> {
    let mut out = json!({});
    let mut scopes = Vec::new();
    for (key, raw) in section {
        match key.as_str() {
            "log_way" => continue,
            "pprof_enable" => {
                if !raw.is_empty() && boolean(raw)? {
                    bail!("legacy pprof_enable=true requires migration to metricsServer.pprofEnable on a separate metrics listener");
                }
            }
            "rfrp_max_proxies" | "rfrp_max_proxies_per_client" |
            "rfrp_max_udp_sources_per_proxy" | "rfrp_max_udp_sources_per_client" |
            "rfrp_max_sudp_sources_per_client" if raw.is_empty() =>
                bail!("empty legacy proxy limit"),
            "dashboard_tls_cert_file" | "dashboard_tls_key_file" if role == Role::Server => continue,
            "dashboard_tls_mode" if role == Role::Server => {
                if !raw.is_empty() && boolean(raw)? {
                    out["webServer"]["tls"] = json!({
                        "certFile": section.get("dashboard_tls_cert_file").cloned().unwrap_or_default(),
                        "keyFile": section.get("dashboard_tls_key_file").cloned().unwrap_or_default(),
                    });
                }
            }
            "start" | "includes" if role == Role::Client => continue,
            "authenticate_heartbeats" | "authenticate_new_work_conns" => {
                if !raw.is_empty() && boolean(raw)? {
                    scopes.push(if key == "authenticate_heartbeats" { "HeartBeats" } else { "NewWorkConns" });
                }
            }
            "allow_ports" if role == Role::Server && !raw.is_empty() => {
                let mut ranges = Vec::new();
                for item in raw.split(',') {
                    let (a, b) = span(item)?;
                    ranges.push(if a == b { json!({"single":a}) } else { json!({"start":a, "end":b}) });
                }
                out["allowPorts"] = Value::Array(ranges);
            }
            "allow_ports" if role == Role::Server => {}
            k if k.starts_with("meta_") && role == Role::Client => out["metadatas"][&k[5..]] = raw.as_str().into(),
            k if k.starts_with("oidc_additional_") && role == Role::Client => {
                out["auth"]["oidc"]["additionalEndpointParams"][&k["oidc_additional_".len()..]] = raw.as_str().into();
            }
            _ => {
                let field = common_field(role, key);
                let field = field.with_context(|| format!("unsupported legacy common field {key}"))?;
                set(&mut out, field, raw).with_context(|| format!("invalid legacy field {key}"))?;
            }
        }
    }
    if !scopes.is_empty() { out["auth"]["additionalScopes"] = scopes.into(); }
    for (field, default) in [("bindPort", 7000), ("serverPort", 7000), ("udpPacketSize", 1500)] {
        if out[field].as_i64() == Some(0) { out[field] = default.into(); }
    }
    Ok(out)
}

fn route_field(visitor: bool, key: &str) -> Option<Field> {
    Some(match (visitor, key) {
            (_, "type") => ("type", Text),
            (_, "sk") => ("secretKey", Text),
            (_, "use_encryption") => ("transport.useEncryption", Bool),
            (_, "use_compression") => ("transport.useCompression", Bool),
            (true, "server_user") => ("serverUser", Text),
            (true, "server_name") => ("serverName", Text),
            (true, "bind_addr") => ("bindAddr", Text),
            (true, "bind_port") => ("bindPort", Number),
            (true, "rfrp_max_sources") => ("rfrpMaxSources", Number),
            (true, "protocol") => ("protocol", Text),
            (true, "keep_tunnel_open") => ("keepTunnelOpen", Bool),
            (true, "max_retries_an_hour") => ("maxRetriesAnHour", PositiveOrDefault),
            (true, "min_retry_interval") => ("minRetryInterval", PositiveOrDefault),
            (true, "fallback_to") => ("fallbackTo", Text),
            (true, "fallback_timeout_ms") => ("fallbackTimeoutMs", PositiveOrDefault),
            (true, "rfrp_fast_fallback") => ("rfrpFastFallback", Bool),
            (true, "rfrp_adaptive_fallback") => ("rfrpAdaptiveFallback", Bool),
            (true, "rfrp_server_first") => ("rfrpServerFirst", Bool),
            (true, "rfrp_relay_only") => ("rfrpRelayOnly", Bool),
            (_, "rfrp_peer_timeout") => ("rfrpPeerTimeout", Number),
            (_, "rfrp_peer_endpoint") => ("natTraversal.rfrpPeerEndpoint", Text),
            (_, "rfrp_learn_peer_port") => ("natTraversal.rfrpLearnPeerPort", Bool),
            (_, "rfrp_peer_challenge") => ("natTraversal.rfrpPeerChallenge", Bool),
            (_, "rfrp_multi_listen") => ("natTraversal.rfrpMultiListen", Bool),
            (_, "rfrp_stun_third") => ("natTraversal.rfrpStunThird", Text),
            (false, "local_ip") => ("localIP", Text),
            (false, "local_port") => ("localPort", Number),
            (false, "remote_port") => ("remotePort", Number),
            (false, "allow_users") => ("allowUsers", List),
            (false, "bandwidth_limit") => ("transport.bandwidthLimit", Text),
            (false, "bandwidth_limit_mode") => ("transport.bandwidthLimitMode", Text),
            (false, "proxy_protocol_version") => ("transport.proxyProtocolVersion", Text),
            (false, "group") => ("loadBalancer.group", Text),
            (false, "group_key") => ("loadBalancer.groupKey", Text),
            (false, "health_check_type") => ("healthCheck.type", Text),
            (false, "health_check_url") => ("healthCheck.path", Text),
            (false, "health_check_timeout_s") => ("healthCheck.timeoutSeconds", Number),
            (false, "health_check_interval_s") => ("healthCheck.intervalSeconds", Number),
            (false, "health_check_max_failed") => ("healthCheck.maxFailed", Number),
            (false, "custom_domains") => ("customDomains", List),
            (false, "subdomain") => ("subdomain", Text),
            (false, "locations") => ("locations", List),
            (false, "http_user") => ("httpUser", Text),
            (false, "http_pwd") => ("httpPassword", Text),
            (false, "route_by_http_user") => ("routeByHTTPUser", Text),
            (false, "host_header_rewrite") => ("hostHeaderRewrite", Text),
            (false, "multiplexer") => ("multiplexer", Text),
            (false, "plugin") => ("plugin.type", Text),
            _ => return None,
    })
}

pub(super) fn route_key(visitor: bool, key: &str) -> bool {
    // Preserve the extension namespace for validation even if the key
    // is misspelled or belongs to the other role. Unrelated INI variables
    // can still be used for interpolation.
    key.starts_with("rfrp_") || route_field(visitor, key).is_some()
        || (!visitor && ["meta_", "header_", "plugin_"].iter().any(|p| key.starts_with(p)))
}

// Plugin parameters are local, raw INI map entries. Keep the accepted keys
// next to their destination fields. In particular never discard a misspelled
// certificate, authentication or header setting during conversion.
fn plugin_parameter(out: &mut Value, plugin: &str, key: &str, raw: &str) -> Result<()> {
    let field = match (plugin, key) {
        ("static_file", "plugin_local_path") => "localPath",
        ("static_file", "plugin_strip_prefix") => "stripPrefix",
        ("static_file" | "http_proxy", "plugin_http_user") => "httpUser",
        ("static_file" | "http_proxy", "plugin_http_passwd") => "httpPassword",
        ("socks5", "plugin_user") => "username",
        ("socks5", "plugin_passwd") => "password",
        ("unix_domain_socket", "plugin_unix_path") => "unixPath",
        ("https2http" | "https2https" | "tls2raw", "plugin_crt_path") => "crtPath",
        ("https2http" | "https2https" | "tls2raw", "plugin_key_path") => "keyPath",
        ("http2http" | "http2https" | "https2http" | "https2https" | "tls2raw", "plugin_local_addr") => "localAddr",
        ("http2http" | "http2https" | "https2http" | "https2https", "plugin_host_header_rewrite") => "hostHeaderRewrite",
        ("http2http" | "http2https" | "https2http" | "https2https", name) => {
            let header = name.strip_prefix("plugin_header_").filter(|s| !s.is_empty())
                .context("unsupported legacy HTTP bridge option or empty header name")?;
            out["requestHeaders"]["set"][header] = raw.into();
            return Ok(());
        }
        _ => bail!("unsupported legacy plugin option"),
    };
    out[field] = raw.into();
    Ok(())
}

pub(super) fn route(section: &Section, visitor: bool) -> Result<Value> {
    let mut out = json!({});
    let plugin = section.get("plugin").map_or("", String::as_str);
    let xtcp = section.get("type").is_some_and(|kind| kind == "xtcp");
    for (key, raw) in section {
        if let Some(field) = route_field(visitor, key) {
            if key.starts_with("rfrp_") {
                if raw.is_empty() { bail!("empty legacy route extension {key}"); }
                if key != "rfrp_max_sources" && !xtcp { bail!("legacy {key} requires an XTCP section"); }
            }
            if matches!(field.1, PositiveOrDefault) && !xtcp {
                bail!("legacy {key} requires an XTCP visitor");
            }
            set(&mut out, field, raw).with_context(|| format!("invalid legacy field {key}"))?;
        } else if key.starts_with("rfrp_") {
            bail!("unsupported legacy route extension or wrong role");
        } else if !visitor && key.starts_with("plugin_") {
            plugin_parameter(&mut out["plugin"], plugin, key, raw)?;
        } else if let Some(k) = key.strip_prefix("meta_") {
            out["metadatas"][k] = raw.as_str().into();
        } else if let Some(k) = key.strip_prefix("header_") {
            out["requestHeaders"]["set"][k] = raw.as_str().into();
        } else {
            bail!("unsupported legacy route parameter");
        }
    }
    Ok(out)
}
