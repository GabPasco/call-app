//! M0 connectivity spike: text chat over a call connection.
//!
//! ```text
//! cargo run -p call-net --example chat -- host          # prints a ticket and waits
//! cargo run -p call-net --example chat -- join <ticket> # or a bare peer id
//! ```
//!
//! Each stdin line is sent as `Control::Hello { display_name: line }` and printed on the
//! other side together with the current path kind and RTT. EOF or `/quit` hangs up.
//! Set `RUST_LOG` for more detail (default `call_net=info`).

use std::io::BufRead;
use std::time::Duration;

use anyhow::{Result, bail};
use call_net::{Call, Control, NetEvent, Node, PathKind};
use crossbeam_channel::RecvTimeoutError;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "call_net=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let node = Node::bind(None).await?;
    println!("my id: {}", node.id());

    let call = match args.first().map(String::as_str) {
        Some("host") => {
            let ticket = node.ticket().await?;
            println!("ticket:\n{ticket}\n");
            println!("waiting for a peer...");
            match node.accept().await? {
                Some(call) => call,
                None => bail!("node shut down"),
            }
        }
        Some("join") => {
            let Some(target) = args.get(1) else { bail!("usage: chat join <ticket|id>") };
            node.dial(target).await?
        }
        _ => bail!("usage: chat host | chat join <ticket|id>"),
    };
    println!("connected to {}", call.remote_id());

    // stdin -> control messages, on its own thread (blocking reads).
    let tx_call = call.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim() == "/quit" {
                break;
            }
            let msg = Control::Hello { version: call_proto::PROTOCOL_VERSION, display_name: line };
            if tx_call.send_control(msg).is_err() {
                return;
            }
        }
        let _ = tx_call.send_control(Control::Bye);
        tx_call.close("peer hung up");
    });

    let reason = tokio::task::spawn_blocking(move || event_loop(&call)).await?;
    println!("call ended: {reason}");
    node.shutdown().await;
    Ok(())
}

/// Print incoming messages and path changes until the call closes.
fn event_loop(call: &Call) -> String {
    let events = call.events();
    let mut last_path = PathKind::Unknown;
    loop {
        match events.recv_timeout(Duration::from_secs(1)) {
            Ok(NetEvent::Control(Control::Hello { display_name, .. })) => {
                let s = call.stats();
                println!("peer> {display_name}    [{} path, rtt {} ms]", s.path, s.rtt_ms);
            }
            Ok(NetEvent::Control(other)) => println!("peer sent {other:?}"),
            Ok(NetEvent::Closed { reason }) => return reason,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return "event channel closed".into(),
        }
        let s = call.stats();
        if s.path != last_path {
            println!("path is now {} (rtt {} ms)", s.path, s.rtt_ms);
            last_path = s.path;
        }
    }
}
