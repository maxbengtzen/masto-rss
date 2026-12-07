//! The HTTP client that every request goes through.

use std::sync::Arc;

/// The version, from the file VERSION.
pub fn version() -> &'static str {
    include_str!("../VERSION").trim()
}

/// Sent with every request.
pub fn user_agent() -> String {
    format!("masto-rss/{}", version())
}

/// A client that doesn't follow redirects (the feed fetch does that itself) and trusts the
/// Mozilla root certificates (the image has no certificate store of its own).
pub fn client() -> reqwest::Client {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // ring rather than aws-lc-rs (C and cmake); rustls deprecates ring's provider only because it
    // lacks post-quantum key exchange.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder()
        .user_agent(user_agent())
        .redirect(reqwest::redirect::Policy::none())
        .tls_backend_preconfigured(tls)
        .build()
        .expect("HTTP client")
}
