//! How a plugin's state passes from one pipeline to the next on a reload.

use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use tower::BoxError;

use crate::configuration::Configuration;
use crate::pipeline::Pipeline;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::plugins::test::PluginTestHarness;
use crate::router_factory::PipelineFactory;
use crate::router_factory::RouterServiceFactory;
use crate::spec::Schema;

const COUNTS_BUILDS: &str = "test.counts_builds";

/// Counts in its state how many times it was built, in its pipeline and every one before
/// it, and holds a value it learned while serving.
struct CountsBuilds {
    state: Arc<Counts>,
}

#[derive(Default)]
struct Counts {
    builds: AtomicU32,
    learned: AtomicU32,
}

/// Copies the counters, so a pipeline never changes another's state.
impl Clone for Counts {
    fn clone(&self) -> Self {
        Self {
            builds: AtomicU32::new(self.builds.load(Ordering::Relaxed)),
            learned: AtomicU32::new(self.learned.load(Ordering::Relaxed)),
        }
    }
}

/// `test.counts_builds` takes no settings.
#[apollo_configuration::configuration]
struct CountsBuildsConfig {}

register_private_plugin!("test", "counts_builds", CountsBuilds);

#[async_trait::async_trait]
impl PluginPrivate for CountsBuilds {
    type Config = CountsBuildsConfig;
    type State = Counts;

    async fn new(init: PluginInit<Self::Config>) -> Result<Self, BoxError> {
        let state = init.state::<Counts>();
        state.builds.fetch_add(1, Ordering::Relaxed);
        Ok(Self { state })
    }
}

const WITH_STATE: &str = indoc::indoc! {"
    plugins:
      test.counts_builds: {}
"};

const WITHOUT_STATE: &str = "";

/// Builds `test.counts_builds` before a plugin that fails to start.
const FAILING: &str = indoc::indoc! {"
    plugins:
      test.counts_builds: {}
      test.always_fails_to_start:
        name: fails
"};

fn configuration(yaml: &str) -> Arc<Configuration> {
    Arc::new(yaml.parse().expect("the configuration is valid"))
}

async fn build(
    configuration: Arc<Configuration>,
    previous: Option<&Pipeline>,
) -> Result<Pipeline, BoxError> {
    let schema = Schema::parse(
        include_str!("../../testdata/supergraph.graphql"),
        &configuration,
    )?;
    PipelineFactory
        .create_pipeline(
            false,
            configuration,
            Arc::new(schema),
            previous.cloned(),
            None,
        )
        .await
}

fn counts(pipeline: &Pipeline) -> Option<&Counts> {
    pipeline.plugins.get(COUNTS_BUILDS).map(|plugin| {
        &*plugin
            .as_any()
            .downcast_ref::<CountsBuilds>()
            .expect("the plugin is CountsBuilds")
            .state
    })
}

fn builds(pipeline: &Pipeline) -> Option<u32> {
    counts(pipeline).map(|counts| counts.builds.load(Ordering::Relaxed))
}

#[tokio::test]
async fn new_sees_the_running_pipelines_state() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    let second = build(configuration(WITH_STATE), Some(&first))
        .await
        .expect("the reload builds");

    // The second build counted on from the first one's state, in a copy of its own.
    assert_eq!(builds(&first), Some(1));
    assert_eq!(builds(&second), Some(2));
}

#[tokio::test]
async fn state_learned_while_serving_survives_a_reload() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    counts(&first)
        .expect("the first pipeline built the plugin")
        .learned
        .store(7, Ordering::Relaxed);

    let second = build(configuration(WITH_STATE), Some(&first))
        .await
        .expect("the reload builds");

    let learned = counts(&second)
        .expect("the reload built the plugin")
        .learned
        .load(Ordering::Relaxed);
    assert_eq!(learned, 7);
}

#[tokio::test]
async fn a_failed_reload_leaves_the_running_state_untouched() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    build(configuration(FAILING), Some(&first))
        .await
        .err()
        .expect("a plugin fails to start, so the reload fails");
    // The failed reload built the plugin, counting in its own copy.
    assert_eq!(builds(&first), Some(1));

    let next = build(configuration(WITH_STATE), Some(&first))
        .await
        .expect("the next reload builds");
    assert_eq!(builds(&first), Some(1));
    assert_eq!(builds(&next), Some(2));
}

#[tokio::test]
async fn a_plugin_not_built_on_a_reload_drops_its_state() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    let without = build(configuration(WITHOUT_STATE), Some(&first))
        .await
        .expect("the reload without the plugin builds");
    let with_again = build(configuration(WITH_STATE), Some(&without))
        .await
        .expect("the reload with the plugin builds");

    assert_eq!(builds(&without), None);
    assert_eq!(builds(&with_again), Some(1));
}

#[tokio::test]
async fn the_test_harness_builds_a_stateful_plugin_with_a_fresh_state() {
    let plugin = PluginTestHarness::<CountsBuilds>::builder()
        .schema(include_str!("../../testdata/supergraph.graphql"))
        .build()
        .await
        .expect("the harness builds the plugin");

    assert_eq!(plugin.state.builds.load(Ordering::Relaxed), 1);
}
