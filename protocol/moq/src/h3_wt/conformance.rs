use super::*;
use crate::tls::{build_quinn_client_config_for_fingerprints, MoqTlsIdentity, ALPN_H3};
use tokio::time::timeout;

#[test]
fn canonical_huffman_table_matches_all_encoder_symbols() {
    // Rebuild the compile-time table and verify each code including EOS.
    let table = HuffmanTable::build();
    for (symbol, &(code, len)) in table.codes.iter().enumerate() {
        assert_eq!(len, HUFFMAN_BIT_LENS[symbol]);
        let mut node = 0;
        for i in (0..len).rev() {
            node = table.trie[node as usize][((code >> i) & 1) as usize];
        }
        assert_eq!(node, -1 - symbol as i16);
    }
    assert_eq!(table.codes[256], (0x3fff_ffff, 30));
}

#[test]
fn static_qpack_only_with_bounded_integer_and_field_sizes() {
    for raw in [&[0, 1][..], &[0, 0, 0x80], &[0, 0, 0x40], &[0, 0, 0x10]] {
        assert_eq!(
            qpack_decode_headers(raw).unwrap_err().h3_code(),
            QPACK_DECOMPRESSION_FAILED
        );
    }
    let mut too_many = vec![0, 0];
    too_many.extend(vec![0xcf; MAX_QPACK_FIELD_LINES + 1]);
    assert!(qpack_decode_headers(&too_many).is_err());
    assert!(decode_prefix_int(&[255; 12], &mut 0, 7).is_err());
    let mut fields = http::HeaderMap::new();
    let url = Url::parse("http://localhost/").unwrap();
    for n in [256, MAX_H3_HEADERS_LEN] {
        fields.insert("x-extra", "a".repeat(n).parse().unwrap());
        let block = qpack_encode_connect_request(&url, &[], &fields).unwrap();
        if n == 256 {
            let decoded = qpack_decode_headers(&block).unwrap();
            assert!(decoded.contains(&("x-extra".into(), "a".repeat(n))));
            assert_eq!(
                WtConnectRequest::from_headers(&decoded).unwrap().authority,
                "localhost"
            );
        } else {
            assert!(qpack_decode_headers(&block).is_err());
        }
    }
    fields.insert("x-extra", http::HeaderValue::from_bytes(&[0xff]).unwrap());
    assert_eq!(
        qpack_encode_connect_request(&url, &[], &fields)
            .unwrap_err()
            .h3_code(),
        H3_MESSAGE_ERROR
    );
    assert!(
        qpack_encode_connect_request(&Url::parse("file:///root").unwrap(), &[], &fields).is_err()
    );
    for status in [200, 400, 403, 404, 500, 503, 429] {
        let response = qpack_encode_connect_response(status, None, true);
        let fields = qpack_decode_headers(&response).unwrap();
        assert_eq!(fields[0], (":status".into(), status.to_string()));
        assert_eq!(
            fields[1],
            ("sec-webtransport-http3-draft".into(), "draft02".into())
        );
    }
}

#[test]
fn structured_field_protocols_and_utf8_close_reasons() {
    let item = r#"moq"draft\edition"#;
    assert_eq!(
        parse_sf_string_item(&format_sf_string_item(item)).unwrap(),
        item
    );
    assert_eq!(
        parse_sf_string_list(r#""one";v="comma, \"quote\"", "two""#).unwrap(),
        ["one", "two"]
    );
    for input in [
        " ",
        "one",
        "\"one\",\"two\"",
        "\"x\"\n",
        "\"x\\",
        "\"x\\z\"",
        "\"x\t\"",
        "\"x",
    ] {
        assert!(parse_sf_string_item(input).is_err(), "{input}");
    }
    assert_eq!(truncate_utf8("abc🎥", 5), "abc");
    for raw in [&[0x40][..], &[1, 0x40]] {
        assert_eq!(
            decode_h3_settings(raw).unwrap_err().h3_code(),
            H3_SETTINGS_ERROR
        );
    }
}

#[test]
fn extended_connect_rejects_invalid_pseudo_headers() {
    let url = Url::parse("https://localhost/live").unwrap();
    let fields = qpack_decode_headers(
        &qpack_encode_connect_request(&url, &[], &Default::default()).unwrap(),
    )
    .unwrap();
    WtConnectRequest::from_headers(&fields).unwrap();
    for (name, val) in [
        (":method", "POST"),
        (":protocol", "udp"),
        (":path", "live"),
        (":authority", ""),
        (":authority", "["),
    ] {
        let mut bad = fields.clone();
        bad.iter_mut().find(|(k, _)| k == name).unwrap().1 = val.into();
        assert!(WtConnectRequest::from_headers(&bad).is_err());
    }
    for (name, pos) in [
        (":status", 0),
        (":method", 0),
        ("x-extra", 0),
        ("X-Extra", fields.len()),
    ] {
        let mut bad = fields.clone();
        bad.insert(pos, (name.into(), "test".into()));
        assert!(WtConnectRequest::from_headers(&bad).is_err());
    }
}

struct Peers {
    _server: quinn::Endpoint,
    _client: quinn::Endpoint,
    server: quinn::Connection,
    client: quinn::Connection,
}

impl Peers {
    async fn new() -> Self {
        let identity = MoqTlsIdentity::generate_self_signed(&[]).unwrap();
        let config = build_quinn_client_config_for_fingerprints(
            vec![*identity.sha256_fingerprint()],
            &[ALPN_H3],
        )
        .unwrap();
        let local = "127.0.0.1:0".parse().unwrap();
        let listener =
            quinn::Endpoint::server(identity.build_quinn_server_config().unwrap(), local).unwrap();
        let endpoint = quinn::Endpoint::client(local).unwrap();
        let dial = endpoint
            .connect_with(config, listener.local_addr().unwrap(), "localhost")
            .unwrap();
        let (client, server) = tokio::join!(dial, async { listener.accept().await.unwrap().await });
        Self {
            server: server.unwrap(),
            client: client.unwrap(),
            _server: listener,
            _client: endpoint,
        }
    }
    async fn uni(&self, bytes: &[u8]) {
        let mut send = self.client.open_uni().await.unwrap();
        send.write_all(bytes).await.unwrap();
        send.finish().unwrap();
    }
    async fn incoming(&self, bytes: &[u8]) -> quinn::RecvStream {
        self.uni(bytes).await;
        timeout(Duration::from_secs(3), self.server.accept_uni())
            .await
            .unwrap()
            .unwrap()
    }
}

fn varints(values: &[u64]) -> Vec<u8> {
    let mut b = Vec::new();
    for &v in values {
        encode_varint(v, &mut b).unwrap();
    }
    b
}

#[tokio::test]
async fn fragmented_headers_skip_extensions_and_enforce_frame_limits() {
    let peers = Peers::new().await;
    let mut b = encode_h3_frame(31, &[0; 1025]).to_vec();
    b.extend(encode_h3_frame(H3_FRAME_HEADERS, b"headers"));
    let mut recv = peers.incoming(&b).await;
    assert_eq!(
        read_first_headers_frame(&mut recv, None).await.unwrap(),
        b"headers"
    );
    assert_eq!(read_stream_varint(&mut recv).await.unwrap(), None);
    for (raw, code) in [
        (varints(&[H3_FRAME_HEADERS, 65537]), H3_MESSAGE_ERROR),
        (varints(&[H3_FRAME_DATA, 0]), H3_FRAME_UNEXPECTED),
        (varints(&[31, 65537]), H3_GENERAL_PROTOCOL_ERROR),
        (varints(&[31, 1]), H3_GENERAL_PROTOCOL_ERROR),
        (varints(&[1, 5]), H3_GENERAL_PROTOCOL_ERROR),
        (vec![0x40], H3_GENERAL_PROTOCOL_ERROR),
    ] {
        let mut r = peers.incoming(&raw).await;
        assert_eq!(
            read_first_headers_frame(&mut r, None)
                .await
                .unwrap_err()
                .h3_code(),
            code
        );
    }
}

#[tokio::test]
async fn settings_must_be_first_bounded_complete_and_support_webtransport() {
    for (fields, code) in [
        (vec![0, 1, 0], 0x010a),
        (vec![0, 4, 16385], H3_SETTINGS_ERROR),
        (vec![0, 4, 1], H3_GENERAL_PROTOCOL_ERROR),
        (vec![0, 4, 0], H3_GENERAL_PROTOCOL_ERROR),
    ] {
        let p = Peers::new().await;
        p.uni(&varints(&fields)).await;
        let e = timeout(
            Duration::from_secs(3),
            exchange_h3_settings(&p.server, true),
        )
        .await
        .unwrap()
        .err()
        .unwrap();
        assert_eq!(e.h3_code(), code);
    }
    for id in [H3_STREAM_QPACK_ENCODER, H3_STREAM_QPACK_DECODER] {
        let p = Peers::new().await;
        for _ in 0..2 {
            p.uni(&varints(&[id])).await;
        }
        let err = timeout(
            Duration::from_secs(3),
            exchange_h3_settings(&p.server, true),
        )
        .await
        .unwrap()
        .err()
        .unwrap();
        assert_eq!(err.h3_code(), H3_STREAM_CREATION_ERROR);
    }
}

#[tokio::test]
async fn duplicate_critical_streams_close_established_sessions() {
    for stream in [
        H3_STREAM_CONTROL,
        H3_STREAM_QPACK_ENCODER,
        H3_STREAM_QPACK_DECODER,
    ] {
        let p = Peers::new().await;
        let mut state = WtUniAcceptState {
            early_ready: VecDeque::new(),
            classifying: FuturesUnordered::new(),
            qpack_encoder: None,
            qpack_decoder: None,
        };
        for raw in [
            vec![],
            vec![1],
            varints(&[H3_STREAM_WEBTRANSPORT_UNI]),
            varints(&[H3_STREAM_WEBTRANSPORT_UNI, 4]),
        ] {
            let kind = classify_uni_stream(p.incoming(&raw).await).await;
            assert!(handle_post_handshake_uni(&mut state, 0, &p.server, kind).is_none());
        }
        for _ in 0..if stream == H3_STREAM_CONTROL { 1 } else { 2 } {
            assert!(p.server.close_reason().is_none());
            let kind = classify_uni_stream(p.incoming(&varints(&[stream])).await).await;
            assert!(handle_post_handshake_uni(&mut state, 0, &p.server, kind).is_none());
        }
        assert!(p.server.close_reason().is_some());
    }
}

#[tokio::test]
async fn bad_connect_response_status_and_protocol_fail_handshake() {
    for (headers, reason) in [
        (qpack_encode_connect_response(403, None, false), "403"),
        (
            qpack_encode_connect_response(200, Some("other"), false),
            "other",
        ),
        (Bytes::from_static(&[0, 0]), "missing :status"),
        (
            Bytes::from_static(&[0, 0, 0x5f, 9, 1, b'a']),
            "invalid :status",
        ),
    ] {
        let p = Peers::new().await;
        let url = Url::parse("https://localhost/").unwrap();
        let server = async {
            let _settings = exchange_h3_settings(&p.server, false).await.unwrap();
            let (mut send, mut recv) = p.server.accept_bi().await.unwrap();
            read_first_headers_frame(&mut recv, None).await.unwrap();
            send.write_all(&encode_h3_frame(1, &headers)).await.unwrap();
            send.finish().unwrap();
            p.server.closed().await
        };
        let (_, result) = timeout(Duration::from_secs(4), async {
            tokio::join!(server, connect_webtransport(&p.client, &url))
        })
        .await
        .unwrap();
        let err = result.err().unwrap();
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[tokio::test]
async fn offered_protocol_must_be_accepted_or_explicitly_omitted() {
    for offer in [&["other"][..], &[]] {
        let p = Peers::new().await;
        let url = Url::parse("https://localhost/").unwrap();
        p.uni(&encode_h3_control_settings_stream()).await;
        let (mut send, _recv) = p.client.open_bi().await.unwrap();
        let req = qpack_encode_connect_request(&url, offer, &Default::default()).unwrap();
        send.write_all(&encode_h3_frame(H3_FRAME_HEADERS, &req))
            .await
            .unwrap();
        let result = timeout(Duration::from_secs(4), accept_webtransport(&p.server))
            .await
            .unwrap();
        if offer.is_empty() {
            let state = result.unwrap();
            assert!(state.negotiated_protocol.is_none());
            for raw in [
                vec![],
                varints(&[H3_FRAME_WEBTRANSPORT_BI]),
                vec![1, 0],
                varints(&[H3_FRAME_WEBTRANSPORT_BI, 4]),
                varints(&[H3_FRAME_WEBTRANSPORT_BI, 0, 9]),
            ] {
                let (mut tx, _rx) = p.client.open_bi().await.unwrap();
                tx.write_all(&raw).await.unwrap();
                tx.finish().unwrap();
            }
            let (_, mut rx) = timeout(Duration::from_secs(4), state.accept_bi(&p.server))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rx.read_to_end(1).await.unwrap(), [9]);
        } else {
            assert!(matches!(result, Err(H3WtError::SubprotocolMismatch(_))));
        }
    }
}

#[tokio::test]
async fn capsule_listener_checks_frame_and_aggregate_limits() {
    let mut partial =
        encode_h3_frame(0, &varints(&[CAPSULE_CLOSE_WEBTRANSPORT_SESSION, 20000])).to_vec();
    partial.extend(varints(&[0, MAX_H3_DATA_FRAME_LEN as u64]));
    let malformed = encode_h3_frame(0, &varints(&[CAPSULE_CLOSE_WEBTRANSPORT_SESSION, 0])).to_vec();
    for data in [varints(&[0, 16385]), partial, malformed] {
        let p = Peers::new().await;
        let tracker = Arc::new(WtCloseTracker::default());
        spawn_capsule_listener(p.server.clone(), p.incoming(&data).await, tracker.clone());
        let err = timeout(Duration::from_secs(4), p.client.closed())
            .await
            .unwrap();
        assert!(
            matches!(err,quinn::ConnectionError::ApplicationClosed(ref close) if close.error_code.into_inner()==H3_MESSAGE_ERROR),
            "{err:?}"
        );
        assert_eq!(tracker.get(), None);
    }
}
