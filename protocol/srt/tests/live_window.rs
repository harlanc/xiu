use bytes::Bytes;
use std::time::{Duration, Instant};
use xsrt::{
    handshake::NegotiatedSession,
    packet::*,
    transport::{LiveReceiver, LiveSender},
};

fn session() -> NegotiatedSession {
    let start = SeqNumber::new(0x7fff_fff0).unwrap();
    NegotiatedSession {
        local_socket_id: 1,
        peer_socket_id: 2,
        peer_addr: "127.0.0.1:9000".parse().unwrap(),
        init_send_seq: start,
        init_recv_seq: start,
        max_packet_size: 1500,
        max_flow_window: 64,
        max_ts_payload_size: 188,
        recv_latency_ms: 20,
        send_latency_ms: 20,
        peer_flags: SrtShakeFlags::REXMITFLG | SrtShakeFlags::NAKREPORT | SrtShakeFlags::TLPKTDROP,
        raw_stream_id: None,
        stream_id: None,
        crypto: None,
    }
}

#[test]
fn ack_and_loss_feedback_across_sequence_rollover() {
    let s = session();
    let mut tx = LiveSender::new(&s);
    let now = Instant::now();
    let (mut data, mut ctrl) = (vec![], vec![]);
    let first = tx.next_seq();
    tx.send_payload(now, 0, Bytes::new(), &s, &mut data, &mut ctrl)
        .unwrap();
    assert!(data.is_empty());
    tx.send_payload(
        now,
        0,
        Bytes::from(vec![42; 188 * 65]),
        &s,
        &mut data,
        &mut ctrl,
    )
    .unwrap();
    assert_eq!(data.len(), 65);
    assert_eq!(tx.next_seq(), first + 65);
    assert!(tx.dropped_packets() > 0 && tx.in_flight() <= 64);
    assert!(tx.next_wakeup().is_some());
    let ack = AckControlInfo::Lite {
        ack_seq: first + 60,
    };
    assert!(tx.on_ack(1, &ack).is_none());
    assert_eq!(tx.oldest_unacked_seq(), first + 60);
    data.clear();
    ctrl.clear();
    tx.on_nak(
        2,
        &[
            LossRange::new(first + 8, first),
            LossRange::single(first),
            LossRange::new(first + 1, first + 70),
            LossRange::single(first + 80),
        ],
        &mut data,
        &mut ctrl,
    );
    assert_eq!(tx.retransmitted_packets(), 5);
    assert_eq!(data.len(), 5);
    for (i, raw) in data.iter().enumerate() {
        let packet = DataPacket::parse(raw).unwrap();
        assert_eq!(packet.seq_number, first + 60 + i as u32);
        assert!(packet.retransmitted);
    }
    assert!(
        matches!(ctrl.last().unwrap().control_type,ControlType::DropReq{first_seq,last_seq,..} if first_seq==first && last_seq==first+59)
    );
    tx.poll_timers(now + Duration::from_secs(1), 1_000_000, &mut ctrl);
    assert_eq!(tx.in_flight(), 0);
    assert_eq!(tx.next_wakeup(), None);
    data.clear();
    tx.on_nak(3, &[LossRange::single(first)], &mut data, &mut ctrl);
    assert!(data.is_empty());
}

#[test]
fn receiver_skips_dropped_packets_and_delivers_each_frame_once() {
    let s = session();
    let now = Instant::now();
    let mut rx = LiveReceiver::new(now, &s);
    let first = s.init_recv_seq;
    let mut data = vec![];
    let mut ctrl = vec![];
    let initial_var = rx.rtt_var_us();
    rx.on_ack_ack(now, 123);
    assert_eq!(rx.rtt_var_us(), initial_var);
    let packet = |n: u32| {
        let mut pkt = DataPacket::parse(&Bytes::from_static(&[0; 16])).unwrap();
        pkt.seq_number = first + n;
        pkt.payload = Bytes::from(vec![n as u8]);
        pkt.timestamp = n * 1000;
        pkt
    };
    let mut encrypted = packet(0);
    encrypted.encryption = DataEncryption::Even;
    assert!(s.open_data_packet(&mut encrypted).is_err());
    for n in [0, 2, 2, 3, 500] {
        rx.on_data_packet(now, 0, packet(n), &mut ctrl, &mut data);
    }
    assert_eq!(rx.contig_seq(), first + 1);
    assert!(rx.next_wakeup(now).is_some());
    rx.on_drop_req(first + 1, first + 1, &mut data);
    assert_eq!(rx.contig_seq(), first + 4);
    rx.poll_timers(
        now + Duration::from_millis(100),
        100_000,
        &mut ctrl,
        &mut data,
    );
    rx.on_data_packet(now, 0, packet(1), &mut ctrl, &mut data);
    rx.on_drop_req(first + 4, first + 7, &mut data);
    rx.on_drop_req(first, first + 1, &mut data);
    assert_eq!(rx.contig_seq(), first + 8);
    rx.on_data_packet(now, 0, packet(80), &mut ctrl, &mut data);
    rx.drain_on_shutdown(&mut data);
    let frames: Vec<_> = data.iter().map(|(_, frame)| frame[0]).collect();
    assert_eq!(frames, [0, 2, 3, 80]);
}

#[tokio::test]
async fn server_rejects_invalid_addresses_and_busy_udp_ports() {
    use xiu_core::hub::Hub;
    use xsrt::{config::SrtConfig, srt::SrtServer};
    let busy = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for bind in ["not-an-ip", "127.0.0.1"] {
        let config = SrtConfig {
            enabled: true,
            bind: bind.into(),
            port: busy.local_addr().unwrap().port(),
            ..Default::default()
        };
        let server = SrtServer::new(config, Hub::new(), None).unwrap();
        assert!(server.run().await.is_err());
    }
}
