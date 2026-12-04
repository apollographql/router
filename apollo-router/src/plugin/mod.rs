//! Plugin system for the router.
//!
//! Provides a customization mechanism for the router.
//!
//! Requests received by the router make their way through a processing pipeline. Each request is
//! processed at:
//!  - router
//!  - execution
//!  - subgraph (multiple in parallel if multiple subgraphs are accessed)
//!
//! stages.
//!
//! A plugin can choose to interact with the flow of requests at any or all of these stages of
//! processing. At each stage a [`Service`] is provided which provides an appropriate
//! mechanism for interacting with the request and response.

mod enabled;
pub mod serde;
#[macro_use]
pub mod test;

use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use ::serde::Deserialize;
/// The crate whose `Configuration` trait every plugin's `Config` must implement.
///
/// Declare a plugin's `Config` with its `#[configuration]` attribute, which needs a direct
/// dependency on `apollo-configuration`. The re-export lets a type the attribute can't express,
/// such as a tuple struct deriving `serde::Deserialize` and `schemars::JsonSchema`, implement
/// `apollo_configuration::Configuration` and `apollo_configuration::Validate` by hand without that
/// dependency. A plugin `Config`'s `Validate` rules run while the router configuration is parsed,
/// and their errors point at the offending values in the plugin's section.
pub use apollo_configuration;
use apollo_configuration::Configuration;
use apollo_configuration::ErrorCollector;
use apollo_configuration::Validate;
use apollo_federation::Supergraph;
use async_trait::async_trait;
pub use enabled::Enabled;
use futures::future::BoxFuture;
use multimap::MultiMap;
use once_cell::sync::Lazy;
use schemars::SchemaGenerator;
use serde_json::Value;
use tower::BoxError;
use tower::Service;
use tower::ServiceBuilder;
use tower::buffer::future::ResponseFuture;

use crate::ListenAddr;
use crate::axum_factory::Endpoint;
use crate::graphql;
use crate::layers::ServiceBuilderExt;
use crate::layers::unconstrained_buffer::UnconstrainedBuffer;
use crate::plugins::subscription::notification::Notify;
use crate::services::connector::request_service as connector_request;
use crate::services::execution;
use crate::services::router;
use crate::services::subgraph;
use crate::services::supergraph;
use crate::uplink::license_enforcement::LicensedSetting;

type ConfigFactory = for<'de> fn(
    &mut dyn erased_serde::Deserializer<'de>,
) -> Result<PluginConfig, erased_serde::Error>;

type InstanceFactory =
    fn(PluginInit<PluginConfig>) -> BoxFuture<'static, Result<Box<dyn DynPlugin>, BoxError>>;

type SchemaFactory = fn(&mut SchemaGenerator) -> schemars::Schema;

type LicensedFeaturesFactory = fn(&PluginConfig, &Supergraph) -> Vec<LicensedSetting>;

type StateFactory = fn(Option<&PluginState>) -> PluginState;

/// A plugin's [`PluginPrivate::State`], with its type erased so plugins of different types
/// can be kept together.
pub(crate) type PluginState = Arc<dyn std::any::Any + Send + Sync>;

/// Each built plugin's state, by plugin name.
pub(crate) type PluginStates = HashMap<String, PluginState>;

/// A plugin's config, deserialized when the router configuration is parsed. It validates
/// itself, so the configuration can run every plugin's rules without knowing their types.
#[derive(Clone)]
pub(crate) struct PluginConfig(Arc<dyn AnyConfig>);

/// A plugin `Config` behind [`PluginConfig`]: its own rules plus downcasting to its type.
trait AnyConfig: Validate + std::any::Any + Send + Sync {}

impl<C: Validate + std::any::Any + Send + Sync> AnyConfig for C {}

impl fmt::Debug for PluginConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Typed config may hold secrets and has no common `Debug` bound.
        f.write_str("PluginConfig")
    }
}

impl PluginConfig {
    pub(crate) fn new<C: Validate + Send + Sync + 'static>(config: C) -> Self {
        Self(Arc::new(config))
    }

    pub(crate) fn typed<C: Clone + 'static>(&self) -> Result<C, BoxError> {
        self.downcast_ref::<C>()
            .cloned()
            .ok_or_else(|| "retained plugin configuration has an unexpected type".into())
    }

    /// The config, when it is a `C`.
    pub(crate) fn downcast_ref<C: 'static>(&self) -> Option<&C> {
        (&*self.0 as &dyn std::any::Any).downcast_ref::<C>()
    }
}

impl Validate for PluginConfig {
    fn validate<'a>(&self, errors: ErrorCollector<'a>) {
        self.0.validate(errors)
    }
}

/// Global list of plugins.
#[linkme::distributed_slice]
pub static PLUGINS: [Lazy<PluginFactory>] = [..];

/// Initialise details for a plugin
#[non_exhaustive]
pub struct PluginInit<T> {
    /// Configuration
    pub config: T,
    /// Previous configuration (if this is a reload)
    pub(crate) previous_config: Option<T>,
    /// Router Supergraph Schema (schema definition language)
    pub supergraph_sdl: Arc<String>,
    /// Router Supergraph Schema ID (SHA256 of the SDL))
    pub(crate) supergraph_schema_id: Arc<String>,
    /// The parsed supergraph schema.
    pub(crate) supergraph: Supergraph,

    /// The parsed subgraph schemas from the query planner, keyed by subgraph name
    pub(crate) subgraph_schemas: Arc<crate::query_planner::SubgraphSchemas>,

    /// Launch ID
    pub(crate) launch_id: Option<Arc<String>>,

    pub(crate) notify: Notify<String, graphql::Response>,

    /// The full router configuration json for use by the telemetry plugin ONLY.
    /// NEVER use this in any other plugin. Plugins should only ever access their pre-defined
    /// configuration subset.
    pub(crate) full_config: Option<Value>,

    /// The full router yaml before it was parsed and env variables expanded
    pub(crate) raw_yaml: Option<Arc<str>>,

    /// This plugin's state; read it with [`state`](Self::state).
    pub(crate) state: Option<PluginState>,

    /// Built with [`fake_builder`](Self::fake_builder), outside any pipeline.
    fake: bool,
}

impl<T> PluginInit<T>
where
    T: for<'de> Deserialize<'de>,
{
    #[cfg(test)]
    pub(crate) fn fake_new(config: T, supergraph_sdl: Arc<String>) -> Self {
        PluginInit::fake_builder()
            .config(config)
            .supergraph_schema_id(crate::spec::Schema::schema_id(&supergraph_sdl).into_inner())
            .supergraph_sdl(supergraph_sdl)
            .launch_id(Arc::new("launch_id".to_string()))
            .notify(Notify::for_tests())
            .build()
    }
}

#[buildstructor::buildstructor]
impl<T> PluginInit<T>
where
    T: for<'de> Deserialize<'de>,
{
    /// Shares `schema`'s parsed supergraph rather than parsing the SDL again.
    #[builder(entry = "router_builder", exit = "build", visibility = "pub(crate)")]
    // buildstructor rejects an elided lifetime on a reference parameter.
    #[allow(clippy::needless_lifetimes)]
    fn router_new_builder<'schema>(
        config: T,
        schema: &'schema crate::spec::Schema,
        subgraph_schemas: Option<Arc<crate::query_planner::SubgraphSchemas>>,
        notify: Notify<String, graphql::Response>,
        full_config: Option<Value>,
        original_config_yaml: Option<Arc<str>>,
    ) -> Self {
        PluginInit {
            config,
            previous_config: None,
            supergraph_sdl: schema.as_string().clone(),
            supergraph_schema_id: schema.schema_id.clone().into_inner(),
            supergraph: schema.federation_supergraph().clone(),
            subgraph_schemas: subgraph_schemas.unwrap_or_default(),
            launch_id: schema.launch_id.clone(),
            notify,
            full_config,
            raw_yaml: original_config_yaml,
            state: None,
            fake: false,
        }
    }

    #[builder(entry = "builder", exit = "build", visibility = "pub")]
    /// Build a new PluginInit for the supplied configuration and SDL.
    ///
    /// You can reuse a notify instance, or build your own.
    ///
    /// # Panics
    ///
    /// `build()` panics if `supergraph_sdl` isn't a valid supergraph. Use `try_builder` to get
    /// an error instead. Empty SDL gives plugins a minimal supergraph.
    pub(crate) fn new_builder(
        config: T,
        previous_config: Option<T>,
        supergraph_sdl: Arc<String>,
        supergraph_schema_id: Arc<String>,
        subgraph_schemas: Option<Arc<crate::query_planner::SubgraphSchemas>>,
        launch_id: Option<Option<Arc<String>>>,
        notify: Notify<String, graphql::Response>,
        full_config: Option<Value>,
        original_config_yaml: Option<Arc<str>>,
    ) -> Self {
        let supergraph =
            parse_supergraph(&supergraph_sdl).expect("`supergraph_sdl` must be a valid supergraph");
        PluginInit {
            config,
            previous_config,
            supergraph_sdl,
            supergraph_schema_id,
            supergraph,
            subgraph_schemas: subgraph_schemas.unwrap_or_default(),
            launch_id: launch_id.flatten(),
            notify,
            full_config,
            raw_yaml: original_config_yaml,
            state: None,
            fake: false,
        }
    }

    #[builder(entry = "try_builder", exit = "build", visibility = "pub")]
    /// Try to build a new PluginInit for the supplied json configuration and SDL.
    ///
    /// You can reuse a notify instance, or build your own.
    ///
    /// # Errors
    ///
    /// `build()` returns an error if the JSON doesn't match the configuration format, or if
    /// `supergraph_sdl` isn't a valid supergraph.
    pub(crate) fn try_new_builder(
        config: serde_json::Value,
        previous_config: Option<serde_json::Value>,
        supergraph_sdl: Arc<String>,
        supergraph_schema_id: Arc<String>,
        subgraph_schemas: Option<Arc<crate::query_planner::SubgraphSchemas>>,
        launch_id: Option<Arc<String>>,
        notify: Notify<String, graphql::Response>,
        full_config: Option<Value>,
        original_config_yaml: Option<Arc<str>>,
    ) -> Result<Self, BoxError> {
        let config: T = serde_json::from_value(config)?;
        let previous_config = previous_config.map(serde_json::from_value).transpose()?;
        let supergraph = parse_supergraph(&supergraph_sdl)?;
        Ok(PluginInit {
            config,
            previous_config,
            supergraph_sdl,
            supergraph,
            supergraph_schema_id,
            subgraph_schemas: subgraph_schemas.unwrap_or_default(),
            launch_id,
            notify,
            full_config,
            raw_yaml: original_config_yaml,
            state: None,
            fake: false,
        })
    }

    /// Create a new PluginInit builder for tests.
    ///
    /// Without `supergraph_sdl`, or with an empty one, plugins see a minimal supergraph.
    ///
    /// # Panics
    ///
    /// `build()` panics if `supergraph_sdl` is set and isn't a valid supergraph.
    #[builder(entry = "fake_builder", exit = "build", visibility = "pub")]
    fn fake_new_builder(
        config: T,
        previous_config: Option<T>,
        supergraph_sdl: Option<Arc<String>>,
        supergraph_schema_id: Option<Arc<String>>,
        subgraph_schemas: Option<Arc<crate::query_planner::SubgraphSchemas>>,
        launch_id: Option<Arc<String>>,
        notify: Option<Notify<String, graphql::Response>>,
        full_config: Option<Value>,
        original_config_yaml: Option<Arc<str>>,
    ) -> Self {
        let supergraph = parse_supergraph(supergraph_sdl.as_deref().map_or("", String::as_str))
            .expect("`supergraph_sdl` must be a valid supergraph");
        PluginInit {
            config,
            previous_config,
            supergraph_sdl: supergraph_sdl.unwrap_or_default(),
            supergraph_schema_id: supergraph_schema_id.unwrap_or_default(),
            supergraph,
            subgraph_schemas: subgraph_schemas.unwrap_or_default(),
            launch_id,
            notify: notify.unwrap_or_else(Notify::for_tests),
            full_config,
            raw_yaml: original_config_yaml,
            state: None,
            fake: true,
        }
    }
}

impl PluginInit<serde_json::Value> {
    /// Attempts to convert the plugin configuration from `serde_json::Value` to the desired type `T`
    pub fn with_deserialized_config<T>(self) -> Result<PluginInit<T>, BoxError>
    where
        T: for<'de> Deserialize<'de>,
    {
        self.try_map_config(|config| Ok(serde_json::from_value(config)?))
    }
}

impl<T> PluginInit<T> {
    /// The same initialisation context with different plugin configuration.
    pub(crate) fn with_config<C>(&self, config: C, previous_config: Option<C>) -> PluginInit<C> {
        PluginInit {
            config,
            previous_config,
            supergraph_sdl: self.supergraph_sdl.clone(),
            supergraph_schema_id: self.supergraph_schema_id.clone(),
            supergraph: self.supergraph.clone(),
            subgraph_schemas: self.subgraph_schemas.clone(),
            launch_id: self.launch_id.clone(),
            notify: self.notify.clone(),
            full_config: self.full_config.clone(),
            raw_yaml: self.raw_yaml.clone(),
            state: None,
            fake: self.fake,
        }
    }

    /// The plugin's state: on a reload, a copy of the state its instance in the running
    /// pipeline holds; otherwise `S::default()`.
    ///
    /// # Panics
    /// Panics when `S` isn't the plugin's own [`State`](PluginPrivate::State) type, or when
    /// no state was set and this init wasn't built with [`fake_builder`](Self::fake_builder).
    // Only test plugins keep state so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn state<S: Default + Send + Sync + 'static>(&self) -> Arc<S> {
        match &self.state {
            Some(state) => state
                .clone()
                .downcast()
                .expect("a plugin's state is always built as its own State type"),
            // Nothing keeps the state of a plugin a unit test builds outside a pipeline.
            None if self.fake => Arc::default(),
            None => panic!(
                "this plugin was built without a state: build it in a pipeline, or with `PluginInit::fake_builder` in a unit test"
            ),
        }
    }

    fn try_map_config<C>(
        self,
        convert: impl Fn(T) -> Result<C, BoxError>,
    ) -> Result<PluginInit<C>, BoxError> {
        Ok(PluginInit {
            config: convert(self.config)?,
            previous_config: self.previous_config.map(&convert).transpose()?,
            supergraph_sdl: self.supergraph_sdl,
            supergraph_schema_id: self.supergraph_schema_id,
            supergraph: self.supergraph,
            subgraph_schemas: self.subgraph_schemas,
            launch_id: self.launch_id,
            notify: self.notify,
            full_config: self.full_config,
            raw_yaml: self.raw_yaml,
            state: self.state,
            fake: self.fake,
        })
    }
}

/// Parses `supergraph_sdl`, or returns a minimal supergraph when it's empty.
fn parse_supergraph(supergraph_sdl: &str) -> Result<Supergraph, BoxError> {
    static MINIMAL: Lazy<Supergraph> = Lazy::new(|| {
        Supergraph::new_with_router_specs(include_str!("../testdata/minimal_supergraph.graphql"))
            .expect("the minimal supergraph is valid")
    });
    if supergraph_sdl.is_empty() {
        return Ok(MINIMAL.clone());
    }
    Ok(Supergraph::new_with_router_specs(supergraph_sdl)?)
}

/// Factories for plugin schema and configuration.
#[derive(Clone)]
pub struct PluginFactory {
    pub(crate) name: String,
    pub(crate) hidden_from_config_json_schema: bool,
    /// Whether the router builds this plugin even when the configuration has no section for
    /// it, with its default config. Set by registering it with
    /// `register_private_plugin!(…, mandatory)`.
    pub(crate) mandatory: bool,
    config_factory: ConfigFactory,
    instance_factory: InstanceFactory,
    schema_factory: SchemaFactory,
    licensed_features_factory: LicensedFeaturesFactory,
    state_factory: StateFactory,
    pub(crate) type_id: TypeId,
}

impl fmt::Debug for PluginFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginFactory")
            .field("name", &self.name)
            .field("type_id", &self.type_id)
            .finish()
    }
}

impl PluginFactory {
    pub(crate) fn is_apollo(&self) -> bool {
        self.name.starts_with("apollo.") || self.name.starts_with("experimental.")
    }

    /// Create a plugin factory.
    pub fn new<P: PluginUnstable>(group: &str, name: &str) -> PluginFactory {
        Self::new_private::<P>(group, name)
    }

    /// Create a plugin factory.
    pub(crate) fn new_private<P: PluginPrivate>(group: &str, name: &str) -> PluginFactory {
        let plugin_factory_name = if group.is_empty() {
            name.to_string()
        } else {
            format!("{group}.{name}")
        };
        tracing::debug!(%plugin_factory_name, "creating plugin factory");
        PluginFactory {
            name: plugin_factory_name,
            hidden_from_config_json_schema: P::HIDDEN_FROM_CONFIG_JSON_SCHEMA,
            mandatory: false,
            config_factory: |deserializer| {
                let config: P::Config = erased_serde::deserialize(deserializer)?;
                Ok(PluginConfig::new(config))
            },
            instance_factory: |init| {
                Box::pin(async move {
                    let init = init.try_map_config(|config| config.typed())?;
                    let plugin = P::new(init).await?;
                    Ok(Box::new(plugin) as Box<dyn DynPlugin>)
                })
            },
            schema_factory: |generator| generator.subschema_for::<<P as PluginPrivate>::Config>(),
            // Panics rather than reporting no settings, which would pass the license check.
            licensed_features_factory: |config, supergraph| {
                let config = config
                    .downcast_ref::<P::Config>()
                    .expect("a plugin's section is always parsed or built as its own Config type");
                P::licensed_features(config, supergraph)
            },
            state_factory: |previous| {
                let state: P::State = previous
                    .map(|previous| {
                        previous
                            .downcast_ref::<P::State>()
                            .expect("a plugin's state is always built as its own State type")
                            .clone()
                    })
                    .unwrap_or_default();
                Arc::new(state)
            },
            type_id: TypeId::of::<P>(),
        }
    }

    /// Marks the plugin as built even when the configuration has no section for it.
    pub(crate) fn into_mandatory(self) -> Self {
        Self {
            mandatory: true,
            ..self
        }
    }

    /// Deserializes a plugin's config from the deserializer the configuration is parsed with,
    /// so errors keep their path in the document.
    pub(crate) fn parse_config<'de>(
        &self,
        deserializer: &mut dyn erased_serde::Deserializer<'de>,
    ) -> Result<PluginConfig, erased_serde::Error> {
        (self.config_factory)(deserializer)
    }

    /// Deserializes a plugin's config from a JSON value, such as the empty section a mandatory
    /// plugin runs with when the configuration has none.
    pub(crate) fn parse_config_value(
        &self,
        config: serde_json::Value,
    ) -> Result<PluginConfig, BoxError> {
        let mut deserializer = <dyn erased_serde::Deserializer>::erase(config);
        Ok(self.parse_config(&mut deserializer)?)
    }

    /// The config the plugin runs with when the configuration has no section for it.
    pub(crate) fn default_config(&self) -> Result<PluginConfig, BoxError> {
        self.parse_config_value(Value::Object(serde_json::Map::new()))
    }

    /// The state for a new instance of this plugin: a copy of `previous`, the state of its
    /// instance in the running pipeline, or the default state when there is none.
    ///
    /// # Panics
    /// Panics when `previous` was built by another plugin.
    pub(crate) fn new_state(&self, previous: Option<&PluginState>) -> PluginState {
        (self.state_factory)(previous)
    }

    /// Constructs the plugin from config deserialized by [`Self::parse_config`].
    pub(crate) async fn create_from_config(
        &self,
        init: PluginInit<PluginConfig>,
    ) -> Result<Box<dyn DynPlugin>, BoxError> {
        (self.instance_factory)(init).await
    }

    /// Deserializes `init`'s config and constructs the plugin from it.
    #[cfg(test)]
    pub(crate) async fn create_instance(
        &self,
        init: PluginInit<serde_json::Value>,
    ) -> Result<Box<dyn DynPlugin>, BoxError> {
        let init = init.try_map_config(|config| self.parse_config_value(config))?;
        self.create_from_config(init).await
    }

    #[cfg(test)]
    pub(crate) async fn create_instance_without_schema(
        &self,
        configuration: &serde_json::Value,
    ) -> Result<Box<dyn DynPlugin>, BoxError> {
        self.create_instance(
            PluginInit::fake_builder()
                .config(configuration.clone())
                .build(),
        )
        .await
    }

    pub(crate) fn create_schema(&self, generator: &mut SchemaGenerator) -> schemars::Schema {
        (self.schema_factory)(generator)
    }

    /// The settings in `config`, parsed by [`Self::parse_config`], that need a license.
    /// See [`PluginPrivate::licensed_features`].
    pub(crate) fn licensed_features(
        &self,
        config: &PluginConfig,
        supergraph: &Supergraph,
    ) -> Vec<LicensedSetting> {
        (self.licensed_features_factory)(config, supergraph)
    }
}

// If we wanted to create a custom subset of plugins, this is where we would do it
/// Get a copy of the registered plugin factories.
pub(crate) fn plugins() -> impl Iterator<Item = &'static Lazy<PluginFactory>> {
    PLUGINS.iter()
}

/// All router plugins must implement the Plugin trait.
///
/// This trait defines lifecycle hooks that enable hooking into Apollo Router services.
/// The trait also provides a default implementations for each hook, which returns the associated service unmodified.
/// For more information about the plugin lifecycle please check this documentation <https://www.apollographql.com/docs/router/customizations/native/#plugin-lifecycle>
#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    /// The configuration for this plugin.
    /// Declare it with `#[apollo_configuration::configuration]`. Implement [`Validate`] and
    /// [`Configuration`] by hand only where the attribute can't express the type, such as a
    /// tuple struct. Use `()` for a plugin without configuration.
    ///
    /// If a plugin is [registered][crate::register_plugin],
    /// it can be enabled through the `plugins` section of Router YAML configuration
    /// by having a sub-section named after the plugin.
    /// The contents of this section are deserialized into this `Config` type and its
    /// [`Validate`] rules run while the router configuration is parsed, so their errors point at
    /// this section. The config is then passed to [`Plugin::new`] as part of [`PluginInit`].
    type Config: Configuration + Clone + Send + Sync + 'static;

    /// This is invoked once after the router starts and compiled-in
    /// plugins are registered.
    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError>
    where
        Self: Sized;

    /// This function is EXPERIMENTAL and its signature is subject to change.
    ///
    /// This service runs at the very beginning and very end of the request lifecycle.
    /// It's the entrypoint of every requests and also the last hook before sending the response.
    /// Define `router_service` if your customization needs to interact at the earliest or latest point possible.
    /// For example, this is a good opportunity to perform JWT verification before allowing a request to proceed further.
    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        service
    }

    /// This service runs after the HTTP request payload has been deserialized into a GraphQL request,
    /// and before the GraphQL response payload is serialized into a raw HTTP response.
    /// Define `supergraph_service` if your customization needs to interact at the earliest or latest point possible, yet operates on GraphQL payloads.
    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        service
    }

    /// This service handles initiating the execution of a query plan after it's been generated.
    /// Define `execution_service` if your customization includes logic to govern execution (for example, if you want to block a particular query based on a policy decision).
    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        service
    }

    /// This service handles communication between the Apollo Router and your subgraphs.
    /// Define `subgraph_service` to configure this communication (for example, to dynamically add headers to pass to a subgraph).
    /// The `_subgraph_name` parameter is useful if you need to apply a customization only specific subgraphs.
    fn subgraph_service(
        &self,
        _subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        service
    }

    /// Return the name of the plugin.
    fn name(&self) -> &'static str
    where
        Self: Sized,
    {
        get_type_of(self)
    }

    /// Return one or several `Endpoint`s and `ListenAddr` and the router will serve your custom web Endpoint(s).
    ///
    /// This method is experimental and subject to change post 1.0
    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        MultiMap::new()
    }
}

/// Plugin trait for unstable features
///
/// This trait defines lifecycle hooks that enable hooking into Apollo Router services. The hooks that are not already defined
/// in the [Plugin] trait are not considered stable and may change at any moment.
/// The trait also provides a default implementations for each hook, which returns the associated service unmodified.
/// For more information about the plugin lifecycle please check this documentation <https://www.apollographql.com/docs/router/customizations/native/#plugin-lifecycle>
#[async_trait]
pub trait PluginUnstable: Send + Sync + 'static {
    /// The configuration for this plugin.
    /// Declare it with `#[apollo_configuration::configuration]`. Implement [`Validate`] and
    /// [`Configuration`] by hand only where the attribute can't express the type, such as a
    /// tuple struct. Use `()` for a plugin without configuration.
    ///
    /// If a plugin is [registered][crate::register_plugin],
    /// it can be enabled through the `plugins` section of Router YAML configuration
    /// by having a sub-section named after the plugin.
    /// The contents of this section are deserialized into this `Config` type and its
    /// [`Validate`] rules run while the router configuration is parsed, so their errors point at
    /// this section. The config is then passed to [`Plugin::new`] as part of [`PluginInit`].
    type Config: Configuration + Clone + Send + Sync + 'static;

    /// This is invoked once after the router starts and compiled-in
    /// plugins are registered.
    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError>
    where
        Self: Sized;

    /// This function is EXPERIMENTAL and its signature is subject to change.
    ///
    /// This service runs at the very beginning and very end of the request lifecycle.
    /// It's the entrypoint of every requests and also the last hook before sending the response.
    /// Define supergraph_service if your customization needs to interact at the earliest or latest point possible.
    /// For example, this is a good opportunity to perform JWT verification before allowing a request to proceed further.
    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        service
    }

    /// This service runs after the HTTP request payload has been deserialized into a GraphQL request,
    /// and before the GraphQL response payload is serialized into a raw HTTP response.
    /// Define supergraph_service if your customization needs to interact at the earliest or latest point possible, yet operates on GraphQL payloads.
    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        service
    }

    /// This service handles initiating the execution of a query plan after it's been generated.
    /// Define `execution_service` if your customization includes logic to govern execution (for example, if you want to block a particular query based on a policy decision).
    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        service
    }

    /// This service handles communication between the Apollo Router and your subgraphs.
    /// Define `subgraph_service` to configure this communication (for example, to dynamically add headers to pass to a subgraph).
    /// The `_subgraph_name` parameter is useful if you need to apply a customization only specific subgraphs.
    fn subgraph_service(
        &self,
        _subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        service
    }

    /// This service handles individual requests to Apollo Connectors.
    ///
    /// Define `connector_request_service` to configure this communication, for example to
    /// dynamically add headers to pass to a REST API. The `source_name` parameter is useful if
    /// you need to apply a customization only to specific connectors.
    ///
    /// One GraphQL operation may produce many connector requests, so this service is
    /// called once per outbound request, not once per operation.
    ///
    /// On the request, a plugin can:
    ///
    /// - read and rewrite the outbound HTTP request — URI, headers, body and method —
    ///   through [`Request::transport_request`]. Note that the method is *not*
    ///   rewritable through the coprocessor `ConnectorRequest` stage, so a plugin that
    ///   changes it has no coprocessor equivalent;
    /// - read the router request that produced it, through
    ///   [`Request::supergraph_request`];
    /// - read and write request-scoped state through [`Request::context`];
    /// - fail the request without making it, through
    ///   [`Request::into_error_response`] — the equivalent of a coprocessor returning
    ///   `Control::Break`.
    ///
    /// On the response, a plugin can read and write [`Response::context`], read and
    /// rewrite the raw transport outcome through [`Response::transport_outcome`], and
    /// read or replace what is returned to the client through [`Response::data`],
    /// [`Response::error`] and their setters. Rewriting `transport_outcome` does not
    /// recompute the mapped response, so changing one without the other makes
    /// telemetry disagree with what the client receives.
    ///
    /// [`Request::transport_request`]: connector_request::Request::transport_request
    /// [`Request::supergraph_request`]: connector_request::Request::supergraph_request
    /// [`Request::context`]: connector_request::Request::context
    /// [`Request::into_error_response`]: connector_request::Request::into_error_response
    /// [`Response::context`]: connector_request::Response::context
    /// [`Response::transport_outcome`]: connector_request::Response::transport_outcome
    /// [`Response::data`]: connector_request::Response::data
    /// [`Response::error`]: connector_request::Response::error
    fn connector_request_service(
        &self,
        service: connector_request::BoxCloneService,
        _source_name: String,
    ) -> connector_request::BoxCloneService {
        service
    }

    /// Return the name of the plugin.
    fn name(&self) -> &'static str
    where
        Self: Sized,
    {
        get_type_of(self)
    }

    /// Return one or several `Endpoint`s and `ListenAddr` and the router will serve your custom web Endpoint(s).
    ///
    /// This method is experimental and subject to change post 1.0
    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        MultiMap::new()
    }

    /// test
    fn unstable_method(&self);
}

#[async_trait]
impl<P> PluginUnstable for P
where
    P: Plugin,
{
    type Config = <P as Plugin>::Config;

    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError>
    where
        Self: Sized,
    {
        Plugin::new(init).await
    }

    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        Plugin::router_service(self, service)
    }

    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        Plugin::supergraph_service(self, service)
    }

    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        Plugin::execution_service(self, service)
    }

    fn subgraph_service(
        &self,
        subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        Plugin::subgraph_service(self, subgraph_name, service)
    }

    // No `connector_request_service` forwarding here on purpose: the hook is only on
    // `PluginUnstable`, so a plugin that implements the stable `Plugin` trait gets the
    // passthrough default rather than a customization point that is still settling.

    /// Return the name of the plugin.
    fn name(&self) -> &'static str
    where
        Self: Sized,
    {
        Plugin::name(self)
    }

    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        Plugin::web_endpoints(self)
    }

    fn unstable_method(&self) {
        todo!()
    }
}

/// Internal Plugin trait
///
/// This trait defines lifecycle hooks that enable hooking into Apollo Router services. The hooks that are not already defined
/// in the [Plugin] or [PluginUnstable] traits are internal hooks not yet open to public usage. This allows testing of new plugin
/// hooks without committing to their API right away.
/// The trait also provides a default implementations for each hook, which returns the associated service unmodified.
/// For more information about the plugin lifecycle please check this documentation <https://www.apollographql.com/docs/router/customizations/native/#plugin-lifecycle>
#[async_trait]
pub(crate) trait PluginPrivate: Send + Sync + 'static {
    /// The configuration for this plugin.
    /// Declare it with `#[apollo_configuration::configuration]`. Implement [`Validate`] and
    /// [`Configuration`] by hand only where the attribute can't express the type, such as a
    /// tuple struct. Use `()` for a plugin without configuration.
    ///
    /// If a plugin is [registered][crate::register_plugin],
    /// it can be enabled through the `plugins` section of Router YAML configuration
    /// by having a sub-section named after the plugin.
    /// The contents of this section are deserialized into this `Config` type and its
    /// [`Validate`] rules run while the router configuration is parsed, so their errors point at
    /// this section. The config is then passed to [`Plugin::new`] as part of [`PluginInit`].
    type Config: Configuration + Clone + Send + Sync + 'static;

    /// What this plugin keeps across reloads; `()` for a plugin that keeps nothing.
    ///
    /// The router keeps the state of every running plugin. On a reload, each new instance
    /// gets a clone of the state its running instance holds, or `Default` when the running
    /// pipeline didn't build this plugin, and reads it from
    /// [`PluginInit::state`] in [`new`](Self::new). A plugin updates its state in place
    /// while it serves. A reload that fails drops its clones, so the running pipeline's
    /// state is untouched, and the next attempt clones it again.
    ///
    /// `clone()` must return an independent copy, so that the running pipeline and the one
    /// being built never share state. A derived `Clone` on a state holding `Arc<Mutex<_>>`
    /// clones the handle, not what it guards: implement `Clone` to copy what is inside.
    ///
    /// Telemetry instruments don't belong in the state: [`activate`](Self::activate) can
    /// install new meter providers, and instruments from the previous ones stop reporting.
    /// Create them when the service stacks are built.
    type State: Clone + Default + Send + Sync + 'static;

    const HIDDEN_FROM_CONFIG_JSON_SCHEMA: bool = false;

    /// The settings in `config` that need a license feature, when the router serves
    /// `supergraph`.
    ///
    /// The startup license check calls this for every plugin with a section in the router
    /// configuration, and refuses to start or reload when the license lacks the feature a
    /// returned setting needs. Return only settings that are in effect: a section that turns a
    /// licensed feature off, or whose feature `supergraph` doesn't use, needs no license. The
    /// default returns nothing.
    fn licensed_features(_config: &Self::Config, _supergraph: &Supergraph) -> Vec<LicensedSetting> {
        Vec::new()
    }

    /// This is invoked once after the router starts and compiled-in
    /// plugins are registered.
    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError>
    where
        Self: Sized;

    /// This function is EXPERIMENTAL and its signature is subject to change.
    ///
    /// This service runs at the very beginning and very end of the request lifecycle.
    /// It's the entrypoint of every requests and also the last hook before sending the response.
    /// Define supergraph_service if your customization needs to interact at the earliest or latest point possible.
    /// For example, this is a good opportunity to perform JWT verification before allowing a request to proceed further.
    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        service
    }

    /// This service runs after the HTTP request payload has been deserialized into a GraphQL request,
    /// and before the GraphQL response payload is serialized into a raw HTTP response.
    /// Define supergraph_service if your customization needs to interact at the earliest or latest point possible, yet operates on GraphQL payloads.
    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        service
    }

    /// This service handles initiating the execution of a query plan after it's been generated.
    /// Define `execution_service` if your customization includes logic to govern execution (for example, if you want to block a particular query based on a policy decision).
    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        service
    }

    /// This service handles communication between the Apollo Router and your subgraphs.
    /// Define `subgraph_service` to configure this communication (for example, to dynamically add headers to pass to a subgraph).
    /// The `_subgraph_name` parameter is useful if you need to apply a customization only specific subgraphs.
    fn subgraph_service(
        &self,
        _subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        service
    }

    /// This service handles HTTP communication
    fn http_client_service(
        &self,
        _subgraph_name: &str,
        service: crate::services::http::BoxCloneService,
    ) -> crate::services::http::BoxCloneService {
        service
    }

    /// This service handles individual requests to Apollo Connectors
    fn connector_request_service(
        &self,
        service: connector_request::BoxCloneService,
        _source_name: String,
    ) -> connector_request::BoxCloneService {
        service
    }

    /// This service handles connector execution (wrapping individual connector requests)
    fn connector_service(
        &self,
        service: crate::services::connect::BoxCloneService,
    ) -> crate::services::connect::BoxCloneService {
        service
    }

    /// Return the name of the plugin.
    fn name(&self) -> &'static str
    where
        Self: Sized,
    {
        get_type_of(self)
    }

    /// Return one or several `Endpoint`s and `ListenAddr` and the router will serve your custom web Endpoint(s).
    ///
    /// This method is experimental and subject to change post 1.0
    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        MultiMap::new()
    }

    /// The point of no return this plugin is about to go live
    fn activate(&self) {}
}

#[async_trait]
impl<P> PluginPrivate for P
where
    P: PluginUnstable,
{
    type Config = <P as PluginUnstable>::Config;
    type State = ();

    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError>
    where
        Self: Sized,
    {
        PluginUnstable::new(init).await
    }

    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        PluginUnstable::router_service(self, service)
    }

    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        PluginUnstable::supergraph_service(self, service)
    }

    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        PluginUnstable::execution_service(self, service)
    }

    fn subgraph_service(
        &self,
        subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        PluginUnstable::subgraph_service(self, subgraph_name, service)
    }

    fn connector_request_service(
        &self,
        service: connector_request::BoxCloneService,
        source_name: String,
    ) -> connector_request::BoxCloneService {
        PluginUnstable::connector_request_service(self, service, source_name)
    }

    /// Return the name of the plugin.
    fn name(&self) -> &'static str
    where
        Self: Sized,
    {
        PluginUnstable::name(self)
    }

    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        PluginUnstable::web_endpoints(self)
    }

    fn activate(&self) {}
}

fn get_type_of<T>(_: &T) -> &'static str {
    std::any::type_name::<T>()
}

/// All router plugins must implement the DynPlugin trait.
///
/// This trait defines lifecycle hooks that enable hooking into Apollo Router services.
/// The trait also provides a default implementations for each hook, which returns the associated service unmodified.
/// For more information about the plugin lifecycle please check this documentation <https://www.apollographql.com/docs/router/customizations/native/#plugin-lifecycle>
#[async_trait]
pub(crate) trait DynPlugin: Send + Sync + 'static {
    /// This service runs at the very beginning and very end of the request lifecycle.
    /// It's the entrypoint of every requests and also the last hook before sending the response.
    /// Define supergraph_service if your customization needs to interact at the earliest or latest point possible.
    /// For example, this is a good opportunity to perform JWT verification before allowing a request to proceed further.
    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService;

    /// This service runs after the HTTP request payload has been deserialized into a GraphQL request,
    /// and before the GraphQL response payload is serialized into a raw HTTP response.
    /// Define supergraph_service if your customization needs to interact at the earliest or latest point possible, yet operates on GraphQL payloads.
    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService;

    /// This service handles initiating the execution of a query plan after it's been generated.
    /// Define `execution_service` if your customization includes logic to govern execution (for example, if you want to block a particular query based on a policy decision).
    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService;

    /// This service handles communication between the Apollo Router and your subgraphs.
    /// Define `subgraph_service` to configure this communication (for example, to dynamically add headers to pass to a subgraph).
    /// The `_subgraph_name` parameter is useful if you need to apply a customization only on specific subgraphs.
    fn subgraph_service(
        &self,
        _subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService;

    /// This service handles HTTP communication
    fn http_client_service(
        &self,
        _subgraph_name: &str,
        service: crate::services::http::BoxCloneService,
    ) -> crate::services::http::BoxCloneService;

    /// This service handles individual requests to Apollo Connectors
    fn connector_request_service(
        &self,
        service: connector_request::BoxCloneService,
        source_name: String,
    ) -> connector_request::BoxCloneService;

    /// This service handles connector execution (wrapping individual connector requests)
    fn connector_service(
        &self,
        service: crate::services::connect::BoxCloneService,
    ) -> crate::services::connect::BoxCloneService;

    /// Return the name of the plugin.
    fn name(&self) -> &'static str;

    /// Return one or several `Endpoint`s and `ListenAddr` and the router will serve your custom web Endpoint(s).
    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint>;

    /// Support downcasting
    fn as_any(&self) -> &dyn std::any::Any;

    /// Support downcasting
    #[cfg(test)]
    #[allow(dead_code)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// The point of no return, this plugin is about to go live
    fn activate(&self) {}
}

#[async_trait]
impl<T> DynPlugin for T
where
    T: PluginPrivate,
    for<'de> <T as PluginPrivate>::Config: Deserialize<'de>,
{
    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        self.router_service(service)
    }

    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        self.supergraph_service(service)
    }

    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        self.execution_service(service)
    }

    fn subgraph_service(
        &self,
        name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        self.subgraph_service(name, service)
    }

    /// This service handles HTTP communication
    fn http_client_service(
        &self,
        name: &str,
        service: crate::services::http::BoxCloneService,
    ) -> crate::services::http::BoxCloneService {
        self.http_client_service(name, service)
    }

    fn connector_request_service(
        &self,
        service: connector_request::BoxCloneService,
        source_name: String,
    ) -> connector_request::BoxCloneService {
        self.connector_request_service(service, source_name)
    }

    fn connector_service(
        &self,
        service: crate::services::connect::BoxCloneService,
    ) -> crate::services::connect::BoxCloneService {
        self.connector_service(service)
    }

    fn name(&self) -> &'static str {
        self.name()
    }

    /// Return one or several `Endpoint`s and `ListenAddr` and the router will serve your custom web Endpoint(s).
    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        self.web_endpoints()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn activate(&self) {
        self.activate()
    }
}

impl<T> From<T> for Box<dyn DynPlugin>
where
    T: PluginPrivate,
{
    fn from(value: T) -> Self {
        Box::new(value)
    }
}

/// Register a plugin with a group and a name
/// Grouping prevent name clashes for plugins, so choose something unique, like your domain name.
/// Plugins will appear in the configuration as a layer property called: {group}.{name}
#[macro_export]
macro_rules! register_plugin {
    ($group: literal, $name: literal, $plugin_type: ident <  $generic: ident >) => {
        //  Artificial scope to avoid naming collisions
        const _: () = {
            use $crate::_private::PLUGINS;
            use $crate::_private::PluginFactory;
            use $crate::_private::once_cell::sync::Lazy;

            #[$crate::_private::linkme::distributed_slice(PLUGINS)]
            #[linkme(crate = $crate::_private::linkme)]
            static REGISTER_PLUGIN: Lazy<PluginFactory> = Lazy::new(|| {
                $crate::plugin::PluginFactory::new::<$plugin_type<$generic>>($group, $name)
            });
        };
    };

    ($group: literal, $name: expr, $plugin_type: ident) => {
        //  Artificial scope to avoid naming collisions
        const _: () = {
            use $crate::_private::PLUGINS;
            use $crate::_private::PluginFactory;
            use $crate::_private::once_cell::sync::Lazy;

            #[$crate::_private::linkme::distributed_slice(PLUGINS)]
            #[linkme(crate = $crate::_private::linkme)]
            static REGISTER_PLUGIN: Lazy<PluginFactory> =
                Lazy::new(|| $crate::plugin::PluginFactory::new::<$plugin_type>($group, $name));
        };
    };
}

/// Register a private plugin with a group and a name
/// Grouping prevent name clashes for plugins, so choose something unique, like your domain name.
/// Plugins will appear in the configuration as a layer property called: {group}.{name}
#[macro_export]
macro_rules! register_private_plugin {
    ($group: literal, $name: literal, $plugin_type: ident <  $generic: ident >) => {
        //  Artificial scope to avoid naming collisions
        const _: () = {
            use $crate::_private::PLUGINS;
            use $crate::_private::PluginFactory;
            use $crate::_private::once_cell::sync::Lazy;

            #[$crate::_private::linkme::distributed_slice(PLUGINS)]
            #[linkme(crate = $crate::_private::linkme)]
            static REGISTER_PLUGIN: Lazy<PluginFactory> = Lazy::new(|| {
                $crate::plugin::PluginFactory::new_private::<$plugin_type<$generic>>($group, $name)
            });
        };
    };

    ($group: literal, $name: literal, $plugin_type: ident) => {
        //  Artificial scope to avoid naming collisions
        const _: () = {
            use $crate::_private::PLUGINS;
            use $crate::_private::PluginFactory;
            use $crate::_private::once_cell::sync::Lazy;

            #[$crate::_private::linkme::distributed_slice(PLUGINS)]
            #[linkme(crate = $crate::_private::linkme)]
            static REGISTER_PLUGIN: Lazy<PluginFactory> = Lazy::new(|| {
                $crate::plugin::PluginFactory::new_private::<$plugin_type>($group, $name)
            });
        };
    };
    // A plugin the router builds even when the configuration has no section for it.
    ($group: literal, $name: literal, $plugin_type: ident, mandatory) => {
        //  Artificial scope to avoid naming collisions
        const _: () = {
            use $crate::_private::PLUGINS;
            use $crate::_private::PluginFactory;
            use $crate::_private::once_cell::sync::Lazy;

            #[$crate::_private::linkme::distributed_slice(PLUGINS)]
            #[linkme(crate = $crate::_private::linkme)]
            static REGISTER_PLUGIN: Lazy<PluginFactory> = Lazy::new(|| {
                $crate::plugin::PluginFactory::new_private::<$plugin_type>($group, $name)
                    .into_mandatory()
            });
        };
    };
}

/// Handler represents a [`Plugin`] endpoint.
#[derive(Clone)]
pub(crate) struct Handler {
    // BoxCloneService is Send but not Sync. The buffer's handle (Arc + Sender) is Sync,
    // which is required for axum's route_service handler to be usable across threads.
    service: UnconstrainedBuffer<
        router::Request,
        <router::BoxCloneService as Service<router::Request>>::Future,
    >,
}

impl Handler {
    pub(crate) fn new(service: router::BoxCloneService) -> Self {
        Self {
            service: ServiceBuilder::new().buffered().service(service),
        }
    }
}

impl Service<router::Request> for Handler {
    type Response = router::Response;
    type Error = BoxError;
    type Future = ResponseFuture<BoxFuture<'static, Result<Self::Response, Self::Error>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, req: router::Request) -> Self::Future {
        self.service.call(req)
    }
}

impl From<router::BoxCloneService> for Handler {
    fn from(original: router::BoxCloneService) -> Self {
        Self::new(original)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UnitPlugin;

    #[async_trait]
    impl Plugin for UnitPlugin {
        type Config = ();

        async fn new(_init: PluginInit<Self::Config>) -> Result<Self, BoxError> {
            Ok(Self)
        }
    }

    /// `type Config = ()` plugins load from a `null` section, which is how `plugin_name:` parses.
    #[tokio::test]
    async fn plugins_without_config_load() {
        let factory = PluginFactory::new::<UnitPlugin>("test", "unit");

        factory
            .create_instance_without_schema(&Value::Null)
            .await
            .expect("a null section is a valid `()` config");
    }

    #[test]
    fn a_fake_init_without_a_state_reads_the_default() {
        let init = PluginInit::fake_builder().config(()).build();

        assert_eq!(*init.with_config((), None).state::<u32>(), 0);
    }

    #[test]
    #[should_panic(
        expected = "this plugin was built without a state: build it in a pipeline, or with `PluginInit::fake_builder` in a unit test"
    )]
    fn an_init_without_a_state_panics_outside_unit_tests() {
        let init = PluginInit::builder()
            .config(())
            .supergraph_sdl(Arc::default())
            .supergraph_schema_id(Arc::default())
            .notify(Notify::for_tests())
            .build();

        init.state::<u32>();
    }
}
