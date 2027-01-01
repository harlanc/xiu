use commonlib::{auth::*, http::*, trace::*};

#[test]
fn token_carriers_and_directional_authentication() {
    let stream = "live".to_owned();
    let auth = Auth::new(
        String::new(),
        "reader".into(),
        Some("writer".into()),
        AuthAlgorithm::Simple,
        AuthType::Push,
    );
    auth.authenticate(&stream, &None, true).unwrap();
    assert_eq!(
        auth.authenticate(&stream, &None, false)
            .unwrap_err()
            .to_string(),
        "no token found."
    );
    for header in ["Basic writer", "Bearer"] {
        assert_eq!(
            get_secret(&SecretCarrier::Bearer(header.into()))
                .unwrap_err()
                .to_string(),
            "invalid token format."
        );
    }
    let query = Some(SecretCarrier::Query("flag&token=writer".into()));
    auth.authenticate(&stream, &query, false).unwrap();
    let bearer = Some(SecretCarrier::Bearer("Bearer reader".into()));
    assert_eq!(
        auth.authenticate(&stream, &bearer, false)
            .unwrap_err()
            .to_string(),
        "token is not correct."
    );
    // The legacy digest includes the stream name, so a token cannot be reused on another stream.
    let auth = Auth::new(
        "test".into(),
        String::new(),
        None,
        AuthAlgorithm::Md5,
        AuthType::Both,
    );
    let token = Some(SecretCarrier::Bearer(format!(
        "Bearer {:x}",
        md5::compute("testlive")
    )));
    auth.authenticate(&stream, &token, true).unwrap();
    assert!(auth
        .authenticate(&"other".to_owned(), &token, true)
        .is_err());
}

#[test]
fn request_and_response_preserve_extension_headers() {
    let input = "GET /health?flag&verbose=yes HTTP/1.1\r\nHost: [::1]:8080\r\nX-Trace-Id: test.id\r\nMalformed\r\n\r\n";
    let req = HttpRequest::unmarshal(input).unwrap();
    assert_eq!(req.uri.schema.to_string(), "unknown");
    assert_eq!(req.uri.marshal(), "/health?flag&verbose=yes");
    assert_eq!(req.query_pairs.len(), 1);
    assert_eq!(req.uri.port, Some(8080));
    let key = "X-Trace-Id".to_owned();
    let trace = extract_or_next_trace_id(req.get_header(&key).map(String::as_str));
    assert_eq!(format!("{trace:?}"), "test.id");
    let local = TraceId::next();
    assert_eq!(format!("{local:?}"), local.as_str());
    let response =
        HttpResponse::unmarshal("HTTP/1.1 204 OK\r\nX-Trace-Id: test.id\r\nMalformed\r\n\r\n")
            .unwrap();
    assert_eq!(response.get_header(&key), req.get_header(&key));
    assert!(response.body.is_none());
    assert!(HttpRequest::unmarshal("OPTIONS rtsp://[::1] RTSP/1.0\r\n\r\n").is_none());
    assert_eq!(Schema::WEBRTC.to_string(), "");
    assert_eq!(
        HttpResponse::unmarshal("HTTP/1.1 x\r\n\r\n")
            .unwrap()
            .status_code,
        0
    );
    assert!(HttpResponse::unmarshal("HTTP/1.1 200 OK\r\n").is_none());
}
