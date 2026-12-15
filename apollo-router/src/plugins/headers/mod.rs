mod config;
mod layer;
mod masking;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use tower::BoxError;
use tower::util::option_layer;

pub(crate) use self::config::Config;
use self::config::Operation;
use self::layer::HeaderRules;
pub(crate) use self::layer::HeadersLayer;
pub(crate) use self::masking::MaskingContextLayer;
use self::masking::merge_subgraph_masking;
use crate::layers::OptionLayer;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;

register_private_plugin!("apollo", "headers", Headers, mandatory);

pub(crate) struct Headers {
    all_rules: Arc<HeaderRules>,
    subgraph_rules: HashMap<String, Arc<HeaderRules>>,
    all_connector_rules: Arc<HeaderRules>,
    connector_source_rules: HashMap<String, Arc<HeaderRules>>,

    masking_rules_map: Arc<crate::services::header_masking::MaskingRulesMap>,
}

#[async_trait::async_trait]
impl PluginPrivate for Headers {
    type Config = Config;
    type State = ();

    async fn new(init: PluginInit<Self::Config>, _state: Arc<()>) -> Result<Self, BoxError> {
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

        let subgraph_rules = init
            .config
            .subgraphs
            .iter()
            .map(|(subgraph_name, sg_config)| {
                let own = sg_config.request.iter().flat_map(|r| &r.operations);
                (subgraph_name.clone(), global_then_own(&operations, own))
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

        let connector_source_rules = init
            .config
            .connector
            .sources
            .iter()
            .map(|(source_name, connector_config)| {
                let own = connector_config.request.iter().flat_map(|r| &r.operations);
                (
                    source_name.clone(),
                    global_then_own(&all_connector_operations, own),
                )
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
            all_rules: Arc::new(HeaderRules::new(operations)),
            all_connector_rules: Arc::new(HeaderRules::new(all_connector_operations)),
            subgraph_rules,
            connector_source_rules,
            masking_rules_map,
        })
    }
}

impl Headers {
    /// Returns a layer that applies this subgraph's header operations, or none when it has no
    /// operations.
    pub(crate) fn subgraph_headers_layer(&self, name: &str) -> OptionLayer<HeadersLayer> {
        let rules = self.subgraph_rules.get(name).unwrap_or(&self.all_rules);
        headers_layer(rules)
    }

    /// Returns a layer that applies this connector source's header operations, or none when
    /// there are none. Every source gets the `connector.all` operations, followed by its own
    /// when it is listed under `connector.sources`.
    pub(crate) fn connector_headers_layer(&self, source_name: &str) -> OptionLayer<HeadersLayer> {
        let rules = self
            .connector_source_rules
            .get(source_name)
            .unwrap_or(&self.all_connector_rules);
        headers_layer(rules)
    }

    /// Returns a layer that inserts a [`MaskingRulesMap`] into the request context.
    pub(crate) fn router_masking_layer(&self) -> MaskingContextLayer {
        MaskingContextLayer::new(self.masking_rules_map.clone())
    }
}

fn global_then_own<'a>(
    global: &'a [Operation],
    own: impl IntoIterator<Item = &'a Operation>,
) -> Arc<HeaderRules> {
    Arc::new(HeaderRules::new(
        global.iter().chain(own).cloned().collect(),
    ))
}

fn headers_layer(rules: &Arc<HeaderRules>) -> OptionLayer<HeadersLayer> {
    option_layer((!rules.is_empty()).then(|| HeadersLayer::new(rules.clone())))
}
