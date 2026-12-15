use std::sync::Arc;

use futures::StreamExt as _;
use futures::future::BoxFuture;
use tower::Service;

use crate::graphql;
use crate::plugins::limits::RouterLimitsConfig;
use crate::plugins::limits::operation_limits;
use crate::plugins::limits::operation_limits::OperationLimits;
use crate::services::query_parsing::ParsedDocument;
use crate::services::supergraph;

/// Layer that enforces operation limits and rejects GraphQL requests that exceed the limits.
///
/// # Context
/// This layer requires the following context values to be available on the request:
/// - [`ParsedDocument`] - An error is returned if the document or its operation counts are missing
///
/// This layer populates the following context values on the request:
/// - [`OperationLimits`] - This can then be used to report telemetry.
pub(crate) struct EnforceOperationLimitsLayer {
    config: Arc<RouterLimitsConfig>,
}

impl EnforceOperationLimitsLayer {
    /// Create an operation limit enforcement layer based on router limits configuration.
    pub(crate) fn new(config: &RouterLimitsConfig) -> Self {
        Self {
            config: Arc::new(config.clone()),
        }
    }
}

impl<S> tower::Layer<S> for EnforceOperationLimitsLayer {
    type Service = EnforceOperationLimits<S>;

    fn layer(&self, inner: S) -> Self::Service {
        EnforceOperationLimits {
            inner,
            config: self.config.clone(),
        }
    }
}

/// Service that enforces operation limits.
#[derive(Clone)]
pub(crate) struct EnforceOperationLimits<S> {
    inner: S,
    config: Arc<RouterLimitsConfig>,
}

impl<S> Service<supergraph::Request> for EnforceOperationLimits<S>
where
    S: Service<supergraph::Request, Response = supergraph::Response>,
    S::Error: From<http::Error> + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: supergraph::Request) -> Self::Future {
        let Some(document) = req
            .context
            .extensions()
            .with_lock(|lock| lock.get::<ParsedDocument>().cloned())
        else {
            // We shouldn't ever reach here unless the pipeline was set up
            // improperly (i.e. programmer error), but do something better than
            // panicking just in case.
            let response = supergraph::Response::error_builder()
                .status_code(http::StatusCode::INTERNAL_SERVER_ERROR)
                .context(req.context)
                .error(
                    graphql::Error::builder()
                        .message("Cannot find executable document")
                        .extension_code("MISSING_EXECUTABLE_DOCUMENT")
                        .build(),
                )
                .build()
                .expect("body is valid");
            return Box::pin(std::future::ready(Ok(response)));
        };

        // Missing counts mean the pipeline was set up improperly, never that the operation is
        // within its limits.
        let Some(&query_metrics) = document.operation_counts.get() else {
            let response = supergraph::Response::error_builder()
                .status_code(http::StatusCode::INTERNAL_SERVER_ERROR)
                .context(req.context)
                .error(
                    graphql::Error::builder()
                        .message("Cannot find the operation's counts")
                        .extension_code("MISSING_OPERATION_COUNTS")
                        .build(),
                )
                .build()
                .expect("body is valid");
            return Box::pin(std::future::ready(Ok(response)));
        };

        let max = OperationLimits {
            depth: self.config.max_depth,
            height: self.config.max_height,
            root_fields: self.config.max_root_fields,
            aliases: self.config.max_aliases,
        };
        let result = operation_limits::check(
            query_metrics,
            max,
            &document.executable,
            document.operation.name.as_deref(),
        );

        // Stash the measurements in context so they can be used for telemetry.
        req.context.extensions().with_lock(|lock| {
            let _ = lock.insert(query_metrics);
        });

        if let Err(OperationLimits {
            depth,
            height,
            root_fields,
            aliases,
        }) = result
            && !self.config.warn_only
        {
            let mut errors = Vec::new();
            let mut build = |exceeded, code, message| {
                if exceeded {
                    errors.push(
                        graphql::Error::builder()
                            .message(message)
                            .extension_code(code)
                            .build(),
                    )
                }
            };
            build(
                depth,
                "MAX_DEPTH_LIMIT",
                "Maximum depth limit exceeded in this operation",
            );
            build(
                height,
                "MAX_HEIGHT_LIMIT",
                "Maximum height (field count) limit exceeded in this operation",
            );
            build(
                root_fields,
                "MAX_ROOT_FIELDS_LIMIT",
                "Maximum root fields limit exceeded in this operation",
            );
            build(
                aliases,
                "MAX_ALIASES_LIMIT",
                "Maximum aliases limit exceeded in this operation",
            );
            let graphql_response = graphql::Response::builder().errors(errors).build();

            let response = http::Response::builder()
                .status(http::StatusCode::BAD_REQUEST)
                .body(futures::stream::once(std::future::ready(graphql_response)).boxed())
                .map_err(Self::Error::from)
                .map(|http_response| supergraph::Response {
                    response: http_response,
                    context: req.context,
                });
            return Box::pin(std::future::ready(response));
        }

        Box::pin(self.inner.call(req))
    }
}

#[cfg(test)]
mod tests {
    use tower::ServiceBuilder;
    use tower::ServiceExt as _;

    use super::*;
    use crate::Context;
    use crate::services::supergraph;
    use crate::spec::Query;
    use crate::spec::Schema;
    use crate::test_harness::tracing_test;

    /// Build a supergraph request for a query.
    fn make_request(schema: &Schema, query: &str) -> supergraph::Request {
        // In the future, we can hopefully just use a query parsing tower layer here...
        let doc = Query::parse_document(query, None, schema, &Default::default()).unwrap();
        doc.operation_counts
            .set(operation_limits::measure(&doc.executable, &doc.operation))
            .unwrap();
        let ctx = Context::new();
        ctx.extensions()
            .with_lock(|lock| lock.insert::<ParsedDocument>(doc));
        supergraph::Request::fake_builder()
            .query(query)
            .context(ctx)
            .build()
            .unwrap()
    }

    fn error_codes(response: &graphql::Response) -> Vec<&str> {
        response
            .errors
            .iter()
            .filter_map(|e| e.extensions.get("code")?.as_str())
            .collect()
    }

    #[tokio::test]
    async fn test_under_limits() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            max_aliases: Some(2),
            max_depth: Some(3),
            max_height: Some(4),
            ..Default::default()
        };

        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            let (_req, responder) = handle.next_request().await.unwrap();
            responder.send_response(supergraph::Response::fake_builder().build().unwrap());
        });

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let mut response = service
            .oneshot(make_request(&schema, "{ me { id } }"))
            .await
            .unwrap();

        let body = response.next_response().await.unwrap();
        assert!(body.errors.is_empty());

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn test_max_root_fields() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            ..Default::default()
        };

        let (mock, handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query = "{ me { id } topProducts { name } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert_eq!(error_codes(&body), &["MAX_ROOT_FIELDS_LIMIT"]);

        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test]
    async fn test_max_aliases() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_aliases: Some(2),
            ..Default::default()
        };

        let (mock, handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query =
            "{ topProducts { productName: name productReviews: reviews { reviewBody: body } } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert_eq!(error_codes(&body), &["MAX_ALIASES_LIMIT"]);

        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test]
    async fn test_max_depth() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_depth: Some(3),
            ..Default::default()
        };

        let (mock, handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query = "{ topProducts { reviews { author { name } } } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert_eq!(error_codes(&body), &["MAX_DEPTH_LIMIT"]);

        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test]
    async fn test_multiple_violations() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            max_aliases: Some(2),
            max_depth: Some(3),
            max_height: Some(4),
            ..Default::default()
        };

        let (mock, handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query = "{
            topProducts {
                productName: name
                productReviews: reviews {
                    reviewAuthor: author {
                        name
                    }
                }
            }
        }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        let mut codes = error_codes(&body);
        codes.sort();
        assert_eq!(
            codes,
            ["MAX_ALIASES_LIMIT", "MAX_DEPTH_LIMIT", "MAX_HEIGHT_LIMIT"]
        );

        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test]
    async fn test_warn_only() {
        let _guard = tracing_test::dispatcher_guard();

        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            max_depth: Some(2),
            warn_only: true,
            ..Default::default()
        };

        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            let (_req, responder) = handle.next_request().await.unwrap();
            responder.send_response(supergraph::Response::fake_builder().build().unwrap());
        });

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query = "{ me { id } topProducts { reviews { body } } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert!(body.errors.is_empty());
        assert!(
            tracing_test::logs_contain("request exceeded complexity limits"),
            "expected a warning to be logged"
        );

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn records_the_stored_counts_for_telemetry() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig::default();

        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            let (req, responder) = handle.next_request().await.unwrap();
            let recorded = req
                .context
                .extensions()
                .with_lock(|lock| lock.get::<OperationLimits<u32>>().copied());
            responder.send_response(supergraph::Response::fake_builder().build().unwrap());
            recorded
        });

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let mut response = service
            .oneshot(make_request(&schema, "{ me { id } topProducts { upc } }"))
            .await
            .unwrap();
        response.next_response().await.unwrap();

        assert_eq!(
            driver.await.unwrap(),
            Some(OperationLimits {
                depth: 2,
                height: 4,
                root_fields: 2,
                aliases: 0,
            })
        );
    }

    #[tokio::test]
    async fn missing_counts_are_an_internal_error() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let query = "{ me { id } }";
        let doc = Query::parse_document(query, None, &schema, &Default::default()).unwrap();
        let ctx = Context::new();
        ctx.extensions()
            .with_lock(|lock| lock.insert::<ParsedDocument>(doc));
        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(ctx)
            .build()
            .unwrap();

        let (mock, _handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(
                &RouterLimitsConfig::default(),
            ))
            .service(mock);

        let mut response = service.oneshot(request).await.unwrap();
        assert_eq!(
            response.response.status(),
            http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body = response.next_response().await.unwrap();
        assert_eq!(error_codes(&body), &["MISSING_OPERATION_COUNTS"]);
    }

    #[tokio::test]
    async fn test_max_root_fields_counts_fragment_root_fields() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            ..Default::default()
        };

        let (mock, handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        // 1. A direct 2-root-field query is rejected with HTTP 400 and `MAX_ROOT_FIELDS_LIMIT`:
        let direct_2_fields = "{ me { id } topProducts { name } }";
        let mut rejected_resp = service
            .clone()
            .oneshot(make_request(&schema, direct_2_fields))
            .await
            .unwrap();
        assert_eq!(
            rejected_resp.response.status(),
            http::StatusCode::BAD_REQUEST
        );
        let rejected_body = rejected_resp.next_response().await.unwrap();
        assert_eq!(error_codes(&rejected_body), &["MAX_ROOT_FIELDS_LIMIT"]);

        // 2. Root fields selected through inline and named fragments count toward the limit, as
        // documented on `RouterLimitsConfig::max_root_fields`, so 6 root fields wrapped in
        // fragments are also rejected with HTTP 400 and `MAX_ROOT_FIELDS_LIMIT`:
        let fragment_6_root_fields = r#"
            query BypassMaxRootFields {
                ... {
                    r1: me { id }
                    r2: me { name }
                    r3: topProducts { name }
                }
                ...MoreRootFields
            }
            fragment MoreRootFields on Query {
                r4: me { username }
                r5: topProducts { upc }
                r6: topProducts { price }
            }
        "#;
        let req = make_request(&schema, fragment_6_root_fields);
        let mut rejected_resp = service.oneshot(req).await.unwrap();
        assert_eq!(
            rejected_resp.response.status(),
            http::StatusCode::BAD_REQUEST
        );
        let rejected_body = rejected_resp.next_response().await.unwrap();
        assert_eq!(
            error_codes(&rejected_body),
            &["MAX_ROOT_FIELDS_LIMIT"],
            "fragment-wrapped root fields should count toward max_root_fields"
        );

        // Make sure the mock service is never called, since every request should have been rejected
        // before reaching it.
        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test]
    async fn test_max_root_fields_counts_field_in_fragment_and_selection_once() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            ..Default::default()
        };

        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            let (_req, responder) = handle.next_request().await.unwrap();
            responder.send_response(supergraph::Response::fake_builder().build().unwrap());
        });

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        // Both selections of `me` merge into a single root field.
        let query = "{ me { id } ... { me { name } } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert!(body.errors.is_empty());

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn test_max_root_fields_counts_repeated_fragment_spread_once() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            ..Default::default()
        };

        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            let (_req, responder) = handle.next_request().await.unwrap();
            responder.send_response(supergraph::Response::fake_builder().build().unwrap());
        });

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query = "{ ...Me ...Me } fragment Me on Query { me { id } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert!(body.errors.is_empty());

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn test_max_root_fields_counts_fragment_reached_through_another_fragment_once() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(2),
            ..Default::default()
        };

        let (mock, mut handle) =
            tower_test::mock::pair::<supergraph::Request, supergraph::Response>();
        let driver = tokio::spawn(async move {
            let (_req, responder) = handle.next_request().await.unwrap();
            responder.send_response(supergraph::Response::fake_builder().build().unwrap());
        });

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        // `Me` is spread both directly and through `MeAndProducts`: two distinct root fields.
        let query = r#"
            { ...MeAndProducts ...Me }
            fragment MeAndProducts on Query { ...Me topProducts { name } }
            fragment Me on Query { me { id } }
        "#;
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert!(body.errors.is_empty());

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn test_max_root_fields_counts_each_alias_across_fragments() {
        let schema = Schema::parse(
            include_str!("../../testdata/supergraph.graphql"),
            &Default::default(),
        )
        .unwrap();
        let config = RouterLimitsConfig {
            max_root_fields: Some(1),
            ..Default::default()
        };

        let (mock, handle) = tower_test::mock::pair::<supergraph::Request, supergraph::Response>();

        let service = ServiceBuilder::new()
            .layer(EnforceOperationLimitsLayer::new(&config))
            .service(mock);

        let query = "{ me { id } ... { otherMe: me { name } } }";
        let mut response = service.oneshot(make_request(&schema, query)).await.unwrap();
        let body = response.next_response().await.unwrap();
        assert_eq!(error_codes(&body), &["MAX_ROOT_FIELDS_LIMIT"]);

        crate::plugin::test::assert_no_mock_calls(handle).await;
    }
}
