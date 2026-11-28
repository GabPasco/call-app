//! Tests that need internet access (n0 relays and discovery). Run with
//! `cargo test -p call-net --test online -- --ignored`.

use std::time::Duration;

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
