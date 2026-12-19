//! Compare each reload with the live policies, not the original file.
//! All callers hold the same writer permit through validation and publication.
use super::*;
use crate::config::{reload, Field};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Grants,
    Pool,
    Private,
    Routes,
    Users,
}

impl Scope {
    fn mismatch(self, field: impl Into<String>) -> anyhow::Error {
        let (command, reason) = match self {
            Self::Users => (
                "users",
                "The account settings changed outside this reload scope",
            ),
            Self::Pool => ("pool", "The pool limit changed outside this reload scope"),
            Self::Grants => ("grants", "Device grants changed outside this reload scope"),
            Self::Routes => ("routes", "Shared routes changed outside this reload scope"),
            Self::Private => ("private", "Private rules changed outside this reload scope"),
        };
        anyhow::Error::new(reload::WrongScope { command, reason }).context(Field(field.into()))
    }
}

impl GrantReloader {
    pub(super) fn candidate(&self, scope: Scope) -> Result<ServerConfig> {
        let config = &self.config;
        let exec = config
            .auth
            .as_ref()
            .map(|auth| auth.exec)
            .unwrap_or_default();
        ServerConfig::load_gateway(&self.path, exec, |next| self.check_scope(scope, next))
            .map_err(reload::gateway_error)
    }

    fn check_scope(&self, scope: Scope, candidate: &mut ServerConfig) -> Result<()> {
        let config = &self.config;
        if let Some(field) = config.startup_change(candidate) {
            return Err(reload::restart(field));
        }
        if let (Some(old), Some(next)) = (&config.auth, &mut candidate.auth) {
            old.reuse_helper(next)?;
        }
        let (grants, pool) = {
            let inner = self.registry.0.lock().unwrap();
            (inner.policy.clone(), inner.pool_limit)
        };
        if scope != Scope::Pool && candidate.transport.pool_limit() != pool {
            return Err(Scope::Pool.mismatch("transport.pool_count"));
        }
        if scope != Scope::Users {
            if let (GatewayChannel::Accounts(server), Some(auth)) =
                (self.registry.channel().as_ref(), candidate.auth.as_ref())
            {
                if let Some(field) = server.changed_account_field(auth) {
                    return Err(Scope::Users.mismatch(field));
                }
            }
        }
        if scope != Scope::Grants {
            let supplied = Policy::new(std::mem::take(&mut candidate.grants), Some(&grants));
            if grants.by_name.len() != supplied.by_name.len()
                || grants.by_name.iter().any(|(name, g)| {
                    !supplied
                        .by_name
                        .get(name)
                        .is_some_and(|v| Arc::ptr_eq(v, g))
                })
            {
                return Err(Scope::Grants.mismatch("grants"));
            }
        }
        if let Some(field) = self.registry.ingress().reload_field(&candidate.routes)? {
            if scope != Scope::Routes {
                return Err(Scope::Routes.mismatch(field));
            }
        }
        if scope != Scope::Private {
            let (_, rules) = self.private.snapshot();
            if *rules != private::Rules::new(&candidate.private_services) {
                return Err(Scope::Private.mismatch("private_services"));
            }
        }
        Ok(())
    }

    pub fn private_summary(&self) -> (u64, usize) {
        self.private.summary()
    }

    pub fn route_summary(&self) -> (u64, usize) {
        self.registry.ingress().summary()
    }

    // Keep the permit across both preparation and commit. A timed-out blocking
    // reader retains its own copy until it exits and can never publish.
    pub(super) async fn prepare<T: Send + 'static>(
        &self,
        scope: Scope,
        preview: bool,
        expected: Option<&str>,
        build: impl FnOnce(&Self, ServerConfig) -> Result<T> + Send + 'static,
    ) -> Result<(Arc<OwnedSemaphorePermit>, T)> {
        ensure!(
            !preview || expected.is_none(),
            "preview does not accept a guard"
        );
        let permit = Arc::new(
            self.writer
                .clone()
                .try_acquire_owned()
                .context("another native reload is in progress")?,
        );
        let held = permit.clone();
        let reloader = self.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _held = held;
            let candidate = reloader.candidate(scope)?;
            build(&reloader, candidate)
        });
        let plan = timeout(Duration::from_secs(5), task)
            .await
            .context("gateway policy validation timed out, configuration unchanged")?
            .context("gateway policy validation task failed")??;
        Ok((permit, plan))
    }

    pub async fn reload_routes(&self, preview: bool, expected: Option<&str>) -> Result<Value> {
        let (_permit, plan) = self
            .prepare(Scope::Routes, preview, expected, |this, candidate| {
                this.registry
                    .ingress()
                    .plan(candidate.routes, &this.preview_key)
            })
            .await?;
        self.registry.ingress().apply(plan, preview, expected)
    }

    pub async fn reload_private(&self, preview: bool, expected: Option<&str>) -> Result<Value> {
        let (_permit, plan) = self
            .prepare(Scope::Private, preview, expected, |this, candidate| {
                let (revision, old) = this.private.snapshot();
                let next = private::Rules::new(&candidate.private_services);
                private::Plan::new(revision, &old, next, &this.preview_key)
            })
            .await?;
        self.private.apply(plan, preview, expected).await
    }
}
