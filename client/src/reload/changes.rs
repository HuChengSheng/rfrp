//! One serialization point for file reloads, Store operations and drain.
//! The owned lock can cross spawn_blocking without letting another writer
//! publish while a disconnected caller's disk operation is still in progress.
use super::{Config, ConfigOptions, DrainRequest, Routes, Sources};
use hyper::StatusCode;
use rfrp_management::{ConfigReload, ConfigSave, ConfigStatus};
use rfrp_native::metrics::{AsyncLock, LockStats};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{oneshot, watch, OwnedMutexGuard};

pub(super) struct State {
    pub sources: Option<Sources>,
    pub drain: Option<oneshot::Sender<DrainRequest>>,
}

pub(super) struct Changes {
    state: AsyncLock<State>,
    pub file: PathBuf,
    pub updates: watch::Sender<Arc<Routes>>,
    pub activity: Arc<std::sync::Mutex<FileActivity>>,
    options: ConfigOptions,
    log: rfrp_config::logging::Log,
    user: String,
    format: frp_wire::session::Format,
    report_backends: std::collections::HashSet<String>,
    sudp_limit: Option<usize>,
    datagram_limits: crate::udp::Limits,
    virtual_net: Option<ipnet::IpNet>,
}

pub(super) enum Rejection {
    Draining,
    Invalid,
    Restart,
    Loader,
}

impl Changes {
    pub fn new(config: &Config, file: PathBuf, options: ConfigOptions, sources: Option<Sources>,
               updates: watch::Sender<Arc<Routes>>, drain: oneshot::Sender<DrainRequest>,
               locks: Arc<LockStats>) -> Self {
        Self {
            state: AsyncLock::new(State { sources, drain: Some(drain) }, locks),
            file, options, updates, activity: Arc::default(), log: config.log.clone(),
            user: config.user.clone(), format: config.wire_format(),
            report_backends: config.rfrp_report_backends.clone(),
            sudp_limit: config.rfrp_max_sudp_sources_per_client,
            datagram_limits: config.rfrp_datagram_limits,
            virtual_net: config.virtual_net.address,
        }
    }

    pub async fn read(&self) -> OwnedMutexGuard<State> {
        self.state.lock().await
    }

    pub async fn write(&self) -> Result<OwnedMutexGuard<State>, Rejection> {
        let state = self.state.lock().await;
        if state.drain.is_none() { return Err(Rejection::Draining); }
        Ok(state)
    }

    pub async fn withdraw(&self) -> Result<(oneshot::Sender<DrainRequest>, u64), Rejection> {
        let mut state = self.write().await?;
        let owner = state.drain.take().ok_or(Rejection::Draining)?;
        let revision = crate::embedded::withdraw(&self.updates).map_err(|_| Rejection::Loader)?;
        Ok((owner, revision))
    }

    pub fn snapshot(&self, status: &crate::status::Status) -> rfrp_management::ConfigStatus {
        let activity = self.activity.lock().unwrap();
        // Store advances desired independently of file activity. Sample
        // applied first so it cannot be newer than the sampled target.
        let applied = status.revision();
        let desired = self.updates.borrow().revision;
        activity.snapshot(desired, applied)
    }

    fn accepts(&self, cfg: &Config, state: &State) -> bool {
        cfg.user == self.user && cfg.wire_format() == self.format &&
            cfg.rfrp_report_backends == self.report_backends &&
            cfg.rfrp_max_sudp_sources_per_client == self.sudp_limit &&
            cfg.rfrp_datagram_limits == self.datagram_limits &&
            cfg.sources.is_some() == state.sources.is_some() && cfg.virtual_net.address == self.virtual_net
    }

    pub async fn reload(&self, strict: bool, reload_dns: bool) -> Result<(), Rejection> {
        let state = self.write().await?;
        let path = self.file.clone();
        let mut options = self.options;
        options.strict = strict;
        let previous = self.updates.borrow().clone();
        let candidate = tokio::task::spawn_blocking(move || {
            let cfg = Config::load_from(&path, options, state.sources.as_ref(), &previous, reload_dns);
            (cfg, previous, state)
        }).await;
        let (candidate, previous, mut state) = candidate.map_err(|_| {
            self.activity.lock().unwrap().rejected();
            Rejection::Loader
        })?;
        let mut cfg = match candidate {
            Ok(cfg) if self.accepts(&cfg, &state) => cfg,
            other => {
                self.activity.lock().unwrap().rejected();
                return Err(if other.is_err() { Rejection::Invalid } else { Rejection::Restart });
            }
        };
        // No await from acceptance through source and revision publication.
        let mut routes = cfg.take_routes();
        let revision = previous.revision + 1;
        routes.revision = revision;
        routes.dns_revision = if previous.plugin_dns.same_server(&routes.plugin_dns) {
            previous.dns_revision
        } else { revision };
        state.sources = cfg.sources.take();
        {
            let mut activity = self.activity.lock().unwrap();
            self.updates.send_replace(Arc::new(routes));
            activity.accepted(revision);
        }
        self.log.info(format_args!("accepted route revision {revision} for {}", self.file.display()));
        Ok(())
    }
}

// Only process-local outcomes of the management API are retained. Never
// expose request bodies, configuration paths or loader diagnostics here.
#[derive(Clone, Copy, Default)]
pub(super) struct FileActivity {
    save: Option<StatusCode>,
    draining: bool,
    saves: u64,
    reloads: u64,
    reload: Option<Result<u64, ()>>,
    pending: bool,
}

impl FileActivity {
    pub fn saved(&mut self, code: StatusCode) {
        self.save = Some(code);
        self.draining = false;
        self.saves = self.saves.saturating_add(1);
        if code.is_success() { self.pending = true; }
    }

    pub fn draining(&mut self) {
        self.saved(StatusCode::CONFLICT);
        self.draining = true;
    }

    pub fn accepted(&mut self, revision: u64) {
        self.reloads = self.reloads.saturating_add(1);
        self.reload = Some(Ok(revision));
        self.pending = false;
    }

    pub fn rejected(&mut self) {
        self.reloads = self.reloads.saturating_add(1);
        self.reload = Some(Err(()));
    }

    fn snapshot(&self, desired_revision: u64, applied_revision: u64) -> ConfigStatus {
        let save = match self.save {
            Some(StatusCode::OK) => ConfigSave::Saved,
            Some(StatusCode::PRECONDITION_REQUIRED) => ConfigSave::MissingVersion,
            Some(StatusCode::PRECONDITION_FAILED) => ConfigSave::Stale,
            Some(StatusCode::CONFLICT) if self.draining => ConfigSave::Draining,
            Some(StatusCode::CONFLICT) => ConfigSave::Locked,
            Some(_) => ConfigSave::Failed,
            None => ConfigSave::None,
        };
        let reload = match self.reload {
            Some(Ok(_)) => ConfigReload::Accepted,
            Some(Err(())) => ConfigReload::Rejected,
            None => ConfigReload::None,
        };
        ConfigStatus {
            save, save_http_status: self.save.map(|s| s.as_u16()), save_attempts: self.saves,
            reload, reload_attempts: self.reloads, reload_revision: self.reload.and_then(Result::ok),
            pending_reload: self.pending, desired_revision, applied_revision,
        }
    }
}
