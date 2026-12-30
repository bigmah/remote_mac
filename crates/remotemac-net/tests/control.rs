//! The control channel over real loopback TCP (RemoteMacKit's `ControlChannelTests`).

use remotemac_core::*;
use remotemac_net::{CloseReason, ControlChannel};
use tokio::net::TcpListener;

fn welcome() -> ControlMessage {
    ControlMessage::Welcome(Welcome {
        host_name: "host".into(),
        app_version: "1".into(),
        udp_port: 1234,
        session_token: vec![0; 16],
        has_virtual_camera: true,
        has_virtual_mic: true,
        extra_screens: 0,
        takes_asks: false,
    })
}

/// Full handshake: greeting exchange, key derivation, sealed hello/welcome.
/// Returns what the client got, and whether the host saw a hello it could read.
fn handshake(host_key: &'static str, client_key: &'static str) -> (Result<ControlMessage, CloseReason>, bool) {
    remotemac_net::runtime().block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let host = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut channel = ControlChannel::new(stream);
            channel.greet_as_host(host_key).await.unwrap();
            match channel.reader.read_message().await {
                Ok(ControlMessage::Hello(_)) => {
                    channel.writer.write_message(&welcome()).await.unwrap();
                    // Stay until the viewer has gone.
                    let _ = channel.reader.read_frame().await;
                    true
                }
                _ => false,
            }
        });
        let client = async {
            let mut channel = ControlChannel::connect(("127.0.0.1", port)).await?;
            channel.greet_as_client(client_key).await?;
            channel.writer.write_message(&ControlMessage::Hello(Hello { client_name: "c".into(), app_version: "1".into(), video: VideoRequest::new(100, 100) })).await?;
            channel.reader.read_message().await
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), client).await.expect("the handshake to finish");
        (result, host.await.unwrap())
    })
}

#[test]
fn handshake_with_matching_key() {
    let (client, host_saw_hello) = handshake("ABCDE-FGHJK-LMNPQ-RSTUV", "abcde fghjk lmnpq rstuv");
    assert!(host_saw_hello);
    assert_eq!(client, Ok(welcome()));
}

#[test]
fn handshake_with_wrong_key_is_rejected() {
    let (client, host_saw_hello) = handshake("ABCDE-FGHJK-LMNPQ-RSTUV", "ZZZZZ-FGHJK-LMNPQ-RSTUV");
    assert!(!host_saw_hello, "host must not act on a hello it cannot authenticate");
    assert!(client.is_err(), "client should not get a welcome");
}

#[test]
fn messages_arrive_in_order_whole_and_from_any_thread() {
    remotemac_net::runtime().block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let host = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut channel = ControlChannel::new(stream);
            channel.greet_as_host("ABCDE-FGHJK-LMNPQ-RSTUV").await.unwrap();
            let mut received = Vec::new();
            loop {
                match channel.reader.read_message().await {
                    Ok(message) => received.push(message),
                    Err(reason) => return (received, reason),
                }
            }
        });
        let mut channel = ControlChannel::connect(("127.0.0.1", port)).await.unwrap();
        channel.greet_as_client("ABCDE-FGHJK-LMNPQ-RSTUV").await.unwrap();
        let (_reader, writer) = channel.split();
        let sender = writer.into_sender();
        // A cursor image far larger than one read, between small messages.
        let big = ControlMessage::CursorShape(CursorShape { id: 9, hot_x: 0.0, hot_y: 0.0, width: 64.0, height: 64.0, png: (0..700_000u32).map(|i| i as u8).collect() });
        let mut sent = Vec::new();
        for i in 0..200u16 {
            sent.push(ControlMessage::Input(InputEvent::Key { code: i, down: true, is_repeat: false, modifiers: 0 }));
            if i == 100 {
                sent.push(big.clone());
            }
        }
        let from_a_thread = sender.clone();
        let messages = sent.clone();
        std::thread::spawn(move || {
            for message in &messages {
                from_a_thread.send(message);
            }
            from_a_thread.send_frame(vec![250, 1, 2, 3]); // a message from a later version: passed over
            from_a_thread.send(&ControlMessage::Bye { reason: "done".into() });
            from_a_thread.close();
        })
        .join()
        .unwrap();
        sent.push(ControlMessage::Bye { reason: "done".into() });
        let (received, reason) = tokio::time::timeout(std::time::Duration::from_secs(10), host).await.unwrap().unwrap();
        assert_eq!(received.len(), sent.len());
        assert!(received == sent);
        assert_eq!(reason, CloseReason::RemoteClosed);
    });
}

#[test]
fn a_frame_too_large_or_a_stranger_closes_the_channel() {
    use tokio::io::AsyncWriteExt;
    remotemac_net::runtime().block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let host = tokio::spawn(async move {
            let mut reasons = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut channel = ControlChannel::new(stream);
                reasons.push(channel.greet_as_host("ABCDE-FGHJK-LMNPQ-RSTUV").await.err());
            }
            reasons
        });
        let mut stranger = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stranger.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut another = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        another.write_all(&[0, 0, 0, 18]).await.unwrap();
        another.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let reasons = tokio::time::timeout(std::time::Duration::from_secs(5), host).await.unwrap().unwrap();
        assert_eq!(reasons, [Some(CloseReason::ProtocolViolation), Some(CloseReason::ProtocolViolation)]);
    });
    // Nobody listening: said at once, not after a timeout.
    let refused = remotemac_net::runtime().block_on(ControlChannel::connect("127.0.0.1:1"));
    assert!(matches!(refused.err(), Some(CloseReason::Network(_))));
}
