//! Provides builder functions & crypto setup for [rustls].

use std::sync::Arc;
use std::sync::LazyLock;

use rustls::ClientConfig;
use rustls::ConfigBuilder;
use rustls::ServerConfig;
use rustls::WantsVerifier;
use rustls::crypto::CryptoProvider;

/// Returns the default [CryptoProvider].
pub(crate) fn default_provider() -> Arc<CryptoProvider> {
    static PROVIDER: LazyLock<Arc<CryptoProvider>> =
        LazyLock::new(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

    PROVIDER.clone()
}

/// Returns a [rustls::ClientConfig] builder with the default crypto provider and default protocol
/// versions.
pub(crate) fn client_config_builder() -> ConfigBuilder<ClientConfig, WantsVerifier> {
    ClientConfig::builder_with_provider(default_provider())
        .with_safe_default_protocol_versions()
        .expect("default protocol versions must be available")
}

/// Returns a [rustls::ServerConfig] builder with the default crypto provider and default protocol
/// versions.
pub(crate) fn server_config_builder() -> ConfigBuilder<ServerConfig, WantsVerifier> {
    ServerConfig::builder_with_provider(default_provider())
        .with_safe_default_protocol_versions()
        .expect("default protocol versions must be available")
}
