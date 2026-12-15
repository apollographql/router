use std::collections::HashMap;

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceResponse;
use prost::Message;
use tower::BoxError;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::OtlpTraceSpec;
use super::mock_otlp_server;
use super::mock_otlp_server_delayed;
use crate::integration::IntegrationTest;
use crate::integration::ValueExt;
use crate::integration::common::Query;
use crate::integration::common::Telemetry;
use crate::integration::common::graph_os_enabled;
use crate::integration::telemetry::TraceSpec;
use crate::integration::telemetry::unique_trace_id;
use crate::integration::telemetry::verifier::Verifier;

#[tokio::test(flavor = "multi_thread")]
async fn test_trace_error() -> Result<(), BoxError> {
    let mock_server = mock_otlp_server_delayed().await;
    let config = include_str!("../fixtures/otlp_invalid_endpoint.router.yaml");

    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;
    let queue_full_errors = async || -> Result<u64, BoxError> {
        const COUNTER: &str = r#"apollo_router_telemetry_batch_processor_errors_total{error="channel full",name="otlp-tracing",otel_scope_name="apollo/router"} "#;
        let metrics = router
            .get_metrics_response()
            .await?
            .error_for_status()?
            .text()
            .await?;
        Ok(metrics
            .lines()
            .find_map(|line| line.strip_prefix(COUNTER))
            .map(str::parse)
            .transpose()?
            .unwrap_or_default())
    };
    let before_traffic = queue_full_errors().await?;
    for _ in 0..4 {
        let (_, response) = router.execute_default_query().await;
        response.error_for_status()?.bytes().await?;
    }
    assert!(
        queue_full_errors().await? > before_traffic,
        "expected sampled queries to increase the full-queue counter"
    );
    router.graceful_shutdown().await;

    drop(mock_server);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_basic() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    for _ in 0..2 {
        TraceSpec::builder()
            .operation_name("ExampleQuery")
            .services(["client", "router", "subgraph"].into())
            .span_names(
                [
                    "query_planning",
                    "client_request",
                    "ExampleQuery__products__0",
                    "fetch",
                    "execution",
                    "query ExampleQuery",
                    "subgraph server",
                    "parse_query",
                    "http_request",
                ]
                .into(),
            )
            .subgraph_sampled(true)
            .build()
            .validate_otlp_trace(&mut router, &mock_server, Query::default())
            .await?;
        TraceSpec::builder()
            .service("router")
            .build()
            .validate_otlp_metrics(&mock_server)
            .await?;
        router.touch_config().await;
        router.assert_reloaded().await;
        router.assert_log_not_contained("OpenTelemetry metric error occurred: Metrics error: metrics provider already shut down");
    }
    router.graceful_shutdown().await;
    Ok(())
}

/// SIGTERM must flush buffered spans before stopping the runtime and exit successfully.
/// The fixture keeps the query below the batch threshold and outside the periodic flush window.
/// On Unix, `graceful_shutdown` sends SIGTERM and lets the router drain the tracer provider.
#[cfg(target_family = "unix")]
#[tokio::test(flavor = "multi_thread")]
async fn test_graceful_shutdown_exits_cleanly() -> Result<(), BoxError> {
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_shutdown_flush.router.yaml");
    // Keep the collector exclusive to the router so it only receives router spans.
    let mut router = IntegrationTest::builder()
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .env_entry("APOLLO_ROUTER_IO_THREADS", "1")
        .build()
        .await;

    router.start().await;
    router.assert_started().await;
    let pending_trace_id = opentelemetry::trace::TraceId::from_hex(&unique_trace_id())?;
    let (_, response) = router
        .execute_query(
            Query::builder()
                .traced(false)
                .header(
                    "traceparent",
                    format!("00-{pending_trace_id}-b7ad6b7169203331-01"),
                )
                .build(),
        )
        .await;
    response.error_for_status()?.bytes().await?;
    let traces = OtlpTraceSpec {
        trace_spec: TraceSpec::builder().service("router").build(),
        mock_server: &mock_server,
    };
    assert_eq!(
        traces.get_trace(pending_trace_id).await?,
        serde_json::json!([])
    );

    router.graceful_shutdown().await;

    router.read_logs();
    router.assert_clean_exit();
    router.assert_log_not_contained("it is being shutdown");
    router.assert_log_not_contained("Failed to shut down OTel tracer provider cleanly");
    // The router's stdout is forwarded by a background pump task, so the last lines it writes
    // before `exit()` can still be in flight when the process is reaped. Drain for a bounded
    // window as well, so the check above cannot pass merely because an error line had not
    // arrived yet.
    router
        .assert_log_not_contains("Failed to shut down OTel tracer provider cleanly")
        .await;
    traces.find_valid_trace(pending_trace_id).await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_resources() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .resource("env", "local1")
        .resource("service.version", "router_version_override")
        .resource("service.name", "router")
        .build()
        .validate_otlp_trace(&mut router, &mock_server, Query::default())
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_otlp_tracing_reload() -> Result<(), BoxError> {
    let mock_server = mock_otlp_server(0..).await;
    let config_initial = include_str!("../fixtures/otlp_tracing.router.yaml");

    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config_initial)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .env_entry("APOLLO_ROUTER_IO_THREADS", "1")
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let old_traces = OtlpTraceSpec {
        trace_spec: TraceSpec::builder()
            .services(["client", "router", "subgraph"].into())
            .resource("env", "local1")
            .build(),
        mock_server: &mock_server,
    };
    let (initial_trace_id, response) = router.execute_default_query().await;
    response.error_for_status()?.bytes().await?;

    // Exercise an unchanged configuration before switching the tracing resource.
    router.touch_config().await;
    router.assert_reloaded().await;
    router.assert_log_not_contained("OpenTelemetry trace error occurred");

    let (pending_trace_id, response) = router.execute_default_query().await;
    response.error_for_status()?.bytes().await?;
    let received = old_traces.get_trace(pending_trace_id).await?;
    assert!(
        received
            .select_path("$..resource.attributes..[?(@.key == 'service.name')].value.stringValue")?
            .iter()
            .all(|service| service.as_str() != Some("router")),
        "the router trace {pending_trace_id} must stay buffered until reload"
    );

    // This config will force a reload as it changes the resource env value
    let config_reload = include_str!("../fixtures/otlp_tracing_reload.router.yaml");
    router.update_config(config_reload).await;
    router.assert_reloaded().await;

    // Execute query and verify resource changed to local2
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .resource("env", "local2")
        .build()
        .validate_otlp_trace(&mut router, &mock_server, Query::default())
        .await?;
    old_traces.find_valid_trace(initial_trace_id).await?;
    old_traces.find_valid_trace(pending_trace_id).await?;
    router.assert_log_not_contained("Failed to shut down OTel tracer provider cleanly");

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_otlp_request_with_datadog_propagator() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_propagation.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(&mut router, &mock_server, Query::default())
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_otlp_request_with_datadog_propagator_no_agent() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_propagation_no_agent.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).build(),
        )
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_otlp_request_with_trace_context_propagator_with_datadog() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config =
        include_str!("../fixtures/otlp_datadog_request_with_trace_context_propagator.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).build(),
        )
        .await?;
    // ---------------------- trace context propagation
    // Testing for a trace containing the right tracestate with m and psr for DD and a sampled trace, so it should be sent to the otlp exporter with sampling priority set to 1
    // And it should also send the trace to subgraph as the trace is sampled
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder()
                .traced(true)
                .header(
                    "traceparent",
                    format!("00-{}-b7ad6b7169203331-01", unique_trace_id()),
                )
                .header("tracestate", "m=1,psr=1")
                .build(),
        )
        .await?;
    // ----------------------
    // Testing for a trace containing the right tracestate with m and psr for DD and an unsampled trace, so it should be sent to the otlp exporter with sampling priority set to 0
    // But it shouldn't send the trace to subgraph as the trace is originally not sampled, the main goal is to measure it at the DD agent level
    TraceSpec::builder()
        .services(["router"].into())
        .priority_sampled("0")
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder()
                .traced(false)
                .header(
                    "traceparent",
                    format!("00-{}-b7ad6b7169203331-02", unique_trace_id()),
                )
                .header("tracestate", "m=1,psr=0")
                .build(),
        )
        .await?;
    // ----------------------
    // Testing for a trace containing a tracestate m and psr with psr set to 1 for DD and an unsampled trace, so it should be sent to the otlp exporter with sampling priority set to 1
    // It should not send the trace to the subgraph as we didn't use the datadog propagator and therefore the trace will remain unsampled.
    TraceSpec::builder()
        .services(["router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder()
                .traced(false)
                .header(
                    "traceparent",
                    format!("00-{}-b7ad6b7169203331-03", unique_trace_id()),
                )
                .header("tracestate", "m=1,psr=1")
                .build(),
        )
        .await?;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_untraced_request_no_sample_datadog_agent() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_agent_no_sample.router.yaml");
    let mut router = IntegrationTest::builder()
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["router"].into())
        .priority_sampled("0")
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(false).build(),
        )
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_untraced_request_sample_datadog_agent() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_agent_sample.router.yaml");
    let mut router = IntegrationTest::builder()
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(false).build(),
        )
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_untraced_request_sample_datadog_agent_unsampled() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_agent_sample_no_sample.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["router"].into())
        .priority_sampled("0")
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(false).build(),
        )
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_priority_sampling_propagated() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_propagation.router.yaml");
    let mut router = IntegrationTest::builder()
        // We're using datadog propagation as this is what we are trying to test.
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    // Parent based sampling. psr MUST be populated with the value that we pass in.
    TraceSpec::builder()
        .services(["client", "router"].into())
        .priority_sampled("-1")
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("-1").build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client", "router"].into())
        .priority_sampled("0")
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("0").build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("1").build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("2")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("2").build(),
        )
        .await?;

    // No psr was passed in the router is free to set it. This will be 1 as we are going to sample here.
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).build(),
        )
        .await?;

    router.graceful_shutdown().await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_priority_sampling_parent_sampler_very_small_no_parent_no_agent_sampling()
-> Result<(), BoxError> {
    // Note that there is a very small chance this test will fail. We are trying to test a non-zero sampler.
    let mock_server = mock_otlp_server(0..).await;

    if !graph_os_enabled() {
        return Ok(());
    }
    let config = include_str!(
        "../fixtures/otlp_parent_sampler_very_small_no_parent_no_agent_sampling.router.yaml"
    );
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    // The router should not respect upstream but also almost never sample if left to its own devices.

    TraceSpec::builder()
        .services(["client"].into())
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).build(),
        )
        .await?;

    TraceSpec::builder()
        .services(["client"].into())
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().psr("-1").traced(true).build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client"].into())
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().psr("0").traced(true).build(),
        )
        .await?;

    TraceSpec::builder()
        .services(["client"].into())
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().psr("1").traced(true).build(),
        )
        .await?;

    TraceSpec::builder()
        .services(["client"].into())
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().psr("2").traced(true).build(),
        )
        .await?;

    TraceSpec::builder()
        .services([].into())
        .subgraph_sampled(false)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(false).build(),
        )
        .await?;

    router.graceful_shutdown().await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_priority_sampling_no_parent_propagated() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_datadog_propagation_no_parent_sampler.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .extra_propagator(Telemetry::Datadog)
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    // The router will ignore the upstream PSR as parent based sampling is disabled.

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("-1").build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("0").build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("1").build(),
        )
        .await?;
    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).psr("2").build(),
        )
        .await?;

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .priority_sampled("1")
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder().traced(true).build(),
        )
        .await?;

    router.graceful_shutdown().await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_attributes() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp.router.yaml");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .services(["client", "router", "subgraph"].into())
        .attribute("client.name", "foobar")
        .build()
        .validate_otlp_trace(
            &mut router,
            &mock_server,
            Query::builder()
                .traced(true)
                .header("apollographql-client-name", "foobar")
                .build(),
        )
        .await?;
    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_plugin_overridden_client_name_is_included_in_telemetry() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }
    let mock_server = mock_otlp_server(1..).await;
    let config = include_str!("../fixtures/otlp_override_client_name.router.yaml");
    // Each iteration validates the resulting trace via `find_valid_trace`,
    // which can poll for up to 10 s while the harness's reqwest client
    // holds an idle keep-alive socket to the router. Under CI load the
    // pooled connection can be RST'd before the next iteration reuses
    // it, surfacing as `error sending request` from `execute_query`.
    // Disable client-side keep-alive so each iteration opens a fresh
    // TCP connection.
    let reqwest_client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .expect("reqwest client build");
    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", mock_server.uri())),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", mock_server.uri())
        .reqwest_client(reqwest_client)
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    // rhai script overrides client.name - no matter what client name we pass via headers, it should
    // end up equalling the value set in the script (`foo`)
    for header_value in [None, Some(""), Some("foo"), Some("bar")] {
        let mut headers = HashMap::default();
        if let Some(value) = header_value {
            headers.insert("apollographql-client-name".to_string(), value.to_string());
        }

        let query = Query::builder().traced(true).headers(headers).build();
        TraceSpec::builder()
            .services(["client", "router", "subgraph"].into())
            .attribute("client.name", "foo")
            .build()
            .validate_otlp_trace(&mut router, &mock_server, query)
            .await
            .unwrap_or_else(|_| panic!("Failed with header value {header_value:?}"));
    }

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_otlp_ipv6() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }

    // Create a TCP listener bound to IPv6 localhost
    // Skip test if IPv6 is not available (common in CI environments)
    let listener = match std::net::TcpListener::bind("[::1]:0") {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
            eprintln!("Skipping test_otlp_ipv6: IPv6 not available");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let ipv6_address = listener.local_addr().expect("Failed to get local address");
    let ipv6_endpoint = format!("http://{}", ipv6_address);

    // Create mock server using the IPv6 listener
    let mock_server = wiremock::MockServer::builder()
        .listener(listener)
        .start()
        .await;

    // Set up the expected mocks for traces and metrics
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            ExportTraceServiceResponse::default().encode_to_vec(),
            "application/x-protobuf",
        ))
        .expect(1..)
        .mount(&mock_server)
        .await;

    let config = include_str!("../fixtures/otlp.router.yaml");

    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp {
            endpoint: Some(format!("{}/v1/traces", ipv6_endpoint)),
        })
        .config(config)
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", &ipv6_endpoint)
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    TraceSpec::builder()
        .operation_name("ExampleQuery")
        .services(["client", "router", "subgraph"].into())
        .span_names(
            [
                "query_planning",
                "client_request",
                "ExampleQuery__products__0",
                "fetch",
                "execution",
                "query ExampleQuery",
                "subgraph server",
                "parse_query",
                "http_request",
            ]
            .into(),
        )
        .subgraph_sampled(true)
        .build()
        .validate_otlp_trace(&mut router, &mock_server, Query::default())
        .await?;

    router.graceful_shutdown().await;
    Ok(())
}
