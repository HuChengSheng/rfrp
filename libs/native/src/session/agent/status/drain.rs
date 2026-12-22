//! A one-way transition owned by the running client, independent of the
//! lifetime of any IPC request or SDK waiter.
use super::AgentStatus;
use anyhow::{ensure, Context, Result};
use tokio::sync::{watch, OwnedSemaphorePermit};
use tokio_util::task::TaskTracker;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Requested,
    Accepted,
    Done,
    Unconfirmed,
    Interrupted,
}

impl Phase {
    fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Unconfirmed | Self::Interrupted)
    }
}

pub(super) struct Drain {
    state: watch::Sender<Phase>,
    streams: TaskTracker,
}

impl Default for Drain {
    fn default() -> Self {
        Self {
            state: watch::channel(Phase::Running).0,
            streams: TaskTracker::new(),
        }
    }
}

impl AgentStatus {
    /// Stop new admissions. Concurrent callers share the gateway acknowledgement.
    /// Dropping a waiter or timing out does not reactivate a client.
    pub async fn drain(&self) -> Result<()> {
        self.0.drain.state.send_if_modified(|phase| {
            if *phase != Phase::Running {
                return false;
            }
            *phase = Phase::Requested;
            true
        });
        let phase = self
            .wait_for(|p| p == Phase::Accepted || p.finished())
            .await;
        ensure!(
            phase != Phase::Unconfirmed,
            "gateway disconnected before confirming drain"
        );
        Ok(())
    }

    /// Wait for the gateway and both local ends, including private visitors.
    /// This may be started before drain is requested.
    pub async fn drained(&self) -> Result<()> {
        let phase = self.wait_for(Phase::finished).await;
        ensure!(
            phase == Phase::Done,
            "gateway disconnected before drain completed"
        );
        Ok(())
    }

    pub fn is_draining(&self) -> bool {
        *self.0.drain.state.borrow() != Phase::Running
    }

    pub fn drain_failed(&self) -> bool {
        matches!(
            *self.0.drain.state.borrow(),
            Phase::Unconfirmed | Phase::Interrupted
        )
    }

    pub(super) fn drain_phase(&self) -> Option<&'static str> {
        match *self.0.drain.state.borrow() {
            Phase::Running => None,
            Phase::Requested | Phase::Accepted => Some("draining"),
            Phase::Done => Some("drained"),
            Phase::Unconfirmed | Phase::Interrupted => Some("drain_failed"),
        }
    }

    async fn wait_for(&self, predicate: fn(Phase) -> bool) -> Phase {
        let mut receiver = self.0.drain.state.subscribe();
        let phase = receiver
            .wait_for(|p| predicate(*p))
            .await
            .expect("sender is held by self");
        *phase
    }

    pub(in crate::session::agent) async fn requested(&self) {
        self.wait_for(|p| p != Phase::Running).await;
    }

    pub(in crate::session::agent) async fn stop_if_offline(&self) {
        self.requested().await;
        if self.0.state.lock().unwrap().live.is_some() {
            std::future::pending::<()>().await;
        }
    }

    pub(in crate::session::agent) fn streams(&self) -> &TaskTracker {
        &self.0.drain.streams
    }

    pub(in crate::session::agent) fn acknowledge_drain(&self) {
        self.0.drain.state.send_replace(Phase::Accepted);
    }

    pub(in crate::session::agent) fn finish_drain(&self, success: bool) {
        {
            let mut state = self.0.state.lock().unwrap();
            state.live = None;
            state.vnet = None;
            state.agent = std::sync::Weak::new();
        }
        self.0.watchers.lock().unwrap().clear();
        self.0.drain.state.send_modify(|phase| {
            *phase = if success {
                Phase::Done
            } else if *phase == Phase::Accepted {
                Phase::Interrupted
            } else {
                Phase::Unconfirmed
            };
        });
    }

    pub(in crate::session::agent) fn write_permit(&self) -> Result<OwnedSemaphorePermit> {
        let permit = self
            .0
            .writer
            .clone()
            .try_acquire_owned()
            .context("target reload busy")?;
        ensure!(
            !self.is_draining(),
            "client is draining. Reload and Store writes are disabled"
        );
        Ok(permit)
    }

    // Existing updates carry this permit through the final Store rename and
    // service acknowledgement. New writes cannot pass write_permit().
    pub(in crate::session::agent) async fn wait_for_writer(&self) {
        let _permit = self
            .0
            .writer
            .acquire()
            .await
            .expect("client writer stays open");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ClientConfig, ServerConfig},
        session::{
            channel::{GatewayChannel, Wire},
            connect_observed, recv, send, Message, VERSION,
        },
    };
    use std::{path::Path, time::Duration};
    use tokio::{net::TcpListener, time::timeout};

    async fn session() -> Result<(AgentStatus, Wire, tokio::task::JoinHandle<Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let key = crate::token::generate()?;
        let auth = format!("[auth]\ntoken='{}'", key.as_str());
        let gateway = ServerConfig::parse(Path::new("server.toml"), &auth)?;
        let channel = GatewayChannel::new(&gateway)?.0;
        let config = format!(
            "server='{}'\n[transport]\npool_count=0\n{auth}",
            listener.local_addr()?
        );
        let client = ClientConfig::parse(Path::new("client.toml"), &config)?;
        let (status, task) = connect_observed(client);
        let task = tokio::spawn(task);
        let (socket, _) = listener.accept().await?;
        let (mut wire, _) = channel
            .accept(socket, &gateway.transport, &Default::default())
            .await?;
        assert!(matches!(recv(&mut wire).await?, Message::Login { .. }));
        send(
            &mut wire,
            &Message::Ready {
                work_format: crate::session::WORK_FORMAT,
                pool_limit: 4,
                version: VERSION,
                multiplex: false,
                run: "drain-test".into(),
                assigned: vec![],
                active_ports: None,
                backend_reports: false,
                dynamic_services: false,
                pool_count: None,
                pool_limit_revision: None,
            },
        )
        .await?;
        while status.snapshot()["phase"] != "online" {
            tokio::task::yield_now().await;
        }
        Ok((status, wire, task))
    }

    #[tokio::test]
    async fn drain_waits_for_inflight_commit_gateway_and_local_streams() -> Result<()> {
        timeout(Duration::from_secs(5), async {
            let (status, mut wire, task) = session().await?;
            let stream = status.streams().token();
            let commit = status.write_permit()?;
            let waiter = tokio::spawn({
                let s = status.clone();
                async move { s.drained().await }
            });
            // Cancelling a caller does not cancel its drain request.
            assert!(timeout(Duration::from_millis(10), status.drain())
                .await
                .is_err());
            assert!(timeout(Duration::from_millis(10), recv(&mut wire))
                .await
                .is_err());
            drop(commit);
            assert!(matches!(recv(&mut wire).await?, Message::Drain {}));
            assert!(status.write_permit().is_err());
            send(&mut wire, &Message::Draining {}).await?;
            status.drain().await?;
            assert!(!waiter.is_finished());
            send(&mut wire, &Message::Drained {}).await?;
            send(&mut wire, &Message::Ping {}).await?;
            assert!(matches!(recv(&mut wire).await?, Message::Pong {}));
            assert_eq!(status.snapshot()["phase"], "draining");
            assert_eq!(status.snapshot()["drain_streams"], 1);
            assert!(!waiter.is_finished());
            drop(stream);
            waiter.await??;
            assert_eq!(status.snapshot()["phase"], "drained");
            assert!(!task.is_finished() && !status.drain_failed());
            assert!(status.write_permit().is_err());
            status.drain().await?;
            task.abort();
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[tokio::test]
    async fn disconnect_during_drain_never_reconnects_or_reports_completion() -> Result<()> {
        timeout(Duration::from_secs(5), async {
            for ack in [false, true] {
                let (status, mut wire, task) = session().await?;
                let request = tokio::spawn({
                    let s = status.clone();
                    async move { s.drain().await }
                });
                assert!(matches!(recv(&mut wire).await?, Message::Drain {}));
                if ack {
                    send(&mut wire, &Message::Draining {}).await?;
                }
                drop(wire);
                assert_eq!(request.await?.is_ok(), ack);
                assert!(status.drained().await.is_err());
                assert!(status.drain_failed());
                assert_eq!(status.snapshot()["phase"], "drain_failed");
                assert!(!task.is_finished());
                assert_eq!(status.snapshot()["attempts"], 1);
                task.abort();
            }
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[tokio::test]
    async fn drain_interrupts_login_without_waiting_for_network_timeout() -> Result<()> {
        timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let config = format!(
                "server='{}'\n[auth]\ntoken='{}'",
                listener.local_addr()?,
                crate::token::generate()?.as_str()
            );
            let client = ClientConfig::parse(Path::new("client.toml"), &config)?;
            let (status, task) = connect_observed(client);
            let task = tokio::spawn(task);
            let _socket = listener.accept().await?;
            status.drain().await?;
            status.drained().await?;
            assert!(status.is_draining() && !status.drain_failed() && !task.is_finished());
            assert_eq!(status.snapshot()["phase"], "drained");
            task.abort();
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
