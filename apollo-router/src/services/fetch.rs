//! Fetch request and response types.

use std::sync::Arc;

use serde_json_bytes::Value;
use serde_json_bytes::json;
use tokio::sync::mpsc;
use tower::BoxError;

use crate::Context;
use crate::error::Error;
use crate::error::FetchError;
use crate::graphql::Request as GraphQLRequest;
use crate::json_ext::Path;
use crate::plugins::subscription::SubscriptionConfig;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::fetch::FetchNode;
use crate::query_planner::fetch::Variables;
use crate::query_planner::subscription::SubscriptionHandle;
use crate::query_planner::subscription::SubscriptionNode;

/// This extension key is private to apollo and may change in the future. Users should not rely on
/// its existence.
const SUBGRAPH_NAME_EXTENSION_KEY: &str = "apollo.private.subgraph.name";

// XXX(@goto-bus-stop): The `SubscriptionRequest` should not be an enum branch here in the future.
// The information it represents must be isolated to the subscription plugin.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Request {
    Fetch(FetchRequest),
    Subscription(SubscriptionRequest),
}

pub(crate) type Response = (Value, Vec<Error>);

/// One subgraph request for the fetches in `fetches`, all to the same subgraph. More than one
/// go out in the operation their batch members share.
pub(crate) struct FetchRequest {
    pub(crate) context: Context,
    pub(crate) supergraph_request: Arc<http::Request<GraphQLRequest>>,
    pub(crate) fetches: Vec<FetchWithVariables>,
    /// Whether this fetch is part of the deferred portion of an `@defer` query
    /// plan. Propagated to `subgraph::Request` so telemetry selectors can split
    /// primary vs deferred fetches.
    pub(crate) is_deferred: bool,
}

/// A fetch a request sends, with its variables under its own names.
pub(crate) struct FetchWithVariables {
    pub(crate) fetch_node: FetchNode,
    pub(crate) variables: Variables,
    /// The paths the fetch merges at that have something to fetch. An entity fetch reports
    /// errors that name no entity at each of them.
    pub(crate) paths: Vec<Path>,
    /// The places of the entities each of `paths` reached, when there are several: an entity
    /// they share is sent once, so `variables` lists it under all of them. Paths with type
    /// conditions over the same list can't tell their entities apart by path alone. Empty for a
    /// single path, which reached every entity in `variables`.
    pub(crate) entity_paths: Vec<Vec<Path>>,
    /// The fetch's part of the operation it shares with the other fetches of its request.
    pub(crate) batch_member: Option<Arc<BatchMember>>,
}

// XXX(@goto-bus-stop): The information represented by this request should be internal to the
// subscription plugin in the future
pub(crate) struct SubscriptionRequest {
    pub(crate) context: Context,
    pub(crate) subscription_node: SubscriptionNode,
    pub(crate) supergraph_request: Arc<http::Request<GraphQLRequest>>,
    pub(crate) variables: Variables,
    pub(crate) current_dir: Path,
    pub(crate) sender: mpsc::Sender<crate::graphql::Response>,
    pub(crate) subscription_handle: Option<SubscriptionHandle>,
    pub(crate) subscription_config: Option<SubscriptionConfig>,
}

#[buildstructor::buildstructor]
impl SubscriptionRequest {
    /// This is the constructor (or builder) to use when constructing a subscription Request.
    ///
    /// Required parameters are required in non-testing code to create a Request.
    #[builder(visibility = "pub")]
    fn new(
        context: Context,
        subscription_node: SubscriptionNode,
        supergraph_request: Arc<http::Request<GraphQLRequest>>,
        variables: Variables,
        current_dir: Path,
        sender: mpsc::Sender<crate::graphql::Response>,
        subscription_handle: Option<SubscriptionHandle>,
        subscription_config: Option<SubscriptionConfig>,
    ) -> Self {
        Self {
            context,
            subscription_node,
            supergraph_request,
            variables,
            current_dir,
            sender,
            subscription_handle,
            subscription_config,
        }
    }
}

/// Map a fetch error result to a [GraphQL error](GraphQLError).
pub(crate) trait ErrorMapping<T> {
    #[allow(clippy::result_large_err)]
    fn map_to_graphql_error(self, service_name: String, current_dir: &Path) -> Result<T, Error>;
}

impl<T> ErrorMapping<T> for Result<T, BoxError> {
    fn map_to_graphql_error(self, service_name: String, current_dir: &Path) -> Result<T, Error> {
        // TODO this is a problem since it restores details about failed service
        //  when errors have been redacted in the include_subgraph_errors module.
        //  Unfortunately, not easy to fix here, because at this point we don't
        //  know if we should be redacting errors for this subgraph...
        self.map_err(|e| match e.downcast::<FetchError>() {
            Ok(inner) => match *inner {
                FetchError::SubrequestHttpError { .. } => *inner,
                _ => FetchError::SubrequestHttpError {
                    status_code: None,
                    service: service_name,
                    reason: inner.to_string(),
                },
            },
            Err(e) => FetchError::SubrequestHttpError {
                status_code: None,
                service: service_name,
                reason: e.to_string(),
            },
        })
        .map_err(|e| e.to_graphql_error(Some(current_dir.to_owned())))
    }
}

/// Extension trait for adding a subgraph name associated with an error.
pub(crate) trait AddSubgraphNameExt {
    /// Add the subgraph name associated with an error
    fn with_subgraph_name(self, subgraph_name: &str) -> Self;

    /// Add the subgraph name associated with an error
    fn add_subgraph_name(&mut self, subgraph_name: &str);
}

impl AddSubgraphNameExt for Error {
    fn with_subgraph_name(mut self, subgraph_name: &str) -> Self {
        self.add_subgraph_name(subgraph_name);
        self
    }

    fn add_subgraph_name(&mut self, subgraph_name: &str) {
        self.extensions
            .insert(SUBGRAPH_NAME_EXTENSION_KEY, json!(subgraph_name));
    }
}

impl<T> AddSubgraphNameExt for Result<T, Error> {
    fn with_subgraph_name(self, subgraph_name: &str) -> Self {
        self.map_err(|e| e.with_subgraph_name(subgraph_name))
    }

    fn add_subgraph_name(&mut self, subgraph_name: &str) {
        if let Err(e) = self {
            e.add_subgraph_name(subgraph_name);
        }
    }
}

/// Extension trait for getting the subgraph name associated with an error, if any.
/// This removes the subgraph name from the error's extensions.
pub(crate) trait SubgraphNameExt {
    /// Get the subgraph name associated with an error, if any
    fn subgraph_name(&mut self) -> Option<String>;
}

impl SubgraphNameExt for Error {
    fn subgraph_name(&mut self) -> Option<String> {
        if let Some(subgraph_name) = self.extensions.remove(SUBGRAPH_NAME_EXTENSION_KEY) {
            subgraph_name
                .as_str()
                .map(|subgraph_name| subgraph_name.to_string())
        } else {
            None
        }
    }
}
