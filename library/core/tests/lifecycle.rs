use bytes::Bytes;
use std::{sync::Arc, time::Duration};
use xiu_core::{
    hub::Hub,
    io::VectoredPacketQueue,
    media::*,
    ring::{GopRingBuffer, LagPolicy},
};

#[test]
fn rational_conversion_reports_invalid_timebases_and_overflow() {
    let invalid = Rational { num: 0, den: 1 };
    assert_eq!(
        Rational::checked_rescale(1, invalid, Rational::US)
            .unwrap_err()
            .to_string(),
        "zero media clock rate"
    );
    assert_eq!(
        Rational::checked_rescale(i64::MIN, Rational::US, Rational::US).unwrap(),
        i64::MIN
    );
    assert_eq!(
        Rational::checked_rescale(i64::MAX, Rational::MS, Rational::US)
            .unwrap_err()
            .to_string(),
        "media timestamp overflow"
    );
}

#[tokio::test]
async fn metadata_updates_and_idle_closure() {
    let ring = GopRingBuffer::new(8);
    let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
    let reader = ring.subscribe(policy);
    let metadata = Arc::new(MediaFrame {
        pts_us: 0,
        dts_us: 0,
        payload: FramePayload::MetaData {
            properties: Default::default(),
        },
    });
    assert_eq!(metadata.byte_len(), 0);
    ring.set_metadata(metadata.clone());
    let tracks = reader.tracks();
    assert!(Arc::ptr_eq(tracks.metadata.as_ref().unwrap(), &metadata));
    ring.set_metadata(metadata);
    assert_eq!(reader.tracks().version, tracks.version);
    assert!(!ring.try_close_if_idle());
    drop(reader);
    assert!(ring.try_close_if_idle());
    assert!(ring.try_subscribe(policy).is_none());
}

#[tokio::test]
async fn ranked_snapshots_prioritize_reader_count_then_traffic() {
    let hub = Hub::new();
    let mut publishers = Vec::new();
    for name in ["first", "second", "third"] {
        let key = StreamKey::new("app", name).unwrap();
        publishers.push(hub.publish(key, "rtmp", 8, None).await.unwrap());
    }
    let ring = &publishers[2].stream.ring;
    ring.set_video_config(VideoCodecConfig::Av1 {
        seq_header_obu: Bytes::new(),
        raw_av1c: Bytes::new(),
        width: 640,
        height: 360,
    });
    ring.set_audio_config(AudioCodecConfig::G711 {
        is_alaw: false,
        sample_rate: 8000,
        channels: 1,
    });
    ring.push(Arc::new(MediaFrame {
        pts_us: 0,
        dts_us: 0,
        payload: FramePayload::Audio {
            codec: AudioCodec::Pcmu,
            data: Bytes::from_static(b"x"),
        },
    }));
    let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
    let reader = publishers[1].stream.ring.subscribe(policy);
    let top = hub.snapshot_streams(Some(2));
    assert_eq!(top.len(), 2);
    assert_eq!(top[0].stream, "second");
    assert_eq!(top[1].stream, "third");
    assert_eq!(top[1].audio.as_ref().unwrap().codec, "pcmu");
    assert_eq!(top[1].video.as_ref().unwrap().codec, "av1");
    drop(reader);
    assert_eq!(hub.snapshot_streams(Some(1))[0].stream, "third");
}

#[tokio::test]
async fn empty_and_stalled_vectored_writes() {
    let mut queue = VectoredPacketQueue::new();
    let (mut tx, _rx) = tokio::io::duplex(1);
    let delay = Duration::from_millis(50);
    assert_eq!(queue.flush_vectored(&mut tx, delay).await.unwrap(), 0);
    queue.push(Bytes::from_static(b"two"));
    assert_eq!(
        queue
            .flush_vectored(&mut tx, delay)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
}
