//! Provides builder functions & crypto setup for [rustls].

use rustls::ClientConfig;
use rustls::ConfigBuilder;
use rustls::ServerConfig;
use rustls::WantsVerifier;
use rustls::crypto::CryptoProvider;

// Install the crypto provider explicitly, before any TLS client is built. The
// workspace standardizes on aws-lc-rs across all rustls-backed dependencies; an
// explicit install avoids relying on rustls' own auto-detection. The equivalent call
// for the router binary itself lives in `executable::main`; this one covers `cargo
// test`/`cargo nextest` unit test binaries, which never go through that entry point.
#[cfg(test)]
#[ctor::ctor(unsafe)]
fn install_default_crypto_provider_for_tests() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Returns a [rustls::ClientConfig] builder with the default crypto provider and default protocol
/// versions.
pub(crate) fn client_config_builder() -> ConfigBuilder<ClientConfig, WantsVerifier> {
    ClientConfig::builder_with_provider(
        CryptoProvider::get_default()
            .expect("default crypto provider must be available")
            .clone(),
    )
    .with_safe_default_protocol_versions()
    .expect("default protocol versions must be available")
}

/// Returns a [rustls::ServerConfig] builder with the default crypto provider and default protocol
/// versions.
pub(crate) fn server_config_builder() -> ConfigBuilder<ServerConfig, WantsVerifier> {
    ServerConfig::builder_with_provider(
        CryptoProvider::get_default()
            .expect("default crypto provider must be available")
            .clone(),
    )
    .with_safe_default_protocol_versions()
    .expect("default protocol versions must be available")
}
