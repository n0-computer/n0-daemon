//! Running the daemon's main function as a service.

use std::{env, time::Duration};

use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{Daemon, Error, Layout, Scope, daemon::SCOPE_ENV, platform};

/// How often a running daemon checks whether its log file needs rotating.
const LOG_CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// The context a daemon's main function runs in.
#[derive(Debug, Clone)]
pub struct DaemonCtx {
    shutdown: CancellationToken,
    scope: Option<Scope>,
    layout: Option<Layout>,
}

impl DaemonCtx {
    /// Returns the context of `daemon` in this process.
    pub(crate) fn new(daemon: &Daemon, shutdown: CancellationToken) -> Self {
        let scope = current_scope(daemon);
        Self {
            shutdown,
            scope,
            layout: scope.and_then(|scope| daemon.layout(scope).ok()),
        }
    }

    /// Returns the token that is cancelled when the daemon should stop.
    pub fn shutdown(&self) -> &CancellationToken {
        &self.shutdown
    }

    /// Returns the scope the daemon is installed in, or `None` when it runs outside one.
    pub fn scope(&self) -> Option<Scope> {
        self.scope
    }

    /// Returns where the installed daemon's files are, or `None` when it runs outside a scope.
    pub fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }
}

/// Runs `main` with the daemon's context.
#[cfg(not(windows))]
pub(crate) async fn serve<F, Fut, T, E>(daemon: &Daemon, main: F) -> Result<T, E>
where
    F: FnOnce(DaemonCtx) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>>,
    T: Send + 'static,
    E: From<Error> + Send + 'static,
{
    daemon.validate()?;
    let token = CancellationToken::new();
    let _signals = AbortOnDropHandle::new(tokio::spawn(cancel_on_signal(token.clone())));
    let ctx = DaemonCtx::new(daemon, token);
    let _rotation = rotate_log_regularly(&ctx);
    main(ctx).await
}

/// Rotates the daemon's log file when it grows large, until the returned handle is dropped.
pub(crate) fn rotate_log_regularly(ctx: &DaemonCtx) -> Option<AbortOnDropHandle<()>> {
    let log = ctx.layout()?.log_file.clone()?;
    let rotation = async move {
        let mut checks = tokio::time::interval(LOG_CHECK_INTERVAL);
        loop {
            checks.tick().await;
            let path = log.clone();
            let rotated = tokio::task::spawn_blocking(move || platform::rotate_log(&path)).await;
            if let Ok(Err(err)) = rotated {
                tracing::warn!("{err}");
            }
        }
    };
    Some(AbortOnDropHandle::new(tokio::spawn(rotation)))
}

/// Runs `main` with the daemon's context.
#[cfg(windows)]
pub(crate) async fn serve<F, Fut, T, E>(daemon: &Daemon, main: F) -> Result<T, E>
where
    F: FnOnce(DaemonCtx) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>>,
    T: Send + 'static,
    E: From<Error> + Send + 'static,
{
    daemon.validate()?;
    crate::windows::serve(daemon, main).await
}

/// Cancels `token` on Ctrl-C, or on SIGTERM where there are signals.
pub(crate) async fn cancel_on_signal(token: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = ctrl_c() => {}
                }
            }
            Err(err) => {
                tracing::warn!("cannot listen for SIGTERM: {err}");
                ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    ctrl_c().await;
    tracing::info!("stopping");
    token.cancel();
}

/// Waits for Ctrl-C, or forever when it cannot be listened for.
async fn ctrl_c() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!("cannot listen for Ctrl-C: {err}");
        std::future::pending::<()>().await;
    }
}

/// Returns the scope this process was installed in, or `None` outside an installation.
///
/// The service definitions set an environment variable.
#[cfg(not(windows))]
pub(crate) fn current_scope(_daemon: &Daemon) -> Option<Scope> {
    scope_from_env()
}

/// Returns the scope this process was installed in, or `None` outside an installation.
///
/// A process Windows starts at sign-in has no environment variable for it, so
/// there the path of the binary decides.
#[cfg(windows)]
pub(crate) fn current_scope(daemon: &Daemon) -> Option<Scope> {
    if let Some(scope) = scope_from_env() {
        return Some(scope);
    }
    if crate::windows::is_dispatched() {
        return Some(Scope::System);
    }
    let exe = env::current_exe().ok()?;
    let layout = daemon.layout(Scope::User).ok()?;
    crate::binary::is_same(&exe, &layout.binary).then_some(Scope::User)
}

/// Returns the scope the service definition set in the environment.
fn scope_from_env() -> Option<Scope> {
    env::var(SCOPE_ENV)
        .ok()
        .and_then(|value| Scope::from_env_value(&value))
}
