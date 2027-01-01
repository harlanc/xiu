use super::*;
use crate::tls::{build_quinn_client_config_with_roots, FingerprintVerifier, MoqTlsIdentity};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

fn endpoints(alpn: &[u8]) -> (quinn::Endpoint, quinn::Endpoint, quinn::ClientConfig) {
    let tls = MoqTlsIdentity::generate_self_signed(&["localhost".into()]).unwrap();
    let addr = "127.0.0.1:0".parse().unwrap();
    let listener = quinn::Endpoint::server(
        tls.build_quinn_server_config_with_alpns(&[alpn]).unwrap(),
        addr,
    )
    .unwrap();
    let client = quinn::Endpoint::client(addr).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(tls.cert_chain()[0].clone()).unwrap();
    let config = build_quinn_client_config_with_roots(roots, &[alpn]).unwrap();
    (listener, client, config)
}

#[tokio::test]
async fn dial_and_accept_reject_mismatched_protocols() {
    for alpn in [ALPN_H3, ALPN_MOQT_22, &b"other"[..]] {
        let (listener, client, config) = endpoints(alpn);
        let addr = listener.local_addr().unwrap();
        let url = Url::parse("https://localhost/").unwrap();
        let dial = async {
            let result = match alpn {
                ALPN_H3 => {
                    MoqTransportSession::connect_raw_quic_addr(
                        &client,
                        config,
                        addr,
                        "localhost",
                        &url,
                    )
                    .await
                }
                ALPN_MOQT_22 => {
                    MoqTransportSession::connect_webtransport_addr(
                        &client,
                        config,
                        addr,
                        "localhost",
                        &url,
                    )
                    .await
                }
                _ => {
                    let conn = client
                        .connect_with(config, addr, "localhost")
                        .unwrap()
                        .await
                        .unwrap();
                    let e = conn.closed().await;
                    assert!(matches!(e, quinn::ConnectionError::ApplicationClosed(_)));
                    return;
                }
            };
            assert!(matches!(result, Err(MoqTransportError::UnsupportedAlpn(_))));
        };
        let accept = async {
            let conn = listener.accept().await.unwrap().await.unwrap();
            if alpn == b"other" {
                assert!(matches!(
                    MoqTransportSession::accept(conn).await,
                    Err(MoqTransportError::UnsupportedAlpn(_))
                ));
            } else {
                conn.closed().await;
            }
        };
        timeout(Duration::from_secs(4), async { tokio::join!(dial, accept) })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn stream_traits_flush_transport_prefix_once() {
    for alpn in [ALPN_H3, ALPN_MOQT_22] {
        let (listener, client, config) = endpoints(alpn);
        let addr = listener.local_addr().unwrap();
        let url = Url::parse("https://localhost/live").unwrap();
        let dial = async {
            if alpn == ALPN_H3 {
                MoqTransportSession::connect_webtransport_addr(
                    &client,
                    config,
                    addr,
                    "localhost",
                    &url,
                )
                .await
            } else {
                MoqTransportSession::connect_raw_quic_addr(&client, config, addr, "localhost", &url)
                    .await
            }
        };
        let accept =
            async { MoqTransportSession::accept_incoming(listener.accept().await.unwrap()).await };
        let (tx, rx) = tokio::join!(dial, accept);
        let tx = tx.unwrap();
        let rx = rx.unwrap();
        assert_eq!(tx.authority(), Some("localhost"));
        assert_eq!(tx.connect_url(), Some(&url));
        assert_eq!(tx.stable_id(), tx.clone().stable_id());
        assert!(tx.rtt() < Duration::from_secs(30));
        assert!(rx.close_reason().is_none());
        for early_flush in [false, true] {
            let mut send = tx.open_uni().await.unwrap();
            if early_flush {
                send.flush().await.unwrap();
            }
            AsyncWriteExt::write_all(&mut send, b"first").await.unwrap();
            assert_eq!(send.write(b"!").await.unwrap(), 1);
            send.shutdown().await.unwrap();
            let mut recv = rx.accept_uni().await.unwrap();
            assert_eq!(recv.id(), send.id());
            let mut one = [0];
            assert_eq!(recv.read(&mut one).await.unwrap(), Some(1));
            assert_eq!(one, [b'f']);
            let mut rest = Vec::new();
            AsyncReadExt::read_to_end(&mut recv, &mut rest)
                .await
                .unwrap();
            assert_eq!(rest, b"irst!");
            assert_eq!(send.stopped().await.unwrap(), None);
            assert!(send.write_all(b"late").await.is_err());
        }
        let mut send = tx.open_uni().await.unwrap();
        send.write_all(b"ab").await.unwrap();
        send.finish().await.unwrap();
        assert!(matches!(
            rx.accept_uni().await.unwrap().read_exact(&mut [0; 3]).await,
            Err(MoqTransportError::UnexpectedEof)
        ));
        let mut send = tx.open_uni().await.unwrap();
        send.write_chunk(Bytes::from_static(b"abc")).await.unwrap();
        send.finish().await.unwrap();
        assert!(matches!(
            rx.accept_uni().await.unwrap().read_to_end(2).await,
            Err(MoqTransportError::ReadTooLong(2))
        ));
        let raw_code = if alpn == ALPN_H3 {
            wt_error_to_http3(7)
        } else {
            7
        };
        tx.inner
            .conn
            .close(quinn::VarInt::from_u64(raw_code).unwrap(), b"shutdown");
        assert_eq!(rx.closed().await.session_close(), Some((7, "shutdown")));
        assert_eq!(
            rx.close_reason().unwrap().session_close(),
            Some((7, "shutdown"))
        );
        assert!(rx.open_uni().await.is_err());
        assert!(rx.open_bi().await.is_err());
        assert!(rx.accept_bi().await.is_err());
        assert!(rx.accept_uni().await.is_err());
        assert!(tx.closed().await.session_close().is_none());
    }
}

#[tokio::test]
async fn literal_targets_and_missing_hosts() {
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let target = resolve_url_target(&ep, &Url::parse("https://[::1]/").unwrap())
        .await
        .unwrap();
    assert_eq!(target, ("[::1]:443".parse().unwrap(), "::1".to_owned()));
    assert!(
        resolve_url_target(&ep, &Url::parse("file:///root").unwrap())
            .await
            .is_err()
    );
    assert!(FingerprintVerifier::from_hex("bad").is_err());
    assert!(FingerprintVerifier::from_hex(&"ff".repeat(32)).is_ok());
}

#[test]
fn transport_errors_preserve_stop_reset_and_non_wt_codes() {
    let mode = MoqTransportMode::WebTransport;
    let code = quinn::VarInt::from_u64(wt_error_to_http3(7)).unwrap();
    let err = map_write_error(mode, quinn::WriteError::Stopped(code));
    assert_eq!(err.stream_stopped_code(), Some(7));
    assert_eq!(err.stream_reset_code(), None);
    let err = map_read_error(mode, quinn::ReadError::Reset(code));
    assert_eq!(err.stream_stopped_code(), None);
    assert_eq!(err.stream_reset_code(), Some(7));
    assert!(matches!(
        map_write_error(mode, quinn::WriteError::Stopped(3u32.into())),
        MoqTransportError::Http3StreamError(3)
    ));
    assert!(matches!(
        map_read_error(mode, quinn::ReadError::Reset(3u32.into())),
        MoqTransportError::Http3StreamError(3)
    ));
    assert!(matches!(
        map_write_error(
            mode,
            quinn::WriteError::ConnectionLost(quinn::ConnectionError::LocallyClosed)
        ),
        MoqTransportError::Connection(_)
    ));
    assert!(matches!(
        map_read_error(mode, quinn::ReadError::ClosedStream),
        MoqTransportError::ClosedStream
    ));
}
