use bytes::Buf;
use commonlib::errors::{AuthError, AuthErrorValue};
use rtmp::{
    chunk::errors::{PackError, PackErrorValue, UnpackError, UnpackErrorValue},
    handshake::errors::{DigestError, DigestErrorValue, HandshakeError, HandshakeErrorValue},
    messages::errors::{MessageError, MessageErrorValue},
    netconnection::errors::NetConnectionError,
    netstream::errors::{NetStreamError, NetStreamErrorValue},
    protocol_control_messages::errors::{ControlMessagesError, ProtocolControlMessageReaderError},
    relay::errors::{ClientError, PushClientErrorValue},
    session::errors::{SessionError, SessionErrorValue},
    user_control_messages::errors::{EventMessagesError, EventMessagesErrorValue},
    utils::RtmpUrlParser,
};
use std::{
    io,
    time::{Duration, UNIX_EPOCH},
};
use xflv::amf0::errors::{Amf0ReadError, Amf0ReadErrorValue, Amf0WriteError, Amf0WriteErrorValue};

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "peer closed")
}
fn short() -> bytes::TryGetError {
    (&[1u8][..]).try_get_u32().unwrap_err()
}
fn long_string() -> Amf0WriteError {
    Amf0WriteErrorValue::NormalStringTooLong.into()
}
fn wrong_type() -> Amf0ReadError {
    Amf0ReadErrorValue::WrongType.into()
}

#[test]
fn session_diagnostics_preserve_protocol_layer_and_root_cause() {
    let cases: [(SessionError, &str); 16] = [
        (closed().into(), "net io error: peer closed"),
        (
            long_string().into(),
            "amf0 write error: normal string too long",
        ),
        (
            UnpackError::from(UnpackErrorValue::CannotParse).into(),
            "unpack error: cannot parse",
        ),
        (
            MessageError::from(wrong_type()).into(),
            "message error: amf0 read error: wrong type",
        ),
        (
            ControlMessagesError::from(closed()).into(),
            "control message error: io error: peer closed",
        ),
        (
            NetConnectionError::from(wrong_type()).into(),
            "net connection error: amf0 read error: wrong type",
        ),
        (
            NetConnectionError::from(long_string()).into(),
            "net connection error: amf0 write error: normal string too long",
        ),
        (
            NetConnectionError::from(PackError::from(closed())).into(),
            "net connection error: pack error: io error: peer closed",
        ),
        (
            NetStreamError::from(long_string()).into(),
            "net stream error: amf0 write error: normal string too long",
        ),
        (
            NetStreamError::from(PackError::from(closed())).into(),
            "net stream error: pack error: io error: peer closed",
        ),
        (
            NetStreamError {
                value: NetStreamErrorValue::InvalidMaxChunkSize { chunk_size: 0 },
            }
            .into(),
            "net stream error: invalid max chunk size: 0",
        ),
        (
            EventMessagesError::from(long_string()).into(),
            "event messages error: amf0 write error: normal string too long",
        ),
        (
            EventMessagesError::from(closed()).into(),
            "event messages error: io error: peer closed",
        ),
        (
            PackError::from(PackErrorValue::NotExistHeader).into(),
            "pack error: not exist header",
        ),
        (
            HandshakeError::from(closed()).into(),
            "handshake error: io error: peer closed",
        ),
        (
            AuthError {
                value: AuthErrorValue::NoTokenFound,
            }
            .into(),
            "Auth err: no token found.",
        ),
    ];
    for (err, expected) in cases {
        assert_eq!(err.to_string(), expected);
    }
}

#[test]
fn session_failures_distinguish_rejection_timeout_and_normal_end() {
    use SessionErrorValue::*;
    for (value, expected) in [
        (Timeout, "timeout"),
        (Amf0ValueCountNotCorrect, "count"),
        (Amf0ValueTypeNotCorrect, "type"),
        (NoAppName, "app name"),
        (NoMediaDataReceived, "media data"),
        (Finish, "finished"),
        (PublishRejected("busy".into()), "publish rejected: busy"),
    ] {
        assert!(SessionError { value }.to_string().contains(expected));
    }
}

#[test]
fn short_read_errors_keep_the_underlying_size_diagnostic() {
    let reason = short().to_string();
    for err in [
        UnpackError::from(short()).to_string(),
        MessageError::from(short()).to_string(),
        HandshakeError::from(short()).to_string(),
        MessageError::from(ProtocolControlMessageReaderError::from(short())).to_string(),
        MessageError::from(EventMessagesError::from(short())).to_string(),
    ] {
        assert!(err.ends_with(&format!("need more data: {reason}")));
    }
}

#[test]
fn state_and_handshake_failures_are_distinguishable() {
    for (err, reason) in [
        (
            UnpackError::from(UnpackErrorValue::UnknowReadState).to_string(),
            "read state",
        ),
        (
            UnpackError::from(UnpackErrorValue::EmptyChunks).to_string(),
            "empty chunks",
        ),
        (
            PackError::from(PackErrorValue::UnknowReadState).to_string(),
            "read state",
        ),
        (
            MessageError::from(MessageErrorValue::UnknowReadState).to_string(),
            "read state",
        ),
        (
            MessageError::from(MessageErrorValue::UnknowMessageType).to_string(),
            "message type",
        ),
        (
            EventMessagesError {
                value: EventMessagesErrorValue::UnknowEventMessageType,
            }
            .to_string(),
            "event message type",
        ),
        (
            HandshakeError::from(HandshakeErrorValue::DigestNotFound).to_string(),
            "Digest not found",
        ),
        (
            HandshakeError::from(HandshakeErrorValue::S0VersionNotCorrect).to_string(),
            "s0 version",
        ),
        (
            HandshakeError::from(
                UNIX_EPOCH
                    .duration_since(UNIX_EPOCH + Duration::from_secs(1))
                    .unwrap_err(),
            )
            .to_string(),
            "system time error",
        ),
        (ClientError::from(closed()).to_string(), "peer closed"),
        (
            ClientError::from(tokio::sync::broadcast::error::RecvError::Closed).to_string(),
            "receive error",
        ),
        (
            ClientError {
                value: PushClientErrorValue::SendError,
            }
            .to_string(),
            "send error",
        ),
    ] {
        assert!(err.contains(reason), "{err}");
    }
    for (value, reason) in [
        (DigestErrorValue::CannotGenerate, "generate"),
        (DigestErrorValue::UnknowSchema, "schema"),
        (DigestErrorValue::DigestLengthNotCorrect, "length"),
    ] {
        let err = HandshakeError::from(DigestError::from(value));
        assert!(err.to_string().starts_with("digest error:"));
        assert!(err.to_string().contains(reason));
    }
}

#[test]
fn relay_urls_validate_components_and_preserve_query_and_explicit_port() {
    for bad in [
        "http://example.org/app/key",
        "rtmp://example.org/app",
        "rtmp://example.org/a/b/c",
    ] {
        assert!(RtmpUrlParser::new(bad.to_owned())
            .parse_url()
            .unwrap_err()
            .to_string()
            .contains("not valid"));
    }
    for (addr, port) in [("localhost", "1935"), ("localhost:5000", "5000")] {
        let mut url = RtmpUrlParser::new(format!("rtmp://{addr}/live/demo?flag&token=test"));
        url.parse_url().unwrap();
        url.append_port("1935".into());
        assert_eq!(url.host_with_port, format!("localhost:{port}"));
        assert_eq!(url.port.as_deref(), Some(port));
        assert_eq!(url.app_name, "live");
        assert_eq!(url.stream_name, "demo");
        assert_eq!(url.query.as_deref(), Some("flag&token=test"));
    }
}

#[test]
fn byte_dumps_wrap_full_rows_and_honor_array_limits() {
    // Run with uncaptured stdout so we can check the public print helpers as a user sees them.
    const CHILD: &str = "XIU_DUMP_SAMPLE";
    if std::env::var_os(CHILD).is_some() {
        use rtmp::utils::print::{print, print2, print_array, printu8};
        let data = bytes::BytesMut::from(&(0u8..17).collect::<Vec<_>>()[..]);
        print(data.clone());
        print2("payload", data.clone());
        printu8(data.clone());
        print_array(&data, 16);
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "byte_dumps_wrap_full_rows_and_honor_array_limits",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let row = "00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F \n";
    assert_eq!(stdout.matches(row).count(), 3);
    assert_eq!(stdout.matches(&format!("{row}10 ")).count(), 2);
    assert!(stdout.contains("payload:17\n"));
    assert!(stdout.contains("12 13 14 15 \n16 "));
}
