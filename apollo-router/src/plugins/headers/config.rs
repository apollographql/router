use std::collections::HashMap;

use apollo_redaction::Redacted;
use http::HeaderValue;
use http::header::HeaderName;
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json_bytes::path::JsonPathInst;

use crate::plugin::serde::deserialize_header_name;
use crate::plugin::serde::deserialize_jsonpath;
use crate::plugin::serde::deserialize_option_header_name;
use crate::plugin::serde::deserialize_option_redacted_header_value;
use crate::plugin::serde::deserialize_redacted_header_value;
use crate::plugin::serde::deserialize_regex;

/// Request-side header configuration: propagation operations + optional masking.
#[apollo_configuration::configuration]
pub(super) struct HeadersLocation {
    /// Propagate/Insert/Remove operations
    // Operation can't take the configuration attribute: its from-body insert holds a JsonPathInst,
    // which has no Debug impl for the macro's derive, nor a Validate impl.
    #[config(skip_validate)]
    pub(super) operations: Vec<Operation>,

    /// Header masking configuration applied to request headers in logs/telemetry.
    pub(super) masking: Option<crate::configuration::header_masking_config::HeaderMaskingConfig>,
}

/// Response-side header configuration. Response propagation isn't a router
/// feature, so only masking is configurable here.
#[apollo_configuration::configuration]
pub(super) struct ResponseHeadersLocation {
    /// Header masking configuration applied to response headers in logs/telemetry.
    pub(super) masking: Option<crate::configuration::header_masking_config::HeaderMaskingConfig>,
}

/// Configuration for connector headers at a specific location
/// Connectors only have request operations - masking is inherited from parent subgraph
#[apollo_configuration::configuration]
pub(super) struct ConnectorHeadersLocation {
    /// Request-side propagate/insert/remove operations
    pub(super) request: Option<ConnectorRequestHeadersLocation>,
}

/// Request-side connector header configuration. Mirrors the wrapped
/// `operations:` shape used by `HeadersLocation`, so connector config doesn't
/// drift from regular subgraph config.
#[apollo_configuration::configuration]
pub(super) struct ConnectorRequestHeadersLocation {
    /// Propagate/Insert/Remove operations
    // Operation can't take the configuration attribute: its from-body insert holds a JsonPathInst,
    // which has no Debug impl for the macro's derive, nor a Validate impl.
    #[config(skip_validate)]
    pub(super) operations: Vec<Operation>,
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Operation {
    Insert(Insert),
    Remove(Remove),
    Propagate(Propagate),
}

schemar_fn!(remove_named, String, "Remove a header given a header name");
schemar_fn!(
    remove_matching,
    String,
    "Remove a header given a regex matching against the header name"
);

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Remove header
pub(super) enum Remove {
    #[schemars(schema_with = "remove_named")]
    #[serde(deserialize_with = "deserialize_header_name")]
    /// Remove a header given a header name
    Named(HeaderName),

    #[schemars(schema_with = "remove_matching")]
    #[serde(deserialize_with = "deserialize_regex")]
    /// Remove a header given a regex matching header name
    Matching(Regex),
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[serde(untagged)]
/// Insert header
pub(super) enum Insert {
    /// Insert static header
    Static(InsertStatic),
    /// Insert header with a value coming from context key (works only for a string in the context)
    FromContext(InsertFromContext),
    /// Insert header with a value coming from body
    FromBody(InsertFromBody),
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Insert static header
pub(super) struct InsertStatic {
    /// The name of the header
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_header_name")]
    pub(super) name: HeaderName,

    /// The value for the header
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_redacted_header_value")]
    pub(super) value: Redacted<HeaderValue>,
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Insert header with a value coming from context key
pub(super) struct InsertFromContext {
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_header_name")]
    /// Specify header name
    pub(super) name: HeaderName,
    /// Specify context key to fetch value
    pub(super) from_context: String,
}

#[derive(Clone, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Insert header with a value coming from body
pub(super) struct InsertFromBody {
    /// The target header name
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_header_name")]
    pub(super) name: HeaderName,

    /// The path in the request body
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_jsonpath")]
    pub(super) path: JsonPathInst,

    /// The default if the path in the body did not resolve to an element
    #[schemars(with = "Option<String>", default)]
    #[serde(deserialize_with = "deserialize_option_redacted_header_value", default)]
    pub(super) default: Option<Redacted<HeaderValue>>,
}

// `JsonPathInst` does not implement `Debug`, so the path is left out.
impl std::fmt::Debug for InsertFromBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InsertFromBody")
            .field("name", &self.name)
            .field("default", &self.default)
            .finish_non_exhaustive()
    }
}

schemar_fn!(
    propagate_matching,
    String,
    "Remove a header given a regex matching header name"
);

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[serde(untagged)]
/// Propagate header
pub(super) enum Propagate {
    /// Propagate header given a header name
    Named {
        /// The source header name
        #[schemars(with = "String")]
        #[serde(deserialize_with = "deserialize_header_name")]
        named: HeaderName,

        /// An optional target header name
        #[schemars(with = "Option<String>", default)]
        #[serde(deserialize_with = "deserialize_option_header_name", default)]
        rename: Option<HeaderName>,

        /// Default value for the header.
        #[schemars(with = "Option<String>", default)]
        #[serde(deserialize_with = "deserialize_option_redacted_header_value", default)]
        default: Option<Redacted<HeaderValue>>,
    },
    /// Propagate header given a regex to match header name
    Matching {
        /// The regex on header name
        #[schemars(schema_with = "propagate_matching")]
        #[serde(deserialize_with = "deserialize_regex")]
        matching: Regex,
    },
}

/// Configuration for connectors (no masking - inherits from parent subgraph)
#[apollo_configuration::configuration]
pub(super) struct ConnectorHeadersConfiguration {
    /// Options applying to all sources across all subgraphs
    pub(super) all: Option<ConnectorHeadersLocation>,

    /// Map of subgraph_name.connector_source_name to configuration
    pub(super) sources: HashMap<String, ConnectorHeadersLocation>,
}

/// Per-subgraph (or global) header configuration. Request configuration covers
/// propagation + masking; response configuration covers masking only.
#[apollo_configuration::configuration]
pub(super) struct GlobalHeadersConfiguration {
    /// Request configuration (operations and masking)
    pub(super) request: Option<HeadersLocation>,

    /// Response configuration (masking only)
    pub(super) response: Option<ResponseHeadersLocation>,
}

/// Configuration for header propagation and masking
#[apollo_configuration::configuration]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "HeadersConfig")]
pub(crate) struct Config {
    /// Rules to apply to all subgraphs (global defaults)
    pub(super) all: Option<GlobalHeadersConfiguration>,

    /// Rules for specific subgraphs
    pub(super) subgraphs: HashMap<String, GlobalHeadersConfiguration>,

    /// Rules for connectors
    pub(super) connector: ConnectorHeadersConfiguration,
}
