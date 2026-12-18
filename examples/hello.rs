//! A daemon that logs a line every ten seconds, and can install itself.
//!
//! ```sh
//! cargo build --example hello --features clap
//! target/debug/examples/hello daemon install --user
//! target/debug/examples/hello daemon status
//! target/debug/examples/hello daemon logs --follow
//! ~/.local/bin/n0-daemon-hello daemon uninstall
//! ```

use std::time::Duration;

use clap::{Parser, Subcommand};
use n0_daemon::{Daemon, DaemonCommand, Scope};
use n0_error::{AnyError, Result};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon in the foreground, as the service does.
    Run,
    /// Install and control the daemon as a service.
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

fn daemon() -> Daemon {
    Daemon::new("n0-daemon-hello")
        .label("computer.n0.daemon-hello")
        .description("n0-daemon example that logs a line every ten seconds")
        .version(env!("CARGO_PKG_VERSION"))
        .arg("run")
        .env("RUST_LOG", "info")
        .default_scope(Scope::User)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    match Cli::parse().command {
        Command::Run => {
            daemon()
                .serve(|ctx| async move {
                    tracing::info!("started, scope {:?}", ctx.scope());
                    let mut ticks = tokio::time::interval(Duration::from_secs(10));
                    loop {
                        tokio::select! {
                            _ = ctx.shutdown().cancelled() => break,
                            _ = ticks.tick() => tracing::info!("still here"),
                        }
                    }
                    tracing::info!("stopped");
                    Ok::<_, AnyError>(())
                })
                .await
        }
        Command::Daemon(command) => {
            let outcome = tokio::task::spawn_blocking(move || command.run(&daemon()))
                .await
                .map_err(AnyError::from_std)??;
            std::process::exit(outcome.exit_code());
        }
    }
}
