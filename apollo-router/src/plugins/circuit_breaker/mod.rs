//! Circuit breaking plugin.
//!
//! Wraps subgraph and connector requests in the apollo-qos
//! [`CircuitBreakerLayer`](apollo_qos::circuit_breaker::CircuitBreakerLayer), so that a
//! dependency which is already failing stops receiving traffic instead of dragging the router
//! down with it. While a circuit is open the router answers the affected fetch immediately with
//! a `503`-flavoured GraphQL error rather than waiting on a call that is unlikely to succeed, and
//! a ramp, which starts once the circuit has been open for `open_duration`, answers the fetches it
//! holds back the same way. A circuit in `measure` mode turns nothing away: it sends every fetch
//! to the target and only counts the ones an enforcing circuit would have turned away.
//!
//! Circuits are per target — one per subgraph and one per connector source — and each is
//! configured with an apollo-qos [`CircuitBreakerConfig`], selected by the `all`/`subgraphs` and
//! `connector.all`/`connector.sources` blocks: a target with an entry of its own is governed by
//! that entry, and every other target by `all`.
//!
//! Configuring the plugin at all protects every target: a block that is left out is the
//! apollo-qos defaults rather than an absence, so `circuit_breaker: {}` puts a default circuit in
//! front of every subgraph and every connector source. A block with `enabled: false` leaves its
//! targets without a circuit layer, and a top-level `enabled: false` is the same as leaving the
//! section out: no plugin is built.
//!
//! ## Reloads
//!
//! A reload builds a new pipeline, and with it a new instance of this plugin, but a target whose
//! circuit settings the reload leaves alone keeps its circuit, and with it its state. The new
//! plugin starts from a copy of the running plugin's [`CircuitStore`], which holds each target's
//! circuit with the settings it was built with. When the new pipeline is activated, the plugin
//! compares those with the target's settings in the new configuration, leaving `mode` aside:
//!
//! - Equal settings: the target's layer is built on its existing circuit. A changed `mode` is
//!   applied to it with `set_mode` at activation, and from then on reaches the pipeline still
//!   serving traffic too, which shares the circuit.
//! - Different settings: the target is reset. Its layer is built on a new closed circuit, which
//!   only the new pipeline uses; the previous pipeline keeps judging its fetches with the old
//!   circuit until it drains. An apollo-qos circuit's settings are fixed for its life, so there
//!   is no applying new ones in place.
//!
//! The settings compared are the ones a target takes effect with: its own block if it has one,
//! and `all` otherwise, with every default filled in. A change to `all` resets every target that
//! takes its settings from `all`, moving a block's value to `all` or back without changing what
//! it resolves to keeps the circuit, and leaving out an optional setting differs from setting it
//! to the value it falls back to.
//!
//! A target the new pipeline does not protect, because it was removed or renamed, or because
//! circuit breaking was turned off, is left out of the new store and loses its state: if it
//! comes back, it starts closed. A reload that fails changes no circuit: the plugin changes
//! circuits only when it is activated, and nothing after that can fail the build.
//!
//! ## Where the options are checked
//!
//! apollo-qos declares the constraints on its options — `min_requests` against `window_size`, the
//! bounds on each of them — as `#[config(validate = …)]` rules. The config structs below are
//! `#[configuration]`, so those rules reach every target's block. The router runs them while it
//! parses its configuration, at startup, on reload and in `router config validate`, and reports
//! each one at the offending key, such as `circuit_breaker.subgraphs.products.min_requests`.
//!
//! ## Where the circuit sits
//!
//! The plugin implements no wrap hook. `pipeline::stages` places its layers itself, and its entry
//! in `create_plugins` decides nothing about where it runs. Every fetch to a target passes through
//! two phases, and the circuit sits between them:
//!
//! - **Admission** is the router deciding whether to send the fetch at all: traffic shaping's
//!   rate limit and load shedding, and a connector's `max_requests`. Those layers sit above the
//!   circuit, so what they turn away never reaches it and is not recorded.
//! - **Execution** is everything done to fulfil an admitted fetch: the target's timeout, every
//!   plugin hook on the fetch's path (Rhai, coprocessors, the response cache, user plugins),
//!   subgraph deduplication and the call itself. All of it is beneath the circuit, so the circuit
//!   judges it. Deduplication runs after the hooks, so each request joined to a fetch is its own
//!   sample, and a failure they share counts once for each of them. An expired timeout reaches the
//!   circuit as the `504` or `Error::GatewayTimeout` it is rendered into and counts, a coprocessor
//!   or plugin failing the fetch counts like any failure of the target's, and a response-cache hit
//!   counts as a success, which also means an open circuit turns cache hits away.
//!
//! Some answers from beneath the circuit say nothing about the target's health, and the router
//! marks them so that the classifiers below record no outcome for them:
//!
//! - A break by a coprocessor, a rhai script or one of the router's own plugins, or a
//!   response-cache hit. The router answered without calling the target. Each plugin that breaks
//!   marks the response it breaks with: a subgraph response carries [`AnsweredByRouter`], and a
//!   connector response sets `answered_by_router`. A third-party plugin's subgraph break isn't
//!   marked, so it is judged by its status.
//! - A file upload whose stream from the client failed while the router was forwarding it to the
//!   subgraph, marked with [`UploadStreamFailed`]. The client is at fault, not the subgraph.
//!
//! Telemetry sits above both phases and records every answer, rejections included.
//!
//! A plugin that replaces the target's service instead of forwarding to it, such as
//! `experimental_mock_subgraphs`, stays behind the circuit. Only a request that never reaches a
//! target at all, a mapping-only connector, goes around it, by way of
//! [`Protected`](service::Protected).

use std::collections::HashMap;
use std::sync::Arc;

use apollo_configuration::configuration;
use apollo_federation::connectors::runtime::errors::Error;
use apollo_federation::connectors::runtime::http_json_transport::TransportRequest;
use apollo_qos::circuit_breaker::CircuitBreaker as Circuit;
use apollo_qos::circuit_breaker::CircuitBreakerConfig;
use apollo_qos::circuit_breaker::CircuitBreakerLayer;
use apollo_qos::circuit_breaker::Outcome;
use http::StatusCode;
use parking_lot::Mutex;
use tower::BoxError;

use self::service::CircuitLayer;
use self::service::Target;
use crate::configuration::Configuration;
use crate::graphql;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::plugins::batching::BatchQuery;
use crate::services::SubgraphResponse;
use crate::services::connector;
use crate::services::connector::request_service::TransportOutcome;
use crate::services::http::AnsweredByRouter;
use crate::services::http::IncompleteResponseBody;
use crate::services::http::UploadStreamFailed;
use crate::services::subgraph;

mod service;

/// Configuration for the circuit breaker plugin.
#[configuration]
// The generated JSON schema puts every definition in one namespace, which already holds
// apollo-qos's `CircuitBreakerConfig`, so the name has to say which plugin it belongs to.
#[schemars(rename = "CircuitBreakerPluginConfig")]
pub(crate) struct Config {
    /// Set to `false` to turn circuit breaking off for every subgraph and connector source, as if
    /// this section were left out. Defaults to `true`.
    #[config(default = true)]
    enabled: bool,
    /// Applied to every subgraph that has no entry of its own under `subgraphs`.
    all: TargetConfig,
    /// Applied to specific subgraphs, in place of `all` rather than on top of it: a subgraph
    /// listed here takes its options from its own block alone, and the default for every option
    /// that block leaves out.
    subgraphs: HashMap<String, TargetConfig>,
    /// Applied to Apollo Connectors requests.
    connector: ConnectorConfig,
}

impl Config {
    /// Whether `configuration` has a `circuit_breaker` section that turns circuit breaking off.
    pub(crate) fn is_turned_off(configuration: &Configuration) -> bool {
        configuration
            .plugin_config("apollo.circuit_breaker")
            .and_then(|config| config.downcast_ref::<Self>())
            .is_some_and(|config| !config.enabled)
    }
}

/// Circuit breaking for one target, or for every target without an entry of its own.
#[configuration]
// The generated JSON schema puts every definition in one namespace, so the name has to say which
// plugin it belongs to.
#[schemars(rename = "CircuitBreakerTargetConfig")]
struct TargetConfig {
    /// Set to `false` to leave the target without a circuit. A block's own `enabled` is never
    /// taken from `all`. Defaults to `true`.
    #[config(default = true)]
    enabled: bool,
    #[serde(flatten)]
    circuit: CircuitBreakerConfig,
}

/// Configuration for circuit breaking on Apollo Connectors requests.
#[configuration]
// The generated JSON schema puts every definition in one namespace, so the name has to say which
// plugin it belongs to.
#[schemars(rename = "CircuitBreakerConnectorConfig")]
struct ConnectorConfig {
    /// Applied to every connector source that has no entry of its own under `sources`.
    all: TargetConfig,
    /// Applied to specific connector sources, keyed by `<subgraph name>.<source name>`, in place
    /// of `all` rather than on top of it: a source listed here takes its options from its own
    /// block alone, and the default for every option that block leaves out.
    ///
    /// A `@connect` with no `@source` has no source name to be keyed by, so it takes the name
    /// the router synthesizes from the directive's position instead — `products.products_Query_products_0`
    /// for a `@connect` on `Query.products` in the `products` subgraph. Those names are not
    /// meant to be written here: configure sourceless connectors through `all`.
    sources: HashMap<String, TargetConfig>,
}

/// Decides whether a response the inner service returned counts as a failure or a success for the
/// circuit, or records no outcome.
///
/// A function pointer rather than a closure so that the resulting
/// [`CircuitBreakerLayer`] has a nameable type, which [`CircuitLayer`] needs to hold it.
type Classifier<Res> = fn(&Res) -> Outcome;

/// A target's circuit, and the settings it was built with.
#[derive(Clone)]
struct BuiltCircuit {
    circuit: Circuit,
    settings: CircuitBreakerConfig,
}

impl BuiltCircuit {
    fn new(settings: &CircuitBreakerConfig) -> Self {
        Self {
            circuit: Circuit::new(settings.clone()),
            settings: settings.clone(),
        }
    }

    /// Whether this circuit can stand for one built with `settings`: only its `mode` may differ,
    /// because that is the one setting a circuit can change.
    fn fits(&self, settings: &CircuitBreakerConfig) -> bool {
        let mut built = self.settings.clone();
        built.mode = settings.mode;
        built == *settings
    }
}

/// The circuit of every target of one kind that a pipeline protects, by target key.
type CircuitMap = Arc<Mutex<HashMap<String, BuiltCircuit>>>;

/// The circuits for one kind of target: all subgraphs, or all connector sources.
///
/// Holds the configuration for each target, and the circuit of each one. Keeping the circuit is
/// what makes it a circuit: however many times the router asks for a service for a given target,
/// every one of them has to record its outcomes against the same state.
struct Circuits<Res> {
    /// Config for targets with no entry of their own.
    all: TargetConfig,
    /// Config per explicitly-configured target, which stands in for `all` rather than layering
    /// over it.
    named: HashMap<String, TargetConfig>,
    classifier: Classifier<Res>,
    /// The running pipeline's circuits this pipeline keeps, from activation until it builds
    /// each target's layer.
    kept: Mutex<HashMap<String, BuiltCircuit>>,
    /// The circuit of every target this pipeline asked for. Until activation, the running
    /// pipeline's circuits.
    circuits: CircuitMap,
}

impl<Res> Circuits<Res> {
    fn new(
        all: TargetConfig,
        named: HashMap<String, TargetConfig>,
        classifier: Classifier<Res>,
        circuits: CircuitMap,
    ) -> Self {
        Self {
            all,
            named,
            classifier,
            kept: Mutex::new(HashMap::new()),
            circuits,
        }
    }

    fn config(&self, target: &str) -> &TargetConfig {
        self.named.get(target).unwrap_or(&self.all)
    }

    /// Keeps each of the running pipeline's circuits whose settings are unchanged apart from
    /// `mode`, and applies the new `mode` to it, which reaches the running pipeline too. A target
    /// that is turned off loses its circuit. Every other target is reset: it loses its circuit,
    /// which is logged, and gets a new closed one when its layer is built.
    fn take_over(&self) {
        let running = std::mem::take(&mut *self.circuits.lock());
        let mut kept = self.kept.lock();
        for (target, built) in running {
            let config = self.config(&target);
            if !config.enabled {
                continue;
            }
            let settings = &config.circuit;
            if !built.fits(settings) {
                tracing::info!(
                    apollo.qos.circuit_breaker.name = %target,
                    apollo.qos.circuit_breaker.state = %built.circuit.state().as_str(),
                    "circuit breaker reset because its settings changed"
                );
                continue;
            }
            if built.settings.mode != settings.mode {
                built.circuit.set_mode(settings.mode);
            }
            kept.insert(
                target,
                BuiltCircuit {
                    circuit: built.circuit,
                    settings: settings.clone(),
                },
            );
        }
    }

    /// The layer protecting `target`, built on the circuit it kept across the reload, or on a new
    /// closed one. `None` when its circuit breaking is turned off.
    fn layer(&self, target: &str) -> Option<CircuitBreakerLayer<Classifier<Res>>> {
        let config = self.config(target);
        if !config.enabled {
            return None;
        }
        let circuit = self
            .circuits
            .lock()
            .entry(target.to_string())
            .or_insert_with(|| {
                self.kept
                    .lock()
                    .remove(target)
                    .unwrap_or_else(|| BuiltCircuit::new(&config.circuit))
            })
            .circuit
            .clone();
        Some(CircuitBreakerLayer::new(target, circuit, self.classifier))
    }
}

/// The circuit of every target one pipeline protects, with the settings each was built with.
///
/// Empty for a pipeline without circuit breaking, so turning it off and on again starts every
/// circuit closed.
#[derive(Default)]
pub(crate) struct CircuitStore {
    subgraphs: CircuitMap,
    /// Kept apart from `subgraphs`: a connector source key and a subgraph name may be the same
    /// string.
    connector_sources: CircuitMap,
}

/// Copies which circuit each target has, but not the circuits themselves: the copy holds the same
/// circuit handles, so the pipeline being built shares each circuit with the one serving.
///
/// This is the one plugin state that is not an independent copy. An apollo-qos circuit cannot be
/// copied, and sharing it is how a target keeps its circuit across a reload. The circuit breaker
/// changes no circuit until it is activated, so a reload that fails changes none.
impl Clone for CircuitStore {
    fn clone(&self) -> Self {
        Self {
            subgraphs: Arc::new(Mutex::new(self.subgraphs.lock().clone())),
            connector_sources: Arc::new(Mutex::new(self.connector_sources.lock().clone())),
        }
    }
}

#[cfg(test)]
impl CircuitStore {
    pub(crate) fn subgraph(&self, name: &str) -> Option<Circuit> {
        self.subgraphs
            .lock()
            .get(name)
            .map(|built| built.circuit.clone())
    }
}

pub(crate) struct CircuitBreaker {
    subgraphs: Circuits<subgraph::Response>,
    connectors: Circuits<connector::request_service::Response>,
}

#[async_trait::async_trait]
impl PluginPrivate for CircuitBreaker {
    type Config = Config;
    type State = CircuitStore;

    async fn new(
        init: PluginInit<Self::Config>,
        store: Arc<CircuitStore>,
    ) -> Result<Self, BoxError> {
        let config = init.config;

        Ok(Self {
            subgraphs: Circuits::new(
                config.all,
                config.subgraphs,
                classify_subgraph_response,
                store.subgraphs.clone(),
            ),
            connectors: Circuits::new(
                config.connector.all,
                config.connector.sources,
                classify_connector_response,
                store.connector_sources.clone(),
            ),
        })
    }

    /// Takes over the running pipeline's circuits. Circuits change here rather than in `new`,
    /// so a reload that fails changes none.
    fn activate(&self) {
        self.subgraphs.take_over();
        self.connectors.take_over();
    }
}

impl CircuitBreaker {
    /// Returns a layer that puts a subgraph's service behind the circuit named after it, or
    /// `None` when the subgraph's circuit breaking is turned off.
    pub(crate) fn subgraph_circuit_layer(
        &self,
        name: &str,
    ) -> Option<CircuitLayer<SubgraphTarget>> {
        let target = SubgraphTarget {
            name: Arc::from(name),
        };
        Some(CircuitLayer::new(self.subgraphs.layer(name)?, target))
    }

    /// Returns a layer that puts a connector source's service behind the circuit named by its
    /// `<subgraph name>.<source name>` key, or `None` when the source's circuit breaking is
    /// turned off.
    pub(crate) fn connector_source_circuit_layer(
        &self,
        source: &str,
    ) -> Option<CircuitLayer<SourceTarget>> {
        Some(CircuitLayer::new(
            self.connectors.layer(source)?,
            SourceTarget,
        ))
    }
}

/// A subgraph, behind the circuit named after it.
#[derive(Clone)]
pub(crate) struct SubgraphTarget {
    /// Read once when the service is built, rather than off each request, and turned into the
    /// `String` a response carries only for the rare request a circuit rejects.
    name: Arc<str>,
}

impl Target for SubgraphTarget {
    type Request = subgraph::Request;
    type Response = subgraph::Response;

    /// A fetch that joins a subgraph batch waits there until every other fetch of that batch has
    /// reached it, and one the circuit turned away never would, so the whole client batch would
    /// wait forever. It goes around the circuit. A fetch of a batched client request to a subgraph
    /// without batching joins no batch, so it still meets the circuit.
    fn bypasses_circuit(request: &subgraph::Request) -> bool {
        BatchQuery::joined_by(&request.context, &request.subgraph_name).is_some()
    }

    fn reject(&self, request: subgraph::Request) -> subgraph::Response {
        SubgraphResponse::error_builder()
            .status_code(StatusCode::SERVICE_UNAVAILABLE)
            .error(turned_away_error())
            .context(request.context)
            .subgraph_name(self.name.to_string())
            .id(request.id)
            .build()
    }
}

/// A connector source, behind the circuit named by its `<subgraph name>.<source name>` key.
#[derive(Clone)]
pub(crate) struct SourceTarget;

impl Target for SourceTarget {
    type Request = connector::request_service::Request;
    type Response = connector::request_service::Response;

    /// A mapping-only connector never makes a request, so it has nothing to do with the health
    /// of the source it names. It may still name one, and share that source's circuit, so it
    /// has to go around the circuit rather than be turned away while it is open.
    fn bypasses_circuit(request: &connector::request_service::Request) -> bool {
        matches!(request.transport_request, TransportRequest::MappingOnly)
    }

    /// The rejection has to carry the request's response key, or the whole `ConnectResponse`
    /// fails with an error naming no field: `ConnectorService::execute` joins its request
    /// futures with `?`.
    fn reject(
        &self,
        request: connector::request_service::Request,
    ) -> connector::request_service::Response {
        connector::request_service::Response::error_new(
            request.context,
            request.connector.id.subgraph_name.clone(),
            Error::CircuitBreakerOpen,
            TURNED_AWAY_MESSAGE,
            request.key,
        )
    }
}

/// Records no outcome for a subgraph response the router marked as saying nothing about the
/// subgraph's health. Otherwise counts it as a failure when it has a 5xx or a `429` status, or when
/// its body was cut off after the headers arrived, and as a success for anything else.
///
/// A `429` says the subgraph is overloaded, which is what the circuit is for. Any other 4xx says
/// something about the request rather than about the subgraph's health, and a successful response
/// carrying GraphQL errors says the subgraph answered, so neither counts. An `Err` from beneath the
/// circuit always counts as a failure, whatever this returns — though the subgraph service reports
/// a failed fetch as a `500` response rather than an `Err`, and a body it failed to read with the
/// status the headers carried, which is why it marks the response with [`IncompleteResponseBody`].
fn classify_subgraph_response(response: &subgraph::Response) -> Outcome {
    let extensions = response.response.extensions();
    if extensions.get::<AnsweredByRouter>().is_some()
        || extensions.get::<UploadStreamFailed>().is_some()
    {
        return Outcome::Ignored;
    }
    if status_is_failure(response.response.status())
        || extensions.get::<IncompleteResponseBody>().is_some()
    {
        Outcome::Failure
    } else {
        Outcome::Success
    }
}

/// Records no outcome for a connector response the router answered without calling the source.
/// Otherwise counts it as a failure when the fetch failed during execution, or when the source
/// answered with a 5xx or a `429` status or with a body that never arrived in full.
///
/// Every error a connector response carries from beneath the circuit, other than one the router
/// answered with, is execution failing: the source not answering, the target timeout expiring, or
/// a plugin failing the fetch with an error. The errors the router raises when it declines to send
/// a request, such as `Error::RateLimited` and `Error::RequestLimitExceeded`, are raised above the
/// circuit and never reach it.
fn classify_connector_response(response: &connector::request_service::Response) -> Outcome {
    if response.answered_by_router {
        return Outcome::Ignored;
    }
    let is_failure = match &response.transport_outcome {
        TransportOutcome::Error(_) => true,
        TransportOutcome::Response(http_response) => {
            status_is_failure(http_response.inner.status)
                || http_response
                    .inner
                    .extensions
                    .get::<IncompleteResponseBody>()
                    .is_some()
        }
        // Mapping-only requests never touch the network, and go around the circuit before they
        // could get here.
        TransportOutcome::MappingOnly => false,
    };
    if is_failure {
        Outcome::Failure
    } else {
        Outcome::Success
    }
}

/// A status that says the target failed or is overloaded, rather than that the request was at
/// fault.
fn status_is_failure(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

const TURNED_AWAY_MESSAGE: &str =
    "Your request was rejected because the circuit breaker for this service is limiting requests";

/// The error for a fetch the circuit turned away. Its code comes from the connector error, so that
/// rejected subgraph and connector requests cannot drift apart.
fn turned_away_error() -> graphql::Error {
    graphql::Error::builder()
        .message(TURNED_AWAY_MESSAGE)
        .extension_code(Error::CircuitBreakerOpen.code())
        .build()
}

register_private_plugin!("apollo", "circuit_breaker", CircuitBreaker);

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
