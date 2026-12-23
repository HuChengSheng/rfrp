//! A pull-only collector. Business counters live in the gateway, never in the exporter.
use crate::admin::{Activity, ProxyType, State};
use prometheus_client::{
    collector::Collector,
    encoding::{prometheus_text, DescriptorEncoder, EncodeMetric},
    metrics::{counter::ConstCounter, gauge::ConstGauge, MetricType},
    registry::Registry,
};
use rfrp_native::metrics;
use std::fmt;

struct NativeCollector(State);

impl fmt::Debug for NativeCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NativeCollector")
    }
}

impl Collector for NativeCollector {
    fn encode(&self, mut encoder: DescriptorEncoder<'_>) -> fmt::Result {
        let (stats, pending) = {
            let registry = self.0.inner.lock().unwrap();
            let pending: u64 = registry.sessions.values().map(|session| match &session.activity {
                Activity::Pool(pool, _) => pool.work_waits()[0],
                _ => 0,
            }).sum();
            (registry.stats(true), pending)
        };

        for (name, help, value) in [
            ("rfrp_native_uptime_seconds", "Seconds since gateway startup.", self.0.started.elapsed().as_secs()),
            ("rfrp_native_sessions", "Active gateway client sessions.", stats.sessions as u64),
            ("rfrp_native_pending_work_requests", "On-demand work requests awaiting a connection.", pending),
        ] {
            ConstGauge::new(value as i64).encode(
                encoder.encode_descriptor(name, help, None, MetricType::Gauge)?,
            )?;
        }
        for (name, help, mappings) in [
            ("rfrp_native_mappings", "Active gateway mappings by service type.", true),
            ("rfrp_native_connections", "Active connections and associations excluding idle HTTP streams.", false),
        ] {
            let mut family = encoder.encode_descriptor(name, help, None, MetricType::Gauge)?;
            for ty in ProxyType::ALL.into_iter().filter(|ty| ty.is_native()) {
                let counts = stats.by_type[ty as usize];
                let value = if mappings { counts.proxies } else { counts.connections };
                ConstGauge::new(value as i64)
                    .encode(family.encode_family(&[("type", ty.as_str())])?)?;
            }
        }
        let bytes = stats.traffic.native;
        // The Prometheus text encoder supplies the counter's _total suffix.
        for (name, help, sent, received) in [
            ("rfrp_native_payload_bytes", "Application bytes on native transfers, including live flows.", bytes.sent_plain, bytes.received_plain),
            ("rfrp_native_framed_bytes", "Native frame bytes including headers and live flows.", bytes.sent_framed, bytes.received_framed),
        ] {
            let mut family = encoder.encode_descriptor(name, help, None, MetricType::Counter)?;
            for (direction, value) in [("to_client", sent), ("from_client", received)] {
                ConstCounter::new(value)
                    .encode(family.encode_family(&[("direction", direction)])?)?;
            }
        }
        Ok(())
    }
}

impl State {
    pub(crate) async fn serve_native_metrics(
        &self, listener: Option<metrics::Listener>,
    ) -> anyhow::Result<()> {
        let Some(listener) = listener else { return std::future::pending().await };
        let mut registry = Registry::default();
        registry.register_collector(Box::new(NativeCollector(self.clone())));
        let state = self.clone();
        metrics::serve_fallible(Some(listener), move || {
            let earliest = super::earliest_expiry(&state.inner.lock().unwrap());
            let mut out = state.process_and_tls(earliest);
            prometheus_text::encode(&mut out, &registry)?;
            Ok(out)
        }).await
    }
}
