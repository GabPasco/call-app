//! Tests that need internet access (n0 relays and discovery). Run with
//! `cargo test -p call-net --test online -- --ignored`.

use std::time::Duration;

use call_net::chat::ChatEvent;
use call_net::{Control, NetEvent, Node, PathKind};
use iroh::Endpoint;
use iroh::endpoint::presets;

/// A peer without any IP transport can only reach us through the relay.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs internet"]
async fn relay_only_peer_reports_relay_path() {
    let host = Node::bind(None).await.unwrap();
    let ep = Endpoint::builder(presets::N0)
        .alpns(vec![call_proto::ALPN.to_vec()])
        .clear_ip_transports()
        .bind()
        .await
        .unwrap();
    let guest = Node::from_endpoint(ep, true);
    let ticket = host.ticket().await.unwrap();
    let accept = tokio::spawn({
        let host = host.clone();
        async move { host.accept().await.unwrap().unwrap() }
    });
    let a = guest.dial(&ticket).await.unwrap();
    let b = accept.await.unwrap();
    a.send_control(Control::Ping(1)).unwrap();
    let ev = tokio::task::spawn_blocking({
        let rx = b.events();
        move || rx.recv_timeout(Duration::from_secs(10)).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(ev, NetEvent::Control(Control::Ping(1)));
    assert_eq!(a.stats().path, PathKind::Relay);
    assert_eq!(b.stats().path, PathKind::Relay);
    println!("relay rtt: {} ms / {} ms", a.stats().rtt_ms, b.stats().rtt_ms);
    a.close("done");
}

/// Dialing a bare id resolves the address through discovery.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs internet"]
async fn dial_bare_id() {
    let host = Node::bind(None).await.unwrap();
    let guest = Node::bind(None).await.unwrap();
    host.ticket().await.unwrap(); // waits until online, so discovery has published us
    tokio::time::sleep(Duration::from_secs(2)).await;
    let accept = tokio::spawn({
        let host = host.clone();
        async move { host.accept().await.unwrap().unwrap() }
    });
    let a = guest.dial(&host.id()).await.unwrap();
    let b = accept.await.unwrap();
    assert_eq!(b.remote_id(), guest.id());
    a.close("done");
}

/// Chat through the relay, with real round trips and the real send cap.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs internet"]
async fn chat_attachment_through_the_relay() {
    use sha2::Digest;
    const SIZE: usize = 500_000;
    let host = Node::bind(None).await.unwrap();
    let ep = Endpoint::builder(presets::N0).clear_ip_transports().bind().await.unwrap();
    let guest = Node::from_endpoint(ep, true);
    let ticket = host.ticket().await.unwrap();
    let (accepted, dialed) = tokio::join!(host.accept_chat(), guest.dial_chat(&ticket));
    let (sender, receiver) = (accepted.unwrap().unwrap(), dialed.unwrap());

    let name = |kind| std::env::temp_dir().join(format!("call-net-online-{kind}-{}", std::process::id()));
    let (source, part) = (name("source"), name("part"));
    let data: Vec<u8> = (0..SIZE as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    std::fs::write(&source, &data).unwrap();
    let serve = async {
        let Some(ChatEvent::BlobRequest(request)) = sender.next_event().await else { panic!("no request") };
        request.serve(&source).await.unwrap();
    };
    let hash = sha2::Sha256::digest(&data).into();
    let progress = Default::default();
    let start = std::time::Instant::now();
    let both = async { tokio::join!(receiver.fetch_blob(hash, SIZE as u64, &part, &progress), serve).0 };
    tokio::time::timeout(Duration::from_secs(60), both).await.unwrap().unwrap();
    println!("{:.0} kbps through the relay", SIZE as f64 * 8.0 / 1000.0 / start.elapsed().as_secs_f64());
    for file in [source, part] {
        std::fs::remove_file(file).unwrap();
    }
}
