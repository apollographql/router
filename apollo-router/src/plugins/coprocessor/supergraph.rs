use std::ops::ControlFlow;
use std::sync::Arc;

use futures::future;
use futures::stream;
use tower::BoxError;
use tower::ServiceBuilder;
use tower_service::Service;

use super::*;
use crate::graphql;
use crate::json_ext::Value;
use crate::layers::ServiceBuilderExt;
use crate::layers::async_checkpoint::AsyncCheckpointLayer;
use crate::plugins::coprocessor::EXTERNAL_SPAN_NAME;
use crate::plugins::telemetry::config_new::conditions::Condition;
use crate::plugins::telemetry::config_new::supergraph::selectors::SupergraphSelector;
use crate::services::header_masking::MaskingRulesMap;
use crate::services::supergraph;

/// What information is passed to a router request/response stage
#[apollo_configuration::configuration]
#[derive(PartialEq)]
pub(super) struct SupergraphRequestConf {
    /// Condition to trigger this stage
    // Condition is generic, so it can't take the configuration attribute.
    #[config(skip_validate)]
    pub(super) condition: Condition<SupergraphSelector>,
    /// Send the headers
    pub(super) headers: bool,
    /// Send the context
    // ContextConf's Selective tuple variant holds a HashSet, which has no Validate impl.
    #[config(skip_validate)]
    pub(super) context: ContextConf,
    /// Send the body
    pub(super) body: bool,
    /// Send the SDL
    pub(super) sdl: bool,
    /// Send the method
    pub(super) method: bool,
    /// The coprocessor URL for this stage (overrides the global URL if specified)
    pub(super) url: Option<String>,
}

/// What information is passed to a router request/response stage
#[apollo_configuration::configuration]
#[derive(PartialEq)]
pub(super) struct SupergraphResponseConf {
    /// Condition to trigger this stage
    // Condition is generic, so it can't take the configuration attribute.
    #[config(skip_validate)]
    pub(super) condition: Condition<SupergraphSelector>,
    /// Send the headers
    pub(super) headers: bool,
    /// Send the context
    // ContextConf's Selective tuple variant holds a HashSet, which has no Validate impl.
    #[config(skip_validate)]
    pub(super) context: ContextConf,
    /// Send the body (can be true/false or selective with data/errors/extensions)
    pub(super) body: BodyConf,
    /// Send the SDL
    pub(super) sdl: bool,
    /// Send the HTTP status
    pub(super) status_code: bool,
    /// The coprocessor URL for this stage (overrides the global URL if specified)
    pub(super) url: Option<String>,
}

#[apollo_configuration::configuration]
#[derive(PartialEq)]
pub(super) struct SupergraphStage {
    /// The request configuration
    pub(super) request: SupergraphRequestConf,
    // /// The response configuration
    pub(super) response: SupergraphResponseConf,
}

impl SupergraphStage {
    pub(crate) fn as_service<C>(
        &self,
        http_client: C,
        service: supergraph::BoxCloneService,
        default_url: String,
        sdl: Arc<String>,
        response_validation: bool,
    ) -> supergraph::BoxCloneService
    where
        C: Service<HttpRequest, Response = HttpResponse, Error = BoxError>
            + Clone
            + Send
            + Sync
            + 'static,
        <C as tower::Service<HttpRequest>>::Future: Send + 'static,
    {
        let request_layer = (self.request != Default::default()).then_some({
            let request_config = self.request.clone();
            let coprocessor_url = request_config.url.clone().unwrap_or(default_url.clone());
            let http_client = http_client.clone();
            let sdl = sdl.clone();

            AsyncCheckpointLayer::new(move |request: supergraph::Request| {
                let request_config = request_config.clone();
                let coprocessor_url = coprocessor_url.clone();
                let http_client = http_client.clone();
                let sdl = sdl.clone();

                async move {
                    let header_masking_rules = request
                        .context
                        .extensions()
                        .with_lock(|lock| lock.get::<Arc<MaskingRulesMap>>().cloned());
                    let mut succeeded = true;
                    let mut executed = false;
                    let result = process_supergraph_request_stage(
                        http_client,
                        coprocessor_url,
                        sdl,
                        request,
                        request_config,
                        response_validation,
                        &mut executed,
                        header_masking_rules,
                    )
                    .await
                    .map_err(|error| {
                        succeeded = false;
                        tracing::error!("coprocessor: supergraph request stage error: {error}");
                        error
                    });
                    if executed {
                        record_coprocessor_operation(PipelineStep::SupergraphRequest, succeeded);
                    }
                    result
                }
            })
        });

        let response_layer = (self.response != Default::default()).then_some({
            let response_config = self.response.clone();
            let coprocessor_url = response_config.url.clone().unwrap_or(default_url);

            MapFutureLayer::new(move |fut| {
                let coprocessor_url = coprocessor_url.clone();
                let sdl: Arc<String> = sdl.clone();
                let http_client = http_client.clone();
                let response_config = response_config.clone();

                async move {
                    let response: supergraph::Response = fut.await?;
                    let header_masking_rules = response
                        .context
                        .extensions()
                        .with_lock(|lock| lock.get::<Arc<MaskingRulesMap>>().cloned());

                    let mut succeeded = true;
                    let mut executed = false;
                    let result = process_supergraph_response_stage(
                        http_client,
                        coprocessor_url,
                        sdl,
                        response,
                        response_config,
                        response_validation,
                        &mut executed,
                        header_masking_rules,
                    )
                    .await
                    .map_err(|error| {
                        succeeded = false;
                        tracing::error!("coprocessor: supergraph response stage error: {error}");
                        error
                    });
                    if executed {
                        record_coprocessor_operation(PipelineStep::SupergraphResponse, succeeded);
                    }
                    result
                }
            })
        });

        fn external_service_span() -> impl Fn(&supergraph::Request) -> tracing::Span + Clone {
            move |_request: &supergraph::Request| {
                tracing::info_span!(
                    EXTERNAL_SPAN_NAME,
                    "external service" = stringify!(supergraph::Request),
                    "otel.kind" = "INTERNAL"
                )
            }
        }

        ServiceBuilder::new()
            .instrument(external_service_span())
            .option_layer(request_layer)
            .option_layer(response_layer)
            .service(service)
            .boxed_clone()
    }
}

/// This function receives a mutable `executed` flag so the caller can know
/// whether this stage actually ran before an early return or error. This is
/// required because metric recording happens outside this function.
///
/// Using `&mut` here is not the most idiomatic Rust pattern, but it was the
/// least intrusive way to expose this information without refactoring all
/// router stage processing functions.
#[allow(clippy::too_many_arguments)]
async fn process_supergraph_request_stage<C>(
    http_client: C,
    coprocessor_url: String,
    sdl: Arc<String>,
    mut request: supergraph::Request,
    mut request_config: SupergraphRequestConf,
    response_validation: bool,
    executed: &mut bool,
    header_masking_rules: Option<Arc<MaskingRulesMap>>,
) -> Result<ControlFlow<supergraph::Response, supergraph::Request>, BoxError>
where
    C: Service<HttpRequest, Response = HttpResponse, Error = BoxError>
        + Clone
        + Send
        + Sync
        + 'static,
    <C as tower::Service<HttpRequest>>::Future: Send + 'static,
{
    if request_config.condition.evaluate_request(&request) != Some(true) {
        return Ok(ControlFlow::Continue(request));
    }
    // Call into our out of process processor with a body of our body
    // First, extract the data we need from our request and prepare our
    // external call. Use our configuration to figure out which data to send.
    let (parts, body) = request.supergraph_request.into_parts();
    let bytes = Bytes::from(serde_json::to_vec(&body)?);

    let headers_to_send = request_config
        .headers
        .then(|| externalize_header_map(&parts.headers));

    // Log headers with masking for security
    if request_config.headers
        && let Some(rules) = header_masking_rules.as_deref()
    {
        tracing::debug!(
            headers = %rules.get_request(None).mask_headers_debug(&parts.headers),
            "Supergraph request headers (masked)"
        );
    }

    let body_to_send = request_config
        .body
        .then(|| serde_json::from_slice::<Value>(&bytes))
        .transpose()?;
    let context_to_send = request_config
        .context
        .get_context(&request.context)
        .map(|(ctx, _keys)| ctx);
    let sdl_to_send = request_config.sdl.then(|| sdl.clone().to_string());
    let method = request_config.method.then(|| parts.method.to_string());

    let payload = Externalizable::supergraph_builder()
        .stage(PipelineStep::SupergraphRequest)
        .control(Control::default())
        .id(request.context.id.clone())
        .and_headers(headers_to_send)
        .and_body(body_to_send)
        .and_context(context_to_send)
        .and_method(method)
        .and_sdl(sdl_to_send)
        .build();

    let payload_for_log =
        super::scrub_payload_for_log(&payload, header_masking_rules.as_deref(), |r| {
            r.get_request(None)
        });
    tracing::debug!(payload = ?payload_for_log, "externalized output");

    // We use a new context here to avoid any risk of carrying extensions to coprocessor calls that
    // we don't intend for coprocessor calls; if in the future we change it, make sure to
    // understand what could be sent to coprocessors and how that might affect their behavior
    let co_processor_result = {
        // Instantiate timer within the scope of this coprocessor run so it will be
        // dropped automatically when the run goes out of scope
        let _timer = get_coprocessor_timer(PipelineStep::SupergraphRequest);
        payload
            .call(http_client, &coprocessor_url, Context::new())
            .await
        // elapsed time is recorded
    };
    // Indicate the stage was executed to raise execution metric on parent
    *executed = true;

    {
        let co_processor_result_for_log = super::scrub_result_for_log(
            &co_processor_result,
            header_masking_rules.as_deref(),
            |r| r.get_request(None),
        );
        tracing::debug!(co_processor_result = ?co_processor_result_for_log, "co-processor returned");
    }
    let co_processor_output = co_processor_result?;
    validate_coprocessor_output(&co_processor_output, PipelineStep::SupergraphRequest)?;
    // unwrap is safe here because validate_coprocessor_output made sure control is available
    let control = co_processor_output.control.expect("validated above; qed");

    // Thirdly, we need to interpret the control flow which may have been
    // updated by our co-processor and decide if we should proceed or stop.

    if matches!(control, Control::Break(_)) {
        // Ensure the code is a valid http status code
        let code = control.get_http_status()?;

        let res = {
            let graphql_response = {
                let body_value = co_processor_output.body.unwrap_or(Value::Null);
                deserialize_coprocessor_response(body_value, response_validation)
            };

            let mut http_response = http::Response::builder()
                .status(code)
                .body(stream::once(future::ready(graphql_response)).boxed())?;
            if let Some(headers) = co_processor_output.headers {
                *http_response.headers_mut() = internalize_header_map(headers)?;
            }

            let supergraph_response = supergraph::Response {
                response: http_response,
                context: request.context,
            };

            if let Some(context) = co_processor_output.context {
                for (key, value) in context.try_into_iter()? {
                    supergraph_response
                        .context
                        .upsert_json_value(key, move |_current| value);
                }
            }

            supergraph_response
        };
        return Ok(ControlFlow::Break(res));
    }

    // Finally, process our reply and act on the contents. Our processing logic is
    // that we replace "bits" of our incoming request with the updated bits if they
    // are present in our co_processor_output.
    let new_body: graphql::Request = match co_processor_output.body {
        Some(value) => serde_json_bytes::from_value(value)?,
        None => body,
    };

    request.supergraph_request = http::Request::from_parts(parts, new_body);

    if let Some(context) = co_processor_output.context {
        for (key, value) in context.try_into_iter()? {
            request
                .context
                .upsert_json_value(key, move |_current| value);
        }
    }

    if let Some(headers) = co_processor_output.headers {
        *request.supergraph_request.headers_mut() = internalize_header_map(headers)?;
    }

    if let Some(uri) = co_processor_output.uri {
        *request.supergraph_request.uri_mut() = uri.parse()?;
    }

    Ok(ControlFlow::Continue(request))
}

/// This function receives a mutable `executed` flag so the caller can know
/// whether this stage actually ran before an early return or error. This is
/// required because metric recording happens outside this function.
///
/// Using `&mut` here is not the most idiomatic Rust pattern, but it was the
/// least intrusive way to expose this information without refactoring all
/// router stage processing functions.
#[allow(clippy::too_many_arguments)]
async fn process_supergraph_response_stage<C>(
    http_client: C,
    coprocessor_url: String,
    sdl: Arc<String>,
    response: supergraph::Response,
    response_config: SupergraphResponseConf,
    response_validation: bool,
    executed: &mut bool,
    header_masking_rules: Option<Arc<MaskingRulesMap>>,
) -> Result<supergraph::Response, BoxError>
where
    C: Service<HttpRequest, Response = HttpResponse, Error = BoxError>
        + Clone
        + Send
        + Sync
        + 'static,
    <C as tower::Service<HttpRequest>>::Future: Send + 'static,
{
    // Evaluate HTTP-level conditions before moving response.response — after into_parts() the
    // response is partially moved and can no longer be borrowed as a whole.
    let response_condition_matches = response_config.condition.evaluate_response(&response);

    // split the response into parts + body
    let (mut parts, body) = response.response.into_parts();

    // we split the body (which is a stream) into first response + rest of responses,
    // for which we will implement mapping later
    let (first, rest): (Option<graphql::Response>, graphql::ResponseStream) =
        StreamExt::into_future(body).await;

    // If first is None, we return an error
    let first = first.ok_or_else(|| {
        BoxError::from("Coprocessor cannot convert body into future due to problem with first part")
    })?;

    let sdl_to_send = response_config.sdl.then(|| sdl.clone().to_string());

    // The first chunk should call the coprocessor if either the HTTP-level condition (status,
    // headers) or the chunk-level condition (on_graphql_error) matches.
    let chunk_condition_matches = response_config
        .condition
        .evaluate_event_response(&first, &response.context);
    let new_body = if response_condition_matches || chunk_condition_matches {
        // Now we process our first chunk of response
        // Encode headers, body, status, context, sdl to create a payload
        let headers_to_send = response_config
            .headers
            .then(|| externalize_header_map(&parts.headers));

        // Log headers with masking for security
        if response_config.headers
            && let Some(rules) = header_masking_rules.as_deref()
        {
            tracing::debug!(
                headers = %rules.get_response(None).mask_headers_debug(&parts.headers),
                "Supergraph response headers (masked)"
            );
        }

        let body_to_send = filter_graphql_response_body(&first, &response_config.body);
        let status_to_send = response_config.status_code.then(|| parts.status.as_u16());
        let (context_to_send, keys_sent) =
            match response_config.context.get_context(&response.context) {
                Some((ctx, keys)) => (Some(ctx), keys),
                None => (None, HashSet::new()),
            };

        let payload = Externalizable::supergraph_builder()
            .stage(PipelineStep::SupergraphResponse)
            .id(response.context.id.clone())
            .and_headers(headers_to_send)
            .and_body(body_to_send)
            .and_context(context_to_send)
            .and_status_code(status_to_send)
            .and_sdl(sdl_to_send.clone())
            .and_has_next(first.has_next)
            .build();

        // Second, call our co-processor and get a reply.
        let payload_for_log =
            super::scrub_payload_for_log(&payload, header_masking_rules.as_deref(), |r| {
                r.get_response(None)
            });
        tracing::debug!(payload = ?payload_for_log, "externalized output");
        // We use a new context here to avoid any risk of carrying extensions to coprocessor calls
        // that we don't intend for coprocessor calls; if in the future we change it, make sure to
        // understand what could be sent to coprocessors and how that might affect their behavior
        let co_processor_result = {
            let _timer = get_coprocessor_timer(PipelineStep::SupergraphResponse);
            payload
                .call(http_client.clone(), &coprocessor_url, Context::new())
                .await
        };
        // Indicate the stage was executed to raise execution metric on parent
        *executed = true;

        {
            let co_processor_result_for_log = super::scrub_result_for_log(
                &co_processor_result,
                header_masking_rules.as_deref(),
                |r| r.get_response(None),
            );
            tracing::debug!(co_processor_result = ?co_processor_result_for_log, "co-processor returned");
        }
        let co_processor_output = co_processor_result?;

        validate_coprocessor_output(&co_processor_output, PipelineStep::SupergraphResponse)?;

        // Check if the incoming GraphQL response was valid according to GraphQL spec
        let incoming_payload_was_valid =
            crate::plugins::coprocessor::was_incoming_payload_valid(&first, &response_config.body);

        // Third, process our reply and act on the contents. Our processing logic is
        // that we replace "bits" of our incoming response with the updated bits if they
        // are present in our co_processor_output. If they aren't present, just use the
        // bits that we sent to the co_processor.
        let new_body = handle_graphql_response(
            first,
            co_processor_output.body,
            response_validation,
            incoming_payload_was_valid,
            &response_config.body,
        )?;

        if let Some(control) = co_processor_output.control {
            parts.status = control.get_http_status()?
        }

        if let Some(context) = co_processor_output.context {
            update_context_from_coprocessor(&response.context, context, &keys_sent)?;
        }

        if let Some(headers) = co_processor_output.headers {
            parts.headers = internalize_header_map(headers)?;
        }

        new_body
    } else {
        first
    };

    // Clone all the bits we need
    let context = response.context.clone();
    let map_context = response.context.clone();

    // Map the rest of our body to process subsequent chunks of response
    let mapped_stream = rest
        .then(move |deferred_response| {
            let generator_client = http_client.clone();
            let generator_coprocessor_url = coprocessor_url.clone();
            let generator_map_context = map_context.clone();
            let generator_sdl_to_send = sdl_to_send.clone();
            let generator_id = map_context.id.clone();
            let should_be_executed = response_config
                .condition
                .evaluate_event_response(&deferred_response, &map_context);
            let response_config_context = response_config.context.clone();
            let header_masking_rules = header_masking_rules.clone();
            async move {
                if !should_be_executed {
                    return Ok(deferred_response);
                }
                let body_to_send =
                    filter_graphql_response_body(&deferred_response, &response_config.body);
                let (context_to_send, keys_sent) =
                    match response_config_context.get_context(&generator_map_context) {
                        Some((ctx, keys)) => (Some(ctx), keys),
                        None => (None, HashSet::new()),
                    };

                // Note: We deliberately DO NOT send headers or status_code even if the user has
                // requested them. That's because they are meaningless on a deferred response and
                // providing them will be a source of confusion.
                let payload = Externalizable::supergraph_builder()
                    .stage(PipelineStep::SupergraphResponse)
                    .id(generator_id)
                    .and_body(body_to_send)
                    .and_context(context_to_send)
                    .and_sdl(generator_sdl_to_send)
                    .and_has_next(deferred_response.has_next)
                    .build();

                // Second, call our co-processor and get a reply.
                // Deferred-response payloads omit headers entirely, but go through
                // the same scrub for consistency.
                let payload_for_log = super::scrub_payload_for_log(
                    &payload,
                    header_masking_rules.as_deref(),
                    |r| r.get_response(None),
                );
                tracing::debug!(payload = ?payload_for_log, "externalized output");
                // Use a new context to avoid carrying request extensions into the coprocessor
                // HTTP call, consistent with how the initial chunk is handled.
                let co_processor_result = {
                    let _timer = get_coprocessor_timer(PipelineStep::SupergraphResponse);
                    payload
                        .call(generator_client, &generator_coprocessor_url, Context::new())
                        .await
                };
                {
                    let co_processor_result_for_log = super::scrub_result_for_log(
                        &co_processor_result,
                        header_masking_rules.as_deref(),
                        |r| r.get_response(None),
                    );
                    tracing::debug!(co_processor_result = ?co_processor_result_for_log, "co-processor returned");
                }
                let result: Result<graphql::Response, BoxError> = async {
                    let co_processor_output = co_processor_result?;

                    validate_coprocessor_output(
                        &co_processor_output,
                        PipelineStep::SupergraphResponse,
                    )?;

                    // Check if the incoming deferred GraphQL response was valid according to GraphQL spec
                    let incoming_payload_was_valid =
                        crate::plugins::coprocessor::was_incoming_payload_valid(
                            &deferred_response,
                            &response_config.body,
                        );

                    // Third, process our reply and act on the contents. Our processing logic is
                    // that we replace "bits" of our incoming response with the updated bits if they
                    // are present in our co_processor_output. If they aren't present, just use the
                    // bits that we sent to the co_processor.
                    let new_deferred_response = handle_graphql_response(
                        deferred_response,
                        co_processor_output.body,
                        response_validation,
                        incoming_payload_was_valid,
                        &response_config.body,
                    )?;

                    if let Some(context) = co_processor_output.context {
                        update_context_from_coprocessor(
                            &generator_map_context,
                            context,
                            &keys_sent,
                        )?;
                    }

                    Ok(new_deferred_response)
                }
                .await;
                record_coprocessor_operation(PipelineStep::SupergraphResponse, result.is_ok());
                result
            }
        })
        .map(|res: Result<graphql::Response, BoxError>| match res {
            Ok(response) => response,
            Err(e) => {
                tracing::error!("coprocessor error handling deferred supergraph response: {e}");
                graphql::Response::builder()
                    .error(
                        Error::builder()
                            .message("Internal error handling deferred response")
                            .extension_code("INTERNAL_ERROR")
                            .build(),
                    )
                    .build()
            }
        });

    // Create our response stream which consists of our first body chained with the
    // rest of the responses in our mapped stream.
    let stream = once(ready(new_body)).chain(mapped_stream).boxed();

    // Finally, return a response which has a Body that wraps our stream of response chunks.
    Ok(supergraph::Response {
        context,
        response: http::Response::from_parts(parts, stream),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use http::StatusCode;
    use serde_json_bytes::json;
    use tower::BoxError;
    use tower::ServiceExt;

    use super::super::*;
    use super::*;
    use crate::json_ext::Object;
    use crate::metrics::FutureMetricsExt;
    use crate::plugins::coprocessor::test::assert_coprocessor_operations_metrics;
    use crate::plugins::coprocessor::test::assert_fails_unless_200;
    use crate::plugins::coprocessor::test::echoing_coprocessor;
    use crate::plugins::telemetry::config_new::conditions::SelectorOrValue;
    use crate::services::http::HttpRequest;
    use crate::services::http::HttpResponse;
    use crate::services::router;
    use crate::services::supergraph;

    #[allow(clippy::type_complexity)]
    pub(crate) fn mock_with_callback(
        callback: fn(
            http::Request<RouterBody>,
        ) -> BoxFuture<'static, Result<http::Response<RouterBody>, BoxError>>,
    ) -> tower_test::mock::Mock<HttpRequest, HttpResponse> {
        let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
        tokio::spawn(async move {
            while let Some((req, responder)) = handle.next_request().await {
                let context = req.context.clone();
                if let Ok(response) = callback(req.http_request).await {
                    responder.send_response(HttpResponse {
                        http_response: response,
                        context,
                    });
                }
            }
        });
        mock
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request() {
        let supergraph_stage = SupergraphStage {
            request: SupergraphRequestConf {
                condition: Default::default(),
                headers: false,
                context: ContextConf::None,
                body: true,
                sdl: false,
                method: false,
                url: None,
            },
            response: Default::default(),
        };

        let (mock_supergraph_service, mut supergraph_handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let supergraph_driver = tokio::spawn(async move {
            let (req, responder) = supergraph_handle.next_request().await.unwrap();
            // Let's assert that the subgraph request has been transformed as it should have.
            assert_eq!(
                req.supergraph_request.headers().get("cookie").unwrap(),
                "tasty_cookie=strawberry"
            );

            assert_eq!(
                req.context
                    .get::<&str, u8>("this-is-a-test-context")
                    .unwrap()
                    .unwrap(),
                42
            );

            // The subgraph uri should have changed
            assert_eq!(
                Some("MyQuery"),
                req.supergraph_request.body().operation_name.as_deref()
            );

            // The query should have changed
            assert_eq!(
                "query Long {\n  me {\n  name\n}\n}",
                req.supergraph_request.body().query.as_ref().unwrap()
            );

            responder.send_response(
                supergraph::Response::builder()
                    .data(json!({ "test": 1234_u32 }))
                    .errors(Vec::new())
                    .extensions(Object::new())
                    .context(req.context)
                    .build()
                    .unwrap(),
            );
        });

        let mock_http_client = mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        r#"{
                                "version": 1,
                                "stage": "SupergraphRequest",
                                "control": "continue",
                                "headers": {
                                    "cookie": [
                                      "tasty_cookie=strawberry"
                                    ],
                                    "content-type": [
                                      "application/json"
                                    ],
                                    "host": [
                                      "127.0.0.1:4000"
                                    ],
                                    "apollo-federation-include-trace": [
                                      "ftv1"
                                    ],
                                    "apollographql-client-name": [
                                      "manual"
                                    ],
                                    "accept": [
                                      "*/*"
                                    ],
                                    "user-agent": [
                                      "curl/7.79.1"
                                    ],
                                    "content-length": [
                                      "46"
                                    ]
                                  },
                                  "body": {
                                    "query": "query Long {\n  me {\n  name\n}\n}",
                                    "operationName": "MyQuery"
                                  },
                                  "context": {
                                    "entries": {
                                      "accepts-json": false,
                                      "accepts-wildcard": true,
                                      "accepts-multipart": false,
                                      "this-is-a-test-context": 42
                                    }
                                  },
                                  "serviceName": "service name shouldn't change",
                                  "uri": "http://thisurihaschanged"
                            }"#,
                    ))
                    .unwrap())
            })
        });

        let service = supergraph_stage.as_service(
            mock_http_client,
            mock_supergraph_service.boxed_clone(),
            "http://test".to_string(),
            Arc::new("".to_string()),
            true,
        );

        let request = supergraph::Request::fake_builder().build().unwrap();

        assert_eq!(
            json!({ "test": 1234_u32 }),
            service
                .oneshot(request)
                .await
                .unwrap()
                .response
                .into_body()
                .next()
                .await
                .unwrap()
                .data
                .unwrap()
        );
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request_controlflow_break() {
        let supergraph_stage = SupergraphStage {
            request: SupergraphRequestConf {
                condition: Condition::Eq([
                    SelectorOrValue::Selector(SupergraphSelector::RequestHeader {
                        request_header: String::from("another_header"),
                        redact: None,
                        default: None,
                    }),
                    SelectorOrValue::Value("value".to_string().into()),
                ]),
                headers: false,
                context: ContextConf::None,
                body: true,
                sdl: false,
                method: false,
                url: None,
            },
            response: Default::default(),
        };

        // This will never be called because we will fail at the coprocessor.
        let (mock_supergraph_service_1, handle_1) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let mock_http_client = mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        r#"{
                                "version": 1,
                                "stage": "SupergraphRequest",
                                "control": {
                                    "break": 200
                                },
                                "body": {
                                    "errors": [{ "message": "my error message" }]
                                },
                                "context": {
                                    "entries": {
                                        "testKey": true
                                    }
                                },
                                "headers": {
                                    "another_header": ["another value"],
                                    "aheader": ["a value"]
                                }
                            }"#,
                    ))
                    .unwrap())
            })
        });

        let service = supergraph_stage.clone().as_service(
            mock_http_client,
            mock_supergraph_service_1.boxed_clone(),
            "http://test".to_string(),
            Arc::new("".to_string()),
            true,
        );

        let request = supergraph::Request::fake_builder()
            .header("another_header", "value")
            .build()
            .unwrap();

        let crate::services::supergraph::Response {
            mut response,
            context,
        } = service.oneshot(request).await.unwrap();

        assert!(context.get::<_, bool>("testKey").unwrap().unwrap());

        let value = response.headers().get("aheader").unwrap();
        assert_eq!(value, "a value");

        let value = response.headers().get("another_header").unwrap();
        assert_eq!(value, "another value");

        assert_eq!(
            response.body_mut().next().await.unwrap().errors[0]
                .message
                .as_str(),
            "my error message"
        );

        let (mock_supergraph_service_2, mut handle_2) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let driver_2 = tokio::spawn(async move {
            let (req, responder) = handle_2.next_request().await.unwrap();
            responder.send_response(
                supergraph::Response::builder()
                    .data(json!({ "test": 1234_u32 }))
                    .errors(Vec::new())
                    .extensions(Object::new())
                    .context(req.context)
                    .build()
                    .unwrap(),
            );
        });

        // This should not trigger the supergraph response stage because of the condition
        let request = supergraph::Request::fake_builder().build().unwrap();
        let mock_http_client = mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        r#"{
                                "version": 1,
                                "stage": "SupergraphRequest",
                                "control": {
                                    "break": 200
                                },
                                "body": {
                                    "errors": [{ "message": "my error message" }]
                                },
                                "context": {
                                    "entries": {
                                        "testKey": true
                                    }
                                },
                                "headers": {
                                    "another_header": ["another value"],
                                    "aheader": ["a value"]
                                }
                            }"#,
                    ))
                    .unwrap())
            })
        });

        let service = supergraph_stage.as_service(
            mock_http_client,
            mock_supergraph_service_2.boxed_clone(),
            "http://test".to_string(),
            Arc::new("".to_string()),
            true,
        );

        let crate::services::supergraph::Response { context, .. } =
            service.oneshot(request).await.unwrap();

        assert!(context.get::<_, bool>("testKey").ok().flatten().is_none());
        crate::plugin::test::assert_no_mock_calls(handle_1).await;
        crate::plugin::test::await_mock_driver(driver_2).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_response() {
        let supergraph_stage = SupergraphStage {
            response: SupergraphResponseConf {
                condition: Default::default(),
                headers: true,
                context: ContextConf::All,
                body: BodyConf::All(true),
                sdl: true,
                status_code: false,
                url: None,
            },
            request: Default::default(),
        };

        let (mock_supergraph_service, mut supergraph_handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let supergraph_driver = tokio::spawn(async move {
            let (req, responder) = supergraph_handle.next_request().await.unwrap();
            responder.send_response(
                supergraph::Response::builder()
                    .data(json!({ "test": 1234_u32 }))
                    .errors(Vec::new())
                    .extensions(Object::new())
                    .context(req.context)
                    .build()
                    .unwrap(),
            );
        });

        let mock_http_client = mock_with_callback(move |mut res: http::Request<RouterBody>| {
            Box::pin(async move {
                let deserialized_response: Externalizable<Value> =
                    serde_json::from_slice(&router::body::into_bytes(&mut res).await.unwrap())
                        .unwrap();

                assert_eq!(EXTERNALIZABLE_VERSION, deserialized_response.version);
                assert_eq!(
                    PipelineStep::SupergraphResponse.to_string(),
                    deserialized_response.stage
                );

                assert_eq!(
                    json! {{"data":{ "test": 1234_u32 }}},
                    deserialized_response.body.unwrap()
                );

                let input = json!(
                      {
                  "version": 1,
                  "stage": "SupergraphResponse",
                  "control": {
                      "break": 400
                  },
                  "id": "1b19c05fdafc521016df33148ad63c1b",
                  "headers": {
                    "cookie": [
                      "tasty_cookie=strawberry"
                    ],
                    "content-type": [
                      "application/json"
                    ],
                    "host": [
                      "127.0.0.1:4000"
                    ],
                    "apollo-federation-include-trace": [
                      "ftv1"
                    ],
                    "apollographql-client-name": [
                      "manual"
                    ],
                    "accept": [
                      "*/*"
                    ],
                    "user-agent": [
                      "curl/7.79.1"
                    ],
                    "content-length": [
                      "46"
                    ]
                  },
                  "body": {
                    "data": { "test": 42 }
                  },
                  "context": {
                    "entries": {
                      "accepts-json": false,
                      "accepts-wildcard": true,
                      "accepts-multipart": false,
                      "this-is-a-test-context": 42
                    }
                  },
                  "sdl": "the sdl shouldn't change"
                });
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        serde_json::to_string(&input).unwrap(),
                    ))
                    .unwrap())
            })
        });

        let service = supergraph_stage.as_service(
            mock_http_client,
            mock_supergraph_service.boxed_clone(),
            "http://test".to_string(),
            Arc::new("".to_string()),
            true,
        );

        let request = supergraph::Request::canned_builder().build().unwrap();

        let mut res = service.oneshot(request).await.unwrap();

        // Let's assert that the router request has been transformed as it should have.
        assert_eq!(res.response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            res.response.headers().get("cookie").unwrap(),
            "tasty_cookie=strawberry"
        );

        assert_eq!(
            res.context
                .get::<&str, u8>("this-is-a-test-context")
                .unwrap()
                .unwrap(),
            42
        );

        let body = res.response.body_mut().next().await.unwrap();
        // the body should have changed:
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 42_u32 } }),
        );
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn multi_part() {
        let supergraph_stage = SupergraphStage {
            response: SupergraphResponseConf {
                condition: Default::default(),
                headers: true,
                context: ContextConf::All,
                body: BodyConf::All(true),
                sdl: true,
                status_code: false,
                url: None,
            },
            request: Default::default(),
        };

        let (mock_supergraph_service, mut supergraph_handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let supergraph_driver = tokio::spawn(async move {
            let (req, responder) = supergraph_handle.next_request().await.unwrap();
            responder.send_response(
                supergraph::Response::fake_stream_builder()
                    .response(
                        graphql::Response::builder()
                            .data(json!({ "test": 1 }))
                            .has_next(true)
                            .build(),
                    )
                    .response(
                        graphql::Response::builder()
                            .data(json!({ "test": 2 }))
                            .has_next(true)
                            .build(),
                    )
                    .response(
                        graphql::Response::builder()
                            .data(json!({ "test": 3 }))
                            .has_next(false)
                            .build(),
                    )
                    .context(req.context)
                    .build()
                    .unwrap(),
            );
        });

        let mock_http_client = mock_with_callback(move |res: http::Request<RouterBody>| {
            Box::pin(async {
                let mut deserialized_response: Externalizable<Value> = serde_json::from_slice(
                    &router::body::into_bytes(res.into_body()).await.unwrap(),
                )
                .unwrap();
                assert_eq!(EXTERNALIZABLE_VERSION, deserialized_response.version);
                assert_eq!(
                    PipelineStep::SupergraphResponse.to_string(),
                    deserialized_response.stage
                );

                // Copy the has_next from the body into the data for checking later
                deserialized_response
                    .body
                    .as_mut()
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .get_mut("data")
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert(
                        "has_next".to_string(),
                        Value::from(deserialized_response.has_next.unwrap_or_default()),
                    );

                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        serde_json::to_string(&deserialized_response).unwrap_or_default(),
                    ))
                    .unwrap())
            })
        });

        let service = supergraph_stage.as_service(
            mock_http_client,
            mock_supergraph_service.boxed_clone(),
            "http://test".to_string(),
            Arc::new("".to_string()),
            true,
        );

        let request = supergraph::Request::canned_builder()
            .query("foo")
            .build()
            .unwrap();

        let mut res = service.oneshot(request).await.unwrap();

        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 1, "has_next": true }, "hasNext": true }),
        );
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 2, "has_next": true }, "hasNext": true }),
        );
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 3, "has_next": false }, "hasNext": false }),
        );
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn multi_part_only_primary() {
        let supergraph_stage = SupergraphStage {
            response: SupergraphResponseConf {
                condition: Condition::Eq([
                    SelectorOrValue::Selector(SupergraphSelector::IsPrimaryResponse {
                        is_primary_response: true,
                    }),
                    SelectorOrValue::Value(true.into()),
                ]),
                headers: true,
                context: ContextConf::All,
                body: BodyConf::All(true),
                sdl: true,
                status_code: false,
                url: None,
            },
            request: Default::default(),
        };

        let (mock_supergraph_service, mut supergraph_handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let supergraph_driver = tokio::spawn(async move {
            let (req, responder) = supergraph_handle.next_request().await.unwrap();
            responder.send_response(
                supergraph::Response::fake_stream_builder()
                    .response(
                        graphql::Response::builder()
                            .data(json!({ "test": 1 }))
                            .has_next(true)
                            .build(),
                    )
                    .response(
                        graphql::Response::builder()
                            .data(json!({ "test": 2 }))
                            .has_next(true)
                            .build(),
                    )
                    .response(
                        graphql::Response::builder()
                            .data(json!({ "test": 3 }))
                            .has_next(false)
                            .build(),
                    )
                    .context(req.context)
                    .build()
                    .unwrap(),
            );
        });

        let mock_http_client = mock_with_callback(move |res: http::Request<RouterBody>| {
            Box::pin(async {
                let mut deserialized_response: Externalizable<Value> = serde_json::from_slice(
                    &router::body::into_bytes(res.into_body()).await.unwrap(),
                )
                .unwrap();
                assert_eq!(EXTERNALIZABLE_VERSION, deserialized_response.version);
                assert_eq!(
                    PipelineStep::SupergraphResponse.to_string(),
                    deserialized_response.stage
                );

                // Copy the has_next from the body into the data for checking later
                deserialized_response
                    .body
                    .as_mut()
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .get_mut("data")
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert(
                        "has_next".to_string(),
                        Value::from(deserialized_response.has_next.unwrap_or_default()),
                    );

                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        serde_json::to_string(&deserialized_response).unwrap_or_default(),
                    ))
                    .unwrap())
            })
        });

        let service = supergraph_stage.as_service(
            mock_http_client,
            mock_supergraph_service.boxed_clone(),
            "http://test".to_string(),
            Arc::new("".to_string()),
            true,
        );

        let request = supergraph::Request::canned_builder()
            .query("foo")
            .build()
            .unwrap();

        let mut res = service.oneshot(request).await.unwrap();

        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 1, "has_next": true }, "hasNext": true }),
        );
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 2 }, "hasNext": true }),
        );
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(
            serde_json_bytes::to_value(&body).unwrap(),
            json!({ "data": { "test": 3 }, "hasNext": false }),
        );
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn deferred_chunk_metric_incremented_when_on_graphql_error_matches() {
        // Tests that apollo.router.operations.coprocessor is recorded when a deferred
        // supergraph response chunk matches the on_graphql_error condition, even when the
        // first chunk did not match.
        //
        // Bug: record_coprocessor_operation was missing from mapped_stream, so metrics
        // were never recorded for deferred chunks even when the coprocessor was called.
        async {
            let supergraph_stage = SupergraphStage {
                request: Default::default(),
                response: SupergraphResponseConf {
                    condition: Condition::Eq([
                        SelectorOrValue::Selector(SupergraphSelector::OnGraphQLError {
                            on_graphql_error: true,
                        }),
                        SelectorOrValue::Value(true.into()),
                    ]),
                    body: BodyConf::All(true),
                    ..Default::default()
                },
            };

            let (mock_supergraph_service, mut supergraph_handle) =
                tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

            let supergraph_driver = tokio::spawn(async move {
                let (req, responder) = supergraph_handle.next_request().await.unwrap();
                responder.send_response(
                    supergraph::Response::fake_stream_builder()
                        // Chunk 1: no errors — on_graphql_error condition is false → not called
                        .response(
                            graphql::Response::builder()
                                .data(json!({ "test": 1 }))
                                .has_next(true)
                                .build(),
                        )
                        // Chunk 2: has errors — on_graphql_error condition is true → coprocessor called
                        .response(
                            graphql::Response::builder()
                                .error(
                                    crate::graphql::Error::builder()
                                        .message("deferred error")
                                        .build(),
                                )
                                .has_next(false)
                                .build(),
                        )
                        .context(req.context)
                        .build()
                        .unwrap(),
                );
            });

            let mock_http_client = mock_with_callback(|_: http::Request<RouterBody>| {
                Box::pin(async {
                    let response = serde_json_bytes::json!({
                        "version": 1,
                        "stage": "SupergraphResponse",
                        "control": "continue",
                    });
                    Ok(http::Response::builder()
                        .status(200)
                        .body(router::body::from_bytes(
                            serde_json::to_string(&response).unwrap(),
                        ))
                        .unwrap())
                })
            });

            let service = supergraph_stage.as_service(
                mock_http_client,
                mock_supergraph_service.boxed_clone(),
                "http://test".to_string(),
                Arc::new("".to_string()),
                false,
            );

            let request = supergraph::Request::canned_builder()
                .query("query Test { hello }")
                .build()
                .unwrap();

            let mut res = service.oneshot(request).await.unwrap();
            // Drain the stream to force the lazy mapped_stream to run
            while res.response.body_mut().next().await.is_some() {}

            // Coprocessor should have been called exactly once — for the deferred chunk
            // with errors. Before the fix, the metric was silently dropped.
            assert_coprocessor_operations_metrics(&[(
                PipelineStep::SupergraphResponse,
                1,
                Some(true),
            )]);
            crate::plugin::test::await_mock_driver(supergraph_driver).await;
        }
        .with_metrics()
        .await;
    }

    // Helper function to create supergraph stage for validation tests
    fn create_supergraph_stage_for_response_validation_test() -> SupergraphStage {
        SupergraphStage {
            request: Default::default(),
            response: SupergraphResponseConf {
                condition: Condition::True,
                headers: true,
                context: ContextConf::All,
                body: BodyConf::All(true),
                sdl: true,
                status_code: false,
                url: None,
            },
        }
    }

    // Helper function to create mock supergraph service.
    // Returns (Mock, JoinHandle) — the driver is a loop that exits when the service is dropped.
    // All call sites should await the driver after calling oneshot to propagate panics.
    fn create_mock_supergraph_service() -> (
        tower_test::mock::Mock<supergraph::Request, supergraph::Response>,
        tokio::task::JoinHandle<()>,
    ) {
        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            while let Some((req, responder)) = handle.next_request().await {
                responder.send_response(
                    supergraph::Response::builder()
                        .data(json!({ "test": 1234_u32 }))
                        .context(req.context)
                        .build()
                        .unwrap(),
                );
            }
        });
        (mock, driver)
    }

    // Helper functions for supergraph request validation tests
    fn create_supergraph_stage_for_request_validation_test() -> SupergraphStage {
        SupergraphStage {
            request: SupergraphRequestConf {
                condition: Condition::True,
                headers: true,
                context: ContextConf::All,
                body: true,
                sdl: true,
                method: true,
                url: None,
            },
            response: Default::default(),
        }
    }

    // Helper function to create mock http client that returns valid GraphQL break response
    fn create_mock_http_client_supergraph_request_valid_response()
    -> tower_test::mock::Mock<HttpRequest, HttpResponse> {
        mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                let response = json!({
                    "version": 1,
                    "stage": "SupergraphRequest",
                    "control": {
                        "break": 400
                    },
                    "body": {
                        "data": {"test": "valid_response"}
                    }
                });
                Ok(http::Response::builder()
                    .status(200)
                    .body(router::body::from_bytes(
                        serde_json::to_string(&response).unwrap(),
                    ))
                    .unwrap())
            })
        })
    }

    // Helper function to create mock http client that returns empty GraphQL break response
    fn create_mock_http_client_supergraph_request_empty_response()
    -> tower_test::mock::Mock<HttpRequest, HttpResponse> {
        mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                let response = json!({
                    "version": 1,
                    "stage": "SupergraphRequest",
                    "control": {
                        "break": 400
                    },
                    "body": {}
                });
                Ok(http::Response::builder()
                    .status(200)
                    .body(router::body::from_bytes(
                        serde_json::to_string(&response).unwrap(),
                    ))
                    .unwrap())
            })
        })
    }

    // Helper function to create mock http client that returns invalid GraphQL break response
    fn create_mock_http_client_supergraph_request_invalid_response()
    -> tower_test::mock::Mock<HttpRequest, HttpResponse> {
        mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                let response = json!({
                    "version": 1,
                    "stage": "SupergraphRequest",
                    "control": {
                        "break": 400
                    },
                    "body": {
                        "errors": "this should be an array not a string"
                    }
                });
                Ok(http::Response::builder()
                    .status(200)
                    .body(router::body::from_bytes(
                        serde_json::to_string(&response).unwrap(),
                    ))
                    .unwrap())
            })
        })
    }

    // Helper function to create mock http client that returns valid GraphQL response
    fn create_mock_http_client_supergraph_response_valid_response()
    -> tower_test::mock::Mock<HttpRequest, HttpResponse> {
        mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                let input = json!({
                    "version": 1,
                    "stage": "SupergraphResponse",
                    "control": "continue",
                    "body": {
                        "data": {"test": "valid_response"}
                    }
                });
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        serde_json::to_string(&input).unwrap(),
                    ))
                    .unwrap())
            })
        })
    }

    // Helper function to create mock http client that returns invalid GraphQL response
    fn create_mock_http_client_invalid_response()
    -> tower_test::mock::Mock<HttpRequest, HttpResponse> {
        mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                let input = json!({
                    "version": 1,
                    "stage": "SupergraphResponse",
                    "control": "continue",
                    "body": {
                        "errors": "this should be an array not a string"
                    }
                });
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        serde_json::to_string(&input).unwrap(),
                    ))
                    .unwrap())
            })
        })
    }

    // Helper function to create mock http client that returns empty response
    fn create_mock_http_client_empty_response() -> tower_test::mock::Mock<HttpRequest, HttpResponse>
    {
        mock_with_callback(move |_: http::Request<RouterBody>| {
            Box::pin(async {
                let input = json!({
                    "version": 1,
                    "stage": "SupergraphResponse",
                    "control": "continue",
                    "body": {}
                });
                Ok(http::Response::builder()
                    .body(router::body::from_bytes(
                        serde_json::to_string(&input).unwrap(),
                    ))
                    .unwrap())
            })
        })
    }

    #[tokio::test]
    async fn external_plugin_supergraph_response_validation_disabled_invalid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            create_mock_http_client_invalid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            false, // Validation disabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // With validation disabled, uses permissive serde deserialization instead of strict GraphQL validation
        // Falls back to original response when serde deserialization fails (string can't deserialize to Vec<Error>)
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(json!({ "test": 1234_u32 }), body.data.unwrap());
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_response_validation_disabled_empty() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            create_mock_http_client_empty_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            false, // Validation disabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // With validation disabled, empty response deserializes successfully via serde
        // (all fields are optional with defaults), resulting in a response with no data/errors
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(body.data, None);
        assert_eq!(body.errors.len(), 0);
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    // ===== SUPERGRAPH REQUEST VALIDATION TESTS =====
    // For validation tests the supergraph mock is a one-shot driver: it handles at most one
    // request and then exits. await_mock_driver works for both the accept path (request
    // forwarded to supergraph) and the reject path (request blocked before reaching
    // supergraph, driver exits when its handle is dropped).

    #[tokio::test]
    async fn external_plugin_supergraph_request_validation_enabled_valid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            create_mock_http_client_supergraph_request_valid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true, // Validation enabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // Should return 400 due to break with valid GraphQL response
        assert_eq!(res.response.status(), 400);
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(body.data.unwrap()["test"], "valid_response");
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request_validation_enabled_empty() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            create_mock_http_client_supergraph_request_empty_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true, // Validation enabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // Should return 400 with validation error since empty response violates GraphQL spec
        assert_eq!(res.response.status(), 400);
        let body = res.response.body_mut().next().await.unwrap();
        assert!(!body.errors.is_empty());
        assert!(
            body.errors[0]
                .message
                .contains("couldn't deserialize coprocessor output body")
        );
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request_validation_enabled_invalid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            create_mock_http_client_supergraph_request_invalid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true, // Validation enabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // Should return 400 with validation error since errors should be array not string
        assert_eq!(res.response.status(), 400);
        let body = res.response.body_mut().next().await.unwrap();
        assert!(!body.errors.is_empty());
        assert!(
            body.errors[0]
                .message
                .contains("couldn't deserialize coprocessor output body")
        );
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request_validation_disabled_valid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            create_mock_http_client_supergraph_request_valid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            false, // Validation disabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // Should return 400 due to break with valid response preserved via permissive deserialization
        assert_eq!(res.response.status(), 400);
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(body.data.unwrap()["test"], "valid_response");
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request_validation_disabled_empty() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            create_mock_http_client_supergraph_request_empty_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            false, // Validation disabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // Should return 400 with empty response preserved via permissive deserialization
        assert_eq!(res.response.status(), 400);
        let body = res.response.body_mut().next().await.unwrap();
        // Empty object deserializes to GraphQL response with no data/errors
        assert_eq!(body.data, None);
        assert_eq!(body.errors.len(), 0);
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_request_validation_disabled_invalid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            create_mock_http_client_supergraph_request_invalid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            false, // Validation disabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // Should return 400 with fallback to original response since invalid structure can't deserialize
        assert_eq!(res.response.status(), 400);
        let body = res.response.body_mut().next().await.unwrap();
        // Falls back to original response since permissive deserialization fails too
        assert!(body.data.is_some() || !body.errors.is_empty());
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    // ===== SUPERGRAPH RESPONSE VALIDATION TESTS =====

    #[tokio::test]
    async fn external_plugin_supergraph_response_validation_enabled_valid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            create_mock_http_client_supergraph_response_valid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true, // Validation enabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // With validation enabled, valid GraphQL response should be processed normally
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(body.data.unwrap()["test"], "valid_response");
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_response_validation_enabled_empty() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            create_mock_http_client_empty_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true, // Validation enabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();

        // With validation enabled, empty response should cause service call to fail due to GraphQL validation
        let result = service.oneshot(request).await;
        assert!(result.is_err());
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_response_validation_enabled_invalid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            create_mock_http_client_invalid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true, // Validation enabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();

        // With validation enabled, invalid GraphQL response should cause service call to fail
        let result = service.oneshot(request).await;
        assert!(result.is_err());
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[tokio::test]
    async fn external_plugin_supergraph_response_validation_disabled_valid() {
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            create_mock_http_client_supergraph_response_valid_response(),
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            false, // Validation disabled
        );

        let request = supergraph::Request::fake_builder().build().unwrap();
        let mut res = service.oneshot(request).await.unwrap();

        // With validation disabled, valid response processed via permissive deserialization
        let body = res.response.body_mut().next().await.unwrap();
        assert_eq!(body.data.unwrap()["test"], "valid_response");
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
    }

    #[rstest::rstest]
    #[case::ok(StatusCode::OK)]
    #[case::unauthorized(StatusCode::UNAUTHORIZED)]
    #[tokio::test]
    async fn supergraph_request_stage_fails_unless_coprocessor_replies_200(
        #[case] status: StatusCode,
    ) {
        let (http_client, http_driver) = echoing_coprocessor(status);
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_request_validation_test().as_service(
            http_client,
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true,
        );

        let result = service
            .oneshot(supergraph::Request::fake_builder().build().unwrap())
            .await;

        assert_fails_unless_200(status, result);
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
        crate::plugin::test::await_mock_driver(http_driver).await;
    }

    #[rstest::rstest]
    #[case::ok(StatusCode::OK)]
    #[case::unauthorized(StatusCode::UNAUTHORIZED)]
    #[tokio::test]
    async fn supergraph_response_stage_fails_unless_coprocessor_replies_200(
        #[case] status: StatusCode,
    ) {
        let (http_client, http_driver) = echoing_coprocessor(status);
        let (supergraph_mock, supergraph_driver) = create_mock_supergraph_service();
        let service = create_supergraph_stage_for_response_validation_test().as_service(
            http_client,
            supergraph_mock.boxed_clone(),
            "http://test".to_string(),
            Arc::default(),
            true,
        );

        let result = service
            .oneshot(supergraph::Request::fake_builder().build().unwrap())
            .await;

        assert_fails_unless_200(status, result);
        crate::plugin::test::await_mock_driver(supergraph_driver).await;
        crate::plugin::test::await_mock_driver(http_driver).await;
    }
}
