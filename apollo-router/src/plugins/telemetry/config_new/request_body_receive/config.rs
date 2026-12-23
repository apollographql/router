use opentelemetry::KeyValue;
use tower::BoxError;

use crate::Context;
use crate::plugins::telemetry::config_new::DefaultForLevel;
use crate::plugins::telemetry::config_new::Selectors;
use crate::plugins::telemetry::config_new::attributes::DefaultAttributeRequirementLevel;
use crate::plugins::telemetry::otlp::TelemetryDataKind;
use crate::services::router;

/// Empty attributes struct for request body receive duration - no standard attributes, only custom selectors
#[apollo_configuration::configuration]
pub(crate) struct RequestBodyReceiveAttributes {}

impl Selectors<router::Request, router::Response, ()> for RequestBodyReceiveAttributes {
    fn on_request(&self, _request: &router::Request) -> Vec<KeyValue> {
        Vec::new()
    }

    fn on_response(&self, _response: &router::Response) -> Vec<KeyValue> {
        Vec::new()
    }

    fn on_error(&self, _error: &BoxError, _ctx: &Context) -> Vec<KeyValue> {
        Vec::new()
    }
}

impl DefaultForLevel for RequestBodyReceiveAttributes {
    fn defaults_for_level(
        &mut self,
        _requirement_level: DefaultAttributeRequirementLevel,
        _kind: TelemetryDataKind,
    ) {
        // No standard attributes to configure
    }
}
