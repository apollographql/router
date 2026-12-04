//! How a plugin's state passes from one pipeline to the next on a reload.

use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use tower::BoxError;

use crate::configuration::Configuration;
use crate::pipeline::Pipeline;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::router_factory::PipelineFactory;
use crate::router_factory::RouterServiceFactory;
use crate::spec::Schema;

const COUNTS_INHERITS: &str = "test.counts_inherits";

/// Hands on a counter of how many times its state was inherited, and a value it learned
/// while serving. Every pipeline that inherits the counter shares it, so an inherit shows
/// in the pipeline that handed it over. The learned value is copied, so it reaches the next
/// pipeline only if the state is taken after it was learned.
struct CountsInherits {
    inherits: Mutex<Arc<AtomicU32>>,
    learned: Mutex<u32>,
}

/// `test.counts_inherits` takes no settings.
#[apollo_configuration::configuration]
struct CountsInheritsConfig {}

register_private_plugin!("test", "counts_inherits", CountsInherits);

#[async_trait::async_trait]
impl PluginPrivate for CountsInherits {
    type Config = CountsInheritsConfig;
    type State = (Arc<AtomicU32>, u32);

    async fn new(_init: PluginInit<Self::Config>) -> Result<Self, BoxError> {
        Ok(Self {
            inherits: Mutex::default(),
            learned: Mutex::default(),
        })
    }

    fn inherit_state(&self, (inherits, learned): Self::State) {
        inherits.fetch_add(1, Ordering::Relaxed);
        *self.inherits.lock() = inherits;
        *self.learned.lock() = learned;
    }

    fn hand_over_state(&self) -> Option<Self::State> {
        Some((self.inherits.lock().clone(), *self.learned.lock()))
    }
}

const WITH_STATE: &str = indoc::indoc! {"
    plugins:
      test.counts_inherits: {}
"};

const WITHOUT_STATE: &str = "";

/// Builds `test.counts_inherits` before a plugin that fails to start.
const FAILING: &str = indoc::indoc! {"
    plugins:
      test.counts_inherits: {}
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

fn counts_inherits(pipeline: &Pipeline) -> Option<&CountsInherits> {
    pipeline.plugins.get(COUNTS_INHERITS).map(|plugin| {
        plugin
            .as_any()
            .downcast_ref::<CountsInherits>()
            .expect("the plugin is CountsInherits")
    })
}

fn inherits(pipeline: &Pipeline) -> Option<u32> {
    counts_inherits(pipeline).map(|plugin| plugin.inherits.lock().load(Ordering::Relaxed))
}

#[tokio::test]
async fn state_survives_a_reload() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    let second = build(configuration(WITH_STATE), Some(&first))
        .await
        .expect("the reload builds");

    // The second pipeline inherited the first one's counter and handed the same one on.
    assert_eq!(inherits(&first), Some(1));
    assert_eq!(inherits(&second), Some(1));
}

#[tokio::test]
async fn state_learned_while_serving_survives_a_reload() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    *counts_inherits(&first)
        .expect("the first pipeline built the plugin")
        .learned
        .lock() = 7;

    let second = build(configuration(WITH_STATE), Some(&first))
        .await
        .expect("the reload builds");

    let learned = *counts_inherits(&second)
        .expect("the reload built the plugin")
        .learned
        .lock();
    assert_eq!(learned, 7);
}

#[tokio::test]
async fn a_failed_reload_keeps_the_previous_state() {
    let first = build(configuration(WITH_STATE), None)
        .await
        .expect("the first pipeline builds");
    build(configuration(FAILING), Some(&first))
        .await
        .err()
        .expect("a plugin fails to start, so the reload fails");
    assert_eq!(inherits(&first), Some(0));

    let next = build(configuration(WITH_STATE), Some(&first))
        .await
        .expect("the next reload builds");
    assert_eq!(inherits(&first), Some(1));
    assert_eq!(inherits(&next), Some(1));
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

    assert_eq!(inherits(&without), None);
    assert_eq!(inherits(&first), Some(0));
    assert_eq!(inherits(&with_again), Some(0));
}
