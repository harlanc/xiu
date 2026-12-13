//! URL path + MOQT `track_namespace` merging, lossless `.msf` suffix stripping,
//! `SUBSCRIBE_NAMESPACE` prefix matching, audio query preference, and `Auth` token extraction.

use commonlib::auth::SecretCarrier;
use xiu_core::media::{StreamKey, StreamKeyError};

use crate::wire::kvp::AuthToken;

/// Trailing broadcast suffix used by `moq.dev` clients (`moq-cli` / `@moq/watch` / `@moq/publish`)
/// to select standard IETF `moqt-22` + `MSF` + `LOC` mode.
pub const MSF_BROADCAST_SUFFIX: &str = ".msf";

/// Per-connection audio egress preference parsed from URL / `SETUP` query (`?audio=aac|opus`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum MoqAudioPreference {
    /// Zero-transcode passthrough of the stream's native audio track (`Opus` or `AAC`).
    #[default]
    Native,
    /// Request on-demand `Opus -> AAC` shared bridge (`?audio=aac`).
    Aac,
    /// Request on-demand `AAC -> Opus` shared bridge (`?audio=opus`).
    Opus,
}

/// Normalized connection-level routing & query metadata extracted after `SETUP`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectionRouteContext {
    /// Base URI path segments from WebTransport `:path` (or Raw QUIC `SETUP` `PATH`).
    pub base_segments: Vec<String>,
    /// Raw query string without leading `'?'` from WebTransport `:path` (or `SETUP` `PATH`).
    pub raw_query: Option<String>,
    /// Connection-level `SETUP` `AUTHORIZATION_TOKEN` fallback, if provided.
    pub setup_token: Option<AuthToken>,
    /// Optional `?audio=aac|opus` egress transcode override.
    pub audio_preference: MoqAudioPreference,
}

impl ConnectionRouteContext {
    /// Builds connection routing context from the transport connection path/query and peer `SETUP`.
    pub fn from_transport_and_setup(
        transport_path: &str,
        transport_query: Option<&str>,
        setup_path: Option<&str>,
        setup_token: Option<AuthToken>,
    ) -> Self {
        let (tp_path, tp_inline_q) = split_path_and_query(transport_path);
        let mut base_segments = split_clean_segments(tp_path);

        let mut setup_query = None;
        if let Some(sp) = setup_path {
            let (sp_path, sp_q) = split_path_and_query(sp);
            setup_query = sp_q.filter(|q| !q.is_empty()).map(str::to_owned);
            if base_segments.is_empty() {
                base_segments = split_clean_segments(sp_path);
            }
        }

        let raw_query = transport_query
            .filter(|q| !q.is_empty())
            .map(str::to_owned)
            .or_else(|| tp_inline_q.filter(|q| !q.is_empty()).map(str::to_owned))
            .or(setup_query);

        let audio_preference = raw_query
            .as_deref()
            .map(parse_audio_preference)
            .unwrap_or(MoqAudioPreference::Native);

        Self {
            base_segments,
            raw_query,
            setup_token,
            audio_preference,
        }
    }

    /// Resolves a peer's MOQT `track_namespace` against this connection's base URI path,
    /// stripping any trailing `.msf` suffix for `Hub` routing while keeping the exact wire
    /// `track_namespace` verbatim for responses and reverse `SUBSCRIBE` requests.
    pub fn resolve_namespace(
        &self,
        wire_namespace: &[String],
    ) -> Result<ResolvedMoqNamespace, StreamKeyError> {
        resolve_stream_namespace(&self.base_segments, wire_namespace)
    }

    /// Resolves the credential [`SecretCarrier`] for `commonlib::auth::Auth`:
    /// 1. Connection URL / `SETUP` `PATH` query string when it contains `token=...`;
    /// 2. Per-request `AUTHORIZATION_TOKEN (0x03)`;
    /// 3. Connection `SETUP` `AUTHORIZATION_TOKEN (0x03)`;
    /// 4. Any remaining non-empty connection query string (so `Auth` reports `NoTokenFound`).
    pub fn extract_secret_carrier(
        &self,
        request_token: Option<&AuthToken>,
    ) -> Option<SecretCarrier> {
        if let Some(q) = self.raw_query.as_deref() {
            if query_has_key(q, "token") {
                return Some(SecretCarrier::Query(q.to_owned()));
            }
        }
        if let Some(carrier) = request_token.and_then(auth_token_to_carrier) {
            return Some(carrier);
        }
        if let Some(carrier) = self.setup_token.as_ref().and_then(auth_token_to_carrier) {
            return Some(carrier);
        }
        self.raw_query
            .as_ref()
            .map(|q| SecretCarrier::Query(q.clone()))
    }

    /// Computes the `NAMESPACE (0x08)` suffix to advertise for `key` (`<stream>.msf`) when a
    /// client subscribes via `SUBSCRIBE_NAMESPACE (0x50)` with `namespace_prefix`.
    pub fn match_namespace_announcement(
        &self,
        namespace_prefix: &[String],
        key: &StreamKey,
    ) -> Option<Vec<String>> {
        match_subscribe_namespace_suffix(&self.base_segments, namespace_prefix, key)
    }
}

/// Resolved `<app>/<stream>` key paired with the peer's original wire `track_namespace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedMoqNamespace {
    /// Clean `xiu-core` stream key (`<app>/<stream>`, without `.msf`).
    pub stream_key: StreamKey,
    /// Original wire `track_namespace` sent by the peer, preserved verbatim on the MOQT wire.
    pub wire_namespace: Vec<String>,
    /// Whether `.msf` was stripped from the final stream segment.
    pub has_msf_suffix: bool,
}

/// Returns `true` if `track_namespace` targets a MOQT transport-reserved namespace (`"."` or `".session"`).
#[inline]
pub fn is_reserved_namespace(track_namespace: &[String]) -> bool {
    matches!(
        track_namespace.first().map(String::as_str),
        Some("." | ".session")
    )
}

/// Strips a trailing `.msf` suffix if and only if the remaining stem is non-empty.
#[inline]
pub fn strip_msf_suffix(segment: &str) -> (&str, bool) {
    match segment.strip_suffix(MSF_BROADCAST_SUFFIX) {
        Some(stem) if !stem.is_empty() => (stem, true),
        _ => (segment, false),
    }
}

/// Appends `.msf` to a stream name unless it already ends with `.msf`.
#[inline]
pub fn ensure_msf_suffix(stream: &str) -> String {
    if stream.ends_with(MSF_BROADCAST_SUFFIX) {
        stream.to_owned()
    } else {
        format!("{stream}{MSF_BROADCAST_SUFFIX}")
    }
}

/// Merges base URI path segments with MOQT `wire_namespace` into a [`ResolvedMoqNamespace`].
pub fn resolve_stream_namespace(
    base_segments: &[String],
    wire_namespace: &[String],
) -> Result<ResolvedMoqNamespace, StreamKeyError> {
    if is_reserved_namespace(wire_namespace) {
        return Err(StreamKeyError::InvalidSegment);
    }

    // Support minimal single-string namespaces like `["live/test.msf"]` while leaving
    // multi-segment tuples untouched so `StreamKey::new` still rejects illegal characters.
    let ns_expanded: Vec<&str> = if wire_namespace.len() == 1 && wire_namespace[0].contains('/') {
        let trimmed = wire_namespace[0].trim_matches('/');
        if trimmed.is_empty() {
            return Err(StreamKeyError::InvalidFormat);
        }
        trimmed.split('/').collect()
    } else {
        wire_namespace.iter().map(String::as_str).collect()
    };

    // Strip optional trailing `/publish` from built-in Web UI connection paths (e.g. `/live/test/publish`).
    let effective_base = match base_segments {
        [app, stream, tail] if tail == "publish" => &[app.clone(), stream.clone()][..],
        other => other,
    };

    // Deduplicate when connection URI already carries `/<app>/<stream>` AND the client also
    // repeats `[<app>, <stream>(.msf)]` in `track_namespace`.
    let merged: Vec<&str> = if effective_base.len() == 2
        && ns_expanded.len() == 2
        && effective_base[0] == ns_expanded[0]
        && strip_msf_suffix(&effective_base[1]).0 == strip_msf_suffix(ns_expanded[1]).0
    {
        ns_expanded
    } else {
        let mut v = Vec::with_capacity(effective_base.len() + ns_expanded.len());
        v.extend(effective_base.iter().map(String::as_str));
        v.extend(ns_expanded);
        v
    };

    if merged.len() != 2 {
        return Err(StreamKeyError::InvalidFormat);
    }

    let app = merged[0];
    if merged[1] == MSF_BROADCAST_SUFFIX {
        return Err(StreamKeyError::InvalidSegment);
    }
    let (stream_clean, has_msf_suffix) = strip_msf_suffix(merged[1]);
    let stream_key = StreamKey::new(app, stream_clean)?;

    Ok(ResolvedMoqNamespace {
        stream_key,
        wire_namespace: wire_namespace.to_vec(),
        has_msf_suffix,
    })
}

/// Matches an active `Hub` [`StreamKey`] against `(base_segments, namespace_prefix)` for
/// `SUBSCRIBE_NAMESPACE`, returning the non-empty relative suffix ending in `<stream>.msf`.
pub fn match_subscribe_namespace_suffix(
    base_segments: &[String],
    namespace_prefix: &[String],
    key: &StreamKey,
) -> Option<Vec<String>> {
    if is_reserved_namespace(namespace_prefix) {
        return None;
    }

    let mut effective_prefix: Vec<&str> =
        Vec::with_capacity(base_segments.len() + namespace_prefix.len());
    if base_segments.len() == 1
        && namespace_prefix.first().map(String::as_str) == Some(base_segments[0].as_str())
    {
        effective_prefix.extend(namespace_prefix.iter().map(String::as_str));
    } else {
        effective_prefix.extend(base_segments.iter().map(String::as_str));
        effective_prefix.extend(namespace_prefix.iter().map(String::as_str));
    }

    let msf_stream = ensure_msf_suffix(key.stream());
    let full = [key.app(), msf_stream.as_str()];

    if effective_prefix.len() >= full.len() {
        return None;
    }
    for (i, pref) in effective_prefix.iter().enumerate() {
        if full[i] != *pref {
            return None;
        }
    }

    Some(
        full[effective_prefix.len()..]
            .iter()
            .map(|&s| s.to_owned())
            .collect(),
    )
}

/// Parses `?audio=aac` or `?audio=opus` from a raw URL query string.
pub fn parse_audio_preference(raw_query: &str) -> MoqAudioPreference {
    for pair in raw_query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.eq_ignore_ascii_case("audio") {
            if v.eq_ignore_ascii_case("aac") {
                return MoqAudioPreference::Aac;
            } else if v.eq_ignore_ascii_case("opus") {
                return MoqAudioPreference::Opus;
            }
        }
    }
    MoqAudioPreference::Native
}

/// Converts a MOQT `AUTHORIZATION_TOKEN (0x03)` into a `commonlib::auth::SecretCarrier`.
/// Accepts `"Bearer <tok>"`, query strings `"token=<tok>&..."`, or bare tokens `"<tok>"`.
pub fn auth_token_to_carrier(token: &AuthToken) -> Option<SecretCarrier> {
    let raw = token.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("Bearer ") {
        return Some(SecretCarrier::Bearer(raw.to_owned()));
    }
    let trimmed_q = raw.strip_prefix('?').unwrap_or(raw);
    if query_has_key(trimmed_q, "token") {
        return Some(SecretCarrier::Query(trimmed_q.to_owned()));
    }
    Some(SecretCarrier::Query(format!("token={trimmed_q}")))
}

fn split_path_and_query(input: &str) -> (&str, Option<&str>) {
    match input.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (input, None),
    }
}

fn split_clean_segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn query_has_key(query: &str, target_key: &str) -> bool {
    query.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(k, v)| k == target_key && !v.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use commonlib::auth::{Auth, AuthAlgorithm, AuthType};

    use super::*;

    #[test]
    fn merge_uri_and_namespace_with_lossless_msf_stripping() {
        // 1. Root URI `/` + `["live", "test.msf"]` (standard moq-cli / @moq/watch)
        let ctx_root = ConnectionRouteContext::from_transport_and_setup("/", None, None, None);
        let wire_ns = vec!["live".to_owned(), "test.msf".to_owned()];
        let res = ctx_root.resolve_namespace(&wire_ns).unwrap();
        assert_eq!(res.stream_key, StreamKey::new("live", "test").unwrap());
        assert_eq!(res.wire_namespace, wire_ns);
        assert!(res.has_msf_suffix);

        // 2. App URI `/live` + `["cam1.msf"]`
        let ctx_app = ConnectionRouteContext::from_transport_and_setup("/live", None, None, None);
        let res2 = ctx_app.resolve_namespace(&["cam1.msf".to_owned()]).unwrap();
        assert_eq!(res2.stream_key, StreamKey::new("live", "cam1").unwrap());
        assert_eq!(res2.wire_namespace, vec!["cam1.msf".to_owned()]);
        assert!(res2.has_msf_suffix);

        // 3. Full WebTransport URI `/live/room9` + empty `[]` OR repeated `["live", "room9.msf"]`
        let ctx_full =
            ConnectionRouteContext::from_transport_and_setup("/live/room9", None, None, None);
        let res_empty = ctx_full.resolve_namespace(&[]).unwrap();
        assert_eq!(
            res_empty.stream_key,
            StreamKey::new("live", "room9").unwrap()
        );
        assert!(!res_empty.has_msf_suffix);

        let res_dup = ctx_full
            .resolve_namespace(&["live".to_owned(), "room9.msf".to_owned()])
            .unwrap();
        assert_eq!(res_dup.stream_key, StreamKey::new("live", "room9").unwrap());
        assert!(res_dup.has_msf_suffix);

        // 4. App == stream (`/live` + `["live"]`) must NOT over-deduplicate
        let res_same = ctx_app.resolve_namespace(&["live".to_owned()]).unwrap();
        assert_eq!(res_same.stream_key, StreamKey::new("live", "live").unwrap());

        // 5. Raw QUIC SETUP PATH fallback (`/live?audio=aac&token=xyz`)
        let ctx_raw = ConnectionRouteContext::from_transport_and_setup(
            "/",
            None,
            Some("/live?audio=aac&token=xyz"),
            None,
        );
        assert_eq!(ctx_raw.audio_preference, MoqAudioPreference::Aac);
        assert_eq!(
            ctx_raw
                .resolve_namespace(&["stream1".to_owned()])
                .unwrap()
                .stream_key,
            StreamKey::new("live", "stream1").unwrap()
        );

        // 6. Edge rejections: bare `.msf`, reserved `.session`, path traversal `..`
        assert!(ctx_app.resolve_namespace(&[".msf".to_owned()]).is_err());
        assert!(ctx_root
            .resolve_namespace(&[".session".to_owned(), "x".to_owned()])
            .is_err());
        assert!(ctx_root
            .resolve_namespace(&["live".to_owned(), "..".to_owned()])
            .is_err());
    }

    #[test]
    fn subscribe_namespace_prefix_matching() {
        let key = StreamKey::new("live", "bunny").unwrap();
        let ctx_root = ConnectionRouteContext::from_transport_and_setup("/", None, None, None);
        assert_eq!(
            ctx_root.match_namespace_announcement(&[], &key),
            Some(vec!["live".to_owned(), "bunny.msf".to_owned()])
        );
        assert_eq!(
            ctx_root.match_namespace_announcement(&["live".to_owned()], &key),
            Some(vec!["bunny.msf".to_owned()])
        );
        assert_eq!(
            ctx_root.match_namespace_announcement(&["vod".to_owned()], &key),
            None
        );

        let ctx_app = ConnectionRouteContext::from_transport_and_setup("/live", None, None, None);
        assert_eq!(
            ctx_app.match_namespace_announcement(&[], &key),
            Some(vec!["bunny.msf".to_owned()])
        );
    }

    #[test]
    fn auth_query_and_moqt_token_fallback_chain() {
        let auth = Auth::new(
            "k".to_owned(),
            "pull_sec".to_owned(),
            Some("push_sec".to_owned()),
            AuthAlgorithm::Simple,
            AuthType::Both,
        );
        let stream_name = "test".to_owned();

        // 1. URL query `?token=pull_sec` wins
        let ctx_url = ConnectionRouteContext::from_transport_and_setup(
            "/live/test",
            Some("audio=opus&token=pull_sec"),
            None,
            None,
        );
        assert_eq!(ctx_url.audio_preference, MoqAudioPreference::Opus);
        assert!(auth
            .authenticate(&stream_name, &ctx_url.extract_secret_carrier(None), true)
            .is_ok());

        // 2. URL query only has `audio=aac` (no `token=`), falls back to Request bare token
        let ctx_no_url_tok = ConnectionRouteContext::from_transport_and_setup(
            "/live",
            Some("audio=aac"),
            None,
            Some(AuthToken::out_of_band(Bytes::from_static(b"setup_wrong"))),
        );
        let req_tok = AuthToken::out_of_band(Bytes::from_static(b"push_sec"));
        assert!(auth
            .authenticate(
                &stream_name,
                &ctx_no_url_tok.extract_secret_carrier(Some(&req_tok)),
                false
            )
            .is_ok());

        // 3. Falls back to SETUP AUTHORIZATION_TOKEN (`token=...` or `Bearer ...`)
        let ctx_setup_tok = ConnectionRouteContext::from_transport_and_setup(
            "/",
            None,
            None,
            Some(AuthToken::out_of_band(Bytes::from_static(
                b"Bearer pull_sec",
            ))),
        );
        assert!(auth
            .authenticate(
                &stream_name,
                &ctx_setup_tok.extract_secret_carrier(None),
                true
            )
            .is_ok());
    }
}
