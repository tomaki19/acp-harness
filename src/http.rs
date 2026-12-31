//! What the HTTP clients of the harness have in common. The one for MCP servers
//! comes from `rmcp` and shares only the TLS provider: it trusts the certificates
//! of the system, where those of internal servers are.

/// Has to run before a client is built, which panics without a TLS provider.
pub fn init_tls() {
    // Installing it twice is refused, which is fine. Deprecated for lacking
    // post-quantum key exchange; the alternative is in C.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A client that trusts the bundled certificates. Those of the system are not
/// used: where there are none, not even a client for plain HTTP can be built.
pub fn client() -> reqwest::ClientBuilder {
    init_tls();
    let bundled = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .filter_map(|certificate| reqwest::Certificate::from_der(certificate).ok());
    reqwest::Client::builder().tls_certs_only(bundled)
}
