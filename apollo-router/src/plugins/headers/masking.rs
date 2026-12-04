use std::sync::Arc;

use tower::BoxError;
use tower::Layer;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tower_service::Service;

use crate::services::router;

/// Resolve the effective masking config for one subgraph by layering its
/// `masking` block on top of the global config:
///
/// - `enabled: false` fully opts the subgraph out (masks nothing).
/// - `replace_defaults: true` makes the subgraph's `sensitive_headers` list
///   authoritative for that subgraph (no inherited headers).
/// - otherwise (the default) the subgraph's list *extends* the inherited list:
///   the global effective list when global masking is enabled, or the built-in
///   sensitive-header defaults when it's disabled — so enabling masking for a
///   single subgraph stays fail-secure rather than silently masking only the
///   subgraph's own list.
pub(super) fn merge_subgraph_masking(
    global: &crate::configuration::header_masking_config::HeaderMaskingConfig,
    sg: &crate::configuration::header_masking_config::HeaderMaskingConfig,
) -> crate::configuration::header_masking_config::HeaderMaskingConfig {
    use crate::configuration::header_masking_config::HeaderMaskingConfig;
    use crate::configuration::header_masking_config::default_sensitive_headers;

    // A subgraph fully opts out with `enabled: false`.
    if !sg.enabled {
        return sg.clone();
    }

    let sensitive_headers = if sg.replace_defaults {
        // Authoritative: mask exactly the subgraph's list for this subgraph.
        sg.sensitive_headers.clone()
    } else {
        // Extend the inherited list. Fall back to the built-in defaults when
        // global masking is disabled so a subgraph that opts *in* still gets
        // the fail-secure list.
        let mut headers = if global.enabled {
            global.effective_sensitive_headers()
        } else {
            default_sensitive_headers()
        };
        headers.extend(sg.sensitive_headers.iter().cloned());
        headers
    };

    HeaderMaskingConfig {
        enabled: true,
        sensitive_headers,
        // Already a fully-resolved list; don't have `from_config` merge
        // defaults a second time.
        replace_defaults: true,
    }
}

/// Layer type for [`Headers::router_masking_layer`].
pub(crate) struct MaskingContextLayer {
    masking_rules_map: Arc<crate::services::header_masking::MaskingRulesMap>,
}

impl MaskingContextLayer {
    pub(super) fn new(
        masking_rules_map: Arc<crate::services::header_masking::MaskingRulesMap>,
    ) -> Self {
        Self { masking_rules_map }
    }
}

impl<S> Layer<S> for MaskingContextLayer
where
    S: Service<router::Request, Response = router::Response, Error = BoxError>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Service = router::BoxCloneService;

    fn layer(&self, inner: S) -> Self::Service {
        let masking_rules_map = self.masking_rules_map.clone();

        ServiceBuilder::new()
            .map_request(move |req: router::Request| {
                req.context.extensions().with_lock(|lock| {
                    lock.insert(masking_rules_map.clone());
                });
                req
            })
            .service(inner)
            .boxed_clone()
    }
}
