//! Loopback SRT listener that controls the timing and order of handshake replies.
use bytes::Bytes;
use std::{net::SocketAddr, time::Duration};
use tokio::{net::UdpSocket, time::timeout};
use xsrt::{
    config::SrtConfig,
    conn::SrtConnection,
    crypto::{KeySize, SrtCryptoContext},
    errors::SrtError,
    handshake::{HandshakeListener, ListenerHandshakeStep},
    packet::*,
};

async fn socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

async fn next_control(socket: &UdpSocket) -> (SocketAddr, ControlPacket) {
    let mut buf = [0; 2048];
    let (n, peer) = socket.recv_from(&mut buf).await.unwrap();
    (peer, ControlPacket::parse_slice(&buf[..n], None).unwrap())
}

fn packet(dest_sockid: u32, control_type: ControlType) -> Bytes {
    ControlPacket {
        timestamp: 1,
        dest_sockid,
        control_type,
    }
    .to_bytes()
}

async fn noise(socket: &UdpSocket, peer: SocketAddr, id: u32) {
    let stray = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    stray
        .send_to(&packet(id, ControlType::Shutdown), peer)
        .await
        .unwrap();
    socket.send_to(b"short", peer).await.unwrap();
    socket
        .send_to(
            &packet(id.wrapping_add(1).max(1), ControlType::Shutdown),
            peer,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn queued_feedback_and_key_refresh_survive_handshake() {
    timeout(Duration::from_secs(10), async {
        let server = socket().await;
        let addr = server.local_addr().unwrap();
        let secret = "fixture-password";
        let config = SrtConfig {
            enabled: true,
            passphrase: Some(secret.into()),
            ..Default::default()
        };
        let listener = HandshakeListener::new(&config, 11).unwrap();
        let dial = SrtConnection::connect(
            addr,
            120,
            Some("live/demo".into()),
            Some((secret.into(), KeySize::Aes128)),
        );
        let accept = async {
            let (peer, req) = next_control(&server).await;
            let ControlType::Handshake(hs) = req.control_type else {
                panic!("expected induction")
            };
            let id = hs.socket_id;
            let rsp = listener.handle_induction(&hs, peer, 1, 17).unwrap();
            noise(&server, peer, id).await;
            server.send_to(&rsp.to_bytes(), peer).await.unwrap();
            let (_, req) = next_control(&server).await;
            let ControlType::Handshake(hs) = req.control_type else {
                panic!("expected conclusion")
            };
            let ListenerHandshakeStep::ConclusionVerified(session) =
                listener.verify_conclusion(&hs, peer, 2, 17).unwrap()
            else {
                panic!("negotiation failed")
            };
            let (rsp, state) = session.accept(12, 3);
            noise(&server, peer, id).await;
            server
                .send_to(&packet(id, ControlType::KeepAlive), peer)
                .await
                .unwrap();
            server.send_to(&rsp.to_bytes(), peer).await.unwrap();
            (peer, id, state.init_send_seq)
        };
        let (client, (peer, id, first)) = tokio::join!(dial, accept);
        let mut client = client.unwrap();
        noise(&server, peer, id).await;
        let (_, km) = SrtCryptoContext::new_initiator(secret, KeySize::Aes128).unwrap();
        for ctrl in [
            ControlType::DropReq {
                msg_id: 1,
                first_seq: first,
                last_seq: first + 1,
            },
            ControlType::Srt(SrtControlPacket::Reject),
            ControlType::Srt(SrtControlPacket::KeyRefreshRequest(km.clone())),
        ] {
            server.send_to(&packet(id, ctrl), peer).await.unwrap();
        }
        loop {
            let (src, reply) = next_control(&server).await;
            assert_eq!(src, peer);
            if let ControlType::Srt(SrtControlPacket::KeyRefreshResponse(KmResponse::Material(
                echo,
            ))) = reply.control_type
            {
                assert_eq!(echo, km);
                break;
            }
        }
        server
            .send_to(&packet(id, ControlType::Shutdown), peer)
            .await
            .unwrap();
        assert!(client.recv_data().await.is_none());
        client.close().await;
        assert!(matches!(
            client.send_data(1, Bytes::new()).await,
            Err(SrtError::ConnectionClosed)
        ));
    })
    .await
    .expect("SRT exchange timed out");
}

#[tokio::test]
async fn handshake_timeout_reports_the_unanswered_phase() {
    async fn check(answer_induction: bool) {
        let server = socket().await;
        let addr = server.local_addr().unwrap();
        let accept = async {
            let (peer, req) = next_control(&server).await;
            let ControlType::Handshake(hs) = req.control_type else {
                panic!("expected induction")
            };
            if answer_induction {
                let listener = HandshakeListener::new(&SrtConfig::default(), 11).unwrap();
                let reply = listener.handle_induction(&hs, peer, 1, 17).unwrap();
                server.send_to(&reply.to_bytes(), peer).await.unwrap();
            }
        };
        let (result, ()) = tokio::join!(
            SrtConnection::connect(addr, 120, Some("live/demo".into()), None),
            accept
        );
        let Err(SrtError::Io(err)) = result else {
            panic!("expected timeout")
        };
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(err.to_string().contains(if answer_induction {
            "Conclusion"
        } else {
            "Induction"
        }));
    }
    timeout(Duration::from_secs(8), async {
        tokio::join!(check(true), check(false));
    })
    .await
    .unwrap();
}
