//! Installs a binary as a system or user service, and runs it as one.
//!
//! A [`Daemon`] installs, controls and runs itself as a service, with
//! systemd on Linux, launchd on macOS, and the service control manager or a
//! sign-in entry on Windows. With the `clap` feature, `DaemonCommand` adds its
//! commands to an app's command line.
//!
//! # Examples
//!
//! ```no_run
//! # #[cfg(feature = "clap")]
//! # mod app {
//! use n0_daemon::{Daemon, DaemonCommand, DaemonCtx, Scope};
//!
//! #[derive(clap::Parser)]
//! enum Cli {
//!     /// Run the daemon, as the service does.
//!     Run,
//!     /// Install and control the service.
//!     #[command(subcommand)]
//!     Daemon(DaemonCommand),
//! }
//!
//! fn daemon() -> Daemon {
//!     Daemon::new("hello")
//!         .version(env!("CARGO_PKG_VERSION"))
//!         .arg("run")
//!         .default_scope(Scope::User)
//! }
//!
//! async fn run(ctx: DaemonCtx) -> Result<(), n0_daemon::Error> {
//!     ctx.shutdown().cancelled().await;
//!     Ok(())
//! }
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//!     match <Cli as clap::Parser>::parse() {
//!         Cli::Run => daemon().serve(run).await?,
//!         Cli::Daemon(command) => {
//!             let outcome = tokio::task::spawn_blocking(move || command.run(&daemon())).await??;
//!             std::process::exit(outcome.exit_code());
//!         }
//!     }
//!     Ok(())
//! }
//! # }
//! # fn main() {}
//! ```
#![warn(missing_docs)]
#![cfg_attr(not(windows), forbid(unsafe_code))]
#![deny(clippy::all)]
#![warn(clippy::pedantic)]

mod binary;
#[cfg(feature = "clap")]
mod cli;
mod daemon;
#[cfg(feature = "clap")]
mod elevate;
mod error;
mod files;
#[cfg(windows)]
mod firewall;
#[cfg(target_os = "macos")]
mod launchd;
mod manager;
mod paths;
mod plan;
mod platform;
mod privilege;
mod record;
mod script;
mod serve;
mod status;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_user;

pub use tokio_util::sync::CancellationToken;

#[cfg(feature = "clap")]
pub use crate::cli::{DaemonCommand, Hooks, NoArgs, Outcome, ScopeArgs};
pub use crate::{
    daemon::{Daemon, Scope},
    error::Error,
    paths::{Dirs, Paths},
    plan::{Action, Plan, Step, confirm},
    privilege::is_elevated,
    serve::DaemonCtx,
    status::{RunState, Status},
};
