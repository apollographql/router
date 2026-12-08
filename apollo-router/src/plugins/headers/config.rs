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

#[apollo_configuration::configuration]
pub(super) struct HeadersLocation {
    /// Header rules, applied in order. A `remove` only affects headers already set, so put it after the rules that add the header. When two `propagate` rules send the same header, only the first takes effect.
    #[config(skip_validate)]
    pub(super) operations: Vec<Operation>,

    /// Which request header values to replace with a placeholder in logs and telemetry.
    pub(super) masking: Option<crate::configuration::header_masking_config::HeaderMaskingConfig>,
}

#[apollo_configuration::configuration]
pub(super) struct ResponseHeadersLocation {
    /// Which response header values to replace with a placeholder in logs and telemetry.
    pub(super) masking: Option<crate::configuration::header_masking_config::HeaderMaskingConfig>,
}

/// Header rules for connector sources.
#[apollo_configuration::configuration]
pub(super) struct ConnectorHeadersLocation {
    /// Rules for the headers sent to the connector source.
    pub(super) request: Option<ConnectorRequestHeadersLocation>,
}

#[apollo_configuration::configuration]
pub(super) struct ConnectorRequestHeadersLocation {
    /// Header rules, applied in order. A `remove` only affects headers already set, so put it after the rules that add the header. When two `propagate` rules send the same header, only the first takes effect.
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

schemar_fn!(remove_named, String, "The name of the header to remove.");
schemar_fn!(
    remove_matching,
    String,
    "Remove every header whose name matches this regex, except `Content-Type`, `Content-Length`, `Content-Encoding`, `Host`, `Accept`, `Accept-Encoding` and hop-by-hop headers."
);

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Stop a header from being sent to the subgraph or connector source.
pub(super) enum Remove {
    #[schemars(schema_with = "remove_named")]
    #[serde(deserialize_with = "deserialize_header_name")]
    /// Remove one named header.
    Named(HeaderName),

    #[schemars(schema_with = "remove_matching")]
    #[serde(deserialize_with = "deserialize_regex")]
    /// Remove every header whose name matches a regex.
    Matching(Regex),
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[serde(untagged)]
/// Set a header to a value the router chooses, replacing any value already set under that name.
pub(super) enum Insert {
    /// Set a header to a fixed value.
    Static(InsertStatic),
    /// Set a header from a request context entry. The entry must be a string.
    FromContext(InsertFromContext),
    /// Set a header from a value in the request body: the client's GraphQL request for a subgraph, or the body the router sends to a connector source.
    FromBody(InsertFromBody),
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Set a header to a fixed value.
pub(super) struct InsertStatic {
    /// The header to set.
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_header_name")]
    pub(super) name: HeaderName,

    /// The header's value.
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_redacted_header_value")]
    pub(super) value: Redacted<HeaderValue>,
}

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Set a header from a request context entry. The entry must be a string.
pub(super) struct InsertFromContext {
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_header_name")]
    /// The header to set.
    pub(super) name: HeaderName,
    /// The context key to read the value from.
    pub(super) from_context: String,
}

#[derive(Clone, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Set a header from a value in the request body: the client's GraphQL request for a subgraph, or the body the router sends to a connector source.
pub(super) struct InsertFromBody {
    /// The header to set.
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_header_name")]
    pub(super) name: HeaderName,

    /// A JSONPath into the request body, such as `$.operationName` for a subgraph.
    #[schemars(with = "String")]
    #[serde(deserialize_with = "deserialize_jsonpath")]
    pub(super) path: JsonPathInst,

    /// The value to use when `path` finds nothing.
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
    "Send every client header whose name matches this regex, except hop-by-hop headers and `Content-Type`, `Content-Length`, `Content-Encoding`, `Host`, `Accept` and `Accept-Encoding`."
);

#[derive(Clone, Debug, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[serde(untagged)]
/// Send a header from the client's request on to the subgraph or connector source.
pub(super) enum Propagate {
    /// Send one named client header.
    Named {
        /// The client header to send.
        #[schemars(with = "String")]
        #[serde(deserialize_with = "deserialize_header_name")]
        named: HeaderName,

        /// Send the header under this name instead.
        #[schemars(with = "Option<String>", default)]
        #[serde(deserialize_with = "deserialize_option_header_name", default)]
        rename: Option<HeaderName>,

        /// The value to send when the client didn't send the header.
        #[schemars(with = "Option<String>", default)]
        #[serde(deserialize_with = "deserialize_option_redacted_header_value", default)]
        default: Option<Redacted<HeaderValue>>,
    },
    /// Send every client header whose name matches a regex.
    Matching {
        /// Send every client header whose name matches this regex, except hop-by-hop headers and `Content-Type`, `Content-Length`, `Content-Encoding`, `Host`, `Accept` and `Accept-Encoding`.
        #[schemars(schema_with = "propagate_matching")]
        #[serde(deserialize_with = "deserialize_regex")]
        matching: Regex,
    },
}

/// Header rules for connector sources. Masking follows each source's subgraph.
#[apollo_configuration::configuration]
pub(super) struct ConnectorHeadersConfiguration {
    /// Header rules for every connector source. A source listed under `sources` gets these rules first, then its own.
    pub(super) all: Option<ConnectorHeadersLocation>,

    /// Header rules for individual connector sources, keyed by `<subgraph name>.<source name>`. These apply after the `connector.all` rules.
    pub(super) sources: HashMap<String, ConnectorHeadersLocation>,
}

/// Header rules and masking for one subgraph, or for all of them.
#[apollo_configuration::configuration]
pub(super) struct GlobalHeadersConfiguration {
    /// Rules for the headers sent to the subgraph, and which of them to mask in logs and telemetry.
    pub(super) request: Option<HeadersLocation>,

    /// Which subgraph response headers to mask in logs and telemetry.
    pub(super) response: Option<ResponseHeadersLocation>,
}

/// Which headers the router sends to subgraphs and connectors, and which header values it hides in logs and telemetry.
#[apollo_configuration::configuration]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "HeadersConfig")]
pub(crate) struct Config {
    /// Header rules for every subgraph. A subgraph listed under `subgraphs` gets these rules first, then its own.
    pub(super) all: Option<GlobalHeadersConfiguration>,

    /// Header rules for individual subgraphs, keyed by subgraph name.
    pub(super) subgraphs: HashMap<String, GlobalHeadersConfiguration>,

    /// Header rules for requests to connector sources.
    pub(super) connector: ConnectorHeadersConfiguration,
}
