mod config;
mod layer;
mod masking;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use tower::BoxError;

pub(crate) use self::config::Config;
use self::config::Operation;
pub(crate) use self::layer::HeadersLayer;
pub(crate) use self::masking::MaskingContextLayer;
use self::masking::merge_subgraph_masking;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;

register_private_plugin!("apollo", "headers", Headers, mandatory);

pub(crate) struct Headers {
    all_operations: Arc<Vec<Operation>>,
    subgraph_operations: HashMap<String, Arc<Vec<Operation>>>,
    all_connector_operations: Arc<Vec<Operation>>,
    connector_source_operations: HashMap<String, Arc<Vec<Operation>>>,

    masking_rules_map: Arc<crate::services::header_masking::MaskingRulesMap>,
}

#[async_trait::async_trait]
impl PluginPrivate for Headers {
    type Config = Config;

    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError> {
        use crate::services::header_masking::DirectionRules;
        use crate::services::header_masking::HeaderMaskingRules;

        // Extract global request operations from all.request.operations
        let operations: Vec<Operation> = init
            .config
            .all
            .as_ref()
            .and_then(|a| a.request.as_ref())
            .map(|r| r.operations.clone())
            .unwrap_or_default();

        // Build subgraph operations (global + subgraph-specific)
        let subgraph_operations = init
            .config
            .subgraphs
            .iter()
            .map(|(subgraph_name, sg_config)| {
                let mut operations = operations.clone();
                if let Some(request) = &sg_config.request {
                    operations.append(&mut request.operations.clone());
                }
                (subgraph_name.clone(), Arc::new(operations))
            })
            .collect();

        // Extract connector operations
        let all_connector_operations: Vec<Operation> = init
            .config
            .connector
            .all
            .as_ref()
            .and_then(|a| a.request.as_ref())
            .map(|r| r.operations.clone())
            .unwrap_or_default();

        let connector_source_operations = init
            .config
            .connector
            .sources
            .iter()
            .map(|(source_name, connector_config)| {
                let mut ops = all_connector_operations.clone();
                if let Some(request) = &connector_config.request {
                    ops.append(&mut request.operations.clone());
                }
                (source_name.clone(), Arc::new(ops))
            })
            .collect();

        // Fail-secure default: when the user hasn't written a `masking:` block,
        // fall back to the full HeaderMaskingConfig::default() (the 12-header
        // sensitive list) — *not* HeaderMaskingRules::default(), which would
        // give an empty HashSet and silently mask nothing.
        let effective_global_request_config = init
            .config
            .all
            .as_ref()
            .and_then(|a| a.request.as_ref())
            .and_then(|r| r.masking.clone())
            .unwrap_or_default();
        let effective_global_response_config = init
            .config
            .all
            .as_ref()
            .and_then(|a| a.response.as_ref())
            .and_then(|r| r.masking.clone())
            .unwrap_or_default();

        let global_request_masking = Arc::new(HeaderMaskingRules::from_config(
            &effective_global_request_config,
        ));
        let global_response_masking = Arc::new(HeaderMaskingRules::from_config(
            &effective_global_response_config,
        ));

        let per_subgraph_request_masking: HashMap<String, Arc<HeaderMaskingRules>> = init
            .config
            .subgraphs
            .iter()
            .filter_map(|(name, sg_config)| {
                let sg_masking = sg_config
                    .request
                    .as_ref()
                    .and_then(|r| r.masking.as_ref())?;
                let merged = merge_subgraph_masking(&effective_global_request_config, sg_masking);
                Some((
                    name.clone(),
                    Arc::new(HeaderMaskingRules::from_config(&merged)),
                ))
            })
            .collect();

        let per_subgraph_response_masking: HashMap<String, Arc<HeaderMaskingRules>> = init
            .config
            .subgraphs
            .iter()
            .filter_map(|(name, sg_config)| {
                let sg_masking = sg_config
                    .response
                    .as_ref()
                    .and_then(|r| r.masking.as_ref())?;
                let merged = merge_subgraph_masking(&effective_global_response_config, sg_masking);
                Some((
                    name.clone(),
                    Arc::new(HeaderMaskingRules::from_config(&merged)),
                ))
            })
            .collect();

        let masking_rules_map = Arc::new(crate::services::header_masking::MaskingRulesMap::new(
            DirectionRules::new(global_request_masking, per_subgraph_request_masking),
            DirectionRules::new(global_response_masking, per_subgraph_response_masking),
        ));

        Ok(Headers {
            all_operations: Arc::new(operations),
            all_connector_operations: Arc::new(all_connector_operations),
            subgraph_operations,
            connector_source_operations,
            masking_rules_map,
        })
    }
}

impl Headers {
    /// Returns a layer that applies this subgraph's header operations.
    ///
    /// Note: masking rules aren't installed here — they're inserted into request context
    /// once by [`Headers::router_masking_layer`], and consumers resolve per-subgraph rules
    /// at read time via `MaskingRulesMap::get_request(Some(name))` / `get_response(...)`.
    pub(crate) fn subgraph_headers_layer(&self, name: &str) -> HeadersLayer {
        let operations = self
            .subgraph_operations
            .get(name)
            .cloned()
            .unwrap_or_else(|| self.all_operations.clone());

        HeadersLayer::new(operations)
    }

    /// Returns a layer that applies this connector source's header operations (falling back
    /// to the global connector operations if the source has none of its own).
    pub(crate) fn connector_headers_layer(&self, source_name: &str) -> HeadersLayer {
        let operations = self
            .connector_source_operations
            .get(source_name)
            .cloned()
            .unwrap_or_else(|| self.all_connector_operations.clone());

        HeadersLayer::new(operations)
    }

    /// Returns a layer that inserts a [`MaskingRulesMap`] into the request context.
    pub(crate) fn router_masking_layer(&self) -> MaskingContextLayer {
        MaskingContextLayer::new(self.masking_rules_map.clone())
    }
}
