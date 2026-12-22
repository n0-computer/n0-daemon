//! Runs the daemon's main function as a service.

use std::{env, time::Duration};

#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use tracing::{info, warn};

use crate::{Daemon, Dirs, Paths, Scope, daemon::SCOPE_ENV, platform, record::Record};

/// How often a running daemon checks whether its log file needs rotating.
const LOG_CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// The context a daemon's main function runs in.
#[derive(Debug, Clone)]
pub struct DaemonCtx {
    shutdown: CancellationToken,
    scope: Option<Scope>,
    paths: Option<Paths>,
}

impl DaemonCtx {
    /// Returns the context of `daemon` in this process.
    pub(crate) fn new(daemon: &Daemon, shutdown: CancellationToken) -> Self {
        let scope = current_scope(daemon);
        Self {
            shutdown,
            scope,
            paths: scope.and_then(|scope| daemon.paths(scope).ok()),
        }
    }

    /// Returns the token that is cancelled when the daemon should stop.
    #[must_use]
    pub fn shutdown(&self) -> &CancellationToken {
        &self.shutdown
    }

    /// Returns the scope the daemon is installed in, or `None` when it runs outside one.
    #[must_use]
    pub fn scope(&self) -> Option<Scope> {
        self.scope
    }

    /// Returns the installed daemon's directories, or `None` when it runs outside a scope.
    #[must_use]
    pub fn dirs(&self) -> Option<&Dirs> {
        self.paths.as_ref().map(|paths| &paths.dirs)
    }

    /// Returns where the installed daemon's files are, or `None` when it runs outside a scope.
    pub(crate) fn paths(&self) -> Option<&Paths> {
        self.paths.as_ref()
    }
}

#[cfg(windows)]
pub(crate) use crate::windows::serve;

/// Runs `main` with the daemon's context.
#[cfg(not(windows))]
pub(crate) async fn serve<F, Fut, T, E>(daemon: &Daemon, main: F) -> Result<T, E>
where
    F: FnOnce(DaemonCtx) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>>,
    T: Send + 'static,
    E: From<crate::Error> + Send + 'static,
{
    let token = CancellationToken::new();
    let _signals = AbortOnDropHandle::new(tokio::spawn(cancel_on_signal(token.clone())));
    let ctx = DaemonCtx::new(daemon, token);
    create_data_dir(&ctx);
    write_start_record(daemon, &ctx);
    let _rotation = rotate_log_regularly(&ctx);
    main(ctx).await
}

/// Creates the installed daemon's data directory if it is missing.
#[cfg(not(windows))]
fn create_data_dir(ctx: &DaemonCtx) {
    let Some(paths) = ctx.paths() else {
        return;
    };
    if let Err(err) = crate::files::create_dir(&paths.dirs.data) {
        warn!(%err, "cannot create the data directory");
    }
}

/// Writes the start record of an installed daemon with [`Daemon::start_record`] set.
pub(crate) fn write_start_record(daemon: &Daemon, ctx: &DaemonCtx) {
    let Some(paths) = ctx.paths().filter(|_| daemon.start_record) else {
        return;
    };
    let Some(record) = Record::of_this_process(daemon) else {
        warn!("an argument holds a control character, so the start is not recorded");
        return;
    };
    if let Err(err) = record.write(daemon, paths) {
        warn!(%err, "cannot record the start");
    }
}

/// Rotates the daemon's log file when it grows large, until the returned handle is dropped.
pub(crate) fn rotate_log_regularly(ctx: &DaemonCtx) -> Option<AbortOnDropHandle<()>> {
    let log = ctx.paths()?.log_file.clone()?;
    let rotation = async move {
        let mut checks = tokio::time::interval(LOG_CHECK_INTERVAL);
        loop {
            checks.tick().await;
            let path = log.clone();
            let rotated = tokio::task::spawn_blocking(move || platform::rotate_log(&path)).await;
            if let Ok(Err(err)) = rotated {
                warn!(%err, "cannot rotate the log");
            }
        }
    };
    Some(AbortOnDropHandle::new(tokio::spawn(rotation)))
}

/// Cancels `token` on Ctrl-C, or on SIGTERM where there are signals.
pub(crate) async fn cancel_on_signal(token: CancellationToken) {
    #[cfg(unix)]
    {
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    () = ctrl_c() => {}
                }
            }
            Err(err) => {
                warn!(%err, "cannot listen for SIGTERM");
                ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    ctrl_c().await;
    info!("stopping");
    token.cancel();
}

/// Waits for Ctrl-C, or forever if the process cannot listen for it.
async fn ctrl_c() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        warn!(%err, "cannot listen for Ctrl-C");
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
    let paths = daemon.paths(Scope::User).ok()?;
    // An install in place registers its own binary.
    let registered = crate::windows_user::registered_binary(daemon);
    let is_user = crate::binary::is_same(&exe, &paths.binary)
        || registered.is_some_and(|binary| crate::binary::is_same(&exe, &binary));
    is_user.then_some(Scope::User)
}

/// Returns the scope the service definition set in the environment.
fn scope_from_env() -> Option<Scope> {
    env::var(SCOPE_ENV).ok().and_then(|value| {
        Scope::ALL
            .into_iter()
            .find(|scope| scope.to_string() == value)
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::Dirs;

    fn setup_ctx(dir: &Path) -> DaemonCtx {
        DaemonCtx {
            shutdown: CancellationToken::new(),
            scope: Some(Scope::User),
            paths: Some(Paths {
                binary: dir.join("hello"),
                definition: None,
                dirs: Dirs {
                    data: dir.to_path_buf(),
                    config: dir.to_path_buf(),
                    cache: None,
                },
                log_file: None,
            }),
        }
    }

    #[test]
    fn write_start_record_writes_only_for_a_daemon_that_keeps_one() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = setup_ctx(dir.path());
        let plain = Daemon::new("hello").version("1.0");
        let recording = plain.clone().start_record(true);
        let paths = ctx.paths().unwrap();

        write_start_record(&plain, &ctx);
        let before = Record::read(&recording, paths);
        write_start_record(&recording, &ctx);
        let after = Record::read(&recording, paths).unwrap();

        assert_eq!(before, None);
        assert_eq!(after.version.as_deref(), Some("1.0"));
        assert_eq!(after.args, env::args().skip(1).collect::<Vec<_>>());
    }
}
