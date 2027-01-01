#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! call-app: peer-to-peer voice calls and screen sharing.
//!
//! No subcommand starts the GUI. `host` / `join <ticket>` run a call in the
//! terminal, optionally sharing a screen (useful for testing without the GUI).

mod attach;
mod call;
mod call_log;
mod chat;
mod cli;
mod config;
mod desktop;
mod firewall;
mod sounds;
mod ui;
mod update;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::call::logic::format_duration;
use crate::call::{ControllerHandle, Shared};
use crate::call_log::CallLogConfig;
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
    /// Directory for JSONL call diagnostic logs (overrides CALL_APP_LOG_DIR and the default).
    #[arg(long, global = true)]
    log_dir: Option<PathBuf>,
    /// Disable JSONL call diagnostic logging for this run.
    #[arg(long, global = true)]
    no_call_log: bool,
    /// Internal: start hidden in the system tray (used by the sign-in autostart entry).
    #[arg(long, global = true, hide = true)]
    background: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print an invite ticket and accept incoming calls until everyone leaves (terminal only).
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
    /// Inspect saved JSONL call diagnostic logs.
    Logs {
        /// Print only the path of the most recent call log file.
        #[arg(long)]
        latest: bool,
        /// Print only the log directory path.
        #[arg(long)]
        dir: bool,
        /// Maximum number of recent logs to list.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Download and install the latest release.
    Update {
        /// Only report whether a newer version exists.
        #[arg(long)]
        check: bool,
        /// Release channel to check (defaults to the saved setting).
        #[arg(long, value_enum)]
        channel: Option<UpdateChannel>,
    },
    /// Internal: run elevated by the app to allow its inbound UDP in Windows Firewall.
    #[command(hide = true)]
    FirewallAllow,
}

fn main() {
    let args = Args::parse();
    if matches!(args.command, Some(Cmd::FirewallAllow)) {
        // The elevated copy does only this, then exits: no logging, updater, or GUI.
        let result = std::env::current_exe()
            .context("finding the app's location")
            .and_then(|exe| firewall::allow(&exe));
        std::process::exit(if result.is_ok() { 0 } else { 1 });
    }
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
    // The GUI runs once per profile: a second launch shows the running window and
    // exits, before any heavy startup work. Terminal subcommands are unaffected.
    let instance = match args.command {
        Some(_) => None,
        // The sign-in autostart (`--background`) leaves a running window alone.
        None => match desktop::single_instance::acquire(args.profile.as_deref(), !args.background) {
            Some(guard) => Some(guard),
            None => {
                tracing::info!("call-app is already running for this profile");
                return Ok(());
            }
        },
    };

    let log_config = CallLogConfig::resolve(
        args.profile.as_deref(),
        args.log_dir,
        args.no_call_log,
    )?;

    if let Some(Cmd::Logs { latest, dir, limit }) = args.command {
        return run_logs_cli(&log_config, latest, dir, limit);
    }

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
            cli::run(runtime.handle(), config, store, log_config, cli::Mode::Host, share)
        }
        Some(Cmd::Join { ticket, share }) => cli::run(
            runtime.handle(),
            config,
            store,
            log_config,
            cli::Mode::Join(ticket),
            share,
        ),
        Some(Cmd::Sources) => {
            for (i, s) in call_video::list_sources()?.iter().enumerate() {
                println!("{i:>3}  {:?}  {}", s.kind, s.name);
            }
            Ok(())
        }
        Some(Cmd::Logs { .. } | Cmd::Update { .. } | Cmd::FirewallAllow) => {
            unreachable!("handled above")
        }
        None => {
            if let Some(instance) = &instance {
                instance.on_activate(desktop::window::show_main_window);
            }
            desktop::autostart::sync(config.launch_at_startup, args.profile.as_deref());
            let ctx_slot: Arc<std::sync::OnceLock<eframe::egui::Context>> = Arc::default();
            let repaint = {
                let slot = ctx_slot.clone();
                Arc::new(move || {
                    if let Some(ctx) = slot.get() {
                        ctx.request_repaint();
                    }
                })
            };
            let shared = Shared::new(config, store, log_config, repaint)
                .with_sounds()
                .with_chat(runtime.handle(), chat::default_dir(args.profile.as_deref())?);
            let updater = update::Updater::new(runtime.handle(), shared.clone());
            updater.start_background();
            let controller = ControllerHandle::spawn(runtime.handle(), shared);
            let title = match args.profile.as_deref() {
                Some(p) => format!("call-app ({p})"),
                None => "call-app".to_string(),
            };
            let result = ui::run(controller.clone(), updater.clone(), ctx_slot, &title, args.background);
            controller.shutdown(std::time::Duration::from_secs(3));
            controller.shared.chat.shutdown(std::time::Duration::from_secs(5));
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            // Release the instance lock first, or the relaunched copy would find it
            // taken and exit as a second instance.
            drop(instance);
            if result.is_ok() && updater.restart_requested() {
                update::restart()?;
            }
            result
        }
    }
}

fn run_logs_cli(cfg: &CallLogConfig, latest: bool, dir_only: bool, limit: usize) -> Result<()> {
    if dir_only {
        println!("{}", cfg.dir.display());
        return Ok(());
    }
    if latest {
        let logs = call_log::list_logs(&cfg.dir, 1)?;
        let Some(first) = logs.first() else {
            bail!("no call logs found in {}", cfg.dir.display());
        };
        println!("{}", first.path.display());
        return Ok(());
    }
    println!("Log directory: {}", cfg.dir.display());
    let logs = call_log::list_logs(&cfg.dir, limit)?;
    if logs.is_empty() {
        println!("No call logs yet.");
        return Ok(());
    }
    for log in logs {
        let started = log.started_ts.as_deref().unwrap_or("?");
        let role = log.role.as_deref().unwrap_or("?");
        let peer = log.peer_name.as_deref().unwrap_or("?");
        let dur = log
            .duration_ms
            .map(|ms| format_duration(Duration::from_millis(ms)))
            .unwrap_or_else(|| "in progress".into());
        let reason = log.end_reason.as_deref().unwrap_or("incomplete");
        println!(
            "{} | {} | {} with {} | {} ({}) | {} B",
            log.path.display(),
            started,
            role,
            peer,
            dur,
            reason,
            log.size_bytes
        );
        if let Some(s) = &log.summary {
            println!(
                "    rtt avg/max {}/{} ms | max loss {:.1}% | direct/relay {}/{} | audio lost {} late {} plc {} underruns {} | video tx/rx {}/{} (dec err {}, dec stalls {}, kf req {}) | warn/err {}/{}",
                s.avg_rtt_ms,
                s.max_rtt_ms,
                s.max_loss_pct,
                s.direct_samples,
                s.relay_samples,
                s.audio_packets_lost,
                s.audio_packets_late,
                s.audio_plc_frames,
                s.audio_output_underruns,
                s.video_tx_frames,
                s.video_rx_frames,
                s.video_rx_decode_errors,
                s.video_rx_decoder_stalls,
                s.video_rx_keyframe_requests,
                s.warn_count,
                s.error_count,
            );
        }
    }
    Ok(())
}

fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_filter(filter);
    let _ = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(call_log::tracing_layer())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevated_firewall_command_parses() {
        let args = Args::try_parse_from(["call-app", firewall::ALLOW_COMMAND]).unwrap();
        assert!(matches!(args.command, Some(Cmd::FirewallAllow)));
    }
}
