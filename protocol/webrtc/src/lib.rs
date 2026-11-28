pub mod errors;
pub mod rtp;
pub mod session;
pub mod webrtc;
pub mod whep;
pub mod whip;

/// Explicitly installs the `ring` CryptoProvider for `rustls` 0.23 so WebRTC DTLS never panics
/// when workspace dependencies unify both `ring` and `aws-lc-rs`.
pub fn install_default_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
