//! The deprecated, configuration-free registry setup: `APOLLO_GRAPH_ARTIFACT_REFERENCE` (or
//! `--graph-artifact-reference`) names the graph artifact and everything else is implied.
//!
//! The `registry` section of `router.yaml` ([`super::registry`]) is its replacement: startup
//! picks exactly one of the two, and combining them is refused (at startup in `executable.rs`,
//! and on configuration reloads by [`super::registry::Registry::resolve`]). Both resolve to the
//! same [`ResolvedRegistry`] shape so downstream code cannot tell them apart; the differences
//! live here, where they can be deleted with the deprecation:
//!
//! - The persisted-queries slot was never implemented on this path; it is always empty.
//! - Tag-following stays coupled to `--hot-reload`, the behavior this path has always had
//!   (the `registry` section always follows tags and pins digests).
//! - Authentication is always the `auto` mode: the graph API key for an Apollo-hosted
//!   registry, the Docker credential store elsewhere.

use super::ConfigurationError;
use super::registry::DEFAULT_POLL_INTERVAL;
use super::registry::ResolvedRegistry;
use super::registry::require_apollo_key;
use super::registry::test_poll_interval;
use crate::registry::OciConfig;
use crate::registry::RegistryAuthMode;
use crate::registry::is_apollo_graph_artifact_reference;
use crate::registry::should_use_ssl;
use crate::registry::validate_oci_reference;

/// The inputs the legacy path runs on: the reference, the key, and the CLI's hot-reload flag.
/// Fixed at startup; unlike the `registry` section, this path does not follow configuration
/// reloads.
pub(crate) struct LegacyRegistry {
    reference: String,
    apollo_key: Option<String>,
    hot_reload: bool,
}

impl LegacyRegistry {
    pub(crate) fn new(reference: String, apollo_key: Option<String>, hot_reload: bool) -> Self {
        Self {
            reference,
            apollo_key,
            hot_reload,
        }
    }

    /// The same per-slot shape [`super::registry::Registry::resolve`] produces: a filled graph
    /// slot and an empty persisted-queries slot.
    pub(crate) fn resolve(&self) -> Result<ResolvedRegistry, ConfigurationError> {
        let (reference, _) = validate_oci_reference(&self.reference).map_err(|err| {
            ConfigurationError::InvalidConfiguration {
                message: "invalid graph artifact reference",
                error: err.to_string(),
            }
        })?;
        let apollo_key = if is_apollo_graph_artifact_reference(&reference) {
            Some(require_apollo_key(self.apollo_key.as_deref(), &reference)?)
        } else {
            self.apollo_key.clone()
        };
        Ok(ResolvedRegistry {
            graph: Some(OciConfig {
                apollo_key,
                use_ssl: should_use_ssl(&reference),
                reference,
                hot_reload: self.hot_reload,
                poll_interval: test_poll_interval().unwrap_or(DEFAULT_POLL_INTERVAL),
                auth: RegistryAuthMode::Auto,
            }),
            persisted_queries: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_legacy_path_fills_the_graph_slot_only() {
        let resolved = LegacyRegistry::new(
            "artifact.api.apollographql.com/my-graph:prod".to_string(),
            Some("key".to_string()),
            false,
        )
        .resolve()
        .unwrap();
        let graph = resolved.graph.unwrap();
        assert_eq!(
            graph.reference,
            "artifact.api.apollographql.com/my-graph:prod"
        );
        assert_eq!(graph.apollo_key.as_deref(), Some("key"));
        // Unlike the registry section, tag-following stays coupled to --hot-reload here.
        assert!(!graph.hot_reload);
        assert!(graph.use_ssl);
        assert_eq!(graph.auth, RegistryAuthMode::Auto);
        // Persisted queries were never implemented on this path.
        assert!(resolved.persisted_queries.is_none());
    }

    #[test]
    fn an_apollo_hosted_reference_requires_the_key() {
        let err = LegacyRegistry::new(
            "artifact.api.apollographql.com/my-graph:prod".to_string(),
            None,
            true,
        )
        .resolve()
        .unwrap_err();
        assert!(err.to_string().contains("APOLLO_KEY"), "{err}");

        // A self-hosted registry needs no key.
        let resolved = LegacyRegistry::new("mirror.internal/my-graph:prod".to_string(), None, true)
            .resolve()
            .unwrap();
        let graph = resolved.graph.unwrap();
        assert_eq!(graph.apollo_key, None);
        assert!(graph.hot_reload);
    }
}
