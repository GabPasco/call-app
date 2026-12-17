//! Headless `host` / `join` modes: a call driven from the terminal, optionally
//! sharing a screen.
//! They run the same controller as the GUI, so they exercise the real call logic.

use std::io::BufRead;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use call_net::PathKind;
use crossbeam_channel::{RecvTimeoutError, unbounded};

use crate::call::logic::{format_duration, normalize_target, short_id};
use crate::call::{Command, ControllerHandle, Phase, Shared};
use crate::call_log::CallLogConfig;
use crate::config::{Config, ConfigStore};

pub enum Mode {
    Host,
    Join(String),
}

enum Input {
    HangUp,
    ToggleMute,
}

/// `share`: what to share automatically once the call starts, as an index into
/// [`call_video::list_sources`] or part of a source's name. Window order can change
/// between two listings, so a name is the reliable choice for windows.
pub fn run(
    rt: &tokio::runtime::Handle,
    config: Config,
    store: ConfigStore,
    log_config: CallLogConfig,
    mode: Mode,
    share: Option<String>,
) -> Result<()> {
    let join_target = match &mode {
        Mode::Join(t) => Some(normalize_target(t).map_err(anyhow::Error::msg)?),
        Mode::Host => None,
    };
    let share_source = match share {
        Some(pick) => {
            let sources = call_video::list_sources()?;
            let found = match pick.trim().parse::<usize>() {
                Ok(i) => sources.get(i),
                Err(_) => {
                    let needle = pick.to_lowercase();
                    sources
                        .iter()
                        .find(|s| s.name.to_lowercase().contains(&needle))
                }
            };
            let Some(src) = found.cloned() else {
                bail!(
                    "--share {pick}: no such source ({} available, see `call-app sources`)",
                    sources.len()
                );
            };
            Some(src)
        }
        None => None,
    };

    println!(
        "call-app {} as \"{}\"",
        env!("CARGO_PKG_VERSION"),
        config.display_name
    );
    let shared = Shared::new(config, store, log_config, Arc::new(|| {}));
    let ctl = ControllerHandle::spawn(rt, shared.clone());

    let (in_tx, in_rx) = unbounded::<Input>();
    {
        let tx = in_tx.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { return };
                let input = match line.trim() {
                    "m" | "M" | "mute" => Input::ToggleMute,
                    _ => Input::HangUp,
                };
                if tx.send(input).is_err() {
                    return;
                }
            }
        });
    }
    {
        let tx = in_tx;
        rt.spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = tx.send(Input::HangUp);
            }
        });
    }

    let result = drive(&ctl, &shared, join_target, share_source, &in_rx);
    ctl.shutdown(Duration::from_secs(3));
    result
}

fn drive(
    ctl: &ControllerHandle,
    shared: &Shared,
    join_target: Option<String>,
    mut share_source: Option<call_video::CaptureSource>,
    inputs: &crossbeam_channel::Receiver<Input>,
) -> Result<()> {
    let mut printed_ticket: Option<String> = None;
    let mut dialed = false;
    let mut call_started = false;
    let mut last_phase: Option<std::mem::Discriminant<Phase>> = None;
    let mut last_notice: Option<Instant> = None;
    let mut last_stats = Instant::now();
    let mut quitting = false;
    let mut printed_ringing = false;
    let mut printed_log_path = false;
    let mut accepted_joins: std::collections::HashSet<String> = std::collections::HashSet::new();

    loop {
        let s = shared.snapshot();
        if let Some(n) = &s.notice
            && last_notice != Some(n.at)
        {
            last_notice = Some(n.at);
            println!("» {}", n.text);
        }
        let phase_changed = last_phase != Some(std::mem::discriminant(&s.phase));
        last_phase = Some(std::mem::discriminant(&s.phase));

        match &s.phase {
            Phase::Starting => {
                if phase_changed {
                    println!("Starting network node…");
                }
            }
            Phase::Failed { error } => bail!("could not start: {error}"),
            Phase::Idle => {
                if call_started || quitting {
                    return Ok(());
                }
                if phase_changed && let Some(id) = &s.my_id {
                    println!("Online as {id}");
                }
                match &join_target {
                    Some(target) if !dialed => {
                        dialed = true;
                        call_started = true; // returning to Idle ends the program
                        ctl.send(Command::Dial {
                            target: target.clone(),
                            label: "peer".into(),
                        });
                    }
                    Some(_) => {}
                    None => {
                        if let Some(t) = &s.ticket
                            && printed_ticket.as_ref() != Some(t)
                        {
                            if printed_ticket.is_none() {
                                println!("\nSend this ticket to your friend:\n\n{t}\n");
                                println!("Waiting for a call… (Enter or Ctrl+C to quit)");
                            }
                            printed_ticket = Some(t.clone());
                        }
                    }
                }
            }
            Phase::Outgoing { ringing, .. } => {
                if phase_changed {
                    println!("Connecting…");
                }
                if *ringing && !printed_ringing {
                    printed_ringing = true;
                    println!("Ringing…");
                }
            }
            Phase::Incoming {
                peer_name,
                peer_id,
                room_peers,
            } => {
                if phase_changed {
                    if room_peers.is_empty() {
                        println!(
                            "Incoming call from {peer_name} ({}), accepting",
                            short_id(peer_id)
                        );
                    } else {
                        println!(
                            "Incoming group call from {peer_name} ({}) with {}, accepting",
                            short_id(peer_id),
                            room_peers.join(", "),
                        );
                    }
                    call_started = true;
                    ctl.send(Command::Accept);
                }
            }
            Phase::InCall => {
                if phase_changed {
                    call_started = true;
                    println!("In call. Type m + Enter to toggle mute, Enter or Ctrl+C to hang up.");
                }
                if !printed_log_path
                    && let Some(path) = s.call.as_ref().and_then(|c| c.log_path.as_ref())
                {
                    printed_log_path = true;
                    println!("Call log: {}", path.display());
                }
                if let Some(src) = share_source.take() {
                    println!("Sharing {}", src.name);
                    ctl.send(Command::StartShare(src));
                }
                // In host mode, automatically let additional joiners into the active room.
                if join_target.is_none()
                    && let Some(c) = &s.call
                {
                    for j in &c.incoming_joins {
                        if accepted_joins.insert(j.peer_id.clone()) {
                            println!(
                                "Incoming join from {} ({}), accepting",
                                j.peer_name,
                                short_id(&j.peer_id),
                            );
                            ctl.send(Command::AcceptJoin(j.peer_id.clone()));
                        }
                    }
                    accepted_joins.retain(|id| c.incoming_joins.iter().any(|j| &j.peer_id == id));
                }
                if last_stats.elapsed() >= Duration::from_secs(1) {
                    last_stats = Instant::now();
                    if let Some(c) = &s.call {
                        let st = &c.stats;
                        let path = match st.path {
                            PathKind::Direct => "direct",
                            PathKind::Relay => "relayed",
                            PathKind::Unknown => "?",
                        };
                        let peers_tag = if c.is_group() {
                            format!(" | {} peers", c.peers.len())
                        } else {
                            String::new()
                        };
                        let any_peer_muted = c.peers.iter().any(|p| p.is_connected() && p.muted);
                        println!(
                            "{}{peers_tag} | {path} | rtt {} ms | ping {} | loss {:.1}% | jitter buf {} ms | lost {} late {} | mic {} {}| spk {}{}",
                            format_duration(c.started.elapsed()),
                            st.rtt_ms,
                            st.ping_ms
                                .map(|p| format!("{p} ms"))
                                .unwrap_or_else(|| "-".into()),
                            st.loss_pct,
                            st.jitter_buffer_ms,
                            st.packets_lost,
                            st.packets_late,
                            meter(c.input_level),
                            if c.muted { "(muted) " } else { "" },
                            meter(c.output_level),
                            if any_peer_muted { " | peer muted" } else { "" },
                        );
                        if c.sharing.is_some() {
                            println!(
                                "    video out: {} fps, {} kbps (target {} kbps / {} fps), dropped {}, {} watching{}",
                                st.video_send_fps,
                                st.video_send_kbps,
                                st.video_target_kbps,
                                st.video_target_fps,
                                st.frames_dropped,
                                c.share_watchers,
                                if c.sharing_audio { ", with sound" } else { "" },
                            );
                        }
                        if let Some(watched) = c.watched()
                            && let Some((w, h)) = watched.remote_share
                        {
                            println!(
                                "    video in ({}): {w}x{h}, {} fps, {} kbps",
                                watched.name, st.video_recv_fps, st.video_recv_kbps
                            );
                        }
                    }
                }
            }
            Phase::Reconnecting { .. } => {
                if phase_changed {
                    println!("Connection lost, reconnecting…");
                }
            }
        }

        match inputs.recv_timeout(Duration::from_millis(200)) {
            Ok(Input::HangUp) => {
                if quitting {
                    return Ok(()); // second request: leave right away
                }
                quitting = true;
                match s.phase {
                    Phase::Idle | Phase::Starting | Phase::Failed { .. } => return Ok(()),
                    Phase::Outgoing { .. } => ctl.send(Command::Cancel),
                    Phase::Incoming { .. } => ctl.send(Command::Decline),
                    Phase::InCall | Phase::Reconnecting { .. } => ctl.send(Command::HangUp),
                }
            }
            Ok(Input::ToggleMute) => {
                if let Some(c) = &s.call {
                    let m = !c.muted;
                    println!("{}", if m { "Muted" } else { "Unmuted" });
                    ctl.send(Command::SetMuted(m));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn meter(level: f32) -> String {
    let n = (level.clamp(0.0, 1.0).sqrt() * 10.0).round() as usize;
    format!("[{}{}]", "#".repeat(n), ".".repeat(10 - n))
}

#[cfg(test)]
mod tests {
    #[test]
    fn meter_bounds() {
        assert_eq!(super::meter(0.0), "[..........]");
        assert_eq!(super::meter(1.0), "[##########]");
        assert_eq!(super::meter(5.0), "[##########]");
    }
}
