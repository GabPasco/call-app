#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! call-app: peer-to-peer voice calls and screen sharing.
//!
//! No subcommand starts the GUI. `host` / `join <ticket>` run a voice-only call
//! in the terminal (useful for testing without the GUI).

mod call;
mod cli;
mod config;
mod ui;
mod update;

use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::call::{ControllerHandle, Shared};
use crate::config::{ConfigStore, UpdateChannel};

#[derive(Parser, Debug)]
#[command(
    name = "call-app",
    version,
    about = "Peer-to-peer voice calls and screen sharing"
)]
struct Args {
    /// Use a separate config file and identity (lets two instances run on one PC).
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Display name to announce to the peer (not saved).
    #[arg(long, global = true)]
    name: Option<String>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print an invite ticket and accept one voice call (terminal only).
    Host {
        /// Share this screen source once the call starts: an index from `call-app sources`
        /// or part of a window's title.
        #[arg(long)]
        share: Option<String>,
    },
    /// Call the peer with this ticket or public id (terminal only).
    Join {
        ticket: String,
        /// Share this screen source once the call starts: an index from `call-app sources`
        /// or part of a window's title.
        #[arg(long)]
        share: Option<String>,
    },
    /// List the monitors and windows that can be shared.
    Sources,
    /// Download and install the latest release.
    Update {
        /// Only report whether a newer version exists.
        #[arg(long)]
        check: bool,
        /// Release channel to check (defaults to the saved setting).
        #[arg(long, value_enum)]
        channel: Option<UpdateChannel>,
    },
}

fn main() {
    let args = Args::parse();
    if args.command.is_some() {
        attach_console();
    }
    init_logging();
    update::init();
    if let Err(e) = run(args) {
        tracing::error!("{e:#}");
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("call-rt")
        .build()
        .context("starting the async runtime")?;

    if let Some(Cmd::Update { check, channel }) = args.command {
        let channel = channel.unwrap_or_else(|| {
            ConfigStore::for_profile(args.profile.as_deref())
                .map(|s| s.load().update_channel)
                .unwrap_or_default()
        });
        return update::run_cli(runtime.handle(), check, channel);
    }
    // Probing the hardware encoders/decoders opens each one (~100 ms): do it now,
    // off the UI thread, rather than when the first call connects.
    std::thread::Builder::new()
        .name("codec-probe".into())
        .spawn(|| {
            let encoders = call_video::encodable_codecs();
            let decoders = call_video::decodable_codecs();
            tracing::info!(?encoders, ?decoders, "video codecs");
        })
        .context("starting the codec probe")?;

    let store = ConfigStore::for_profile(args.profile.as_deref())?;
    let mut config = store.load();
    tracing::info!("config: {}", store.path().display());
    if let Some(name) = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        config.display_name = name.to_string();
    }

    match args.command {
        Some(Cmd::Host { share }) => {
            cli::run(runtime.handle(), config, store, cli::Mode::Host, share)
        }
        Some(Cmd::Join { ticket, share }) => cli::run(
            runtime.handle(),
            config,
            store,
            cli::Mode::Join(ticket),
            share,
        ),
        Some(Cmd::Sources) => {
            for (i, s) in call_video::list_sources()?.iter().enumerate() {
                println!("{i:>3}  {:?}  {}", s.kind, s.name);
            }
            Ok(())
        }
        Some(Cmd::Update { .. }) => unreachable!("handled above"),
        None => {
            let ctx_slot: Arc<std::sync::OnceLock<eframe::egui::Context>> = Arc::default();
            let repaint = {
                let slot = ctx_slot.clone();
                Arc::new(move || {
                    if let Some(ctx) = slot.get() {
                        ctx.request_repaint();
                    }
                })
            };
            let shared = Shared::new(config, store, repaint);
            let updater = update::Updater::new(runtime.handle(), shared.clone());
            updater.start_background();
            let controller = ControllerHandle::spawn(runtime.handle(), shared);
            let title = match args.profile.as_deref() {
                Some(p) => format!("call-app ({p})"),
                None => "call-app".to_string(),
            };
            let result = ui::run(controller.clone(), updater.clone(), ctx_slot, &title);
            controller.shutdown(std::time::Duration::from_secs(3));
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            if result.is_ok() && updater.restart_requested() {
                update::restart()?;
            }
            result
        }
    }
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// Release builds use the Windows GUI subsystem (no console window). For terminal
/// subcommands, reattach to the console we were started from so output shows.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: plain Win32 call with a constant argument; failure (already has a
    // console, or no parent console) is harmless.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}
